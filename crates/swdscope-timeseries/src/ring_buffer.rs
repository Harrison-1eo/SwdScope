use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap};
use std::io::{BufWriter, Write};
use std::path::Path;

use swdscope_core::{Result, SampleBatch, ScalarValue, VariableId};

/// Default per-channel SoA ring buffer capacity (2^17 = 131,072 samples ≈ 2 MB/channel).
pub const DEFAULT_CHANNEL_CAPACITY: usize = 1 << 17;

/// Per-channel ring buffer capacity for dynamically discovered text/binary channels.
pub const DYNAMIC_CHANNEL_CAPACITY: usize = 1 << 16;

/// Maximum standard per-channel capacity matching design manual (2^21 = 2,097,152 samples = 32 MB/channel).
pub const MAX_CHANNEL_CAPACITY: usize = 1 << 21;

/// Small nudge applied to duplicate/out-of-order samples so timestamps stay strictly increasing.
const DUPLICATE_EPSILON: f64 = 1e-6;
/// A backward jump larger than this is considered a possible device clock reset.
const LARGE_BACKWARD_JUMP_S: f64 = 0.5;
/// Number of consecutive monotonic ticks in a new clock segment required before
/// its bias is committed.
const RESET_CONFIRM_TICKS: usize = 3;
/// Number of recent positive raw intervals used to estimate an epoch's cadence.
const STEP_ESTIMATE_WINDOW: usize = 32;
/// Floor for the raw forward gap (in seconds) that is accepted immediately as
/// ordinary progress of the confirmed current clock segment. A gap at or below
/// this bound preserves its exact interval. For high-rate streams (the common
/// case) this fixed 0.25 s allowance covers long scheduler pauses, the 27 ms
/// old-frontier regression and 50 µs / 100 ms cadence variants, while rejecting
/// late samples from a far-away superseded clock range as untrusted jumps.
/// Slower streams get `2 × typical cadence` (see [`ChannelBuffer::forward_gap_limit`]).
const MAX_TRUSTED_FORWARD_GAP_S: f64 = 0.25;
/// Maximum per-tick raw spacing accepted while confirming a pending segment.
/// This preserves ordinary candidate spacing without letting an arbitrary
/// far-future jump through: 0.5 s matches the existing large-backward-jump
/// plausibility scale and bounds each confirmed-segment tick advance.
const MAX_SEGMENT_TICK_GAP_S: f64 = LARGE_BACKWARD_JUMP_S;

/// Bounded recent-interval tracker (no allocation) used to estimate the
/// nominal cadence of the current clock epoch. Taking the central pair average
/// from a small sorted window keeps isolated pauses from inflating the window.
#[derive(Debug, Clone, Copy)]
struct StepTracker {
    samples: [f64; STEP_ESTIMATE_WINDOW],
    len: usize,
    next: usize,
}

impl StepTracker {
    const fn new() -> Self {
        Self {
            samples: [0.0; STEP_ESTIMATE_WINDOW],
            len: 0,
            next: 0,
        }
    }

    fn clear(&mut self) {
        self.len = 0;
        self.next = 0;
    }

    fn push(&mut self, step: f64) {
        if step.is_finite() && step > 0.0 {
            self.samples[self.next] = step;
            self.next = (self.next + 1) % STEP_ESTIMATE_WINDOW;
            self.len = (self.len + 1).min(STEP_ESTIMATE_WINDOW);
        }
    }

    fn typical(&self) -> Option<f64> {
        if self.len == 0 {
            return None;
        }
        let mut sorted = [0.0_f64; STEP_ESTIMATE_WINDOW];
        sorted[..self.len].copy_from_slice(&self.samples[..self.len]);
        sorted[..self.len].sort_by(f64::total_cmp);
        let mid = self.len / 2;
        let center = if self.len.is_multiple_of(2) {
            0.5 * (sorted[mid - 1] + sorted[mid])
        } else {
            sorted[mid]
        };
        center.is_finite().then_some(center)
    }

    fn seed_from_span(&mut self, span: f64, ticks: usize) {
        if ticks >= 2 && span.is_finite() && span > 0.0 {
            self.clear();
            self.push(span / (ticks - 1) as f64);
        }
    }
}

/// Candidate low-clock epoch waiting for enough monotonic ticks to confirm a reset.
#[derive(Debug, Clone, Copy)]
struct PendingReset {
    /// Raw timestamp of the first tick of the candidate epoch.
    first_raw: f64,
    /// Raw timestamp of the most recent tick of the candidate epoch.
    prev_raw: f64,
    /// Mapped timestamp anchor assigned to `first_raw`.
    anchor: f64,
    /// Approximate gap between the old clock frontier and the candidate epoch.
    jump: f64,
    /// Count of monotonic forward ticks observed in the candidate epoch.
    ticks: usize,
    /// Highest raw timestamp seen in the current (old) epoch before the candidate began.
    old_frontier_raw: f64,
    /// Raw timestamps of the staged candidate ticks (index `0..ticks`).
    raws: [f64; RESET_CONFIRM_TICKS],
    /// Physical ring slots holding the staged candidate ticks. Their provisional
    /// timestamps are clamped near the confirmed frontier and are rewritten only
    /// when the candidate is confirmed.
    slots: [usize; RESET_CONFIRM_TICKS],
}

/// Candidate new clock segment after a raw forward jump too large to be trusted
/// as immediate current-epoch progress. The first sample is clamped at the
/// confirmed mapped frontier. Only after [`RESET_CONFIRM_TICKS`] consecutive
/// monotonic ticks is the new bias committed, and even then the unknown gap is
/// folded away: the candidate's first raw value is anchored at the frontier and
/// only its relative spacing is preserved. Thus an old-epoch stream (even a
/// sustained one that keeps advancing beyond any old raw ceiling) is compressed
/// at the frontier and can never produce a near-reset-gap future jump.
#[derive(Debug, Clone, Copy)]
struct PendingForward {
    /// Raw timestamp of the first (clamped) tick of the candidate segment.
    first_raw: f64,
    /// Raw timestamp of the most recent tick of the candidate segment.
    prev_raw: f64,
    /// Mapped timestamp anchor assigned to `first_raw` (the current frontier).
    anchor: f64,
    /// Count of monotonic forward ticks observed in the candidate segment.
    ticks: usize,
    /// Raw timestamps of the staged candidate ticks (index `0..ticks`).
    raws: [f64; RESET_CONFIRM_TICKS],
    /// Physical ring slots holding the staged candidate ticks.
    slots: [usize; RESET_CONFIRM_TICKS],
}

/// Columnar Structure-of-Arrays (SoA) fixed-capacity ring buffer with zero dynamic allocation on push.
///
/// # Monotonically segmented clock
///
/// Stored timestamps are strictly increasing. The channel maintains only one
/// confirmed raw frontier, one `time_bias`, recent cadence samples, and at most
/// one pending candidate (backward reset or large forward jump). It deliberately
/// keeps **no** archived epoch table and no raw-range → old-time matcher.
///
/// * **Before any confirmed reset/backward history** the raw stream is a single
///   forward timeline: every finite forward interval is mapped as `raw + bias`
///   with its exact spacing preserved (including sparse CSV / slow channels
///   with 0.5 s, 1 s, 10 s or larger gaps).
/// * **Ordinary forward progress after a reset** (`raw > frontier` and gap ≤
///   the forward gap limit, at least
///   `MAX_TRUSTED_FORWARD_GAP_S` = 0.25 s and twice the typical cadence for
///   very slow streams) is mapped immediately through the current bias, so a
///   real pause (10/20/27 ms …) keeps its exact raw interval.
/// * **Untrusted large forward jumps** (`raw > frontier`, gap above the limit)
///   start a pending forward segment. Its first two ticks are staged
///   provisionally clamped within a few ULPs of the last emitted timestamp and
///   never move the confirmed frontier, bias or timeline. After
///   `RESET_CONFIRM_TICKS` consecutive monotonic candidate ticks (for pending
///   **forward** candidates each spacing must be below
///   `MAX_SEGMENT_TICK_GAP_S` = 0.5 s) the confirming tick rewrites the staged
///   ring slots to `anchor + (raw - first_raw)`: the new bias anchors the
///   candidate's first raw value at the frontier and preserves only its
///   relative spacing. The unknown gap is folded away, so a late or sustained
///   old-epoch stream beyond any window/raw ceiling can only be
///   clamped/compressed at the frontier and never produces a near-reset-gap
///   future jump; an interrupted candidate is dropped without touching the
///   confirmed frontier or bias (its staged samples keep their provisional
///   clamped timestamps).
/// * **Backward jumps / resets** (`raw < frontier`) similarly start a pending
///   reset anchored at the frontier. Its first two ticks are likewise staged
///   clamped near the frontier; the third monotonic tick confirms and rewrites
///   the staged slots, preserving that candidate's relative spacing (including
///   small rollbacks that cross the old frontier). Unlike the forward
///   candidate's fixed `< 0.5 s` per-tick bound, a pending **reset** candidate
///   accepts a tick spacing `delta` when `delta < 0.5 s` *or*
///   `delta * 10 < jump` (where `jump` is the rollback gap), so a large
///   rollback can confirm a slow new clock whose ticks are ≥0.5 s apart.
///   Duplicates advance the confirmed timeline by at most `DUPLICATE_EPSILON`.
///
/// Boundaries/limitations: a late old-epoch sample within the trusted forward
/// gap is numerically indistinguishable from a real pause and is accepted as
/// ordinary forward progress; unknown jumps across segments are intentionally
/// discarded, so after a sustained old-clock segment is adopted the real new
/// epoch resumes at the compressed frontier rather than at its original old
/// bias. Pending **forward** candidates require `<0.5 s` per tick, so an
/// ultra-slow forward candidate of ≥0.5 s per tick stays clamped; pending
/// **reset** candidates can still confirm slow ticks when `delta * 10 < jump`
/// as described above. Candidate probes are only provisional (a few ULPs)
/// until the third confirming tick, so two-tick oscillations can never ratchet
/// or freeze the confirmed timeline.
pub struct ChannelBuffer {
    timestamps: Box<[f64]>,
    values: Box<[f64]>,
    capacity: usize,
    mask: usize,
    write_pos: usize,
    len: usize,
    /// Constant offset added to incoming timestamps after a backwards jump/device reset,
    /// preserving the true relative spacing of all subsequent samples.
    time_bias: f64,
    /// Raw timestamp of the last accepted sample of the confirmed clock segment
    /// (its raw frontier). Pending candidates never modify it until confirmed.
    last_raw_timestamp: Option<f64>,
    /// Mapped timestamp of the last confirmed clock sample, excluding any
    /// unconfirmed candidate probes. Candidates are anchored above this value
    /// and never advance it until [`RESET_CONFIRM_TICKS`] ticks confirm them.
    confirmed_t: Option<f64>,
    /// Candidate low-clock epoch. The bias is committed only after multiple
    /// consecutive monotonic new-epoch ticks confirm a real reset.
    pending_reset: Option<PendingReset>,
    /// Candidate segment for a forward raw jump larger than the trusted gap.
    pending_forward: Option<PendingForward>,
    /// Highest raw timestamp observed in the current confirmed segment.
    epoch_raw_max: Option<f64>,
    /// Bounded recent raw-interval samples of the current confirmed segment.
    epoch_steps: StepTracker,
    /// True once a backwards/reset or untrusted segment has been confirmed.
    /// Before any such history the raw stream is a single forward timeline, so
    /// legitimate sparse CSV / slowly sampled channels may advance by seconds
    /// or more and preserve their exact intervals. After a reset, old-epoch
    /// late samples can share the raw range, so large forward jumps become
    /// untrusted candidates instead of unbounded future jumps.
    has_reset_history: bool,
}

impl ChannelBuffer {
    /// Creates a new SoA ring buffer. `capacity` is clamped to
    /// `64..=MAX_CHANNEL_CAPACITY` and rounded up to the next power of two.
    ///
    /// This infallible constructor never panics or attempts an allocation
    /// larger than [`MAX_CHANNEL_CAPACITY`] (32 MiB combined f64 arrays). Use
    /// [`Self::try_with_capacity`] when an oversized request must be rejected
    /// instead of clipped.
    pub fn with_capacity(capacity: usize) -> Self {
        let cap = capacity.clamp(64, MAX_CHANNEL_CAPACITY).next_power_of_two();
        Self::allocate(cap)
    }

    /// Fallible capacity-checked constructor. Returns
    /// [`swdscope_core::SwdScopeError::InvalidValue`] when `capacity` exceeds
    /// [`MAX_CHANNEL_CAPACITY`], avoiding huge allocation attempts from
    /// caller-controlled sizes.
    pub fn try_with_capacity(capacity: usize) -> Result<Self> {
        if capacity > MAX_CHANNEL_CAPACITY {
            return Err(swdscope_core::SwdScopeError::InvalidValue(format!(
                "channel capacity {capacity} exceeds maximum {MAX_CHANNEL_CAPACITY}"
            )));
        }
        Ok(Self::allocate(capacity.max(64).next_power_of_two()))
    }

    fn allocate(cap: usize) -> Self {
        debug_assert!((64..=MAX_CHANNEL_CAPACITY).contains(&cap));
        Self {
            timestamps: vec![0.0; cap].into_boxed_slice(),
            values: vec![0.0; cap].into_boxed_slice(),
            capacity: cap,
            mask: cap - 1,
            write_pos: 0,
            len: 0,
            time_bias: 0.0,
            last_raw_timestamp: None,
            confirmed_t: None,
            pending_reset: None,
            pending_forward: None,
            epoch_raw_max: None,
            epoch_steps: StepTracker::new(),
            has_reset_history: false,
        }
    }

    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_CHANNEL_CAPACITY)
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn clear(&mut self) {
        self.write_pos = 0;
        self.len = 0;
        self.time_bias = 0.0;
        self.last_raw_timestamp = None;
        self.confirmed_t = None;
        self.pending_reset = None;
        self.pending_forward = None;
        self.epoch_raw_max = None;
        self.epoch_steps.clear();
        self.has_reset_history = false;
    }

    /// O(1) allocation-free sample append.
    ///
    /// Non-finite timestamps are ignored (the sample is not stored and does
    /// not initialize or disturb the clock state), so a leading NaN/Infinity
    /// cannot poison the raw frontier or the confirmed timeline.
    #[inline]
    pub fn push(&mut self, timestamp_s: f64, value: f64) {
        // Binary search, LTTB buckets, interpolation and FFT all require a non-decreasing
        // time axis. The channel keeps one confirmed, monotonically segmented clock:
        // ordinary forward progress is mapped immediately through `time_bias`; a
        // backward jump starts a pending reset candidate; a forward jump larger than
        // the trusted gap starts a pending forward candidate clamped at the frontier.
        // Only consecutive monotonic ticks confirm a candidate, and confirmation
        // anchors the candidate at the current frontier while preserving only its
        // relative spacing (the unknown gap across segments is folded away).
        if !timestamp_s.is_finite() {
            // Non-finite timestamps carry no clock information: ignore them
            // without touching the confirmed raw frontier or timeline.
            return;
        }
        let last = self.latest().map(|(t, _)| t);
        let slot = self.write_pos & self.mask;
        let mapped = if let Some(last_t) = last {
            let candidate = timestamp_s + self.time_bias;
            if !candidate.is_finite() {
                next_timestamp_after(last_t, DUPLICATE_EPSILON)
            } else {
                self.map_finite_sample(timestamp_s, slot)
            }
        } else {
            self.pending_reset = None;
            self.pending_forward = None;
            self.epoch_steps.clear();
            let mapped = timestamp_s + self.time_bias;
            self.last_raw_timestamp = Some(timestamp_s);
            self.confirmed_t = Some(mapped);
            self.epoch_raw_max = Some(timestamp_s);
            mapped
        };
        let idx = self.write_pos & self.mask;
        self.timestamps[idx] = mapped;
        self.values[idx] = value;
        self.write_pos = self.write_pos.wrapping_add(1);
        if self.len < self.capacity {
            self.len += 1;
        }
    }

    /// Maps one finite raw timestamp against the confirmed raw frontier and
    /// returns a stored timestamp strictly greater than the last emitted one.
    ///
    /// Candidates (pending reset or pending large-forward) are only staged:
    /// the first two ticks keep provisional timestamps clamped within a few
    /// ULPs of the last emitted/confirmed frontier and never move
    /// `confirmed_t`, `last_raw_timestamp`, `time_bias` or the cadence tracker.
    /// The confirming tick rewrites the staged ring slots to
    /// `anchor + (raw - first_raw)` and commits the new bias. An interrupted
    /// candidate is dropped; its staged samples remain at their provisional
    /// clamped timestamps and the interrupting sample is classified afresh
    /// against the unchanged confirmed state.
    ///
    /// Strategy (deliberately simple and conservative):
    /// 1. An open backward candidate is advanced first, so a small rollback can
    ///    cross the old raw frontier and still confirm by relative spacing.
    /// 2. An open large-forward candidate is cancelled immediately when `raw`
    ///    is ordinary progress near the confirmed frontier (isolated late-old
    ///    sample followed by real current-epoch ticks never freezes). Otherwise
    ///    the first two monotonic candidate ticks stay provisionally clamped
    ///    near the frontier and the confirming tick after
    ///    [`RESET_CONFIRM_TICKS`] ticks rewrites all staged ticks relative to
    ///    the anchor.
    /// 3. With no open candidate, `raw > frontier_raw` within
    ///    [`Self::forward_gap_limit`] advances the confirmed segment immediately
    ///    and preserves the exact interval (including 27 ms pauses).
    /// 4. `raw > frontier_raw` beyond that limit is an untrusted forward jump:
    ///    it starts a new pending forward candidate (staged clamped until
    ///    confirmation) and never adds its unknown gap to the timeline.
    /// 5. `raw == frontier_raw` is a duplicate nudged by at most
    ///    [`DUPLICATE_EPSILON`]. `raw < frontier_raw` starts a pending reset at
    ///    the frontier, staged clamped and confirmed only by consecutive
    ///    monotonic ticks (the third tick rewrites the staged relative spacing).
    fn map_finite_sample(&mut self, raw: f64, slot: usize) -> f64 {
        // A few ULPs keep clamped/candidate ticks strictly ordered without
        // inflating timestamps when a burst of late samples turns out not to be
        // a real reset.
        let frontier = self.clamped_frontier();
        let Some(confirmed_raw) = self.last_raw_timestamp else {
            // Unreachable for a non-empty buffer, but keep the function total.
            return frontier;
        };
        let confirmed_t = self.confirmed_t.unwrap_or(frontier);
        let last_emitted = self.latest().map(|(t, _)| t).unwrap_or(confirmed_t);

        // 1. Pending backward/reset candidate.
        if let Some(mut pending) = self.pending_reset.take() {
            // A single out-of-order sample below the frontier followed by an
            // ordinary forward tick above it is a resumed old clock, not a
            // confirmed reset. (A rollback crossing the old frontier has
            // already accumulated at least two candidate ticks at/below it.)
            let prev_tentative = pending.anchor + (pending.prev_raw - pending.first_raw);
            let delta = raw - pending.prev_raw;
            // Ordinary current-epoch progress is closer to the confirmed raw
            // frontier than to the previous candidate tick: an oscillating
            // low-clock probe pair (for example 0.0/0.1 below a confirmed
            // .302 frontier) must not turn the real .303 continuation into a
            // bogus third candidate tick that confirms a phantom epoch.
            let current_gap = raw - confirmed_raw;
            let gap_tolerance = 1e-12 * delta.abs().max(1.0);
            let closer_to_confirmed_frontier = pending.ticks >= 2
                && delta > 0.0
                && current_gap > gap_tolerance
                && current_gap + gap_tolerance < delta;
            // A genuine candidate crossing the old frontier keeps a cadence
            // comparable to its first interval; a large cadence break after
            // two probe ticks means the confirmed current epoch resumed.
            let previous_interval = if pending.ticks >= 2 {
                pending.raws[1] - pending.raws[0]
            } else {
                0.0
            };
            let cadence_break = pending.ticks >= 2
                && previous_interval > 0.0
                && (delta > 1.5 * previous_interval || delta < 0.5 * previous_interval);
            let resumed_old_clock = raw > confirmed_raw
                && raw + self.time_bias > confirmed_t
                && current_gap <= self.forward_gap_limit()
                && (raw + self.time_bias > prev_tentative
                    || closer_to_confirmed_frontier
                    || cadence_break);
            if !resumed_old_clock {
                // Do not cancel merely because the candidate catches up with the
                // old frontier: after a small rollback (e.g. 1–4 ms) a genuine new
                // epoch crosses old_frontier_raw by its third tick. A large jump
                // back into the old cadence is still rejected by `plausible_tick`
                // below, which is what distinguishes a resumed old clock from a
                // continuing new epoch.
                let plausible_tick =
                    delta > 0.0 && (delta < MAX_SEGMENT_TICK_GAP_S || delta * 10.0 < pending.jump);
                if plausible_tick {
                    pending.ticks += 1;
                    if pending.ticks >= RESET_CONFIRM_TICKS {
                        // Commit the bias and rewrite the staged ticks to the
                        // candidate's real relative spacing. The unknown gap
                        // across segments was folded into the anchor.
                        let new_bias = pending.anchor - pending.first_raw;
                        let tentative = pending.anchor + (raw - pending.first_raw);
                        if new_bias.is_finite()
                            && pending.anchor.is_finite()
                            && tentative.is_finite()
                            && tentative > confirmed_t
                        {
                            let staged = pending.ticks - 1;
                            return self.commit_staged_candidate(
                                pending.anchor,
                                pending.first_raw,
                                raw,
                                &pending.raws[..staged],
                                &pending.slots[..staged],
                            );
                        }
                        // Degenerate candidate: restart it instead of committing
                        // a bias that could move time backwards.
                        let restart_anchor = self.clamped_frontier();
                        self.pending_reset = Some(PendingReset {
                            first_raw: raw,
                            prev_raw: raw,
                            anchor: restart_anchor,
                            jump: pending.jump,
                            ticks: 1,
                            old_frontier_raw: pending.old_frontier_raw,
                            raws: [raw, 0.0, 0.0],
                            slots: [slot, 0, 0],
                        });
                        return restart_anchor;
                    }
                    // Still unconfirmed: keep the sample clamped within a few
                    // ULPs of the last emitted timestamp. The candidate's
                    // tentative span is NOT exposed and confirmed state stays
                    // untouched.
                    let mapped = next_timestamp_after(last_emitted, Self::tiny_nudge(last_emitted));
                    pending.prev_raw = raw;
                    pending.raws[pending.ticks - 1] = raw;
                    pending.slots[pending.ticks - 1] = slot;
                    self.pending_reset = Some(pending);
                    return mapped;
                }
                if delta == 0.0 {
                    // Repeated tick: restart accumulation at a fresh anchor so many
                    // duplicates cannot confirm a reset or cause a backwards step.
                    let restart_anchor = self.clamped_frontier();
                    self.pending_reset = Some(PendingReset {
                        first_raw: raw,
                        prev_raw: raw,
                        anchor: restart_anchor,
                        jump: pending.jump,
                        ticks: 1,
                        old_frontier_raw: pending.old_frontier_raw,
                        raws: [raw, 0.0, 0.0],
                        slots: [slot, 0, 0],
                    });
                    return restart_anchor;
                }
                if delta < 0.0 {
                    // The candidate epoch itself stepped backwards; restart there.
                    let jump = (pending.old_frontier_raw - raw).max(0.0);
                    let restart_anchor = self.clamped_frontier();
                    self.pending_reset = Some(PendingReset {
                        first_raw: raw,
                        prev_raw: raw,
                        anchor: restart_anchor,
                        jump,
                        ticks: 1,
                        old_frontier_raw: pending.old_frontier_raw,
                        raws: [raw, 0.0, 0.0],
                        slots: [slot, 0, 0],
                    });
                    return restart_anchor;
                }
                // Implausible forward jump while a low-clock candidate was open:
                // the old clock (or an older buffered sample) resumed. Drop the
                // candidate and classify this sample against the confirmed
                // frontier below (it is usually ordinary forward progress there).
            }
        }

        // 2. Pending large-forward candidate.
        if let Some(mut pending) = self.pending_forward.take() {
            // Ordinary current-epoch progress near the confirmed raw frontier
            // proves the earlier large jump was an isolated late sample.
            if raw > confirmed_raw && (raw - confirmed_raw) <= self.forward_gap_limit() {
                return self.accept_forward(raw, raw - confirmed_raw);
            }
            let delta = raw - pending.prev_raw;
            if delta > 0.0 && delta < MAX_SEGMENT_TICK_GAP_S {
                pending.ticks += 1;
                if pending.ticks >= RESET_CONFIRM_TICKS {
                    let new_bias = pending.anchor - pending.first_raw;
                    let tentative = pending.anchor + (raw - pending.first_raw);
                    if new_bias.is_finite()
                        && pending.anchor.is_finite()
                        && tentative.is_finite()
                        && tentative > confirmed_t
                    {
                        let staged = pending.ticks - 1;
                        return self.commit_staged_candidate(
                            pending.anchor,
                            pending.first_raw,
                            raw,
                            &pending.raws[..staged],
                            &pending.slots[..staged],
                        );
                    }
                    let restart_anchor = self.clamped_frontier();
                    self.pending_forward = Some(PendingForward {
                        first_raw: raw,
                        prev_raw: raw,
                        anchor: restart_anchor,
                        ticks: 1,
                        raws: [raw, 0.0, 0.0],
                        slots: [slot, 0, 0],
                    });
                    return restart_anchor;
                }
                let mapped = next_timestamp_after(last_emitted, Self::tiny_nudge(last_emitted));
                pending.prev_raw = raw;
                pending.raws[pending.ticks - 1] = raw;
                pending.slots[pending.ticks - 1] = slot;
                self.pending_forward = Some(pending);
                return mapped;
            }
            // Candidate interrupted (backward step or another implausible
            // jump, including a repeated sample): drop it and classify `raw`
            // from scratch against the unchanged confirmed state below.
        }

        // 3. Ordinary forward progress of the confirmed current segment.
        if raw > confirmed_raw {
            let gap = raw - confirmed_raw;
            if gap <= self.forward_gap_limit() {
                return self.accept_forward(raw, gap);
            }
            // 4. Untrusted large forward jump: clamp the first tick at the
            // frontier and wait for consecutive monotonic ticks before
            // adopting the candidate's relative spacing. The unknown jump is
            // never added to the timeline.
            let anchor = next_timestamp_after(last_emitted, Self::tiny_nudge(last_emitted));
            self.pending_forward = Some(PendingForward {
                first_raw: raw,
                prev_raw: raw,
                anchor,
                ticks: 1,
                raws: [raw, 0.0, 0.0],
                slots: [slot, 0, 0],
            });
            return anchor;
        }
        if raw == confirmed_raw {
            // 5a. Duplicate tick: keep strict ordering with a tiny ULP-scale
            // nudge, but leave the confirmed raw/time frontier unchanged. The
            // old fixed 1 us step per duplicate pushed the confirmed timeline
            // forward into the next real interval and swallowed its spacing.
            let mapped = next_timestamp_after(last_emitted, Self::tiny_nudge(last_emitted));
            self.pending_reset = None;
            self.pending_forward = None;
            self.confirmed_t = Some(confirmed_t);
            return mapped;
        }
        // 5b. Backward raw sample: start a pending reset clamped at the
        // frontier. Any non-duplicate raw timestamp below the frontier starts a
        // candidate regardless of absolute jump size, so sub-0.5 s device
        // resets work too; multiple consecutive monotonic ticks are still
        // required before committing the bias.
        let old_frontier_raw = self
            .epoch_raw_max
            .unwrap_or(confirmed_raw)
            .max(confirmed_raw);
        let anchor = next_timestamp_after(last_emitted, Self::tiny_nudge(last_emitted));
        self.pending_reset = Some(PendingReset {
            first_raw: raw,
            prev_raw: raw,
            anchor,
            jump: (old_frontier_raw - raw).max(0.0),
            ticks: 1,
            old_frontier_raw,
            raws: [raw, 0.0, 0.0],
            slots: [slot, 0, 0],
        });
        anchor
    }

    /// Accepts ordinary forward progress of the confirmed current segment,
    /// preserving the exact raw interval `gap`. Returns a timestamp strictly
    /// greater than the last emitted timestamp.
    fn accept_forward(&mut self, raw: f64, gap: f64) -> f64 {
        self.pending_reset = None;
        self.pending_forward = None;
        if gap.is_finite() && gap > 0.0 {
            self.epoch_steps.push(gap);
        }
        let confirmed_t = self.confirmed_t.unwrap_or_else(|| self.clamped_frontier());
        let last_emitted = self.latest().map(|(t, _)| t).unwrap_or(confirmed_t);
        self.last_raw_timestamp = Some(raw);
        self.record_current_raw(raw);
        let candidate = raw + self.time_bias;
        let mapped = if candidate.is_finite() && candidate > last_emitted && candidate > confirmed_t
        {
            candidate
        } else {
            next_timestamp_after(
                last_emitted.max(confirmed_t),
                Self::tiny_nudge(last_emitted.max(confirmed_t)),
            )
        };
        self.confirmed_t = Some(mapped);
        mapped
    }

    /// Rewrites staged candidate ring slots to `anchor + (raw - first_raw)`
    /// (preserving their relative spacing) and commits the confirming sample.
    /// `staged_raws`/`staged_slots` describe the earlier (unconfirmed) ticks;
    /// the current confirming tick is written by `push` with the returned
    /// timestamp. Returns the assigned timestamp for the confirming tick.
    fn commit_staged_candidate(
        &mut self,
        anchor: f64,
        first_raw: f64,
        confirming_raw: f64,
        staged_raws: &[f64],
        staged_slots: &[usize],
    ) -> f64 {
        let new_bias = anchor - first_raw;
        let mut previous = f64::NEG_INFINITY;
        for (index, (&raw, &staged_slot)) in staged_raws.iter().zip(staged_slots.iter()).enumerate()
        {
            let desired = anchor + (raw - first_raw);
            let assigned = if index == 0 || (desired.is_finite() && desired > previous) {
                desired
            } else {
                next_timestamp_after(previous, Self::tiny_nudge(previous))
            };
            self.timestamps[staged_slot] = assigned;
            previous = assigned;
        }
        let desired = anchor + (confirming_raw - first_raw);
        let assigned = if desired.is_finite() && desired > previous {
            desired
        } else {
            next_timestamp_after(previous, Self::tiny_nudge(previous))
        };
        let ticks = staged_raws.len() + 1;
        self.time_bias = new_bias;
        self.last_raw_timestamp = Some(confirming_raw);
        self.confirmed_t = Some(assigned);
        self.epoch_raw_max = Some(first_raw.max(confirming_raw));
        self.epoch_steps.clear();
        self.epoch_steps
            .seed_from_span(confirming_raw - first_raw, ticks);
        self.has_reset_history = true;
        self.pending_reset = None;
        self.pending_forward = None;
        assigned
    }

    /// Clamped candidate timestamp: one tiny nudge above the latest emitted
    /// timestamp (which may include provisional candidate probes). Candidate
    /// probes only consume ULPs here, never the candidate's tentative span.
    fn clamped_frontier(&self) -> f64 {
        let last_emitted = self
            .latest()
            .map(|(t, _)| t)
            .or(self.confirmed_t)
            .unwrap_or(0.0);
        next_timestamp_after(last_emitted, Self::tiny_nudge(last_emitted))
    }

    /// Maximum raw-domain forward gap still accepted immediately as ordinary
    /// progress of the confirmed current segment. High-rate streams use the
    /// fixed conservative floor [`MAX_TRUSTED_FORWARD_GAP_S`] (0.25 s); very
    /// slow streams scale with twice their recent typical cadence so ordinary
    /// forward ticks are never permanently clamped. Anything larger is bounded
    /// by [`Self::map_finite_sample`] as an untrusted pending segment and can
    /// only advance the timeline after confirmation, without its unknown gap.
    fn forward_gap_limit(&self) -> f64 {
        if !self.has_reset_history || self.epoch_steps.len == 0 {
            // No confirmed cadence yet (for example the first interval after
            // buffer creation or `clear`): accept this finite forward interval
            // so coarse synthetic time axes (0.5 s / 1 s / 10 s CSV-style
            // streams) keep their true spacing instead of being clamped.
            // Before any backwards/reset history there is no old-epoch raw
            // range that a large forward jump could ambiguously belong to.
            return f64::MAX;
        }
        let typical_step = self.epoch_steps.typical().unwrap_or(0.001);
        (typical_step * 2.0).max(MAX_TRUSTED_FORWARD_GAP_S)
    }

    #[inline]
    fn tiny_nudge(t: f64) -> f64 {
        t.abs().max(1.0) * 8.0 * f64::EPSILON
    }

    fn record_current_raw(&mut self, raw: f64) {
        self.epoch_raw_max = Some(match self.epoch_raw_max {
            Some(v) => v.max(raw),
            None => raw,
        });
    }

    #[inline]
    fn physical_index(&self, logical_idx: usize) -> usize {
        let start = self.write_pos.wrapping_sub(self.len);
        start.wrapping_add(logical_idx) & self.mask
    }

    #[inline]
    pub fn get(&self, logical_idx: usize) -> Option<(f64, f64)> {
        if logical_idx >= self.len {
            return None;
        }
        let p = self.physical_index(logical_idx);
        Some((self.timestamps[p], self.values[p]))
    }

    #[inline]
    pub fn get_unchecked_logical(&self, logical_idx: usize) -> (f64, f64) {
        let p = self.physical_index(logical_idx);
        (self.timestamps[p], self.values[p])
    }

    pub fn latest(&self) -> Option<(f64, f64)> {
        if self.len == 0 {
            None
        } else {
            self.get(self.len - 1)
        }
    }

    pub fn time_bounds(&self) -> Option<(f64, f64)> {
        if self.len == 0 {
            return None;
        }
        let (t0, _) = self.get_unchecked_logical(0);
        let (t1, _) = self.get_unchecked_logical(self.len - 1);
        Some((t0, t1))
    }

    /// First logical index whose timestamp is `>= t`.
    fn lower_bound_time(&self, t: f64) -> usize {
        let mut lo = 0usize;
        let mut hi = self.len;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.get_unchecked_logical(mid).0 < t {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// First logical index whose timestamp is `> t`.
    fn upper_bound_time(&self, t: f64) -> usize {
        let mut lo = 0usize;
        let mut hi = self.len;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.get_unchecked_logical(mid).0 <= t {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// O(log N) binary search returning logical index range `[start..end)` covering `[t_start, t_end]`.
    pub fn range_indices(&self, t_start: f64, t_end: f64) -> (usize, usize) {
        if self.len == 0 || !t_start.is_finite() || !t_end.is_finite() || t_end < t_start {
            return (0, 0);
        }
        // Lower bound for t_start
        let mut lo = 0usize;
        let mut hi = self.len;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.get_unchecked_logical(mid).0 < t_start {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        // Include 1 sample just before viewport start for clean edge line continuity
        let start_idx = lo.saturating_sub(1);

        // Upper bound for t_end
        let mut lo2 = start_idx;
        let mut hi2 = self.len;
        while lo2 < hi2 {
            let mid = lo2 + (hi2 - lo2) / 2;
            if self.get_unchecked_logical(mid).0 <= t_end {
                lo2 = mid + 1;
            } else {
                hi2 = mid;
            }
        }
        // Include 1 sample just past viewport end for clean edge continuity
        let end_idx = (lo2 + 1).min(self.len);
        (start_idx, end_idx)
    }

    /// O(log N) binary search returning the logical range `[lo..hi)` strictly
    /// inside the closed viewport `[t_start, t_end]` (no neighbor expansion).
    /// Returns `(0, 0)` for an empty/invalid viewport or non-finite bounds.
    pub fn strict_range_indices(&self, t_start: f64, t_end: f64) -> (usize, usize) {
        if self.len == 0 || !t_start.is_finite() || !t_end.is_finite() || t_end < t_start {
            return (0, 0);
        }
        let lo = self.lower_bound_time(t_start);
        let hi = self.upper_bound_time(t_end);
        if lo >= hi { (0, 0) } else { (lo, hi) }
    }

    /// Extracts `(timestamps, values)` inside `[t_start, t_end]`.
    pub fn extract_window(&self, t_start: f64, t_end: f64) -> (Vec<f64>, Vec<f64>) {
        let (lo, hi) = self.range_indices(t_start, t_end);
        let count = hi.saturating_sub(lo);
        let mut ts = Vec::with_capacity(count);
        let mut ys = Vec::with_capacity(count);
        for i in lo..hi {
            let (t, y) = self.get_unchecked_logical(i);
            ts.push(t);
            ys.push(y);
        }
        (ts, ys)
    }

    /// Extracts the most recent `max_samples` points.
    pub fn extract_recent(&self, max_samples: usize) -> (Vec<f64>, Vec<f64>) {
        let count = self.len.min(max_samples);
        let start = self.len - count;
        let mut ts = Vec::with_capacity(count);
        let mut ys = Vec::with_capacity(count);
        for i in start..self.len {
            let (t, y) = self.get_unchecked_logical(i);
            ts.push(t);
            ys.push(y);
        }
        (ts, ys)
    }

    /// Linearly interpolates or returns nearest value at `target_t` (for dual-cursor readout).
    pub fn sample_at_time(&self, target_t: f64) -> Option<f64> {
        if self.len == 0 || !target_t.is_finite() {
            return None;
        }
        let mut lo = 0usize;
        let mut hi = self.len;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.get_unchecked_logical(mid).0 < target_t {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo == 0 {
            return Some(self.get_unchecked_logical(0).1);
        }
        if lo >= self.len {
            return Some(self.get_unchecked_logical(self.len - 1).1);
        }
        let (t0, y0) = self.get_unchecked_logical(lo - 1);
        let (t1, y1) = self.get_unchecked_logical(lo);
        let dt = t1 - t0;
        if dt.abs() < 1e-12 {
            Some(y1)
        } else {
            let alpha = ((target_t - t0) / dt).clamp(0.0, 1.0);
            let value = y0 + alpha * (y1 - y0);
            if value.is_finite() {
                Some(value)
            } else {
                // Opposite-sign extreme finite values can overflow y1-y0 even
                // though their weighted interpolation is representable.
                let weighted = y0 * (1.0 - alpha) + y1 * alpha;
                weighted.is_finite().then_some(weighted)
            }
        }
    }
}

impl Default for ChannelBuffer {
    fn default() -> Self {
        Self::new()
    }
}

/// Multi-channel columnar time-series store holding per-channel `ChannelBuffer`s and latest raw values.
pub struct TimeSeriesStore {
    channel_capacity: usize,
    buffers: HashMap<VariableId, ChannelBuffer>,
    latest_raw: HashMap<VariableId, ScalarValue>,
    latest_time_s: f64,
}

impl TimeSeriesStore {
    pub fn with_channel_capacity(channel_capacity: usize) -> Self {
        Self {
            channel_capacity: channel_capacity.clamp(64, MAX_CHANNEL_CAPACITY),
            buffers: HashMap::new(),
            latest_raw: HashMap::new(),
            latest_time_s: 0.0,
        }
    }

    pub fn new() -> Self {
        Self::with_channel_capacity(DEFAULT_CHANNEL_CAPACITY)
    }

    pub fn ingest_batch(&mut self, batch: &SampleBatch) {
        let mut actual_latest = batch.timestamp_s;
        for pt in &batch.samples {
            let cap = self.channel_capacity;
            let buf = self
                .buffers
                .entry(pt.var_id)
                .or_insert_with(|| ChannelBuffer::with_capacity(cap));
            buf.push(batch.timestamp_s, pt.value);
            actual_latest =
                actual_latest.max(buf.latest().map(|(t, _)| t).unwrap_or(batch.timestamp_s));
            self.latest_raw.insert(pt.var_id, pt.raw);
        }
        self.latest_time_s = self.latest_time_s.max(actual_latest);
    }

    pub fn push_scalar(&mut self, id: VariableId, timestamp_s: f64, value: f64) {
        let _ = self.push_scalar_with_capacity(id, timestamp_s, value, self.channel_capacity);
    }

    pub fn push_scalar_with_capacity(
        &mut self,
        id: VariableId,
        timestamp_s: f64,
        value: f64,
        capacity: usize,
    ) -> f64 {
        let cap = capacity.clamp(64, MAX_CHANNEL_CAPACITY);
        let buf = self
            .buffers
            .entry(id)
            .or_insert_with(|| ChannelBuffer::with_capacity(cap));
        buf.push(timestamp_s, value);
        let actual_t = buf.latest().map(|(t, _)| t).unwrap_or(timestamp_s);
        self.latest_time_s = self.latest_time_s.max(actual_t);
        self.latest_raw.insert(id, ScalarValue::Float(value));
        actual_t
    }

    pub fn channel(&self, id: VariableId) -> Option<&ChannelBuffer> {
        self.buffers.get(&id)
    }

    pub fn latest_raw(&self, id: VariableId) -> Option<ScalarValue> {
        self.latest_raw.get(&id).copied()
    }

    pub fn remove_channel(&mut self, id: VariableId) {
        self.buffers.remove(&id);
        self.latest_raw.remove(&id);
    }

    pub fn latest_time_s(&self) -> f64 {
        self.latest_time_s
    }

    pub fn clear_all(&mut self) {
        for buf in self.buffers.values_mut() {
            buf.clear();
        }
        self.latest_raw.clear();
        self.latest_time_s = 0.0;
    }

    /// Exports selected channels inside `[t_start, t_end]` (or all data if `None`) to CSV using buffered I/O.
    ///
    /// Rows are the sorted, de-duplicated union of every selected channel's
    /// timestamps, produced with a k-way min-heap merge without copying points.
    /// **Only actual samples are written:** a cell is left empty when that
    /// channel has no sample at the union timestamp. No interpolation or
    /// nearest-neighbour synthesis is performed. Non-finite samples are also
    /// written as empty cells so a spreadsheet import never encounters
    /// `NaN`/`inf` tokens.
    ///
    /// The header is always a **single CSV line**. Channel names are escaped
    /// for spreadsheets after a header-only normalization: CR/LF characters
    /// are replaced with spaces (so a name containing a newline cannot split
    /// the header across physical lines and break line-oriented CSV readers),
    /// and an all-whitespace name is replaced with `channel_<1-based column>`.
    /// Normal single-line, non-blank names go through [`csv_escape_field`]
    /// unchanged and round-trip via [`csv_unescape_field`] after CSV quote
    /// removal; names containing line breaks or consisting only of whitespace
    /// cannot be recovered byte-for-byte from a line-parsed header.
    pub fn export_csv(
        &self,
        channels: &[(VariableId, String)],
        time_range: Option<(f64, f64)>,
        path: &Path,
    ) -> Result<usize> {
        let mut file = BufWriter::with_capacity(64 * 1024, std::fs::File::create(path)?);
        write!(file, "timestamp_s")?;
        for (col, (_, name)) in channels.iter().enumerate() {
            let normalized = normalize_csv_header_name(name, col);
            write!(file, ",{}", csv_escape_field(&normalized))?;
        }
        writeln!(file)?;

        let (range_start, range_end) = match time_range {
            Some((t0, t1)) => {
                if t0.is_nan() || t1.is_nan() || t1 < t0 {
                    file.flush()?;
                    return Ok(0);
                }
                (t0, t1)
            }
            None => (f64::NEG_INFINITY, f64::INFINITY),
        };
        let mut cursors: Vec<(&ChannelBuffer, usize, usize)> = Vec::new();
        let mut seen: HashMap<VariableId, usize> = HashMap::new();
        let mut col_cursors: Vec<Option<usize>> = vec![None; channels.len()];
        let mut heap: BinaryHeap<Reverse<(HeapTime, usize)>> = BinaryHeap::new();
        for (col, (id, _)) in channels.iter().enumerate() {
            if let Some(&cursor_idx) = seen.get(id) {
                col_cursors[col] = Some(cursor_idx);
                continue;
            }
            let Some(cb) = self.buffers.get(id) else {
                continue;
            };
            if cb.is_empty() {
                continue;
            }
            let (lo, hi) = if time_range.is_some() {
                let lo = cb.lower_bound_time(range_start);
                let hi = cb.upper_bound_time(range_end);
                if lo < hi { (lo, hi) } else { (0, 0) }
            } else {
                (0, cb.len())
            };
            if lo >= hi {
                continue;
            }
            let cursor_idx = cursors.len();
            let (first_t, _) = cb.get_unchecked_logical(lo);
            cursors.push((cb, lo, hi));
            seen.insert(*id, cursor_idx);
            col_cursors[col] = Some(cursor_idx);
            heap.push(Reverse((HeapTime(first_t), cursor_idx)));
        }

        let mut rows = 0usize;
        // Reuse one scratch list instead of allocating per row. For the value
        // check below each cursor only ever advances to strictly later
        // timestamps, so "this cursor's current sample is exactly this row's
        // timestamp" is equivalent to membership in row_cursors and is O(1)
        // (the old `row_cursors.contains` made wide exports O(columns²/row)).
        let mut row_cursors = Vec::with_capacity(cursors.len());
        while let Some(Reverse((HeapTime(t), cursor_idx))) = heap.pop() {
            if !t.is_finite() {
                break;
            }
            // Merge duplicate timestamps across channels into one row. Cursors
            // still point at this row's samples until every column is written,
            // so only exact hits are emitted; other channels stay blank.
            row_cursors.clear();
            row_cursors.push(cursor_idx);
            while let Some(Reverse((HeapTime(peek_t), peek_cursor))) = heap.peek().copied() {
                if peek_t.total_cmp(&t) != Ordering::Equal {
                    break;
                }
                heap.pop();
                row_cursors.push(peek_cursor);
            }
            // Shortest round-trippable f64 representation: no precision loss
            // for tiny/large signal values or timestamps.
            write!(file, "{t}")?;
            for cursor in col_cursors.iter().copied() {
                write!(file, ",")?;
                if let Some(cindex) = cursor {
                    let (cb, idx, _) = cursors[cindex];
                    let (sample_t, val) = cb.get_unchecked_logical(idx);
                    // A cursor whose current sample is at `t` belongs to this
                    // union row; later samples stay blank. Duplicate output
                    // columns share the same cursor and both emit this value.
                    if sample_t.total_cmp(&t) == Ordering::Equal && val.is_finite() {
                        write!(file, "{val}")?;
                    }
                }
            }
            writeln!(file)?;
            rows += 1;
            for &cindex in &row_cursors {
                advance_export_cursor(cindex, &mut cursors, &mut heap);
            }
        }
        file.flush()?;
        Ok(rows)
    }
}

/// Total-ordered timestamp wrapper for the export merge heap.
#[derive(Debug, Clone, Copy)]
struct HeapTime(f64);

impl PartialEq for HeapTime {
    fn eq(&self, other: &Self) -> bool {
        self.0.total_cmp(&other.0) == Ordering::Equal
    }
}

impl Eq for HeapTime {}

impl PartialOrd for HeapTime {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapTime {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0)
    }
}

fn advance_export_cursor(
    cursor_idx: usize,
    cursors: &mut [(&ChannelBuffer, usize, usize)],
    heap: &mut BinaryHeap<Reverse<(HeapTime, usize)>>,
) {
    let (cb, idx, hi) = &mut cursors[cursor_idx];
    *idx += 1;
    if *idx < *hi {
        let (next_t, _) = cb.get_unchecked_logical(*idx);
        heap.push(Reverse((HeapTime(next_t), cursor_idx)));
    }
}

/// Adds `delta` when representable, otherwise returns the next representable
/// f64 above `t` (negative values step toward zero). This preserves strict
/// timestamp monotonicity even when the timestamps are large relative to
/// `delta` (e.g. epoch-scale seconds where `t + 1e-6 == t`).
fn next_timestamp_after(t: f64, delta: f64) -> f64 {
    let nudged = t + delta;
    if nudged.is_finite() && nudged > t {
        return nudged;
    }
    if !t.is_finite() {
        return t;
    }
    if t == 0.0 {
        return f64::from_bits(1);
    }
    let bits = t.to_bits();
    let next = if bits & (1u64 << 63) == 0 {
        f64::from_bits(bits + 1)
    } else {
        f64::from_bits(bits - 1)
    };
    // There is no finite f64 above f64::MAX; saturate at the frontier rather
    // than fabricating an infinite timestamp that corrupts the whole axis.
    if next.is_finite() { next } else { t }
}

fn is_csv_formula_prefix(c: char) -> bool {
    matches!(c, '=' | '+' | '-' | '@' | '\t' | '\r')
}

/// Restricts a channel name to a single non-blank header cell before standard
/// spreadsheet escaping. CR/LF become spaces; names that are empty or consist
/// only of whitespace get a deterministic non-blank column fallback.
pub fn normalize_csv_header_name(name: &str, col_index: usize) -> String {
    let single_line: String = name
        .chars()
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .collect();
    if single_line.trim().is_empty() {
        format!("channel_{}", col_index + 1)
    } else {
        single_line
    }
}

/// Characters a spreadsheet may ignore before evaluating a cell as a formula.
/// Apostrophes are included so the escape/unescape prefix (which itself starts
/// with an apostrophe) stays unambiguous for names such as `"'=literal"`.
fn is_formula_leading_padding(c: char) -> bool {
    c == '\'' || c.is_whitespace()
}

fn starts_with_spreadsheet_formula(field: &str) -> bool {
    field
        .trim_start_matches(is_formula_leading_padding)
        .chars()
        .next()
        .is_some_and(is_csv_formula_prefix)
}

/// Reversibly neutralizes spreadsheet formula prefixes in a CSV header name.
///
/// A leading apostrophe is inserted when the name consists of any number of
/// apostrophes or Unicode whitespace followed by a formula trigger
/// (`= + - @`, tab or carriage return). The formula check is therefore made
/// after trimming whitespace a spreadsheet would ignore. [`csv_unescape_field`]
/// removes exactly the added apostrophe, so names beginning with one or more
/// literal apostrophes round-trip too. Fields with leading/trailing whitespace
/// (including non-ASCII whitespace such as NBSP or ideographic space) are
/// always quoted so CSV consumers cannot silently trim them; standard CSV
/// quoting for commas, quotes and line breaks is applied last.
///
/// Note that CSV quoting alone does not make a line break safe for a
/// **line-oriented CSV header parser**. [`TimeSeriesStore::export_csv`]
/// therefore normalizes CR/LF to spaces and replaces all-whitespace header
/// names with a non-blank column fallback; this function remains a general
/// reversible CSV field escaper for fields/tests that keep embedded newlines.
pub fn csv_escape_field(field: &str) -> String {
    let mut s = field.to_string();
    if starts_with_spreadsheet_formula(field) {
        s.insert(0, '\'');
    }
    let has_edge_whitespace = field.chars().next().is_some_and(char::is_whitespace)
        || field.chars().last().is_some_and(char::is_whitespace);
    if has_edge_whitespace || s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

/// Reverses the spreadsheet-safe prefix added by [`csv_escape_field`].
/// Pass the already-unquoted field value (after CSV quote removal).
pub fn csv_unescape_field(field: &str) -> String {
    if let Some(remainder) = field.strip_prefix('\'')
        && starts_with_spreadsheet_formula(remainder)
    {
        return remainder.to_string();
    }
    field.to_string()
}

impl Default for TimeSeriesStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_wraps_cleanly_and_binary_searches() {
        let mut rb = ChannelBuffer::with_capacity(64);
        for i in 0..200 {
            rb.push(i as f64 * 0.01, (i as f64).sin());
        }
        assert_eq!(rb.len(), 64);
        let (t0, t1) = rb.time_bounds().unwrap();
        assert!((t0 - 1.36).abs() < 1e-9);
        assert!((t1 - 1.99).abs() < 1e-9);

        let (ts, _) = rb.extract_window(1.50, 1.60);
        assert!(ts.first().copied().unwrap() <= 1.50);
        assert!(ts.last().copied().unwrap() >= 1.60);

        let interp = rb.sample_at_time(1.505).unwrap();
        assert!(interp.is_finite());
    }

    #[test]
    fn backward_timestamp_jump_is_rebased_preserving_spacing() {
        let mut rb = ChannelBuffer::with_capacity(64);
        rb.push(100.0, 1.0);
        rb.push(100.001, 2.0);
        // Device timer reset / host clock step back by ~100 s.
        rb.push(0.0, 3.0);
        rb.push(0.001, 4.0);
        rb.push(0.002, 5.0);
        let (ts, _) = rb.extract_recent(rb.len());
        assert_eq!(ts.len(), 5);
        assert!(ts.windows(2).all(|w| w[1] > w[0]));
        for pair in ts.windows(2).skip(2) {
            assert!(
                ((pair[1] - pair[0]) - 0.001).abs() < 1e-6,
                "post-jump spacing collapsed: {ts:?}"
            );
        }
        // Exact duplicates stay strictly ordered with a ULP-scale nudge rather
        // than consuming a full 1 us of the next real sample interval.
        rb.push(0.002, 6.0);
        let (ts2, _) = rb.extract_recent(rb.len());
        let last_gap = ts2[ts2.len() - 1] - ts2[ts2.len() - 2];
        assert!(
            last_gap > 0.0 && last_gap <= DUPLICATE_EPSILON,
            "duplicate gap={last_gap}"
        );
        // The following genuine 10 us interval must remain ~10 us after a burst
        // of duplicates instead of collapsing to ULP/noise.
        for value in 7..=21 {
            rb.push(0.002, value as f64);
        }
        rb.push(0.002_010, 22.0);
        let (ts3, _) = rb.extract_recent(2);
        let genuine_gap = ts3[1] - ts3[0];
        assert!(
            (genuine_gap - 1.0e-5).abs() < 1.0e-8,
            "post-duplicate genuine gap={genuine_gap}"
        );
    }

    #[test]
    fn small_clock_reset_keeps_forward_progress_after_pause_jump() {
        // Regression: a 4 ms rollback on a 1 kHz clock must rebase to the
        // current frontier, then a 10 ms scheduler pause (raw 0.012 -> 0.022)
        // must advance the stored time by 10 ms (not be misclassified as a late
        // sample from the 0..10 ms old epoch and frozen at the frontier).
        let mut rb = ChannelBuffer::with_capacity(128);
        let mut raws: Vec<f64> = (0..=10).map(|i| i as f64 * 0.001).collect();
        raws.extend([
            0.006, 0.007, 0.008, 0.009, 0.010, 0.011, 0.012, 0.022, 0.023, 0.024,
        ]);
        for &raw in &raws {
            rb.push(raw, raw);
        }
        let (ts, _) = rb.extract_recent(rb.len());
        assert_eq!(ts.len(), raws.len());
        assert!(
            ts.windows(2).all(|w| w[1] > w[0]),
            "not strictly increasing: {ts:?}"
        );
        for (i, &t) in ts.iter().enumerate() {
            // The first new-epoch tick is anchored a few ULPs above the old
            // frontier (10 ms), then every subsequent 1 ms raw tick maps 1 ms
            // later. The pause to 0.022 therefore lands at 26 ms.
            let expected_ms = if i <= 10 {
                i as f64
            } else if i <= 17 {
                10.0 + (i - 11) as f64
            } else {
                26.0 + (i - 18) as f64
            };
            assert!(
                (t * 1000.0 - expected_ms).abs() < 1e-6,
                "index {i} raw={} stored={}ms expected={expected_ms}ms; all={ts:?}",
                raws[i],
                t * 1000.0
            );
        }
        assert!(
            ((ts[18] - ts[17]) - 0.010).abs() < 1e-9,
            "post-pause jump did not preserve its 10 ms spacing: {ts:?}"
        );
    }

    #[test]
    fn small_rollback_past_old_frontier_confirms_reset_without_compression() {
        // Regression: raw 0.009 -> 0.010 -> 0.011 crosses the old frontier
        // (0.010) on the third candidate tick. That must still confirm the
        // 1 ms rollback instead of cancelling the pending reset and squeezing
        // the samples into consecutive ULPs at 11 ms.
        let mut rb = ChannelBuffer::with_capacity(128);
        let mut raws: Vec<f64> = (0..=10).map(|i| i as f64 * 0.001).collect();
        raws.extend([0.009, 0.010, 0.011, 0.012]);
        for &raw in &raws {
            rb.push(raw, raw);
        }
        let (ts, _) = rb.extract_recent(rb.len());
        assert_eq!(ts.len(), raws.len());
        assert!(
            ts.windows(2).all(|w| w[1] > w[0]),
            "not strictly increasing: {ts:?}"
        );
        // First candidate tick is just above the old 10 ms frontier; the three
        // following new-epoch ticks must each advance by the full 1 ms spacing.
        assert!(
            (ts[11] - 0.010).abs() < 1e-9,
            "first reset tick was not anchored at old frontier: {ts:?}"
        );
        for i in 12..raws.len() {
            let gap = ts[i] - ts[i - 1];
            assert!(
                (gap - 0.001).abs() < 1e-9,
                "index {i} raw={} compressed: gap={} stored={ts:?}",
                raws[i],
                gap
            );
            let expected_ms = 10.0 + (i - 11) as f64;
            assert!(
                (ts[i] * 1000.0 - expected_ms).abs() < 1e-6,
                "index {i} stored={}ms expected={expected_ms}ms; all={ts:?}",
                ts[i] * 1000.0
            );
        }
    }

    #[test]
    fn reset_to_zero_then_pause_advances_with_real_raw_spacing() {
        let mut rb = ChannelBuffer::with_capacity(4096);
        for i in 0..=1000 {
            rb.push(i as f64 * 0.001, i as f64);
        }
        let old_frontier_t = rb.latest().unwrap().0;
        let new_raws = [0.0_f64, 0.001, 0.002, 0.010, 0.011, 0.012];
        for &raw in &new_raws {
            rb.push(raw, raw);
        }
        let (ts, _) = rb.extract_recent(rb.len());
        assert!(ts.windows(2).all(|w| w[1] > w[0]), "not monotonic: {ts:?}");
        for (j, &raw) in new_raws.iter().enumerate() {
            let stored = ts[1001 + j];
            let expected = old_frontier_t + raw;
            assert!(
                (stored - expected).abs() < 1e-9,
                "reset raw={raw}: stored={stored} expected={expected}; tail={:?}",
                &ts[1001..]
            );
        }
        // The 8 ms scheduler pause (raw 0.002 -> 0.010) must be preserved,
        // never collapsed to zero spacing at the old 1 s frontier.
        assert!(
            (ts[1004] - ts[1003] - 0.008).abs() < 1e-9,
            "tail={:?}",
            &ts[1001..]
        );
        assert!((ts[1005] - ts[1004] - 0.001).abs() < 1e-9);
        assert!((ts[1006] - ts[1005] - 0.001).abs() < 1e-9);
    }

    #[test]
    fn short_epoch_reset_to_zero_then_pause_is_not_stale_clamped() {
        let mut rb = ChannelBuffer::with_capacity(1024);
        for i in 0..=100 {
            rb.push(i as f64 * 0.001, i as f64);
        }
        let old_frontier_t = rb.latest().unwrap().0;
        let new_raws = [0.0_f64, 0.001, 0.002, 0.010, 0.011, 0.012, 0.022];
        for &raw in &new_raws {
            rb.push(raw, raw);
        }
        let (ts, _) = rb.extract_recent(rb.len());
        assert!(ts.windows(2).all(|w| w[1] > w[0]), "not monotonic: {ts:?}");
        for (j, &raw) in new_raws.iter().enumerate() {
            let expected = old_frontier_t + raw;
            assert!(
                (ts[101 + j] - expected).abs() < 1e-9,
                "raw={raw}: stored={} expected={expected}; tail={:?}",
                ts[101 + j],
                &ts[101..]
            );
        }
        assert!((ts[107] - ts[106] - 0.010).abs() < 1e-9);
    }

    #[test]
    fn small_rollback_then_pause_preserves_real_time() {
        let mut rb = ChannelBuffer::with_capacity(1024);
        for i in 0..=100 {
            rb.push(i as f64 * 0.001, i as f64);
        }
        let old_frontier_t = rb.latest().unwrap().0;
        let new_raws = [0.096_f64, 0.097, 0.098, 0.103, 0.104, 0.105];
        for &raw in &new_raws {
            rb.push(raw, raw);
        }
        let (ts, _) = rb.extract_recent(rb.len());
        assert!(ts.windows(2).all(|w| w[1] > w[0]), "not monotonic: {ts:?}");
        for (j, &raw) in new_raws.iter().enumerate() {
            let expected = old_frontier_t + (raw - 0.096);
            assert!(
                (ts[101 + j] - expected).abs() < 1e-9,
                "raw={raw}: stored={} expected={expected}; tail={:?}",
                ts[101 + j],
                &ts[101..]
            );
        }
        // Previously raw 0.103 was frozen at the 0.102 frontier and only
        // jumped at 0.110. The 5 ms pause must advance by 5 ms immediately.
        assert!((ts[104] - ts[103] - 0.005).abs() < 1e-9);
        assert!((ts[105] - ts[104] - 0.001).abs() < 1e-9);
        assert!((ts[106] - ts[105] - 0.001).abs() < 1e-9);
    }

    #[test]
    fn repeated_resets_to_zero_are_each_rebased_and_keep_pause_time() {
        let mut rb = ChannelBuffer::with_capacity(1024);
        for i in 0..=50 {
            rb.push(i as f64 * 0.001, i as f64);
        }
        let mut anchors = Vec::new();
        // Three immediate resets to zero: each 0/1/2 ms triplet confirms a
        // new epoch without matching the previous epoch's 2 ms frontier.
        for _ in 0..3 {
            anchors.push(rb.latest().unwrap().0);
            rb.push(0.0, 0.0);
            rb.push(0.001, 0.001);
            rb.push(0.002, 0.002);
        }
        rb.push(0.010, 0.010);
        rb.push(0.011, 0.011);
        let (ts, _) = rb.extract_recent(rb.len());
        assert_eq!(ts.len(), 51 + 3 * 3 + 2);
        assert!(ts.windows(2).all(|w| w[1] > w[0]), "not monotonic: {ts:?}");
        for (epoch, &anchor) in anchors.iter().enumerate() {
            let base = 51 + epoch * 3;
            for j in 0..3 {
                let raw = j as f64 * 0.001;
                let expected = anchor + raw;
                assert!(
                    (ts[base + j] - expected).abs() < 1e-9,
                    "epoch={epoch} j={j}: stored={} expected={expected}; tail={:?}",
                    ts[base + j],
                    &ts[51..]
                );
            }
        }
        let last_anchor = *anchors.last().unwrap();
        let tail = ts.len() - 2;
        assert!(
            (ts[tail] - (last_anchor + 0.010)).abs() < 1e-9,
            "tail={:?}",
            &ts[tail..]
        );
        assert!((ts[tail + 1] - (last_anchor + 0.011)).abs() < 1e-9);
        assert!((ts[tail + 1] - ts[tail] - 0.001).abs() < 1e-9);
    }

    #[test]
    fn late_old_frontier_samples_after_reset_to_zero_are_recognized_and_bounded() {
        let mut rb = ChannelBuffer::with_capacity(4096);
        for i in 0..=1000 {
            rb.push(i as f64 * 0.001, i as f64);
        }
        let old_frontier_t = rb.latest().unwrap().0;
        for i in 0..=12 {
            rb.push(i as f64 * 0.001, 100.0 + i as f64);
        }
        let before_stale = rb.latest().unwrap().0;
        let late_old = [0.9985_f64, 0.999, 1.000, 1.0005, 1.001];
        for &raw in &late_old {
            rb.push(raw, 999.0);
        }
        let after_stale = rb.latest().unwrap().0;
        assert!(
            after_stale >= before_stale && after_stale - before_stale < 0.005,
            "late old samples were neither compressed nor clamped: before={before_stale} after={after_stale}"
        );
        assert!(
            after_stale < old_frontier_t + 0.020,
            "late old frontier samples were not clamped: {after_stale}"
        );
        assert!(
            rb.pending_forward.is_none(),
            "a sustained old-clock burst must be folded into a confirmed segment, not kept pending forever"
        );
        // New-epoch progress resumes after the three-tick confirmation,
        // anchored at the current frontier with its real 1 ms spacing.
        let resume_anchor = after_stale;
        rb.push(0.013, 13.0);
        rb.push(0.014, 14.0);
        rb.push(0.015, 15.0);
        // The first two ticks are unconfirmed candidates and stay clamped;
        // the third tick confirms and rewrites the staged ring slots, so the
        // finalized history is inspected after confirmation.
        let (new_ts, _) = rb.extract_recent(3);
        let (t1, t2, t3) = (new_ts[0], new_ts[1], new_ts[2]);
        assert!(
            t1 > resume_anchor && t1 - resume_anchor < 1e-6,
            "first new-epoch tick was not clamped at the current frontier: anchor={resume_anchor} t1={t1}"
        );
        assert!(
            (t2 - t1 - 0.001).abs() < 1e-6 && (t3 - t2 - 0.001).abs() < 1e-6,
            "new epoch spacing was not preserved after late old stream: {t1} {t2} {t3}"
        );
        assert!(
            t3 < old_frontier_t + 0.020,
            "new epoch jumped after late old stream: {t3}"
        );
        assert!(rb.pending_reset.is_none() && rb.pending_forward.is_none());
    }

    fn xorshift64(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    #[test]
    fn randomized_reset_pause_sequences_keep_true_monotonic_new_epoch_time() {
        for seed in 1u64..=120 {
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(1);
            let replay_seed = state;
            let mut next_u64 = || xorshift64(&mut state);
            let mut rb = ChannelBuffer::with_capacity(1024);
            let old_count = 20 + (next_u64() % 140) as usize;
            let step_choices = [0.0005_f64, 0.001, 0.002, 0.005];
            let mut old_raw = 0.0_f64;
            let mut last_old_step = 0.001_f64;
            for _ in 0..=old_count {
                rb.push(old_raw, old_raw);
                last_old_step = step_choices[(next_u64() as usize) % step_choices.len()];
                old_raw += last_old_step;
            }
            let old_last_raw = old_raw - last_old_step;
            let old_last_t = rb.latest().unwrap().0;
            assert!((old_last_t - old_last_raw).abs() < 1e-12);
            // Mode 0/2: reset to zero; mode 1/3: roll back by 1..8 old ticks
            // (small rollback crossing/near the old frontier).
            let mode = next_u64() % 4;
            let reset_start = if mode % 2 == 0 {
                0.0
            } else {
                let back = 1.0 + (next_u64() % 8) as f64;
                (old_last_raw - back * last_old_step).max(0.0)
            };
            let mut new_raw = reset_start;
            let mut expected_times = Vec::new();
            // Confirmation ticks are contiguous at the old cadence (rollback
            // is at least two old ticks, so the pending candidate crosses the
            // old frontier naturally). Scheduler pauses up to 12 ms are then
            // exercised after the reset is confirmed.
            let confirm_steps = [last_old_step, last_old_step, last_old_step];
            let new_step_choices = [0.0005_f64, 0.001, 0.002, 0.010, 0.012];
            for tick in 0..24 {
                rb.push(new_raw, new_raw);
                expected_times.push(old_last_t + (new_raw - reset_start));
                let step = if tick < confirm_steps.len() {
                    confirm_steps[tick]
                } else {
                    new_step_choices[(next_u64() as usize) % new_step_choices.len()]
                };
                new_raw += step;
            }
            let (ts, _) = rb.extract_recent(rb.len());
            let new_ts = &ts[ts.len() - expected_times.len()..];
            assert!(
                ts.windows(2).all(|w| w[1] > w[0]),
                "seed={seed} replay={replay_seed}: not strictly monotonic: {new_ts:?}"
            );
            for (i, (&got, &expected)) in new_ts.iter().zip(&expected_times).enumerate() {
                assert!(
                    (got - expected).abs() < 1e-7,
                    "seed={seed} replay={replay_seed} mode={mode} reset_start={reset_start} \
                     old_last={old_last_raw}: index {i} got={got} expected={expected}; \
                     new_ts={new_ts:?}"
                );
            }
        }
    }

    #[test]
    fn isolated_late_sample_does_not_shift_future_timestamps() {
        let mut rb = ChannelBuffer::with_capacity(64);
        for (t, y) in [
            (10.0, 1.0),
            (10.001, 2.0),
            (10.0005, 99.0),
            (10.002, 3.0),
            (10.003, 4.0),
        ] {
            rb.push(t, y);
        }
        let (ts, _) = rb.extract_recent(rb.len());
        assert!(ts.windows(2).all(|w| w[1] > w[0]));
        assert!(
            (ts[3] - 10.002).abs() < 1e-9,
            "late sample shifted timeline: {ts:?}"
        );
        assert!(
            (ts[4] - 10.003).abs() < 1e-9,
            "late sample shifted timeline: {ts:?}"
        );
        assert!(((ts[4] - ts[3]) - 0.001).abs() < 1e-9);

        let mut consecutive = ChannelBuffer::with_capacity(64);
        for (t, y) in [
            (10.0, 1.0),
            (10.001, 2.0),
            (10.0005, 99.0),
            (10.0008, 98.0),
            (10.002, 3.0),
        ] {
            consecutive.push(t, y);
        }
        let (ts, _) = consecutive.extract_recent(consecutive.len());
        assert!(
            (ts[4] - 10.002).abs() < 1e-9,
            "two late samples shifted clock: {ts:?}"
        );

        let mut large = ChannelBuffer::with_capacity(64);
        for (t, y) in [
            (10.0, 1.0),
            (10.001, 2.0),
            (9.0, 97.0),
            (9.5, 96.0),
            (10.002, 3.0),
        ] {
            large.push(t, y);
        }
        let (ts, _) = large.extract_recent(large.len());
        assert!(
            (ts[4] - 10.002).abs() < 1e-9,
            "buffered older samples shifted clock: {ts:?}"
        );
    }

    #[test]
    fn csv_export_leaves_channels_blank_outside_their_time_range() {
        let mut store = TimeSeriesStore::new();
        let a = VariableId(1);
        let b = VariableId(2);
        for (t, a_value, b_value) in [(0.0, 10.0, 11.0), (0.5, 12.0, 13.0), (1.0, 14.0, 15.0)] {
            store.push_scalar(a, t, a_value);
            store.push_scalar(b, t, b_value);
        }
        store.push_scalar(a, 1.5, 16.0);
        store.push_scalar(a, 2.0, 17.0);
        let path = std::env::temp_dir().join(format!(
            "swdscope_export_clamp_{}_{}.csv",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let rows = store
            .export_csv(&[(a, "a".into()), (b, "b".into())], None, &path)
            .unwrap();
        assert_eq!(rows, 5);
        let csv = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(path);
        let lines: Vec<_> = csv.lines().collect();
        assert!(
            lines[4].ends_with(','),
            "stale endpoint value was emitted: {}",
            lines[4]
        );
        assert!(
            lines[5].ends_with(','),
            "stale endpoint value was emitted: {}",
            lines[5]
        );
        assert!(lines[3].ends_with(",15"));
    }

    #[test]
    fn two_consecutive_late_samples_do_not_confirm_clock_reset() {
        let mut rb = ChannelBuffer::with_capacity(64);
        for (t, y) in [
            (10.0, 1.0),
            (10.001, 2.0),
            (0.0, 90.0),
            (0.001, 91.0),
            (10.002, 3.0),
            (10.003, 4.0),
        ] {
            rb.push(t, y);
        }
        let (ts, ys) = rb.extract_recent(rb.len());
        assert_eq!(ts.len(), 6);
        assert_eq!(ys, vec![1.0, 2.0, 90.0, 91.0, 3.0, 4.0]);
        assert!(
            ts.windows(2).all(|w| w[1] > w[0]),
            "timestamps must stay strictly increasing: {ts:?}"
        );
        assert!(
            (ts[4] - 10.002).abs() < 1e-5,
            "two late samples shifted the timeline: {ts:?}"
        );
        assert!(
            (ts[5] - 10.003).abs() < 1e-5,
            "late samples shifted following timestamps: {ts:?}"
        );
        assert!(
            ts[5] < 11.0,
            "clock reset was falsely confirmed by two late samples: {ts:?}"
        );
    }

    #[test]
    fn repeated_zero_ticks_then_forward_tick_stays_monotonic() {
        let mut rb = ChannelBuffer::with_capacity(4096);
        rb.push(100.0, 1.0);
        rb.push(100.001, 2.0);
        rb.push(0.0, 3.0);
        let mut previous = rb.latest().unwrap().0;
        for _ in 0..2000 {
            rb.push(0.0, 4.0);
            let now = rb.latest().unwrap().0;
            assert!(
                now > previous,
                "duplicate tick moved time backwards: {previous} -> {now}"
            );
            previous = now;
        }
        for (t, y) in [(0.001, 5.0), (0.002, 6.0), (0.003, 7.0), (0.004, 8.0)] {
            rb.push(t, y);
            let now = rb.latest().unwrap().0;
            assert!(
                now > previous,
                "forward tick moved time backwards: {previous} -> {now}"
            );
            previous = now;
        }
        let (ts, _) = rb.extract_recent(rb.len());
        assert!(ts.iter().all(|t| t.is_finite()));
        assert!(ts.windows(2).all(|w| w[1] > w[0]));
        // Once confirmed, the new epoch ticks keep their relative spacing.
        for pair in ts.windows(2).rev().take(3) {
            assert!(
                ((pair[1] - pair[0]) - 0.001).abs() < 1e-6,
                "confirmed epoch spacing collapsed: {ts:?}"
            );
        }
    }

    #[test]
    fn one_isolated_tick_between_late_samples_does_not_reset() {
        let mut rb = ChannelBuffer::with_capacity(64);
        for (t, y) in [
            (10.0, 1.0),
            (10.001, 2.0),
            (0.0, 90.0),
            (0.001, 91.0),
            (0.002, 92.0),
            (10.002, 3.0),
            (10.003, 4.0),
        ] {
            rb.push(t, y);
        }
        let (ts, _) = rb.extract_recent(rb.len());
        assert!(ts.windows(2).all(|w| w[1] > w[0]), "not monotonic: {ts:?}");
        // Three monotonic low ticks confirm a reset, so the old 10.002 sample
        // is now far behind the new epoch and must not move time backwards.
        assert!(ts.iter().all(|t| t.is_finite()));
        let mut rb_none = ChannelBuffer::with_capacity(64);
        for (t, _) in [
            (10.0, 1.0),
            (10.001, 2.0),
            (0.0, 90.0),
            (0.001, 91.0),
            (10.002, 3.0),
            (10.003, 4.0),
        ] {
            rb_none.push(t, 1.0);
        }
        let (ts_none, _) = rb_none.extract_recent(rb_none.len());
        assert!(ts_none[4] < 11.0 && ts_none[5] < 11.0);
    }

    #[test]
    fn sub_half_second_real_reset_is_rebased_with_full_spacing() {
        let mut rb = ChannelBuffer::with_capacity(1024);
        rb.push(0.4, 0.0);
        rb.push(0.0, 1.0);
        for i in 1..=400 {
            rb.push(i as f64 * 0.001, i as f64);
        }
        let (ts, _) = rb.extract_recent(rb.len());
        assert_eq!(ts.len(), 402);
        assert!(
            ts.windows(2).all(|w| w[1] > w[0]),
            "timestamps must be strictly increasing: {ts:?}"
        );
        let span = ts[ts.len() - 1] - ts[0];
        assert!(
            (span - 0.4).abs() < 1e-6,
            "0.4s reset was squeezed instead of rebased: first={} last={} span={span}",
            ts[0],
            ts[ts.len() - 1]
        );
        // Confirmed new-epoch ticks keep their 1 ms spacing all the way to 0.4s.
        for pair in ts.windows(2).skip(3) {
            assert!(
                ((pair[1] - pair[0]) - 0.001).abs() < 1e-7,
                "post-reset spacing collapsed: {ts:?}"
            );
        }
    }

    #[test]
    fn late_old_epoch_sample_after_confirmed_reset_does_not_jump_forward() {
        let mut rb = ChannelBuffer::with_capacity(64);
        for (t, y) in [
            (100.0, 1.0),
            (100.001, 2.0),
            (0.0, 3.0),
            (0.001, 4.0),
            (0.002, 5.0),
            (0.003, 6.0),
            (0.004, 7.0),
            (100.0005, 99.0),
        ] {
            rb.push(t, y);
        }
        let (ts, ys) = rb.extract_recent(rb.len());
        assert_eq!(ts.len(), 8);
        assert_eq!(ys[7], 99.0);
        assert!(
            ts.windows(2).all(|w| w[1] > w[0]),
            "timestamps must be strictly increasing: {ts:?}"
        );
        assert!(
            ts[7] < 101.0,
            "late old-epoch sample permanently jumped the timeline: {ts:?}"
        );
        // The current epoch continues normally after the stale sample.
        rb.push(0.005, 8.0);
        let latest = rb.latest().unwrap().0;
        assert!(
            (latest - 100.006).abs() < 1e-3,
            "current epoch did not continue after stale old sample: {latest}"
        );
    }

    #[test]
    fn confirmed_reset_then_old_epoch_continuation_is_clamped_not_rebased_again() {
        let mut rb = ChannelBuffer::with_capacity(64);
        for (t, y) in [
            (100.0, 1.0),
            (100.001, 2.0),
            (10.0, 3.0),
            (10.001, 4.0),
            (10.002, 5.0),
            (100.002, 99.0),
        ] {
            rb.push(t, y);
        }
        let (ts, ys) = rb.extract_recent(rb.len());
        assert_eq!(ts.len(), 6);
        assert_eq!(ys[5], 99.0);
        assert!(
            ts.windows(2).all(|w| w[1] > w[0]),
            "timestamps must be strictly increasing: {ts:?}"
        );
        assert!(
            ts[5] < 101.0,
            "old-epoch frame caused a ~90s permanent jump: {ts:?}"
        );
        assert!(
            (ts[5] - 100.003).abs() < 1e-6,
            "old sample should be clamped at the confirmed frontier: {ts:?}"
        );

        // Three more frames that belong to the old raw epoch must not confirm
        // a bogus new reset or move time forward permanently.
        for (t, y) in [(100.003, 100.0), (100.004, 101.0), (100.005, 102.0)] {
            rb.push(t, y);
        }
        let (ts2, _) = rb.extract_recent(rb.len());
        assert!(ts2.windows(2).all(|w| w[1] > w[0]));
        assert!(
            ts2.iter().skip(5).all(|&t| t < 101.0),
            "three old-epoch frames shifted the timeline: {ts2:?}"
        );
        // The current 10.xxx epoch resumes after its own three monotonic
        // confirmation ticks, anchored at the current frontier. The unknown
        // old-stream gap was folded away rather than shifting time by ~90 s.
        let frontier_before_resume = rb.latest().unwrap().0;
        for (t, y) in [(10.003, 103.0), (10.004, 104.0), (10.005, 105.0)] {
            rb.push(t, y);
        }
        let resumed = rb.extract_recent(3).0;
        assert!(
            resumed.windows(2).all(|w| w[1] > w[0]),
            "resumed current epoch is not monotonic: {resumed:?}"
        );
        assert!(
            (resumed[1] - resumed[0] - 0.001).abs() < 1e-6
                && (resumed[2] - resumed[1] - 0.001).abs() < 1e-6,
            "current epoch lost its 1 ms spacing after old frames: {resumed:?}"
        );
        assert!(
            resumed[0] >= frontier_before_resume && resumed[2] - frontier_before_resume <= 0.003,
            "current epoch jumped or lost synchronization after old frames: frontier={frontier_before_resume} resumed={resumed:?}"
        );
        assert!(
            resumed[2] < 101.0,
            "current epoch jumped after old frames: {resumed:?}"
        );
    }

    #[test]
    fn long_old_clock_continuation_beyond_raw_max_is_clamped_not_jumped() {
        let mut rb = ChannelBuffer::with_capacity(64);
        for (t, y) in [
            (100.0, 1.0),
            (100.001, 2.0),
            (10.0, 3.0),
            (10.001, 4.0),
            (10.002, 5.0),
            (100.002, 6.0),
            (100.01, 7.0),
            (100.05, 8.0),
            (100.10, 9.0),
            (100.20, 10.0),
        ] {
            rb.push(t, y);
        }
        let (ts, ys) = rb.extract_recent(rb.len());
        assert_eq!(ts.len(), 10);
        assert_eq!(ys[9], 10.0);
        assert!(
            ts.windows(2).all(|w| w[1] > w[0]),
            "timestamps must be strictly increasing: {ts:?}"
        );
        assert!(
            ts.iter().skip(5).all(|&t| t < 101.0),
            "old clock continuation beyond raw_max jumped the timeline: {ts:?}"
        );
        assert!(
            (ts[5] - 100.003).abs() < 1e-6,
            "first old-stream tick should be clamped at the confirmed frontier: {ts:?}"
        );
        let expected_gaps = [0.008_f64, 0.040, 0.050, 0.100];
        for (pair, expected) in ts[5..].windows(2).zip(expected_gaps) {
            assert!(
                (pair[1] - pair[0] - expected).abs() < 1e-9,
                "old-stream relative spacing was not retained after clamping the unknown gap: {ts:?}"
            );
        }
        assert!(
            ts[9] - ts[5] < 0.25,
            "sustained old clock compressed into a near-reset jump: {ts:?}"
        );

        // The current 10.xxx epoch resumes after its own three-tick
        // confirmation anchored at the current frontier, preserving its 1 ms
        // spacing and never jumping near the old raw clock value.
        let frontier_before_resume = rb.latest().unwrap().0;
        for (t, y) in [
            (10.003, 11.0),
            (10.004, 12.0),
            (10.005, 13.0),
            (10.006, 14.0),
        ] {
            rb.push(t, y);
        }
        let (ts2, _) = rb.extract_recent(rb.len());
        assert_eq!(ts2.len(), 14);
        assert!(ts2.windows(2).all(|w| w[1] > w[0]));
        assert!(
            ts2[10] >= frontier_before_resume && ts2[13] - frontier_before_resume <= 0.005,
            "resumed epoch shifted away from the current frontier: frontier={frontier_before_resume} tail={:?}",
            &ts2[10..]
        );
        assert!(
            (ts2[11] - ts2[10] - 0.001).abs() < 1e-6
                && (ts2[12] - ts2[11] - 0.001).abs() < 1e-6
                && (ts2[13] - ts2[12] - 0.001).abs() < 1e-6,
            "resumed epoch lost its 1 ms spacing: {:?}",
            &ts2[10..]
        );
        assert!(
            ts2[13] < 101.0,
            "current epoch jumped after long old stream: {ts2:?}"
        );
        assert!(
            rb.pending_forward.is_none() && rb.pending_reset.is_none(),
            "confirmed new-epoch progress must leave no pending candidate"
        );
    }

    #[test]
    fn far_forward_untrusted_jump_is_clamped_until_confirmed() {
        let mut rb = ChannelBuffer::with_capacity(64);
        for (t, y) in [
            (100.0, 1.0),
            (100.001, 2.0),
            (10.0, 3.0),
            (10.001, 4.0),
            (10.002, 5.0),
            // Late old-epoch sample: larger than the 0.25 s trusted forward
            // gap, so it must be clamped at the frontier pending confirmation.
            (100.002, 6.0),
        ] {
            rb.push(t, y);
        }
        let pending = rb
            .pending_forward
            .expect("large forward jump should open a pending segment candidate");
        assert_eq!(pending.first_raw, 100.002);
        assert_eq!(pending.ticks, 1);
        assert_eq!(rb.last_raw_timestamp, Some(10.002));
        assert!(
            (rb.latest().unwrap().0 - 100.003).abs() < 1e-6,
            "untrusted forward jump must be clamped at the confirmed frontier: {}",
            rb.latest().unwrap().0
        );
        // A far-future single sample (300 s) is untrusted too and stays clamped;
        // it never produces a ~200 s jump with the old reset bias.
        rb.push(300.0, 7.0);
        let latest = rb.latest().unwrap().0;
        assert!(
            latest.is_finite() && latest < 101.0,
            "far-future sample jumped the timeline instead of being clamped: {latest}"
        );
        let pending = rb
            .pending_forward
            .expect("isolated far-future sample should remain an unconfirmed candidate");
        assert_eq!(pending.first_raw, 300.0);
        assert_eq!(pending.ticks, 1);
        // A continuous stream at that raw range confirms after three monotonic
        // ticks and keeps only its relative spacing at the current frontier.
        rb.push(300.001, 8.0);
        rb.push(300.002, 9.0);
        let (ts, _) = rb.extract_recent(rb.len());
        assert!(ts.windows(2).all(|w| w[1] > w[0]), "not monotonic: {ts:?}");
        assert!(
            ts.windows(2)
                .rev()
                .take(2)
                .all(|w| (w[1] - w[0] - 0.001).abs() < 1e-6),
            "confirmed far-future stream lost relative spacing: {ts:?}"
        );
        assert!(
            ts.iter().skip(5).all(|&t| t < 101.0),
            "confirmed far-future stream jumped the timeline: {ts:?}"
        );
        assert!(rb.pending_forward.is_none());
    }

    #[test]
    fn normal_monotone_sparse_timestamps_keep_true_intervals() {
        // Before any reset history the channel is one forward timeline:
        // sparse CSV / slow dynamic channels with 0.5 s, 1 s or 10 s steps must
        // keep their exact raw spacing instead of being folded at a frontier.
        let mut rb = ChannelBuffer::with_capacity(64);
        let raws = [0.0_f64, 0.5, 1.0, 2.0, 10.0, 110.0];
        for &raw in &raws {
            rb.push(raw, raw);
        }
        let (ts, _) = rb.extract_recent(rb.len());
        assert_eq!(ts.len(), raws.len());
        for (got, expected) in ts.iter().zip(raws) {
            assert!(
                (got - expected).abs() < 1e-12,
                "normal sparse forward interval was altered: got={ts:?} expected={raws:?}"
            );
        }
        assert!(ts.windows(2).all(|w| w[1] > w[0]));
        assert!(!rb.has_reset_history);
    }

    #[test]
    fn high1_late_old_sample_after_reset_to_zero_does_not_jump_timeline() {
        let mut rb = ChannelBuffer::with_capacity(4096);
        for i in 0..=1000 {
            rb.push(i as f64 * 0.001, i as f64);
        }
        for i in 0..=2 {
            rb.push(i as f64 * 0.001, 100.0 + i as f64);
        }
        let reset_frontier = rb.latest().unwrap().0;
        assert!(
            (reset_frontier - 1.002).abs() < 1e-6,
            "reset epoch should anchor at old frontier: {reset_frontier}"
        );
        // Old epoch 0..1 s late frontier sample. The old bug stored ~1.900
        // permanently shifting the whole new epoch.
        rb.push(0.900, 999.0);
        let late = rb.latest().unwrap().0;
        assert!(
            late >= reset_frontier && late - reset_frontier < 1e-6,
            "late old sample was not clamped at the reset frontier: before={reset_frontier} after={late}"
        );
        assert!(late < 1.01, "late old sample jumped to ~1.900: {late}");
        // The real new epoch resumes immediately at its true 1 ms spacing.
        let mut previous = late;
        for (j, raw) in [0.003_f64, 0.004, 0.005, 0.006].into_iter().enumerate() {
            rb.push(raw, raw);
            let now = rb.latest().unwrap().0;
            let expected = reset_frontier + (j + 1) as f64 * 0.001;
            assert!(
                (now - expected).abs() < 1e-6,
                "new epoch shifted after late old sample: raw={raw} got={now} expected={expected}"
            );
            assert!((now - previous - 0.001).abs() < 1e-6);
            previous = now;
        }
        assert!(previous < 1.01);
    }

    #[test]
    fn high1_old_burst_after_reset_is_compressed_and_new_epoch_resumes() {
        let mut rb = ChannelBuffer::with_capacity(4096);
        for i in 0..=1000 {
            rb.push(i as f64 * 0.001, i as f64);
        }
        for i in 0..=2 {
            rb.push(i as f64 * 0.001, 100.0 + i as f64);
        }
        let reset_frontier = rb.latest().unwrap().0;
        for raw in [0.900_f64, 0.901, 0.902, 0.903] {
            rb.push(raw, 999.0);
        }
        let after_old = rb.latest().unwrap().0;
        assert!(
            after_old - reset_frontier < 0.005,
            "old burst should be clamped/compressed near the frontier, not jump to ~1.9: before={reset_frontier} after={after_old}"
        );
        assert!(after_old < 1.01);
        // New epoch resumes near the current frontier, retaining 1 ms spacing
        // once its candidate confirms; it must not stay frozen at 1.9 either.
        for raw in [0.003_f64, 0.004, 0.005, 0.006] {
            rb.push(raw, raw);
        }
        // The first two ticks were staged as unconfirmed candidates; inspect
        // the finalized history after the third tick confirmed and rewrote them.
        let (tail, _) = rb.extract_recent(4);
        assert!(
            tail.windows(2).all(|w| w[1] > w[0]),
            "not monotonic: {tail:?}"
        );
        assert!(
            tail.iter()
                .all(|&t| t >= after_old && t < reset_frontier + 0.010),
            "new epoch jumped after old burst: reset_frontier={reset_frontier} after_old={after_old} tail={tail:?}"
        );
        for pair in tail.windows(2) {
            assert!(
                (pair[1] - pair[0] - 0.001).abs() < 1e-6,
                "new epoch lost 1 ms spacing after old burst: {tail:?}"
            );
        }
    }

    #[test]
    fn high1_late_old_sample_with_reset_epoch_starting_at_point_300() {
        let mut rb = ChannelBuffer::with_capacity(4096);
        for i in 0..=1300 {
            rb.push(i as f64 * 0.001, i as f64);
        }
        for raw in [0.300_f64, 0.301, 0.302] {
            rb.push(raw, 200.0 + raw);
        }
        let reset_frontier = rb.latest().unwrap().0;
        assert!(
            (reset_frontier - 1.302).abs() < 1e-6,
            "reset epoch should map raw .302 to old frontier 1.302: {reset_frontier}"
        );
        // Late old sample from deep inside the old raw range (old mapped
        // 1.0005, current bias would have produced 2.0005).
        rb.push(1.0005, 999.0);
        let late = rb.latest().unwrap().0;
        assert!(
            late >= reset_frontier && late - reset_frontier < 1e-6,
            "late old sample jumped: before={reset_frontier} after={late}"
        );
        assert!(late < 1.4, "late old sample was mapped to ~2.0005: {late}");
        // Real new epoch progress resumes at 1.303, 1.304, ... immediately.
        let mut previous = late;
        for (j, raw) in [0.303_f64, 0.304, 0.305].into_iter().enumerate() {
            rb.push(raw, raw);
            let now = rb.latest().unwrap().0;
            let expected = reset_frontier + (j + 1) as f64 * 0.001;
            assert!(
                (now - expected).abs() < 1e-6,
                "new epoch did not continue after late old sample: raw={raw} got={now} expected={expected}"
            );
            assert!((now - previous - 0.001).abs() < 1e-6);
            previous = now;
        }
        assert!(previous < 1.4);
    }

    #[test]
    fn high1_reset_100_to_10_sustained_old_stream_is_compressed_not_jumped() {
        let mut rb = ChannelBuffer::with_capacity(1024);
        for raw in [100.0_f64, 100.001] {
            rb.push(raw, raw);
        }
        for raw in [10.0_f64, 10.001, 10.002] {
            rb.push(raw, raw);
        }
        let reset_frontier = rb.latest().unwrap().0;
        assert!((reset_frontier - 100.003).abs() < 1e-6);
        // Sustained old-epoch stream beyond the old raw frontier (and beyond
        // the former active-stale raw_limit) at 10 ms spacing through 100.302.
        let old_stream: Vec<f64> = (0..=10).map(|k| 100.202 + k as f64 * 0.010).collect();
        let mut previous = reset_frontier;
        for &raw in &old_stream {
            rb.push(raw, 999.0);
            let now = rb.latest().unwrap().0;
            assert!(
                now > previous,
                "not monotonic at raw={raw}: {previous} -> {now}"
            );
            assert!(
                now - previous <= MAX_TRUSTED_FORWARD_GAP_S + 1e-9,
                "sustained old stream stepped past the maximum trusted forward gap: raw={raw} step={}",
                now - previous
            );
            assert!(
                now < 101.0,
                "sustained old stream jumped near/after the old raw+bias value (~190.301): raw={raw} stored={now}"
            );
            previous = now;
        }
        // Inspect finalized history after the third tick rewrote the staged
        // clamped ticks into their relative-spacing positions.
        let (stored, _) = rb.extract_recent(old_stream.len());
        assert!(stored[stored.len() - 1] - reset_frontier <= 0.102 + 1e-6);
        for pair in stored.windows(2) {
            assert!(
                (pair[1] - pair[0] - 0.010).abs() < 1e-6,
                "old stream relative spacing was not preserved after clamping the unknown gap: {stored:?}"
            );
        }
        // The true 10.xxx epoch resumes after the old stream stops, anchored
        // at the current frontier with its real 1 ms spacing (not frozen at
        // the old ~100.003 frontier and not jumped).
        let frontier_after_old = rb.latest().unwrap().0;
        for raw in [10.003_f64, 10.004, 10.005, 10.006] {
            rb.push(raw, raw);
        }
        let (tail, _) = rb.extract_recent(4);
        assert!(
            tail.windows(2).all(|w| w[1] > w[0]),
            "not monotonic: {tail:?}"
        );
        for pair in tail.windows(2) {
            assert!(
                (pair[1] - pair[0] - 0.001).abs() < 1e-6,
                "current epoch lost 1 ms spacing after sustained old stream: {tail:?}"
            );
        }
        assert!(
            tail.iter()
                .all(|&t| t >= frontier_after_old && t - frontier_after_old <= 0.004),
            "current epoch jumped or froze after sustained old stream: frontier={frontier_after_old} tail={tail:?}"
        );
        assert!(rb.pending_forward.is_none() && rb.pending_reset.is_none());
    }

    #[test]
    fn high1_cadence_variants_50us_and_100ms_stay_bounded() {
        for cadence in [0.00005_f64, 0.1] {
            let mut rb = ChannelBuffer::with_capacity(32768);
            let old_count = (1.0 / cadence).round() as usize;
            for i in 0..=old_count {
                let raw = i as f64 * cadence;
                rb.push(raw, raw);
            }
            let old_frontier_raw = old_count as f64 * cadence;
            let _ = old_frontier_raw;
            // Reset-to-zero new epoch confirmed by three ticks at this cadence.
            for k in 0..=2 {
                let raw = k as f64 * cadence;
                rb.push(raw, 100.0 + k as f64);
            }
            let reset_frontier = rb.latest().unwrap().0;
            assert!(
                reset_frontier >= 1.0 && reset_frontier < 1.0 + 2.0 * cadence + 1e-6,
                "cadence={cadence}: unexpected reset frontier {reset_frontier}"
            );
            // Late old .900 sample would have mapped near old_frontier + .9.
            rb.push(0.900, 999.0);
            let late = rb.latest().unwrap().0;
            assert!(
                late >= reset_frontier && late - reset_frontier < 1e-6,
                "cadence={cadence}: late old sample was not clamped: before={reset_frontier} after={late}"
            );
            assert!(
                late < 1.0 + 2.0 * cadence + 0.01,
                "cadence={cadence}: late old sample jumped to ~1.9: {late}"
            );
            // Real new epoch continues with exact cadence spacing.
            let mut previous = late;
            for k in 3..=5 {
                let raw = k as f64 * cadence;
                rb.push(raw, 200.0 + k as f64);
                let now = rb.latest().unwrap().0;
                let expected = reset_frontier + (k - 2) as f64 * cadence;
                assert!(
                    (now - expected).abs() < 1e-6,
                    "cadence={cadence}: new epoch shifted: k={k} got={now} expected={expected}"
                );
                assert!((now - previous - cadence).abs() < 1e-6);
                previous = now;
            }
            assert!(previous < 1.0 + 6.0 * cadence + 0.01);

            // Sustained old-clock stream at the same cadence after reset:
            // compressed relative spacing, never a ~reset-gap future jump.
            let mut stream_rb = ChannelBuffer::with_capacity(32768);
            for i in 0..=old_count {
                let raw = i as f64 * cadence;
                stream_rb.push(raw, raw);
            }
            for k in 0..=2 {
                let raw = k as f64 * cadence;
                stream_rb.push(raw, 100.0 + k as f64);
            }
            let base = stream_rb.latest().unwrap().0;
            let mut previous = base;
            for k in 0..=5 {
                let raw = 0.900 + k as f64 * cadence;
                stream_rb.push(raw, 999.0);
                let now = stream_rb.latest().unwrap().0;
                assert!(
                    now > previous,
                    "cadence={cadence}: old stream not monotonic"
                );
                assert!(
                    now - previous <= MAX_TRUSTED_FORWARD_GAP_S + 1e-9,
                    "cadence={cadence}: old stream exceeded trusted forward gap: {}",
                    now - previous
                );
                assert!(
                    now < base + 6.0 * cadence + 1e-6,
                    "cadence={cadence}: sustained old stream jumped: base={base} now={now}"
                );
                previous = now;
            }
            // Finalized history: the first two stream ticks were staged and
            // rewritten by the third tick, so inspect the ring contents now.
            let (old_stream_ts, _) = stream_rb.extract_recent(6);
            for pair in old_stream_ts.windows(2) {
                assert!(
                    (pair[1] - pair[0] - cadence).abs() < 1e-6,
                    "cadence={cadence}: old stream relative spacing not retained after confirmation: {old_stream_ts:?}"
                );
            }
            let finalized_previous = old_stream_ts[5];
            assert!(
                (finalized_previous - base - 5.0 * cadence).abs() < 1e-6,
                "cadence={cadence}: old stream relative spacing not retained: base={base} last={finalized_previous}"
            );
            let frontier_after_old = stream_rb.latest().unwrap().0;
            assert_eq!(frontier_after_old, finalized_previous);
            for k in 3..=6 {
                let raw = k as f64 * cadence;
                stream_rb.push(raw, 300.0 + k as f64);
            }
            let (tail, _) = stream_rb.extract_recent(4);
            assert!(tail.windows(2).all(|w| w[1] > w[0]));
            for pair in tail.windows(2) {
                assert!(
                    (pair[1] - pair[0] - cadence).abs() < 1e-6,
                    "cadence={cadence}: current epoch lost spacing after old stream: {tail:?}"
                );
            }
            assert!(
                tail.iter()
                    .all(|&t| t >= frontier_after_old
                        && t - frontier_after_old <= 4.0 * cadence + 1e-6),
                "cadence={cadence}: current epoch jumped after old stream: frontier={frontier_after_old} tail={tail:?}"
            );
        }
    }

    #[test]
    fn high3_alternating_unconfirmed_low_and_forward_probes_never_ratchet() {
        // PoC A: confirmed reset epoch at .300/.301/.302. Alternating samples
        // that never reach three monotonic ticks must not move the confirmed
        // frontier or anchor: the old code ratcheted +0.1 s per two-tick
        // "tentative" pair and froze the real .303 continuation ~10 s ahead.
        let mut rb = ChannelBuffer::with_capacity(4096);
        for i in 0..=1300 {
            rb.push(i as f64 * 0.001, i as f64);
        }
        for raw in [0.300_f64, 0.301, 0.302] {
            rb.push(raw, 200.0 + raw);
        }
        let reset_frontier = rb.latest().unwrap().0;
        assert!((reset_frontier - 1.302).abs() < 1e-6);
        assert_eq!(rb.last_raw_timestamp, Some(0.302));
        assert_eq!(rb.confirmed_t, Some(reset_frontier));
        let mut previous_latest = reset_frontier;
        for _ in 0..100 {
            for raw in [0.0_f64, 0.1] {
                rb.push(raw, 999.0);
                let latest = rb.latest().unwrap().0;
                assert!(latest > previous_latest, "tentative probes not monotonic");
                assert_eq!(
                    rb.last_raw_timestamp,
                    Some(0.302),
                    "unconfirmed low probes advanced the confirmed raw frontier"
                );
                assert_eq!(
                    rb.confirmed_t,
                    Some(reset_frontier),
                    "unconfirmed low probes advanced the confirmed timeline"
                );
                assert!(
                    latest - reset_frontier < 1e-9,
                    "unconfirmed probes consumed more than ULPs: latest={latest} frontier={reset_frontier}"
                );
                previous_latest = latest;
            }
        }
        // Real new-epoch continuation resumes at its true relative time.
        for (index, raw) in [0.303_f64, 0.304, 0.305].into_iter().enumerate() {
            rb.push(raw, raw);
            let now = rb.latest().unwrap().0;
            let expected = reset_frontier + (index + 1) as f64 * 0.001;
            assert!(
                (now - expected).abs() < 1e-6,
                "real new epoch was shifted after oscillating probes: raw={raw} got={now} expected={expected}"
            );
        }
        assert!(rb.latest().unwrap().0 < reset_frontier + 0.004);
        assert_eq!(rb.last_raw_timestamp, Some(0.305));
        assert!(rb.pending_reset.is_none() && rb.pending_forward.is_none());
        let (tail_ts, _) = rb.extract_recent(3);
        assert_eq!(tail_ts.len(), 3);

        // PoC B: confirmed reset epoch at 0/.001/.002. Alternating far-forward
        // pairs are never confirmed; the real .303 continuation must resume
        // with normal 1 ms spacing at the reset frontier, not freeze ~10 s away.
        let mut forward_rb = ChannelBuffer::with_capacity(4096);
        for i in 0..=1000 {
            forward_rb.push(i as f64 * 0.001, i as f64);
        }
        for k in 0..=2 {
            forward_rb.push(k as f64 * 0.001, 100.0 + k as f64);
        }
        let reset_zero_frontier = forward_rb.latest().unwrap().0;
        assert!((reset_zero_frontier - 1.002).abs() < 1e-6);
        let mut previous_latest = reset_zero_frontier;
        for _ in 0..100 {
            for raw in [50.0_f64, 50.1] {
                forward_rb.push(raw, 999.0);
                let latest = forward_rb.latest().unwrap().0;
                assert!(latest > previous_latest, "forward probes not monotonic");
                assert_eq!(
                    forward_rb.last_raw_timestamp,
                    Some(0.002),
                    "unconfirmed forward probes advanced the confirmed raw frontier"
                );
                assert_eq!(
                    forward_rb.confirmed_t,
                    Some(reset_zero_frontier),
                    "unconfirmed forward probes advanced the confirmed timeline"
                );
                assert!(
                    latest - reset_zero_frontier < 1e-9,
                    "unconfirmed forward probes consumed more than ULPs: latest={latest}"
                );
                previous_latest = latest;
            }
        }
        let true_raws: Vec<f64> = (0..20).map(|i| 0.303 + i as f64 * 0.001).collect();
        for (index, &raw) in true_raws.iter().enumerate() {
            forward_rb.push(raw, raw);
            let now = forward_rb.latest().unwrap().0;
            if index < 2 {
                // The .303 continuation is .301 s after confirmed raw .002,
                // beyond the high-rate trusted gap, so it restarts a segment
                // anchored at the confirmed frontier with clamped probes.
                assert_eq!(forward_rb.last_raw_timestamp, Some(0.002));
                assert!(
                    now - reset_zero_frontier < 1e-9,
                    "new-stream probes moved away from the frontier: {now}"
                );
            }
        }
        let (true_ts, _) = forward_rb.extract_recent(true_raws.len());
        assert!(
            true_ts.windows(2).all(|w| w[1] > w[0]),
            "real continuation not monotonic: {true_ts:?}"
        );
        for (index, &stored) in true_ts.iter().enumerate() {
            let expected = reset_zero_frontier + index as f64 * 0.001;
            assert!(
                (stored - expected).abs() < 1e-9,
                "real new stream after forward oscillation is not normal: index={index} stored={stored} expected={expected} all={true_ts:?}"
            );
        }
        assert_eq!(
            forward_rb.last_raw_timestamp,
            Some(*true_raws.last().unwrap())
        );
        assert!(forward_rb.pending_reset.is_none() && forward_rb.pending_forward.is_none());
    }

    #[test]
    fn high3_oscillating_probe_pairs_near_frontier_do_not_confirm_phantom_epoch() {
        // Any two-tick low pair (including values close to or equal to the
        // confirmed raw frontier) that ends without a cadence-consistent third
        // tick must not turn the real .303 continuation into a phantom reset.
        for pair in [
            (0.0_f64, 0.1),
            (0.0, 0.25),
            (0.0, 0.3019),
            (0.0, 0.302),
            (0.1, 0.0),
        ] {
            let mut rb = ChannelBuffer::with_capacity(2048);
            for i in 0..=1300 {
                rb.push(i as f64 * 0.001, i as f64);
            }
            for raw in [0.300_f64, 0.301, 0.302] {
                rb.push(raw, 200.0 + raw);
            }
            let reset_frontier = rb.latest().unwrap().0;
            assert!((reset_frontier - 1.302).abs() < 1e-6);
            for _ in 0..100 {
                for raw in [pair.0, pair.1] {
                    rb.push(raw, 999.0);
                    assert_eq!(rb.last_raw_timestamp, Some(0.302));
                    assert_eq!(rb.confirmed_t, Some(reset_frontier));
                    assert!(rb.latest().unwrap().0 - reset_frontier < 1e-9);
                }
            }
            for (index, raw) in [0.303_f64, 0.304, 0.305].into_iter().enumerate() {
                rb.push(raw, raw);
                let now = rb.latest().unwrap().0;
                let expected = reset_frontier + (index + 1) as f64 * 0.001;
                assert!(
                    (now - expected).abs() < 1e-6,
                    "pair={pair:?}: real continuation shifted: raw={raw} got={now} expected={expected}"
                );
            }
            assert_eq!(rb.last_raw_timestamp, Some(0.305));
            assert!(rb.pending_reset.is_none() && rb.pending_forward.is_none());
        }
    }

    #[test]
    fn high3_two_tick_low_probes_do_not_freeze_old_stream_for_seconds() {
        // PoC high2: two unconfirmed low-clock probes (0.0 then a 9 s tick)
        // must stay clamped; the old stream resuming at 100.002 must keep its
        // exact 1 ms spacing immediately instead of freezing for ~9000 ticks.
        let mut rb = ChannelBuffer::with_capacity(16384);
        rb.push(100.0, 1.0);
        rb.push(100.001, 2.0);
        let base = rb.latest().unwrap().0;
        rb.push(0.0, 3.0);
        rb.push(9.0, 4.0);
        assert_eq!(rb.last_raw_timestamp, Some(100.001));
        assert_eq!(rb.confirmed_t, Some(base));
        let pending = rb
            .pending_reset
            .expect("two low probes should still be an unconfirmed reset candidate");
        assert_eq!(pending.ticks, 2);
        assert!(rb.latest().unwrap().0 - base < 1e-9);
        let (_, ys) = rb.extract_recent(2);
        assert_eq!(ys, vec![3.0, 4.0], "candidate values must be retained");

        let total = 9000usize;
        let mut previous = rb.latest().unwrap().0;
        for i in 0..total {
            let raw = 100.002 + i as f64 * 0.001;
            rb.push(raw, 1000.0 + i as f64);
            let now = rb.latest().unwrap().0;
            assert!(now > previous, "old stream froze at i={i} raw={raw}");
            let expected = 100.002 + i as f64 * 0.001;
            assert!(
                (now - expected).abs() < 1e-9,
                "old stream lost spacing after two low probes: i={i} raw={raw} got={now} expected={expected}"
            );
            previous = now;
        }
        assert!((previous - 109.001).abs() < 1e-9);
        assert!(
            (rb.last_raw_timestamp.unwrap() - 109.001).abs() < 1e-9,
            "final confirmed raw frontier is stale: {:?}",
            rb.last_raw_timestamp
        );
        assert!(rb.pending_reset.is_none() && rb.pending_forward.is_none());
    }

    #[test]
    fn high3_forward_far_pair_then_real_epoch_recovers_immediately() {
        // Reset to zero is confirmed by 0/.001/.002; two far-forward ticks at
        // 1.010/1.410 used to store the tentative 1.402 mapping and freeze the
        // real .303 epoch for hundreds of ticks. They must stay clamped and the
        // real epoch must continue immediately with exact 1 ms spacing.
        let mut rb = ChannelBuffer::with_capacity(4096);
        for i in 0..=1000 {
            rb.push(i as f64 * 0.001, i as f64);
        }
        for k in 0..=2 {
            rb.push(k as f64 * 0.001, 100.0 + k as f64);
        }
        let reset_frontier = rb.latest().unwrap().0;
        assert!((reset_frontier - 1.002).abs() < 1e-6);
        rb.push(1.010, 50.0);
        rb.push(1.410, 51.0);
        assert_eq!(rb.last_raw_timestamp, Some(0.002));
        assert_eq!(rb.confirmed_t, Some(reset_frontier));
        let pending = rb
            .pending_forward
            .expect("far forward pair should remain an unconfirmed forward candidate");
        assert_eq!(pending.ticks, 2);
        assert!(rb.latest().unwrap().0 - reset_frontier < 1e-9);

        let true_raws: Vec<f64> = (0..20).map(|i| 0.303 + i as f64 * 0.001).collect();
        let mut previous = rb.latest().unwrap().0;
        for &raw in &true_raws {
            rb.push(raw, raw);
            let now = rb.latest().unwrap().0;
            assert!(now > previous, "real epoch frozen after far-forward pair");
            previous = now;
        }
        let (true_ts, _) = rb.extract_recent(true_raws.len());
        for (index, &stored) in true_ts.iter().enumerate() {
            let expected = reset_frontier + index as f64 * 0.001;
            assert!(
                (stored - expected).abs() < 1e-9,
                "real epoch after far-forward pair is not normal: index={index} stored={stored} expected={expected} all={true_ts:?}"
            );
        }
        assert_eq!(rb.last_raw_timestamp, Some(*true_raws.last().unwrap()));
        assert!(rb.pending_reset.is_none() && rb.pending_forward.is_none());
    }

    #[test]
    fn randomized_candidate_ab_oscillation_never_jumps_or_freezes() {
        for seed in 1u64..=48 {
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(91);
            let replay_seed = state;
            let mut next_u64 = || xorshift64(&mut state);
            let mut rb = ChannelBuffer::with_capacity(2048);
            for i in 0..=1000 {
                rb.push(i as f64 * 0.001, i as f64);
            }
            // Confirmed reset epoch 0/.001/.002 at frontier ~1.002.
            for k in 0..=2 {
                rb.push(k as f64 * 0.001, 100.0 + k as f64);
            }
            let reset_frontier = rb.latest().unwrap().0;
            assert_eq!(rb.last_raw_timestamp, Some(0.002));
            assert_eq!(rb.confirmed_t, Some(reset_frontier));
            let mut next_true_raw = 0.003_f64;
            for phase in 0..24 {
                let confirmed_before = rb.confirmed_t.unwrap();
                let raw_before = rb.last_raw_timestamp.unwrap();
                let latest_before = rb.latest().unwrap().0;
                let mut previous = latest_before;
                let attack = next_u64() % 5;
                let rounds = 8 + (next_u64() % 40) as usize;
                let push_probe = |rb: &mut ChannelBuffer, raw: f64, previous: &mut f64| {
                    rb.push(raw, 7.0);
                    let latest = rb.latest().unwrap().0;
                    assert!(
                        latest > *previous,
                        "seed={seed} replay={replay_seed} phase={phase} attack={attack}: probe not monotonic"
                    );
                    assert_eq!(
                        rb.last_raw_timestamp,
                        Some(raw_before),
                        "seed={seed} replay={replay_seed} phase={phase} attack={attack}: unconfirmed probe moved confirmed raw"
                    );
                    assert_eq!(
                        rb.confirmed_t,
                        Some(confirmed_before),
                        "seed={seed} replay={replay_seed} phase={phase} attack={attack}: unconfirmed probe moved confirmed time"
                    );
                    assert!(
                        latest - confirmed_before < 1e-9,
                        "seed={seed} replay={replay_seed} phase={phase} attack={attack}: probes consumed more than ULPs: latest={latest} confirmed={confirmed_before}"
                    );
                    *previous = latest;
                };
                match attack {
                    0 => {
                        // Low-clock A/B oscillation below the confirmed raw
                        // frontier: tick 1 / tick 2 then reverse, never third.
                        for _ in 0..rounds {
                            push_probe(&mut rb, 0.0, &mut previous);
                            push_probe(&mut rb, 0.0005, &mut previous);
                        }
                    }
                    1 => {
                        // Repeated low duplicate restarts at a fresh clamped anchor.
                        for _ in 0..rounds {
                            push_probe(&mut rb, 0.0, &mut previous);
                        }
                    }
                    2 => {
                        // Low pair then the old/current epoch sample interrupts
                        // before confirmation (two-tick recovery).
                        for _ in 0..rounds {
                            push_probe(&mut rb, 0.0, &mut previous);
                            push_probe(&mut rb, 0.0007, &mut previous);
                            push_probe(&mut rb, 0.0002, &mut previous);
                        }
                    }
                    3 => {
                        // Far-forward A/B oscillation: forward tick 1 / tick 2
                        // then reverse, never reaching the third confirming tick.
                        for _ in 0..rounds {
                            push_probe(&mut rb, raw_before + 50.0, &mut previous);
                            push_probe(&mut rb, raw_before + 50.1, &mut previous);
                        }
                    }
                    _ => {
                        // Single isolated far-forward probe followed by real
                        // current-epoch progress (cancels the candidate).
                        push_probe(&mut rb, raw_before + 50.0, &mut previous);
                    }
                }
                // Real stream recovery: 20 confirmed ticks must be normal,
                // monotonic, exactly spaced and anchored at the frontier the
                // attacks never moved.
                for j in 0..20 {
                    let raw = next_true_raw;
                    rb.push(raw, raw);
                    let now = rb.latest().unwrap().0;
                    assert_eq!(
                        rb.last_raw_timestamp,
                        Some(raw),
                        "seed={seed} replay={replay_seed} phase={phase} attack={attack} j={j}: recovery tick was not confirmed"
                    );
                    assert_eq!(
                        rb.confirmed_t,
                        Some(now),
                        "seed={seed} replay={replay_seed} phase={phase} attack={attack} j={j}: confirmed_t diverged"
                    );
                    let expected = confirmed_before + (raw - raw_before);
                    assert!(
                        (now - expected).abs() < 1e-6,
                        "seed={seed} replay={replay_seed} phase={phase} attack={attack} j={j}: recovery tick shifted: got={now} expected={expected} raw={raw} raw_before={raw_before}"
                    );
                    next_true_raw += 0.001;
                }
                let (tail, _) = rb.extract_recent(20);
                assert!(
                    tail.windows(2)
                        .all(|w| w[1] > w[0] && (w[1] - w[0] - 0.001).abs() < 1e-9),
                    "seed={seed} replay={replay_seed} phase={phase} attack={attack}: recovery stream spacing broken: {tail:?}"
                );
                assert!(rb.pending_reset.is_none() && rb.pending_forward.is_none());
            }
        }
    }

    #[test]
    fn leading_non_finite_timestamps_do_not_poison_first_finite_clock() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut rb = ChannelBuffer::with_capacity(64);
            rb.push(bad, 99.0);
            rb.push(f64::NAN, 98.0);
            rb.push(f64::INFINITY, 97.0);
            assert!(rb.is_empty(), "non-finite timestamps must be ignored");
            assert_eq!(rb.last_raw_timestamp, None);
            assert_eq!(rb.confirmed_t, None);
            let raws = [0.0_f64, 0.001, 0.002, 0.003, 0.004];
            for &raw in &raws {
                rb.push(raw, raw);
            }
            let (ts, ys) = rb.extract_recent(rb.len());
            assert_eq!(ts.len(), raws.len());
            assert_eq!(ys, raws.to_vec());
            for (index, (&got, &raw)) in ts.iter().zip(&raws).enumerate() {
                assert_eq!(
                    got, raw,
                    "leading {bad}: first finite clock shifted at {index}"
                );
            }
            for pair in ts.windows(2) {
                assert!((pair[1] - pair[0] - 0.001).abs() < 1e-15);
            }
            assert_eq!(rb.last_raw_timestamp, Some(0.004));
            assert_eq!(rb.confirmed_t, Some(0.004));
            // Mid-stream non-finite timestamps are ignored without disturbing
            // the confirmed clock either.
            rb.push(f64::NAN, 123.0);
            rb.push(0.005, 5.0);
            let (ts, ys) = rb.extract_recent(rb.len());
            assert_eq!(ts.len(), raws.len() + 1);
            assert_eq!(ts.last().copied(), Some(0.005));
            assert_eq!(ys.last().copied(), Some(5.0));
        }
    }

    #[test]
    fn high2_rollback_frontier_then_27ms_gap_and_1ms_ticks_preserve_real_time() {
        let mut rb = ChannelBuffer::with_capacity(4096);
        for i in 0..=1000 {
            rb.push(i as f64 * 0.001, i as f64);
        }
        let old_frontier_t = rb.latest().unwrap().0;
        for raw in [0.970_f64, 0.971, 0.972] {
            rb.push(raw, 200.0 + raw);
        }
        let rollback_frontier = rb.latest().unwrap().0;
        assert!(
            (rollback_frontier - (old_frontier_t + 0.002)).abs() < 1e-6,
            "rollback should anchor .970 at old frontier: {rollback_frontier}"
        );
        // Real current-epoch tick .999 is 27 ms after confirmed raw .972; it
        // must advance immediately preserving the exact 27 ms gap.
        rb.push(0.999, 999.0);
        let t999 = rb.latest().unwrap().0;
        assert!(
            (t999 - rollback_frontier - 0.027).abs() < 1e-9,
            "27 ms gap after rollback was not preserved: delta={}",
            t999 - rollback_frontier
        );
        assert!(
            (t999 - (old_frontier_t + 0.029)).abs() < 1e-6,
            "unexpected mapped time for raw .999: {t999}"
        );
        // Every following 1 ms real tick through 1.252 must advance by 1 ms;
        // the old bug froze this whole range and then jumped ~281 ms at 1.253.
        let mut previous = t999;
        for i in 0..=252 {
            let raw = 1.000 + i as f64 * 0.001;
            rb.push(raw, 1000.0 + i as f64);
            let now = rb.latest().unwrap().0;
            assert!(
                (now - previous - 0.001).abs() < 1e-9,
                "raw={raw}: expected 1 ms advance, got {} (prev={previous} now={now})",
                now - previous
            );
            previous = now;
        }
        assert!(
            (previous - (t999 + 0.253)).abs() < 1e-6,
            "continuous real ticks were frozen or jumped: start={t999} end={previous}"
        );
        assert!(
            (previous - (old_frontier_t + 0.282)).abs() < 1e-6,
            "unexpected final mapping after .999..1.252: {previous}"
        );
        assert!(rb.pending_forward.is_none() && rb.pending_reset.is_none());
    }

    #[test]
    fn randomized_segmented_clock_bounds_forward_steps_and_preserves_true_ticks() {
        let old_step_choices = [0.00005_f64, 0.0001, 0.0005, 0.001, 0.002, 0.005, 0.01, 0.05];
        let true_steps = [
            0.00005_f64,
            0.0001,
            0.0005,
            0.001,
            0.002,
            0.005,
            0.01,
            0.02,
            0.027,
            0.05,
            0.1,
            0.2,
        ];
        let large_pauses = [0.3_f64, 1.0];
        for seed in 1u64..=100 {
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(31);
            let replay_seed = state;
            let mut next_u64 = || xorshift64(&mut state);
            let mut rb = ChannelBuffer::with_capacity(1024);
            let old_count = 20 + (next_u64() % 60) as usize;
            let mut old_raw = 0.0_f64;
            let mut last_old_step = 0.001_f64;
            for _ in 0..=old_count {
                rb.push(old_raw, old_raw);
                last_old_step = old_step_choices[(next_u64() as usize) % old_step_choices.len()];
                old_raw += last_old_step;
            }
            let old_last_raw = old_raw - last_old_step;
            let old_last_t = rb.latest().unwrap().0;
            let reset_start = if next_u64() % 2 == 0 {
                0.0
            } else {
                let back = 1.0 + (next_u64() % 6) as f64;
                (old_last_raw - back * last_old_step).max(0.0)
            };
            let mut raws = vec![reset_start];
            for _ in 0..2 {
                let next = *raws.last().unwrap() + last_old_step;
                raws.push(next);
            }
            let mut current = *raws.last().unwrap();
            let mut forced_small_remaining = 0u32;
            for i in 0..180usize {
                let gap = if forced_small_remaining > 0 {
                    forced_small_remaining -= 1;
                    0.001
                } else if i % 17 == 5 {
                    let pause = large_pauses[(next_u64() as usize) % large_pauses.len()];
                    forced_small_remaining = 5;
                    pause
                } else {
                    true_steps[(next_u64() as usize) % true_steps.len()]
                };
                current += gap;
                raws.push(current);
            }
            let mut previous_stored = old_last_t;
            let mut last_confirmed: Option<(f64, f64)> = None;
            for (index, &raw) in raws.iter().enumerate() {
                let had_pending = rb.pending_reset.is_some() || rb.pending_forward.is_some();
                rb.push(raw, raw);
                let now = rb.latest().unwrap().0;
                assert!(
                    now.is_finite() && now > previous_stored,
                    "seed={seed} replay={replay_seed} index={index} raw={raw}: not strictly increasing (prev={previous_stored}, now={now})"
                );
                let stored_gap = now - previous_stored;
                assert!(
                    stored_gap <= MAX_TRUSTED_FORWARD_GAP_S + 1e-9,
                    "seed={seed} replay={replay_seed} index={index} raw={raw}: stored forward gap {stored_gap} exceeds trusted maximum"
                );
                if rb.confirmed_t == Some(now)
                    && let Some(confirmed_raw) = rb.last_raw_timestamp
                {
                    if !had_pending && let Some((prev_raw, prev_stored)) = last_confirmed {
                        let raw_gap = raw - prev_raw;
                        if raw_gap > 0.0 && raw_gap <= MAX_TRUSTED_FORWARD_GAP_S {
                            assert!(
                                (now - prev_stored - raw_gap).abs() < 1e-6,
                                "seed={seed} replay={replay_seed} index={index}: consecutive true tick spacing not preserved: raw_gap={raw_gap} stored_gap={} prev_raw={prev_raw} raw={raw}",
                                now - prev_stored
                            );
                        }
                    }
                    last_confirmed = Some((confirmed_raw, now));
                }
                previous_stored = now;
            }
            let final_stored = rb.latest().unwrap().0;
            let last_raw = *raws.last().unwrap();
            assert!(
                rb.last_raw_timestamp == Some(last_raw),
                "seed={seed}: final true tick remained an unconfirmed candidate: raw={last_raw} confirmed_raw={:?}",
                rb.last_raw_timestamp
            );
            assert_eq!(
                rb.confirmed_t,
                Some(final_stored),
                "seed={seed}: final confirmed timestamp diverged from the stored frontier"
            );
            assert!(
                rb.pending_reset.is_none() && rb.pending_forward.is_none(),
                "seed={seed}: final true tick left a pending candidate"
            );
        }
    }

    #[test]
    fn randomized_sustained_old_stream_cannot_jump_or_freeze_true_ticks() {
        let old_step_choices = [0.00005_f64, 0.0001, 0.0005, 0.001, 0.002, 0.005, 0.01, 0.05];
        let burst_step_choices = [0.00005_f64, 0.0001, 0.0005, 0.001, 0.002, 0.005, 0.01, 0.05];
        let true_step_choices = [
            0.00005_f64,
            0.0001,
            0.0005,
            0.001,
            0.002,
            0.005,
            0.01,
            0.02,
            0.027,
            0.05,
            0.1,
        ];
        for seed in 1u64..=100 {
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(47);
            let replay_seed = state;
            let mut next_u64 = || xorshift64(&mut state);
            let mut rb = ChannelBuffer::with_capacity(1024);
            let old_count = 20 + (next_u64() % 60) as usize;
            let mut old_raw = 0.0_f64;
            let mut last_old_step = 0.001_f64;
            for _ in 0..=old_count {
                rb.push(old_raw, old_raw);
                last_old_step = old_step_choices[(next_u64() as usize) % old_step_choices.len()];
                old_raw += last_old_step;
            }
            let old_last_raw = old_raw - last_old_step;
            let reset_start = if next_u64() % 2 == 0 {
                0.0
            } else {
                let back = 1.0 + (next_u64() % 6) as f64;
                (old_last_raw - back * last_old_step).max(0.0)
            };
            // Three contiguous reset-confirmation ticks.
            rb.push(reset_start, reset_start);
            rb.push(reset_start + last_old_step, reset_start + last_old_step);
            rb.push(
                reset_start + 2.0 * last_old_step,
                reset_start + 2.0 * last_old_step,
            );
            let reset_anchor = rb.latest().unwrap().0;
            let mut previous_stored = reset_anchor;

            // Sustained old-epoch stream continuing beyond the old raw frontier.
            let burst_len = 8 + (next_u64() % 20) as usize;
            let mut burst_raws: Vec<f64> = Vec::with_capacity(burst_len);
            let mut burst_raw = old_last_raw + last_old_step;
            for _ in 0..burst_len {
                rb.push(burst_raw, 999.0);
                let now = rb.latest().unwrap().0;
                assert!(
                    now.is_finite() && now > previous_stored,
                    "seed={seed} replay={replay_seed}: old burst not strictly increasing"
                );
                let step = now - previous_stored;
                assert!(
                    step <= MAX_TRUSTED_FORWARD_GAP_S + 1e-9,
                    "seed={seed} replay={replay_seed}: old burst forward step {step} exceeds trusted maximum"
                );
                burst_raws.push(burst_raw);
                previous_stored = now;
                burst_raw += burst_step_choices[(next_u64() as usize) % burst_step_choices.len()];
            }
            // Inspect finalized history: the first two burst ticks were staged
            // clamped candidates until the third confirmed and rewrote them.
            let (burst_stored, _) = rb.extract_recent(burst_len);
            for i in 1..burst_len {
                let raw_gap = burst_raws[i] - burst_raws[i - 1];
                let stored_gap = burst_stored[i] - burst_stored[i - 1];
                assert!(
                    (stored_gap - raw_gap).abs() < 2.0 * DUPLICATE_EPSILON,
                    "seed={seed} replay={replay_seed}: old burst relative spacing was not preserved after clamping: raw_gap={raw_gap} stored_gap={stored_gap}"
                );
            }

            // Real new-epoch ticks resume after the old burst stops. The first
            // resumes at the current frontier; all subsequent consecutive
            // ticks preserve true spacing and never remain frozen.
            let true_count = 40usize;
            let mut true_raws: Vec<f64> = Vec::with_capacity(true_count);
            let mut true_raw = reset_start + 3.0 * last_old_step;
            let mut previous_true_stored = previous_stored;
            for i in 0..true_count {
                rb.push(true_raw, true_raw);
                let now = rb.latest().unwrap().0;
                assert!(
                    now.is_finite() && now > previous_true_stored,
                    "seed={seed} replay={replay_seed}: true tick {i} frozen or non-monotonic (prev={previous_true_stored}, now={now})"
                );
                let step = now - previous_true_stored;
                assert!(
                    step <= MAX_TRUSTED_FORWARD_GAP_S + 1e-9,
                    "seed={seed} replay={replay_seed}: true tick {i} forward step {step} exceeds trusted maximum"
                );
                true_raws.push(true_raw);
                previous_true_stored = now;
                true_raw += true_step_choices[(next_u64() as usize) % true_step_choices.len()];
            }
            // Finalized true history after the three-tick reset confirmation
            // rewrote the staged ticks to their relative spacing.
            let (true_stored, _) = rb.extract_recent(true_count);
            for i in 3..true_count {
                let raw_gap = true_raws[i] - true_raws[i - 1];
                let stored_gap = true_stored[i] - true_stored[i - 1];
                assert!(
                    (stored_gap - raw_gap).abs() < 2.0 * DUPLICATE_EPSILON,
                    "seed={seed} replay={replay_seed}: true tick {i} spacing not preserved after old burst: raw_gap={raw_gap} stored_gap={stored_gap}"
                );
            }
            let raw_span = true_raws[true_count - 1] - true_raws[3];
            let stored_span = true_stored[true_count - 1] - true_stored[3];
            assert!(
                (stored_span - raw_span).abs() < 2.0 * DUPLICATE_EPSILON,
                "seed={seed} replay={replay_seed}: continuous true ticks were frozen/compressed: raw_span={raw_span} stored_span={stored_span}"
            );
        }
    }

    #[test]
    fn non_finite_timestamps_keep_buffer_monotonic() {
        let mut rb = ChannelBuffer::with_capacity(64);
        rb.push(1.0, 1.0);
        rb.push(f64::NAN, 2.0);
        rb.push(f64::INFINITY, 3.0);
        rb.push(f64::NEG_INFINITY, 4.0);
        rb.push(1.001, 5.0);
        let (ts, _) = rb.extract_recent(rb.len());
        assert!(ts.iter().all(|t| t.is_finite()));
        assert!(ts.windows(2).all(|w| w[1] > w[0]), "not monotonic: {ts:?}");
    }

    #[test]
    fn strict_range_indices_does_not_include_neighbors() {
        let mut rb = ChannelBuffer::with_capacity(128);
        for i in 0..100 {
            rb.push(i as f64 * 0.5, i as f64);
        }
        // range_indices keeps one neighbor on each side for UI line continuity.
        let (lo, hi) = rb.range_indices(2.0, 3.0);
        assert!(rb.get_unchecked_logical(lo).0 < 2.0);
        assert!(rb.get_unchecked_logical(hi - 1).0 > 3.0);
        // strict_range_indices only returns samples inside [2.0, 3.0].
        let (lo, hi) = rb.strict_range_indices(2.0, 3.0);
        assert!(hi > lo);
        assert_eq!(hi - lo, 3);
        for i in lo..hi {
            let (t, _) = rb.get_unchecked_logical(i);
            assert!((2.0..=3.0).contains(&t), "out-of-viewport sample {t}");
        }
        assert_eq!(rb.strict_range_indices(3.0, 2.0), (0, 0));
        assert_eq!(rb.strict_range_indices(2.1, 2.4), (0, 0));
        assert_eq!(rb.strict_range_indices(f64::NAN, 3.0), (0, 0));
        assert_eq!(rb.strict_range_indices(2.0, f64::INFINITY), (0, 0));
        let empty = ChannelBuffer::with_capacity(64);
        assert_eq!(empty.strict_range_indices(0.0, 1.0), (0, 0));
    }

    #[test]
    fn csv_export_uses_union_of_all_channel_timestamps_and_honors_time_range() {
        let mut store = TimeSeriesStore::new();
        let a = VariableId(1);
        let b = VariableId(2);
        // First channel is short; second channel extends well past its end.
        for (t, v) in [(0.0, 10.0), (1.0, 11.0)] {
            store.push_scalar(a, t, v);
        }
        for (t, v) in [
            (0.0, 20.0),
            (1.0, 21.0),
            (2.0, 22.0),
            (3.0, 23.0),
            (4.0, 24.0),
        ] {
            store.push_scalar(b, t, v);
        }
        let path = std::env::temp_dir().join(format!(
            "swdscope_export_union_{}_{}.csv",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let channels = [(a, "a".to_string()), (b, "b".to_string())];
        let rows = store.export_csv(&channels, None, &path).unwrap();
        assert_eq!(
            rows, 5,
            "all timestamps from the long channel must be exported"
        );
        let csv = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<_> = csv.lines().collect();
        assert_eq!(lines.len(), 6);
        assert_eq!(lines[1], "0,10,20");
        assert_eq!(lines[2], "1,11,21");
        assert_eq!(lines[3], "2,,22");
        assert_eq!(lines[4], "3,,23");
        assert_eq!(lines[5], "4,,24");

        // Time range filtering works even where the first channel has no data.
        let rows = store
            .export_csv(&channels, Some((1.5, 3.5)), &path)
            .unwrap();
        assert_eq!(rows, 2);
        let csv = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<_> = csv.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[1], "2,,22");
        assert_eq!(lines[2], "3,,23");

        // Inclusive boundaries keep exact endpoint rows.
        let rows = store
            .export_csv(&channels, Some((1.0, 2.0)), &path)
            .unwrap();
        assert_eq!(rows, 2);
        // Invalid and out-of-range windows yield no rows.
        assert_eq!(
            store
                .export_csv(&channels, Some((3.0, 2.0)), &path)
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .export_csv(&channels, Some((10.0, 20.0)), &path)
                .unwrap(),
            0
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn csv_export_merges_duplicate_timestamps_into_one_row() {
        let mut store = TimeSeriesStore::new();
        let a = VariableId(1);
        let b = VariableId(2);
        store.push_scalar(a, 0.0, 1.0);
        store.push_scalar(a, 0.5, 2.0);
        store.push_scalar(b, 0.25, 4.0);
        store.push_scalar(b, 0.5, 3.0);
        let path = std::env::temp_dir().join(format!(
            "swdscope_export_merge_{}_{}.csv",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let rows = store
            .export_csv(&[(a, "a".into()), (b, "b".into())], None, &path)
            .unwrap();
        assert_eq!(rows, 3);
        let csv = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<_> = csv.lines().collect();
        assert_eq!(lines[1], "0,1,");
        assert_eq!(lines[2], "0.25,,4");
        assert_eq!(lines[3], "0.5,2,3");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn csv_export_uses_round_trippable_float_format() {
        let mut store = TimeSeriesStore::new();
        let a = VariableId(1);
        let expected = [1e-7_f64, 4.9e-7, 5.1e-7, 1.234_567_890_123_45];
        for (i, value) in expected.into_iter().enumerate() {
            store.push_scalar(a, i as f64, value);
        }
        let path = std::env::temp_dir().join(format!(
            "swdscope_export_precision_{}_{}.csv",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        store.export_csv(&[(a, "a".into())], None, &path).unwrap();
        let csv = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let lines: Vec<_> = csv.lines().collect();
        assert_eq!(lines[0], "timestamp_s,a");
        for (line, expected_value) in lines[1..].iter().zip(expected) {
            let value_text = line.split_once(',').unwrap().1;
            let parsed: f64 = value_text.parse().unwrap();
            assert_eq!(
                parsed.to_bits(),
                expected_value.to_bits(),
                "value {value_text} did not round-trip (line={line})"
            );
        }
    }

    #[test]
    fn duplicate_timestamps_stay_strictly_increasing_at_epoch_scale() {
        for base in [1e12_f64, -1e12_f64, 9_007_199_254_740_992.0] {
            let mut rb = ChannelBuffer::with_capacity(64);
            rb.push(base, 1.0);
            rb.push(base, 2.0);
            rb.push(base, 3.0);
            let (ts, ys) = rb.extract_recent(rb.len());
            assert_eq!(ys, vec![1.0, 2.0, 3.0]);
            assert!(
                ts.windows(2).all(|w| w[1] > w[0] && w[1].is_finite()),
                "base={base:e} not strictly increasing: {ts:?}"
            );
        }
    }

    #[test]
    fn duplicate_timestamps_at_f64_max_saturate_finite() {
        let mut rb = ChannelBuffer::with_capacity(8);
        rb.push(f64::MAX, 1.0);
        rb.push(f64::MAX, 2.0);
        rb.push(f64::MAX, 3.0);
        let (ts, ys) = rb.extract_recent(rb.len());
        assert_eq!(ys, vec![1.0, 2.0, 3.0]);
        assert!(ts.iter().all(|t| t.is_finite()), "ts={ts:?}");
        assert!(ts.windows(2).all(|w| w[1] >= w[0]), "ts={ts:?}");
    }

    #[test]
    fn csv_export_writes_only_actual_samples_without_interpolation() {
        let mut store = TimeSeriesStore::new();
        let a = VariableId(1);
        let b = VariableId(2);
        for (t, v) in [(0.0, 0.0), (1.0, 10.0)] {
            store.push_scalar(a, t, v);
        }
        store.push_scalar(b, 0.5, 5.0);
        let path = std::env::temp_dir().join(format!(
            "swdscope_export_no_interp_{}_{}.csv",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let channels = [(a, "a".to_string()), (b, "b".to_string())];
        let rows = store.export_csv(&channels, None, &path).unwrap();
        assert_eq!(rows, 3);
        let csv = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let lines: Vec<_> = csv.lines().collect();
        assert_eq!(
            lines,
            vec!["timestamp_s,a,b", "0,0,", "0.5,,5", "1,10,"],
            "channel a must stay blank at b's timestamp instead of interpolating 5"
        );
    }

    #[test]
    fn csv_export_omits_non_finite_samples_and_roundtrips_escaped_headers() {
        let mut store = TimeSeriesStore::new();
        let a = VariableId(1);
        store.push_scalar(a, 0.0, f64::NAN);
        store.push_scalar(a, 1.0, f64::INFINITY);
        store.push_scalar(a, 2.0, 3.5);
        let path = std::env::temp_dir().join(format!(
            "swdscope_export_nonfinite_{}_{}.csv",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let rows = store
            .export_csv(&[(a, "=cmd|calc".to_string())], None, &path)
            .unwrap();
        assert_eq!(rows, 3);
        let csv = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let lines: Vec<_> = csv.lines().collect();
        assert_eq!(lines, vec!["timestamp_s,'=cmd|calc", "0,", "1,", "2,3.5"]);
        assert_eq!(csv_unescape_field(&lines[0][13..]), "=cmd|calc");

        for name in [
            "=SUM(A1)",
            "+1",
            "-1",
            "@cmd",
            "'=literal",
            "'plain",
            "plain",
            "",
        ] {
            let escaped = csv_escape_field(name);
            assert_eq!(csv_unescape_field(&escaped), name, "name={name:?}");
        }
        // Names containing CSV delimiters are quoted after the reversible prefix.
        let quoted = csv_escape_field("=a,b");
        assert_eq!(quoted, "\"'=a,b\"");
        assert_eq!(csv_unescape_field("'=a,b"), "=a,b");
        assert_eq!(csv_unescape_field("''=literal"), "'=literal");
    }

    #[test]
    fn csv_escape_quotes_edge_whitespace_and_detects_formulas_after_trimming() {
        // Normal names are still emitted without unnecessary quotes.
        assert_eq!(csv_escape_field("plain"), "plain");
        assert_eq!(csv_unescape_field("plain"), "plain");

        let quoted_unquote = |escaped: &str| -> String {
            assert!(
                escaped.starts_with('"') && escaped.ends_with('"'),
                "field was not CSV-quoted: {escaped:?}"
            );
            escaped[1..escaped.len() - 1].replace("\"\"", "\"")
        };

        // Leading/trailing ASCII and Unicode whitespace is quoted so consumers
        // cannot trim it away. This includes names that are otherwise harmless.
        for name in [
            " leading",
            "trailing ",
            "\tleading-tab",
            "trailing-cr\r",
            "\u{00a0}nbsp-led",
            "nbsp-tail\u{00a0}",
            "\u{3000}ideographic-led",
            "ideographic-tail\u{3000}",
            "\u{2003}em-space-led-and-tail\u{2029}",
        ] {
            let escaped = csv_escape_field(name);
            let unquoted = quoted_unquote(&escaped);
            assert_eq!(
                csv_unescape_field(&unquoted),
                name,
                "edge-whitespace name {name:?} did not round-trip via {escaped:?}"
            );
        }

        // Formula detection happens after trimming whitespace a spreadsheet
        // would ignore, and the guard is combined with quoting for edge spaces.
        for name in [
            " =SUM(A1)",
            "\t=1+1",
            "\r\n+cmd",
            "\u{00a0}-1",
            "\u{3000}@cmd",
            "'   =literal",
            "  '\u{00a0}=literal-prefixed",
        ] {
            let escaped = csv_escape_field(name);
            let protected = if escaped.starts_with('"') {
                quoted_unquote(&escaped)
            } else {
                escaped.clone()
            };
            assert!(
                protected.starts_with('\''),
                "formula after whitespace/apostrophe padding was not guarded: {name:?} -> {escaped:?}"
            );
            assert_eq!(
                csv_unescape_field(&protected),
                name,
                "guarded name {name:?} did not round-trip via {escaped:?}"
            );
        }

        // The exact string form for a whitespace-padded formula: apostrophe
        // guard first, then CSV quoting because the original had edge space.
        assert_eq!(csv_escape_field(" =cmd"), "\"' =cmd\"");
        assert_eq!(csv_unescape_field("' =cmd"), " =cmd");
    }

    #[test]
    fn csv_export_header_is_single_line_and_filters_newline_blank_names() {
        let mut store = TimeSeriesStore::new();
        let a = VariableId(1);
        let b = VariableId(2);
        let c = VariableId(3);
        let d = VariableId(4);
        store.push_scalar(a, 0.0, 1.0);
        store.push_scalar(b, 1.0, 2.0);
        store.push_scalar(c, 2.0, 3.0);
        store.push_scalar(d, 3.0, 4.0);
        let path = std::env::temp_dir().join(format!(
            "swdscope_export_header_{}_{}.csv",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let channels = [
            (a, "line\nbreak\rname".to_string()),
            (b, " \t\u{00a0} ".to_string()),
            (c, "\t\n".to_string()),
            (d, " =cmd\nline".to_string()),
        ];
        let rows = store.export_csv(&channels, None, &path).unwrap();
        assert_eq!(rows, 4);
        let csv = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(
            lines.len(),
            5,
            "newline/blank header names must not create extra physical lines: {lines:?}"
        );
        assert_eq!(
            lines[0],
            "timestamp_s,line break name,channel_2,channel_3,\"' =cmd line\""
        );
        assert!(!lines[0].contains('\r'));
        assert_eq!(lines[1], "0,1,,,");
        assert_eq!(lines[2], "1,,2,,");
        assert_eq!(lines[3], "2,,,3,");
        assert_eq!(lines[4], "3,,,,4");
        // Normal values after CSV quote removal still round-trip via unescape.
        assert_eq!(csv_unescape_field("' =cmd line"), " =cmd line");
        assert_eq!(csv_unescape_field("line break name"), "line break name");
    }

    #[test]
    fn csv_export_handles_many_columns_with_sparse_and_dense_rows() {
        let mut store = TimeSeriesStore::with_channel_capacity(1024);
        let mut channels = Vec::new();
        for col in 0..128u32 {
            let id = VariableId(col + 1);
            channels.push((id, format!("ch{col}")));
            // Dense rows shared by all columns plus one timestamp unique to
            // this column, exercising both wide rows and sparse blank cells.
            for row in 0..64u32 {
                store.push_scalar(id, row as f64 * 0.001, (col * 1000 + row) as f64);
            }
            store.push_scalar(
                id,
                10.0 + col as f64, /* extra sparse timestamp */
                col as f64,
            );
        }
        // Duplicate output column shares one cursor and must still emit values.
        channels.push((VariableId(1), "duplicate-ch0".to_string()));
        let path = std::env::temp_dir().join(format!(
            "swdscope_export_wide_{}_{}.csv",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let rows = store.export_csv(&channels, None, &path).unwrap();
        assert_eq!(rows, 64 + 128);
        let csv = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let mut lines = csv.lines();
        let header = lines.next().unwrap();
        assert!(header.starts_with("timestamp_s,ch0,ch1,"));
        assert!(header.ends_with(",duplicate-ch0"));
        let first: Vec<&str> = lines.next().unwrap().split(',').collect();
        assert_eq!(first.len(), 130);
        assert_eq!(first[1], "0");
        assert_eq!(first[2], "1000");
        assert_eq!(*first.last().unwrap(), "0");
        // At t=10.0 only ch0 has a sample; all other ordinary columns stay
        // blank while its duplicate output column repeats ch0's value.
        let sparse = lines.find(|line| line.starts_with("10,")).unwrap();
        let cells: Vec<&str> = sparse.split(',').collect();
        assert_eq!(cells.len(), 130);
        assert_eq!(cells[1], "0");
        assert_eq!(cells[2], "");
        assert_eq!(cells[129], "0");
    }

    #[test]
    fn channel_buffer_capacity_is_bounded_for_extreme_requests() {
        assert!(ChannelBuffer::try_with_capacity(MAX_CHANNEL_CAPACITY).is_ok());
        assert!(matches!(
            ChannelBuffer::try_with_capacity(MAX_CHANNEL_CAPACITY + 1),
            Err(swdscope_core::SwdScopeError::InvalidValue(_))
        ));
        assert!(matches!(
            ChannelBuffer::try_with_capacity(usize::MAX),
            Err(swdscope_core::SwdScopeError::InvalidValue(_))
        ));
        let clamped = ChannelBuffer::with_capacity(usize::MAX);
        assert_eq!(clamped.capacity(), MAX_CHANNEL_CAPACITY);
        assert!(clamped.is_empty());
    }
}
