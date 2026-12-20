use std::collections::HashMap;

use swdscope_core::{TraceEvent, TraceEventKind};

use crate::crc::crc16_ccitt;

const MAGIC: [u8; 2] = [0x53, 0x57]; // 'S', 'W'
const PKT_SAMPLES: u8 = 0x01;
const PKT_TRACE: u8 = 0x02;
const PKT_TRACE_META: u8 = 0x03;
/// Maximum UTF-8 byte length of a registered trace track name (matching the C
/// SDK's default `SWDSCOPE_MAX_TRACK_NAME_LEN`).
const MAX_TRACK_NAME_LEN: usize = 64;
const TIMER_WRAP_HIGH: u32 = 0xC000_0000;
const TIMER_WRAP_LOW: u32 = 0x4000_0000;
/// A timer value at or below this after a reboot is considered "near origin"
/// (16.777216 seconds of uptime).
const RESTART_ORIGIN_MAX_US: u32 = 0x0100_0000;
/// Broader low-half window for a wrapped-timeline reboot whose first surviving
/// sample has a nonzero sequence weakly regressing from the old watermark
/// while raw advances. Values at or above this bound (for example 0x1000_0000)
/// are mid-cycle late/forward frames, not origin-adjacent reboot evidence.
const RESTART_WEAK_FORWARD_MAX_US: u32 = 0x1000_0000;
/// Backward timer movement smaller than this (65.536 ms) is treated as ordinary
/// jitter/reordering rather than restart evidence.
const RESTART_MIN_BACKWARD_US: u32 = 0x0001_0000;
/// For a host-proven high frontier only an almost-exact origin timestamp is
/// strong enough to open a trace-only restart candidate immediately; larger
/// origin-region values remain ambiguous late frames.
const RESTART_ZERO_MAX_US: u32 = 0x0000_0100;
const SEQ_RESET_REWIND_MIN: u16 = 0x0800;
const SEQ_RESET_LOW_MAX: u16 = 0x0400;
/// Confirmation delta budget for a forward-origin restart candidate whose raw
/// timestamp has already moved forward from the old frontier into the
/// origin-region window while its nonzero sequence weakly regressed from the
/// old watermark. Such a candidate is self-proving only when the next frame
/// crosses the old frontier; the wider budget covers boot-time packet loss
/// without widening the ordinary low-sequence restart budget.
const RESTART_FORWARD_ORIGIN_MAX_DELTA: u16 = 32;
/// A sequence rollover `0xFFFx -> 0x000x` is only considered natural when the
/// previous sequence was within this many counts of the 16-bit wrap and the
/// forward distance (lost frames + 1) is at most the same small budget. A jump
/// from 0xF000 to 0 would mean ~61k missing packets and is reboot evidence, not
/// a rollover.
const SEQ_ROLLOVER_MAX_DROPS: u16 = 16;
/// Tight tolerance for an origin-region forward step on an already wrapped
/// clock to match the anchored modular prediction. The old 500 ms floor let a
/// reboot at raw 0.1/20 s (delivered after ~0.1/20 s) masquerade as ordinary
/// forward progress. The strict check is used only for restart protection;
/// epoch-increment wrap proofs keep their separate relative tolerance.
const ANCHOR_FORWARD_TOLERANCE_US: f64 = 128.0;
/// Host-time slack allowed when deciding whether a near-rollover sequence plus
/// a high-to-low timer crossing is still a natural wrap. One second covers
/// ordinary delivery/scheduling delay for short crossings while a multi-second
/// pause (for example 5000 s against a ~66 ms wrap span) is rejected as a
/// restart even when the sequence rolls over near `0xFFFF`.
const NATURAL_WRAP_HOST_SLACK_S: f64 = 1.0;
/// A lone deferred frame followed by a high-half frame is only confirmed as a
/// real boundary crossing when host time proves it or the two frames are a
/// local transition. A huge gap from one pending frame to `>= 0xC000_0000`
/// is indistinguishable from an old-epoch late frame and must not be promoted.
const LOCAL_PENDING_CONFIRM_WINDOW_S: f64 = 5.0;
/// Largest legal SDK wire frame: 255 channels, 12-byte header/CRC overhead.
const MAX_SDK_FRAME_BYTES: usize = 12 + 255 * 4;
/// Maximum retained bytes while searching for a frame boundary.
const MAX_SDK_STREAM_BUF_BYTES: usize = 128 * 1024;
/// Retain three maximum-frame windows at the tail during compaction so a
/// maximum SDK frame followed by trailing garbage, or two complete tail frames,
/// remain recoverable by an idle poll.
const SDK_TAIL_WINDOW_FRAMES: usize = 3;
/// CRC bytes we are willing to inspect per incoming byte while resyncing.
/// A valid frame costs at most about one CRC byte per input byte; hostile
/// streams of tiny false `SW` headers can otherwise force ~1000x work.
const SDK_CRC_WORK_PER_INPUT_BYTE: u64 = 8;
const MAX_SDK_CRC_WORK_BUDGET: u64 = 8 * 1024 * 1024;
const SDK_CRC_REFILL_PER_S: f64 = MAX_SDK_CRC_WORK_BUDGET as f64;

/// Packet decoded from Tier 3 `target-sdk/c/swdscope_target.h` binary RTT stream.
#[derive(Debug, Clone)]
pub enum TargetSdkPacket {
    Samples {
        seq: u16,
        timestamp_us: u64,
        values: Vec<f32>,
    },
    Trace(TraceEvent),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimerStep {
    Forward,
    Wrap,
    Backward,
}

#[derive(Debug, Clone, Copy)]
struct StreamClock {
    last_raw: u32,
    epoch: u64,
    last_host_s: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestartOrigin {
    /// Low-origin late/stale candidate: raw is at or below the old frontier
    /// and the sequence is not strong reset evidence. Confirmation must cross
    /// the old frontier (`raw > pre_drop_raw`) and stays within the ordinary
    /// small boot-loss budget.
    WeakLow,
    /// Sequence-proven strong reset (large rewind to a low sequence). Trusted
    /// as origin-adjacent even while its raw timestamp is still below the old
    /// frontier; confirmation stays within the ordinary budget.
    StrongReset,
    /// Forward-origin candidate: raw already moved forward from the old
    /// frontier into the origin-region window while the sequence weakly
    /// regressed from the old watermark. Pending sequences need not be low and
    /// confirmation uses the wider boot-loss budget. Confirmation still has to
    /// cross the old frontier; this deliberately does not try to separate an
    /// old-stream large forward jump from a genuine reboot (see the residual
    /// ambiguity documented on `pending_restart_confirms`).
    WeakForward,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingKind {
    /// Low-to-high forward jump whose host elapsed time does not prove it.
    ForwardHigh,
    /// First near-origin low frame after a wrap: restart candidate that must
    /// be confirmed by a following monotonic low frame (or `flush_pending`).
    RestartLow { pre_drop_raw: u32 },
    /// Sequence-proven reset or an origin-region forward step that conflicts
    /// with the anchored clock on a wrapped timeline. Held until the next
    /// low, onward-increasing frame on the same stream confirms epoch 0.
    RestartConfirm {
        pre_drop_raw: u32,
        origin: RestartOrigin,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SdkFrameCheck {
    Valid(usize),
    Invalid,
    BudgetExhausted,
}

#[derive(Debug)]
struct PendingSdkFrame {
    raw_ts: u32,
    host_s: Option<f64>,
    old_epoch: u64,
    /// Sample sequence watermark at the time this frame was deferred. Used to
    /// distinguish an old-stream continuation from a real reboot while
    /// confirming a pending restart candidate.
    old_last_seq: Option<u16>,
    kind: PendingKind,
    /// Packet payload with a placeholder timestamp; the epoch is applied when
    /// the pending decision resolves.
    packet: TargetSdkPacket,
}

/// Stateful streaming decoder matching `target-sdk/c/swdscope_target.h`.
#[derive(Debug, Default)]
pub struct TargetSdkDecoder {
    buf: Vec<u8>,
    last_seq: Option<u16>,
    /// Independent last-raw/epoch state for sample and trace timestamps: the
    /// two streams may be interleaved or delayed relative to each other, while
    /// sharing the device's single wrap epoch.
    sample_clock: Option<StreamClock>,
    trace_clock: Option<StreamClock>,
    /// Highest wrap epoch observed on the current device timeline. A device
    /// restart resets this (and both stream clocks and sequence tracking)
    /// together so one stream cannot publish a stale epoch for packets that
    /// arrived before the other stream noticed the restart.
    wrap_epoch: u64,
    /// (raw timestamp, host arrival time) recorded whenever the shared wrap
    /// epoch is established. Another epoch increment is allowed only when host
    /// elapsed time since this anchor can cover the device span across that wrap.
    epoch_anchor: Option<(u32, Option<f64>)>,
    /// Optional `track_id -> name` registrations received through
    /// `PKT_TRACE_META`. Streams without metadata keep the `Track_N`/`Event_N`
    /// fallback names.
    track_names: HashMap<u16, String>,
    /// Per-stream bounded pending chain: up to 3 verified-increasing forward
    /// frames, or one low-origin restart candidate.
    pending: [Vec<PendingSdkFrame>; 2],
    /// Per-stream tentative baseline emitted by an unproven `flush_pending`.
    /// Does not overwrite confirmed clocks unless the next frame continues above
    /// the tentative raw timestamp.
    tentative_forward: [Option<(u32, Option<f64>)>; 2],
    /// Set when an unconfirmed forward lookahead for a stream was flushed and
    /// then discarded. The next ordinary low continuation belongs to the old
    /// confirmed epoch, not to a newly suspected origin reboot.
    released_forward_lookahead: [bool; 2],
    pub packets_ok: u64,
    pub crc_errors: u64,
    /// Well-formed candidate headers that carry an invalid payload: zero
    /// sample count, unknown trace kind, or malformed/empty track metadata.
    pub framing_errors: u64,
    /// Candidate checks skipped because the per-burst CRC work budget was
    /// exhausted while resyncing through adversarial noise.
    pub work_limited: u64,
    pub seq_drops: u64,
    /// Bytes removed from the unverified middle of the bounded SDK buffer by
    /// compaction. Frames discarded there are counted here explicitly instead
    /// of being silently forgotten.
    pub bytes_compacted: u64,
    /// Number of bounded-buffer compactions performed.
    pub buffer_compactions: u64,
    crc_work_budget: u64,
    last_crc_host_s: Option<f64>,
    /// Last `process_sdk_buffer` pass stopped because CRC work tokens ran out.
    last_budget_limited: bool,
}

impl TargetSdkDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Resets timing, epoch and pending-restart state only. Deliberately keeps
    /// the framing buffer: this is also called mid-parse when a restart is
    /// confirmed, and the bytes remaining after the confirming frame belong to
    /// the same burst on the new timeline. The public `reset_timing` clears the
    /// buffer as well because it marks a transport/session boundary.
    fn reset_timing_state(&mut self) {
        self.last_seq = None;
        self.sample_clock = None;
        self.trace_clock = None;
        self.wrap_epoch = 0;
        self.epoch_anchor = None;
        self.pending = [Vec::new(), Vec::new()];
        self.tentative_forward = [None, None];
        self.released_forward_lookahead = [false, false];
    }

    fn stream_clock(&self, stream: usize) -> Option<StreamClock> {
        if stream == 0 {
            self.sample_clock
        } else {
            self.trace_clock
        }
    }

    /// Clears sequence and timestamp unwrap state for a known transport
    /// reconnect or session rebuild, so the next device packet starts at epoch 0.
    ///
    /// This also discards every byte retained in the framing buffer (an
    /// incomplete old half-frame or a complete old frame that was left
    /// unparsed, for example after CRC work-budget exhaustion). Those bytes
    /// belong to the old session and must not be scanned or emitted alongside
    /// the first frame of the new session.
    pub fn reset_timing(&mut self) {
        self.reset_timing_state();
        // A known reconnect/session rebuild starts without any track metadata
        // from the previous device firmware.
        self.track_names.clear();
        self.buf.clear();
        self.last_budget_limited = false;
    }

    /// Drops all deferred pending frames without touching wrap epoch, epoch
    /// anchors, stream clocks, host timestamps, or sequence state. Safe to call
    /// while paused instead of `flush_pending`.
    pub fn discard_pending(&mut self) {
        for stream in 0..2 {
            let had_forward = self.tentative_forward[stream].is_some()
                || self.pending[stream]
                    .iter()
                    .any(|frame| matches!(frame.kind, PendingKind::ForwardHigh));
            if had_forward {
                self.released_forward_lookahead[stream] = true;
            }
        }
        self.pending = [Vec::new(), Vec::new()];
        self.tentative_forward = [None, None];
    }

    /// Releases any deferred per-stream chain.
    ///
    /// With enough host elapsed time a `ForwardHigh` chain is committed as
    /// current-epoch forward progress. Otherwise all frames in the chain are
    /// emitted on the tentative current epoch without touching confirmed state,
    /// and the chain's last frame is remembered as a tentative baseline for the
    /// next same-stream timestamp. A low-origin restart candidate is emitted as
    /// a tentative epoch-0 single frame without mutating clocks, sequence
    /// watermark, wrap epoch, anchor, or tentative state.
    pub fn flush_pending(&mut self, host_now_s: Option<f64>) -> Vec<TargetSdkPacket> {
        let mut out = Vec::new();
        for stream in 0..2 {
            let frames = std::mem::take(&mut self.pending[stream]);
            if frames.is_empty() {
                continue;
            }
            self.tentative_forward[stream] = None;
            if matches!(
                frames[0].kind,
                PendingKind::RestartLow { .. } | PendingKind::RestartConfirm { .. }
            ) {
                for frame in frames {
                    out.push(Self::with_epoch(frame.packet, frame.raw_ts, 0));
                }
                continue;
            }
            let last = frames.last().expect("non-empty forward chain");
            // Sequence-less trace high-half candidates are never promoted by
            // quiet-time alone: without three ordered frames there is no proof
            // they are current-epoch progress. Release them read-only on the
            // previous epoch and leave the confirmed low frontier untouched.
            if stream == 1
                && frames
                    .iter()
                    .all(|frame| matches!(frame.packet, TargetSdkPacket::Trace(_)))
                && frames.iter().any(|frame| frame.raw_ts >= TIMER_WRAP_HIGH)
            {
                for frame in frames {
                    out.push(Self::with_epoch(
                        frame.packet,
                        frame.raw_ts,
                        frame.old_epoch.saturating_sub(1),
                    ));
                }
                continue;
            }
            let clock = self.stream_clock(stream);
            let prev_raw = clock.map_or(0, |clock| clock.last_raw);
            let forward_ticks = last.raw_ts.saturating_sub(prev_raw) as u64;
            let elapsed = clock.and_then(|clock| host_elapsed_s(clock.last_host_s, host_now_s));
            if forward_plausible(forward_ticks, elapsed) {
                for frame in frames {
                    self.commit_pending_forward(stream, &frame, frame.old_epoch);
                    out.push(Self::with_epoch(
                        frame.packet,
                        frame.raw_ts,
                        frame.old_epoch,
                    ));
                }
            } else {
                let last_raw = last.raw_ts;
                let last_host = last.host_s;
                self.tentative_forward[stream] = Some((last_raw, last_host));
                for frame in frames {
                    // The frames are released to the caller now, even though
                    // their timestamp baseline remains tentative. Sequence
                    // delivery must therefore be accounted exactly once here,
                    // independent of whether a later raw timestamp promotes the
                    // timestamp baseline. Clocks, epoch and anchor stay untouched.
                    if stream == 0
                        && let TargetSdkPacket::Samples { seq, .. } = &frame.packet
                    {
                        self.advance_sample_sequence(*seq);
                    }
                    out.push(Self::with_epoch(
                        frame.packet,
                        frame.raw_ts,
                        frame.old_epoch,
                    ));
                }
            }
        }
        out
    }

    fn with_timestamp_us(packet: TargetSdkPacket, ts_us: u64) -> TargetSdkPacket {
        match packet {
            TargetSdkPacket::Samples { seq, values, .. } => TargetSdkPacket::Samples {
                seq,
                timestamp_us: ts_us,
                values,
            },
            TargetSdkPacket::Trace(mut event) => {
                event.timestamp_ns = ts_us.saturating_mul(1000);
                TargetSdkPacket::Trace(event)
            }
        }
    }

    fn with_epoch(packet: TargetSdkPacket, raw_ts: u32, epoch: u64) -> TargetSdkPacket {
        let ts_us = (epoch << 32) | raw_ts as u64;
        Self::with_timestamp_us(packet, ts_us)
    }

    fn advance_sample_sequence(&mut self, seq: u16) {
        advance_sequence_state(&mut self.last_seq, &mut self.seq_drops, seq);
    }

    fn accept_pending_as_fresh(&mut self, pending: &PendingSdkFrame) {
        match &pending.packet {
            TargetSdkPacket::Samples { seq, .. } => {
                self.sample_clock = Some(StreamClock {
                    last_raw: pending.raw_ts,
                    epoch: 0,
                    last_host_s: pending.host_s,
                });
                self.last_seq = Some(*seq);
            }
            TargetSdkPacket::Trace(_) => {
                self.trace_clock = Some(StreamClock {
                    last_raw: pending.raw_ts,
                    epoch: 0,
                    last_host_s: pending.host_s,
                });
            }
        }
    }

    fn commit_pending_forward(&mut self, stream: usize, pending: &PendingSdkFrame, epoch: u64) {
        let clock = StreamClock {
            last_raw: pending.raw_ts,
            epoch,
            last_host_s: pending.host_s,
        };
        if stream == 0 {
            self.sample_clock = Some(clock);
        } else {
            self.trace_clock = Some(clock);
        }
        if epoch > self.wrap_epoch {
            self.wrap_epoch = epoch;
        }
        if let TargetSdkPacket::Samples { seq, .. } = &pending.packet {
            self.advance_sample_sequence(*seq);
        }
    }

    fn anchor_proves_span(&self, span_ticks: u64, host_now_s: Option<f64>) -> bool {
        let Some((_, anchor_host)) = self.epoch_anchor else {
            return false;
        };
        let span_s = span_ticks as f64 * 1e-6;
        host_elapsed_s(anchor_host, host_now_s)
            .is_some_and(|elapsed| span_s <= elapsed + (span_s * 0.05).max(0.05))
    }

    fn anchor_proves_reaching_raw(&self, raw: u32, host_now_s: Option<f64>) -> bool {
        let Some((anchor_raw, _)) = self.epoch_anchor else {
            return false;
        };
        if raw < anchor_raw {
            return false;
        }
        self.anchor_proves_span((raw - anchor_raw) as u64, host_now_s)
    }

    fn anchor_proves_full_wrap_to(&self, raw: u32, host_now_s: Option<f64>) -> bool {
        let Some((anchor_raw, _)) = self.epoch_anchor else {
            return false;
        };
        let span_ticks = (1u64 << 32) - anchor_raw as u64 + raw as u64;
        self.anchor_proves_span(span_ticks, host_now_s)
    }

    /// True only when positive host elapsed time covers the forward timer span
    /// from `clock` to `raw`. Equality of raw values never proves elapsed time.
    fn host_proves_wrap_span(
        &self,
        clock: &StreamClock,
        raw: u32,
        host_now_s: Option<f64>,
    ) -> bool {
        let ticks = raw.wrapping_sub(clock.last_raw) as u64;
        match host_elapsed_s(clock.last_host_s, host_now_s) {
            // Positive host elapsed covers the forward span when long enough.
            Some(elapsed) if elapsed > 0.0 => forward_plausible(ticks, Some(elapsed)),
            // Offline frames, or multiple frames sharing one host timestamp,
            // have no elapsed-time evidence. Only a short deterministic local
            // crossing is accepted; larger near-origin jumps prefer restart.
            _ => forward_plausible(ticks, None),
        }
    }

    /// Whether live host timing is still compatible with a natural high-to-low
    /// timer wrap whose device span is `raw.wrapping_sub(clock.last_raw)`.
    /// Offline/zero-elapsed frames are always compatible. A finite pause that
    /// exceeds the device wrap span by more than a one-second delivery budget
    /// (or 5% for long spans) contradicts a natural wrap and must not be forced
    /// merely because the sample sequence happened to roll over near 0xFFFF.
    fn natural_wrap_host_compatible(
        &self,
        clock: &StreamClock,
        raw: u32,
        host_now_s: Option<f64>,
    ) -> bool {
        let span_ticks = raw.wrapping_sub(clock.last_raw) as u64;
        let span_s = span_ticks as f64 * 1e-6;
        let elapsed = host_elapsed_s(clock.last_host_s, host_now_s).or_else(|| {
            self.epoch_anchor
                .and_then(|(_, anchor_host)| host_elapsed_s(anchor_host, host_now_s))
        });
        match elapsed {
            Some(elapsed) if elapsed > 0.0 => {
                let allowance = (span_s * 0.05).max(NATURAL_WRAP_HOST_SLACK_S);
                elapsed <= span_s + allowance
            }
            _ => true,
        }
    }

    /// Confirmation rule for a pending origin restart.
    ///
    /// Sample streams carry a sequence number. A new-origin candidate is only
    /// confirmed by a frame that is plausibly the next packet of the new
    /// stream (`seq` advances by 1..=budget from the pending frame and raw is
    /// monotonic from the pending raw timestamp). The origin class decides the
    /// frontier requirement and budget:
    ///
    /// * [`RestartOrigin::WeakLow`]: pending frames are late/low old-stream
    ///   frames at or below the old frontier. Confirmation must strictly cross
    ///   the old frontier (`raw > pre_drop_raw`) and stay within
    ///   [`SEQ_ROLLOVER_MAX_DROPS`], except for a pending frame at almost-exact
    ///   timer origin (`raw < RESTART_ZERO_MAX_US`, the canonical boot
    ///   restart signature) whose next low frame may still sit below a tiny
    ///   old frontier. A duplicate of the current frontier, a small (or even
    ///   sub-jitter) backward step, or an old-stream continuation with sequence
    ///   adjacent to the old watermark is never confirmation. Those frames are
    ///   emitted read-only on the old epoch and do not inflate sequence drops.
    ///   This also means a historical old frame repeated below the frontier is
    ///   never mistaken for reboot confirmation.
    /// * [`RestartOrigin::StrongReset`]: a large sequence rewind to a low value
    ///   is itself strong restart evidence, so an onward monotonic low frame
    ///   below the old frontier may still confirm (ordinary reboot signature).
    /// * [`RestartOrigin::WeakForward`]: raw already moved forward from the old
    ///   frontier into the origin-region window while the sequence weakly
    ///   regressed. Pending sequences need not be low and the delta budget is
    ///   [`RESTART_FORWARD_ORIGIN_MAX_DELTA`]. Crossing the old frontier is
    ///   allowed even when the confirming sequence is a small forward step
    ///   from the old watermark, because a new stream can cross that watermark
    ///   while still on its own origin timeline.
    ///
    /// Residual ambiguity (deliberately not guessed): a weak forward-origin
    /// candidate followed by an old-stream frame that jumps far forward
    /// (`raw` far above `pre_drop_raw`) is wire-identical to a genuine reboot
    /// whose next surviving packet crossed the old watermark. Only near
    /// duplicates/regressions are rejected; a large raw jump after a
    /// forward-origin candidate is treated as new-origin confirmation. Callers
    /// that know a reboot from the transport lifecycle should use
    /// `reset_timing` instead of relying on this heuristic.
    ///
    /// Trace-only streams have no sequence: require a still-low monotonic raw
    /// timestamp that remains below the pre-drop frontier, keeping ambiguous
    /// recovered-low frames on the established epoch.
    fn pending_restart_confirms(pending: &PendingSdkFrame, raw_ts: u32, seq: Option<u16>) -> bool {
        let (pre_drop_raw, origin) = match pending.kind {
            PendingKind::RestartLow { pre_drop_raw } => (pre_drop_raw, RestartOrigin::WeakLow),
            PendingKind::RestartConfirm {
                pre_drop_raw,
                origin,
            } => (pre_drop_raw, origin),
            PendingKind::ForwardHigh => return false,
        };
        if raw_ts >= 0x8000_0000 {
            return false;
        }
        if let TargetSdkPacket::Samples {
            seq: pending_seq, ..
        } = &pending.packet
        {
            let Some(current_seq) = seq else {
                return false;
            };
            if raw_ts < pending.raw_ts {
                return false;
            }
            // An old stream that was never interrupted continues from its old
            // sequence watermark with a small forward step. Such a frame must
            // not confirm a reset even when its sequence also happens to be a
            // small step from the late pending frame (for example pending late
            // seq 0 followed by normal old-stream seq 3).
            let old_stream_adjacent = pending.old_last_seq.is_some_and(|previous| {
                let gap = current_seq.wrapping_sub(previous);
                (1..=SEQ_ROLLOVER_MAX_DROPS).contains(&gap)
            });
            match origin {
                RestartOrigin::WeakLow => {
                    // A pending frame at almost-exact timer origin (boot
                    // restart with seq 0 or a few lost boot packets) may be
                    // confirmed by the next low frame below a tiny old
                    // frontier. Any other late/low pending frame must be
                    // confirmed by a frame that truly crosses the old
                    // frontier; duplicates, small backward jitter and old
                    // historical repeats at/below it are never confirmation.
                    let pending_near_exact_origin = pending.raw_ts < RESTART_ZERO_MAX_US;
                    if (!pending_near_exact_origin && raw_ts <= pre_drop_raw) || old_stream_adjacent
                    {
                        return false;
                    }
                    let delta = current_seq.wrapping_sub(*pending_seq);
                    *pending_seq <= SEQ_RESET_LOW_MAX
                        && (1..=SEQ_ROLLOVER_MAX_DROPS).contains(&delta)
                }
                RestartOrigin::StrongReset => {
                    let delta = current_seq.wrapping_sub(*pending_seq);
                    *pending_seq <= SEQ_RESET_LOW_MAX
                        && (1..=SEQ_ROLLOVER_MAX_DROPS).contains(&delta)
                }
                RestartOrigin::WeakForward => {
                    if raw_ts <= pre_drop_raw {
                        return false;
                    }
                    // Crossing the old watermark with a sequence adjacent to
                    // the old watermark is allowed here: a new stream can
                    // reach that watermark while still on its origin timeline.
                    // A weak forward-origin candidate followed by an old-stream
                    // frame that jumps far above the frontier is wire-identical
                    // to that reboot and is deliberately confirmed (residual
                    // ambiguity documented above).
                    let delta = current_seq.wrapping_sub(*pending_seq);
                    (1..=RESTART_FORWARD_ORIGIN_MAX_DELTA).contains(&delta)
                }
            }
        } else {
            raw_ts <= RESTART_ORIGIN_MAX_US && raw_ts >= pending.raw_ts && raw_ts < pre_drop_raw
        }
    }

    /// True when both a positive host-time lower bound and the anchored
    /// modular clock prediction agree that `raw` is ordinary forward progress.
    /// Used to keep a reboot in the origin region from being mistaken for a
    /// wrapped epoch's next low sample when raw increased only slightly.
    fn anchored_forward_proven(
        &self,
        clock: &StreamClock,
        raw: u32,
        host_now_s: Option<f64>,
    ) -> bool {
        if raw <= clock.last_raw || self.epoch_anchor.is_none() {
            return false;
        }
        let Some(elapsed) = host_elapsed_s(clock.last_host_s, host_now_s).filter(|e| *e > 0.0)
        else {
            return false;
        };
        let ticks = (raw - clock.last_raw) as u64;
        if !forward_plausible(ticks, Some(elapsed)) {
            return false;
        }
        let matches_clock = self
            .epoch_anchor
            .is_some_and(|(anchor_raw, _)| anchor_raw == clock.last_raw);
        if matches_clock {
            // The shared anchor belongs to this stream's confirmed wrap
            // frontier: require a tight modular match so a reboot whose raw
            // value happens to advance by roughly the host elapsed time is not
            // accepted as ordinary progress.
            self.anchor_predicts_raw_with_tolerance(
                raw,
                host_now_s,
                0.000_001,
                ANCHOR_FORWARD_TOLERANCE_US,
            )
        } else {
            // The other stream established the shared wrap epoch and this
            // stream's first low frame is a slightly different phase; use the
            // relative tolerance instead of a tight per-stream match.
            self.anchor_predicts_raw(raw, host_now_s)
        }
    }

    /// Checks that `raw` is where a free-running device clock anchored at
    /// `epoch_anchor` should be after the host elapsed time (modulo 2^32 us).
    /// This is the upper-side counterpart to `anchor_proves_span`: mere lower
    /// coverage is not enough when a long pause exceeds a full period, because
    /// a reboot at the origin would otherwise look like "one more wrap".
    fn anchor_predicts_raw(&self, raw: u32, host_now_s: Option<f64>) -> bool {
        // Relative drift (clock skew) plus a fixed allowance for host-side
        // buffering. A pause that is many percent longer than the device span
        // contradicts the modular prediction and is treated as a restart for
        // the origin-region wrap/restart decisions that use this helper.
        self.anchor_predicts_raw_with_tolerance(raw, host_now_s, 0.04, 150_000.0)
    }

    fn anchor_predicts_raw_with_tolerance(
        &self,
        raw: u32,
        host_now_s: Option<f64>,
        relative: f64,
        minimum_tolerance_us: f64,
    ) -> bool {
        let Some((anchor_raw, anchor_host)) = self.epoch_anchor else {
            return false;
        };
        let Some(elapsed) = host_elapsed_s(anchor_host, host_now_s) else {
            return false;
        };
        let period_us = (1u64 << 32) as f64;
        let expected_us = (anchor_raw as f64 + elapsed * 1e6).rem_euclid(period_us);
        let raw_us = raw as f64;
        let direct_diff = (raw_us - expected_us).abs();
        // Circular distance on the 32-bit timer: an early post-wrap frame such as
        // raw=0x50 shortly after an anchor at raw=0x1000 is still a close match.
        let circular_diff = direct_diff.min(period_us - direct_diff);
        let tolerance_us = (elapsed * relative * 1e6).max(minimum_tolerance_us);
        circular_diff <= tolerance_us
    }

    fn sample_restart(
        &self,
        seq: u16,
        ts_raw: u32,
        host_now_s: Option<f64>,
        allow_forward_origin_restart: bool,
    ) -> bool {
        let Some(clock) = self.sample_clock else {
            return false;
        };
        let step = timer_step(clock.last_raw, ts_raw, clock.last_host_s, host_now_s);
        // A 16-bit sequence restart to zero plus a timer jump into the origin
        // region is strong restart evidence even when a long host gap could also
        // explain a natural wrap. Do not confuse a natural 0xFFFF -> 0 wrap with
        // a reset.
        let seq_zero_restart = ts_raw <= RESTART_ORIGIN_MAX_US
            && seq == 0
            && self
                .last_seq
                .is_some_and(|previous| previous != 0 && previous != u16::MAX);
        let long_gap_restart = ts_raw <= RESTART_ORIGIN_MAX_US
            && step == TimerStep::Wrap
            && self.epoch_anchor.is_some()
            && !self.anchor_predicts_raw(ts_raw, host_now_s);
        // First-cycle boundary: seq->0 anywhere in the origin region is a
        // restart unless positive host elapsed time can actually cover the
        // forward timer span (or an anchor proves a wrap below). Same-host
        // batches and offline captures have no such proof. Do not use an
        // almost-zero raw threshold: reboots often resume at 0x100/0x200 us.
        if seq_zero_restart
            && allow_forward_origin_restart
            && self.wrap_epoch == 0
            && clock.epoch == 0
            && (ts_raw == 0 || !self.host_proves_wrap_span(&clock, ts_raw, host_now_s))
        {
            return true;
        }
        if seq_zero_restart
            && step != TimerStep::Forward
            && (step == TimerStep::Backward || long_gap_restart)
        {
            return true;
        }
        // A long-pause Wrap whose origin-region raw contradicts the anchored
        // clock prediction is a restart even when the first surviving sequence
        // is nonzero (for example packet 0..4 were lost around the reboot).
        if long_gap_restart {
            return true;
        }
        let seq_reset_strong = self.last_seq.is_some_and(|previous| {
            if seq >= previous {
                return false;
            }
            let rewind = previous - seq;
            rewind >= SEQ_RESET_REWIND_MIN && (seq <= SEQ_RESET_LOW_MAX || rewind >= 0x4000)
        });
        // After a wrap, a reboot can resume at a raw timestamp slightly above
        // the old low frontier (e.g. 0x100 -> 0x200), which is an increasing
        // value even though the device restarted. Sequence reset to zero (or a
        // strong reset rewind) in the origin region therefore opens a restart
        // unless positive host time plus the anchored clock prediction both
        // prove ordinary forward progress. Callers suppress this when a
        // pending/tentative lookahead already resolved the frame as normal.
        if step == TimerStep::Forward
            && allow_forward_origin_restart
            && ts_raw > clock.last_raw
            && ts_raw <= RESTART_ORIGIN_MAX_US
            && (seq == 0 || seq_reset_strong)
            && !self.anchored_forward_proven(&clock, ts_raw, host_now_s)
        {
            return true;
        }
        if step != TimerStep::Backward {
            return false;
        }
        let backward_ticks = clock.last_raw - ts_raw;
        let near_origin = ts_raw <= RESTART_ORIGIN_MAX_US;
        let backward_large = backward_ticks >= RESTART_MIN_BACKWARD_US;
        // A first post-restart sample commonly has seq=0. After a wrap, a
        // non-wrap backward timer into the origin region with seq==0 is a
        // restart signature even when the previous seq was below 0x800 (so
        // `seq_reset_strong` would be false).
        if near_origin && seq == 0 && self.last_seq.is_some_and(|previous| previous != 0) {
            return true;
        }
        // Once an epoch exists, ordinary late/reordered frames must never clear
        // it. Require independent sequence-reset evidence (and a significant
        // timer rewind) before accepting a restart.
        seq_reset_strong && (near_origin || backward_large)
    }

    fn trace_restart(
        &self,
        ts_raw: u32,
        host_now_s: Option<f64>,
        allow_forward_origin_restart: bool,
    ) -> bool {
        let Some(clock) = self.trace_clock else {
            return false;
        };
        let step = timer_step(clock.last_raw, ts_raw, clock.last_host_s, host_now_s);
        // First-cycle trace-only stream has no sequence counter. Across the
        // timer rollover boundary (high -> low) the deterministic choice is a
        // natural wrap: offline and same-host captures have no better
        // information. With live host timing, an anchored modular prediction
        // that strongly contradicts the low timestamp (for example a ~1 s or
        // ~5000 s pause for a 66 ms device span) marks a reboot instead. A
        // clock already within 32 ms of the wrap is treated as a local
        // boundary crossing regardless of host scheduling latency.
        if allow_forward_origin_restart
            && clock.epoch == 0
            && self.wrap_epoch == 0
            && step != TimerStep::Forward
        {
            // An exact-zero timestamp after a high timer is the canonical
            // reboot signature even when both frames share a host timestamp.
            if ts_raw == 0 {
                return true;
            }
            if ts_raw <= TIMER_WRAP_LOW && clock.last_raw >= TIMER_WRAP_HIGH {
                if clock.last_raw >= 0xFFFF_8000 {
                    return false;
                }
                if let Some(elapsed) =
                    host_elapsed_s(clock.last_host_s, host_now_s).filter(|elapsed| *elapsed > 0.0)
                    && self
                        .epoch_anchor
                        .is_some_and(|(_, anchor_host)| anchor_host.is_some_and(f64::is_finite))
                {
                    // Keep the historical 0..=1 s natural-wrap acceptance window
                    // for short boundary crossings; longer pauses fall back to
                    // the anchored modular prediction (5000 s is a restart).
                    if elapsed <= NATURAL_WRAP_HOST_SLACK_S {
                        return false;
                    }
                    return !self.anchor_predicts_raw(ts_raw, host_now_s);
                }
                // Offline / no-host trace-only capture: the only deterministic
                // boundary interpretation is a natural wrap.
                return false;
            }
            if ts_raw <= RESTART_ORIGIN_MAX_US
                && !self.host_proves_wrap_span(&clock, ts_raw, host_now_s)
            {
                let elapsed = host_elapsed_s(clock.last_host_s, host_now_s);
                if elapsed.is_some_and(|e| e > 0.0) || ts_raw < 0x1000 {
                    return true;
                }
            }
        }
        if clock.epoch != 0 || self.wrap_epoch != 0 {
            // Trace packets have no sequence counter. Once wrapped, any raw
            // forward step in the low-origin region (same-batch, small host
            // elapsed, scheduling jitter, or arbitrary small positive step) is
            // deliberately treated as ordinary current-epoch progress: a
            // same-batch forward reboot is mathematically indistinguishable
            // from normal progress on this wire format. Only raw-backward
            // frames or an explicit `reset_timing` may return to epoch 0.
            // Host proof of a modular wrap advances to the next epoch; it
            // never returns to epoch 0. The host-anchored exact-origin check
            // below only applies to non-forward (`TimerStep != Forward`) raw
            // movement, i.e. an actual timer regression.
            // Live timestamps can still recognize an almost-exact origin jump
            // that contradicts the anchored clock prediction (a reboot after a
            // long pause). Offline/None-host callers retain the conservative
            // lookahead path below.
            if host_now_s.is_some() && self.epoch_anchor.is_some() {
                return ts_raw <= RESTART_ZERO_MAX_US
                    && !self.anchor_predicts_raw(ts_raw, host_now_s)
                    && timer_step(clock.last_raw, ts_raw, clock.last_host_s, host_now_s)
                        != TimerStep::Forward;
            }
            // Trace packets carry no sequence number, so after a wrap a
            // near-origin timestamp is ambiguous (device restart vs delayed
            // frame from early in the current epoch). Prefer keeping the
            // established epoch; callers can use `reset_timing` when a reboot
            // is known from the transport/session lifecycle.
            return false;
        }
        if step != TimerStep::Backward {
            return false;
        }
        let backward_ticks = clock.last_raw - ts_raw;
        ts_raw <= RESTART_ORIGIN_MAX_US && backward_ticks >= RESTART_MIN_BACKWARD_US
    }

    fn unwrap_timestamp(
        &mut self,
        stream: usize,
        raw: u32,
        host_now_s: Option<f64>,
        force_natural_wrap: bool,
        stale: bool,
    ) -> u64 {
        let previous = if stream == 0 {
            self.sample_clock
        } else {
            self.trace_clock
        };
        let (epoch, clock) = match previous {
            None => {
                // The other stream may already have observed a wrap. Inherit the
                // device epoch unless this first packet is clearly pre-wrap.
                let epoch = if self.wrap_epoch > 0 && raw >= 0x8000_0000 {
                    self.wrap_epoch - 1
                } else {
                    self.wrap_epoch
                };
                let clock = StreamClock {
                    last_raw: raw,
                    epoch,
                    last_host_s: host_now_s,
                };
                // Establish the free-running clock anchor on the first frame,
                // symmetric with the Binary decoder. Without this a first-cycle
                // long host pause could only be checked as a one-sided lower
                // bound and an origin reboot looked like a natural wrap.
                if self.epoch_anchor.is_none()
                    && let Some(host) = host_now_s.filter(|h| h.is_finite())
                {
                    self.epoch_anchor = Some((raw, Some(host)));
                }
                (epoch, clock)
            }
            Some(previous) => {
                // A stale sequence seen as a backward/wrap candidate is a late
                // frame from the established epoch: classify it read-only and
                // never mint an epoch, move the anchor, or update the clock.
                if stale && raw < previous.last_raw {
                    return (previous.epoch << 32) | raw as u64;
                }
                let missed_shared_wrap_low = self.wrap_epoch > previous.epoch && raw < 0x8000_0000;
                if raw >= previous.last_raw {
                    let epoch = if missed_shared_wrap_low {
                        self.wrap_epoch
                    } else {
                        previous.epoch
                    };
                    (
                        epoch,
                        StreamClock {
                            last_raw: raw,
                            epoch,
                            last_host_s: host_now_s,
                        },
                    )
                } else {
                    let step = if force_natural_wrap {
                        TimerStep::Wrap
                    } else {
                        timer_step(previous.last_raw, raw, previous.last_host_s, host_now_s)
                    };
                    match step {
                        TimerStep::Wrap
                            if stream == 0 && !force_natural_wrap && !missed_shared_wrap_low =>
                        {
                            // A sample-stream wrap is forced only when the raw
                            // values actually cross the high->low boundary or
                            // host time proves the complete anchored wrap.
                            // Anything else that timer_step called Wrap (for
                            // example a long host pause over a tiny low-half
                            // backward step) is read-only stale movement.
                            return (previous.epoch << 32) | raw as u64;
                        }
                        TimerStep::Backward => {
                            if self.wrap_epoch > previous.epoch && raw < 0x8000_0000 {
                                // This stream missed a shared wrap observed by the
                                // other stream; catch it up without an extra epoch.
                                (
                                    self.wrap_epoch,
                                    StreamClock {
                                        last_raw: raw,
                                        epoch: self.wrap_epoch,
                                        last_host_s: host_now_s,
                                    },
                                )
                            } else if self.wrap_epoch == previous.epoch
                                && self.epoch_anchor.is_some()
                                && self.anchor_proves_full_wrap_to(raw, host_now_s)
                                && self.anchor_predicts_raw(raw, host_now_s)
                            {
                                // Host time since the wrap anchor covers the full
                                // device span to this low timestamp: this is a
                                // genuine natural wrap even though the gap since the
                                // immediately preceding frame is shorter.
                                let epoch = previous.epoch.wrapping_add(1);
                                self.wrap_epoch = epoch;
                                self.epoch_anchor = Some((raw, host_now_s));
                                (
                                    epoch,
                                    StreamClock {
                                        last_raw: raw,
                                        epoch,
                                        last_host_s: host_now_s,
                                    },
                                )
                            } else {
                                // A late/out-of-order low frame is read-only for timing:
                                // map it on the current stream epoch but never lower the
                                // confirmed raw/host frontier (otherwise the next real
                                // high frame is misclassified as a previous-epoch leftover).
                                return (previous.epoch << 32) | raw as u64;
                            }
                        }
                        TimerStep::Wrap => {
                            let mut epoch = if self.wrap_epoch > previous.epoch {
                                // The other stream already advanced the shared epoch.
                                self.wrap_epoch
                            } else {
                                previous.epoch.wrapping_add(1)
                            };
                            if epoch > self.wrap_epoch {
                                let anchor_proves = force_natural_wrap
                                    || self.wrap_epoch == 0
                                    || (self.anchor_proves_full_wrap_to(raw, host_now_s)
                                        && self.anchor_predicts_raw(raw, host_now_s));
                                if anchor_proves {
                                    self.wrap_epoch = epoch;
                                    self.epoch_anchor = Some((raw, host_now_s));
                                } else {
                                    // Host time since the epoch anchor proves the
                                    // recent high clock was a late/fake chain:
                                    // continue on the current epoch's low clock
                                    // instead of inventing another epoch.
                                    epoch = previous.epoch;
                                }
                            }
                            (
                                epoch,
                                StreamClock {
                                    last_raw: raw,
                                    epoch,
                                    last_host_s: host_now_s,
                                },
                            )
                        }
                        _ if missed_shared_wrap_low => (
                            self.wrap_epoch,
                            StreamClock {
                                last_raw: raw,
                                epoch: self.wrap_epoch,
                                last_host_s: host_now_s,
                            },
                        ),
                        _ => (
                            previous.epoch,
                            StreamClock {
                                last_raw: raw,
                                epoch: previous.epoch,
                                last_host_s: host_now_s,
                            },
                        ),
                    }
                }
            }
        };
        if stream == 0 {
            self.sample_clock = Some(clock);
        } else {
            self.trace_clock = Some(clock);
        }
        (epoch << 32) | (raw as u64)
    }

    fn process_incoming(
        &mut self,
        stream: usize,
        raw_ts: u32,
        host_now_s: Option<f64>,
        seq: Option<u16>,
        packet: TargetSdkPacket,
    ) -> Vec<TargetSdkPacket> {
        let mut out = Vec::new();
        let released_forward_hint = std::mem::take(&mut self.released_forward_lookahead[stream]);
        // Set when the immediately preceding restart candidate was rejected by
        // this frame while the frame sits at/below the old frontier. Such a
        // frame belongs to the old epoch; it must not open a fresh low-origin
        // candidate on the same read-only frame.
        let mut rejected_restart_at_or_below_frontier = false;
        // Evaluated before pending lookahead mutates self.last_seq. A non-stale
        // forward sequence (or a continuous trace-only stream) proves this raw
        // timestamp above the frontier is current-epoch progress, even when
        // frames arrive in the same host-time batch.
        let incoming_forward_proven = seq.is_some_and(|value| {
            let relation = classify_sequence(self.last_seq, value);
            (relation.forward_natural || relation.natural_rollover)
                && !relation.stale
                && !relation.strong_reset
        });

        // Resolve a tentative flush baseline first: it becomes confirmed only
        // when the next raw timestamp is a plausible local/host-proven
        // continuation above it. A far old-epoch high frame must not promote it.
        let mut bypass_defer = false;
        let had_tentative = self.tentative_forward[stream].take();
        let tentative_was_present = had_tentative.is_some();
        if let Some((tentative_raw, tentative_host)) = had_tentative
            && raw_ts > tentative_raw
        {
            let forward_ticks = raw_ts.wrapping_sub(tentative_raw) as u64;
            let forward_s = forward_ticks as f64 * 1e-6;
            let elapsed = host_elapsed_s(tentative_host, host_now_s);
            if forward_plausible(forward_ticks, elapsed)
                || forward_s <= LOCAL_PENDING_CONFIRM_WINDOW_S
            {
                let epoch = self
                    .stream_clock(stream)
                    .map_or(self.wrap_epoch, |clock| clock.epoch);
                let clock = StreamClock {
                    last_raw: tentative_raw,
                    epoch,
                    last_host_s: tentative_host,
                };
                if stream == 0 {
                    self.sample_clock = Some(clock);
                } else {
                    self.trace_clock = Some(clock);
                }
                bypass_defer = true;
            }
        }

        let pending_frames = std::mem::take(&mut self.pending[stream]);
        if !pending_frames.is_empty() {
            if matches!(
                pending_frames[0].kind,
                PendingKind::RestartLow { .. } | PendingKind::RestartConfirm { .. }
            ) {
                let pending = pending_frames
                    .into_iter()
                    .next()
                    .expect("restart pending frame");
                match pending.kind {
                    PendingKind::RestartLow { pre_drop_raw } => {
                        if Self::pending_restart_confirms(&pending, raw_ts, seq) {
                            self.reset_timing_state();
                            self.accept_pending_as_fresh(&pending);
                            out.push(Self::with_epoch(pending.packet, pending.raw_ts, 0));
                            bypass_defer = true;
                        } else {
                            rejected_restart_at_or_below_frontier = raw_ts <= pre_drop_raw;
                            out.push(Self::with_epoch(
                                pending.packet,
                                pending.raw_ts,
                                pending.old_epoch,
                            ));
                        }
                    }
                    PendingKind::RestartConfirm { pre_drop_raw, .. } => {
                        // A sequence-confirmed reboot is confirmed by a small
                        // forward sequence step with monotonic raw time; the
                        // trace-only/no-sequence variant requires a still-low
                        // raw timestamp below the pre-drop frontier. The held
                        // frame is emitted on epoch 0 and the current frame is
                        // then processed as fresh epoch-0 progress.
                        if Self::pending_restart_confirms(&pending, raw_ts, seq) {
                            self.reset_timing_state();
                            self.accept_pending_as_fresh(&pending);
                            out.push(Self::with_epoch(pending.packet, pending.raw_ts, 0));
                            bypass_defer = true;
                        } else {
                            rejected_restart_at_or_below_frontier = raw_ts <= pre_drop_raw;
                            out.push(Self::with_epoch(
                                pending.packet,
                                pending.raw_ts,
                                pending.old_epoch,
                            ));
                        }
                    }
                    PendingKind::ForwardHigh => unreachable!("restart pending matched above"),
                }
            } else {
                let last_raw = pending_frames
                    .last()
                    .expect("non-empty forward chain")
                    .raw_ts;
                if raw_ts > last_raw {
                    if raw_ts >= TIMER_WRAP_HIGH {
                        let trace_without_seq = stream == 1 && seq.is_none();
                        let confirmed = incoming_forward_proven
                            || pending_frames.len() >= 2
                            || ((!trace_without_seq || last_raw < TIMER_WRAP_HIGH) && {
                                let (confirmed_raw, confirmed_host) = self
                                    .stream_clock(stream)
                                    .map_or((0, None), |clock| (clock.last_raw, clock.last_host_s));
                                let total_ticks = raw_ts.wrapping_sub(confirmed_raw) as u64;
                                let elapsed = host_elapsed_s(confirmed_host, host_now_s);
                                let local_s = (raw_ts - last_raw) as f64 * 1e-6;
                                forward_plausible(total_ticks, elapsed)
                                    || local_s <= LOCAL_PENDING_CONFIRM_WINDOW_S
                            });
                        if confirmed {
                            for frame in pending_frames {
                                self.commit_pending_forward(stream, &frame, frame.old_epoch);
                                out.push(Self::with_epoch(
                                    frame.packet,
                                    frame.raw_ts,
                                    frame.old_epoch,
                                ));
                            }
                            bypass_defer = true;
                        } else if trace_without_seq {
                            // Keep accumulating sequence-less high candidates
                            // until three ordered frames or a low continuation
                            // resolves late-vs-forward.
                            let mut pending_frames = pending_frames;
                            let old_epoch = self
                                .stream_clock(stream)
                                .map_or(self.wrap_epoch, |clock| clock.epoch);
                            pending_frames.push(PendingSdkFrame {
                                raw_ts,
                                host_s: host_now_s,
                                old_epoch,
                                old_last_seq: self.last_seq,
                                kind: PendingKind::ForwardHigh,
                                packet,
                            });
                            self.pending[stream] = pending_frames;
                            return out;
                        } else {
                            // The pending frame and current high frame are late
                            // frames from the previous epoch. Release the pending
                            // frame there without committing timing/epoch state;
                            // let the normal path classify the current high frame.
                            for frame in pending_frames {
                                let late_epoch = frame.old_epoch.saturating_sub(1);
                                if let TargetSdkPacket::Samples {
                                    seq: pending_seq, ..
                                } = &frame.packet
                                {
                                    self.advance_sample_sequence(*pending_seq);
                                }
                                out.push(Self::with_epoch(frame.packet, frame.raw_ts, late_epoch));
                            }
                        }
                    } else {
                        let mut pending_frames = pending_frames;
                        let old_epoch = self
                            .stream_clock(stream)
                            .map_or(self.wrap_epoch, |clock| clock.epoch);
                        pending_frames.push(PendingSdkFrame {
                            raw_ts,
                            host_s: host_now_s,
                            old_epoch,
                            old_last_seq: self.last_seq,
                            kind: PendingKind::ForwardHigh,
                            packet,
                        });
                        if pending_frames.len() >= 3 {
                            for frame in pending_frames {
                                self.commit_pending_forward(stream, &frame, frame.old_epoch);
                                out.push(Self::with_epoch(
                                    frame.packet,
                                    frame.raw_ts,
                                    frame.old_epoch,
                                ));
                            }
                        } else {
                            self.pending[stream] = pending_frames;
                        }
                        return out;
                    }
                } else if raw_ts < 0x8000_0000 {
                    let confirmed_low = self
                        .stream_clock(stream)
                        .map_or(last_raw, |clock| clock.last_raw);
                    if raw_ts <= confirmed_low {
                        // The low frame is itself late/early (at or below the
                        // original confirmed low). That proves the preceding
                        // high chain was NOT confirmed current-epoch forward
                        // progress: release it read-only on the previous epoch.
                        // Only advance the sequence watermark (never clocks or
                        // epoch). Do NOT emit the current low frame here or
                        // early-return: it must still go through the normal
                        // sequence/restart/reset candidate classification so a
                        // reboot is not hidden behind the released late high
                        // frame.
                        for frame in pending_frames {
                            let late_epoch = frame.old_epoch.saturating_sub(1);
                            if let TargetSdkPacket::Samples {
                                seq: pending_seq, ..
                            } = &frame.packet
                            {
                                self.advance_sample_sequence(*pending_seq);
                            }
                            out.push(Self::with_epoch(frame.packet, frame.raw_ts, late_epoch));
                        }
                    } else {
                        // Normal onward low progress (> original confirmed low):
                        // the pending chain was late on the previous epoch.
                        for frame in pending_frames {
                            let late_epoch = frame.old_epoch.saturating_sub(1);
                            if let TargetSdkPacket::Samples {
                                seq: pending_seq, ..
                            } = &frame.packet
                            {
                                self.advance_sample_sequence(*pending_seq);
                            }
                            out.push(Self::with_epoch(frame.packet, frame.raw_ts, late_epoch));
                        }
                        bypass_defer = true;
                    }
                } else {
                    // High duplicate/rewind while pending: release as previous-
                    // epoch late chain and let the normal late-high guard handle
                    // the current frame without bypassing it.
                    for frame in pending_frames {
                        let late_epoch = frame.old_epoch.saturating_sub(1);
                        if let TargetSdkPacket::Samples {
                            seq: pending_seq, ..
                        } = &frame.packet
                        {
                            self.advance_sample_sequence(*pending_seq);
                        }
                        out.push(Self::with_epoch(frame.packet, frame.raw_ts, late_epoch));
                    }
                }
            }
        }

        let false_high_continuation = self.stream_clock(stream).is_some_and(|clock| {
            self.wrap_epoch > 0
                && clock.epoch > 0
                && clock.last_raw >= 0x8000_0000
                && raw_ts < 0x8000_0000
                && raw_ts < clock.last_raw
                && !self.anchor_proves_reaching_raw(clock.last_raw, host_now_s)
        });

        let allow_forward_origin_restart =
            !tentative_was_present && !bypass_defer && !released_forward_hint;
        let seq_relation = seq.map(|value| classify_sequence(self.last_seq, value));
        let clock_before = self.stream_clock(stream);
        let near_rollover_wrap_candidate = stream == 0
            && seq_relation.is_some_and(|relation| relation.natural_rollover)
            && clock_before.is_some_and(|clock| raw_ts < clock.last_raw);
        // Forcing a timer wrap solely because the sequence rolled over is only
        // legitimate at an actual high-to-low timer boundary, or when host time
        // anchored at the confirmed clock proves the complete wrap span and
        // agrees with the modular clock prediction. A small backward step in
        // the low half (for example 0x0300_0000 -> 0x02FF_FFF0) is ordinary
        // jitter/late duplicate read-only movement, never a new epoch.
        let timer_boundary_wrap = clock_before
            .is_some_and(|clock| clock.last_raw >= TIMER_WRAP_HIGH && raw_ts <= TIMER_WRAP_LOW);
        let natural_wrap_host_ok = clock_before
            .is_none_or(|clock| self.natural_wrap_host_compatible(&clock, raw_ts, host_now_s));
        let near_rollover_wrap_contradicts =
            near_rollover_wrap_candidate && timer_boundary_wrap && !natural_wrap_host_ok;
        let host_proves_full_wrap = clock_before.is_some_and(|clock| {
            self.anchor_proves_full_wrap_to(raw_ts, host_now_s)
                && self.anchor_predicts_raw(raw_ts, host_now_s)
                && self.host_proves_wrap_span(&clock, raw_ts, host_now_s)
        });
        let force_natural_wrap = stream == 0
            && seq_relation.is_some_and(|relation| relation.forward_natural)
            && clock_before.is_some_and(|clock| raw_ts < clock.last_raw)
            && !near_rollover_wrap_contradicts
            && (timer_boundary_wrap || host_proves_full_wrap);
        if !false_high_continuation {
            if let (Some(seq_value), Some(relation)) = (seq, seq_relation) {
                let wrapped_timeline =
                    clock_before.is_some_and(|clock| clock.epoch > 0 || self.wrap_epoch > 0);
                if wrapped_timeline {
                    if near_rollover_wrap_contradicts {
                        // A near-rollover sequence does not force a natural
                        // timer wrap when host elapsed time grossly contradicts
                        // the short device wrap span; treat it as a restart.
                        self.reset_timing_state();
                    } else if allow_forward_origin_restart
                        && !relation.forward_natural
                        && let Some(clock) = clock_before
                    {
                        // Sequence-proven reboot on a wrapped timeline, or a
                        // duplicate/low seq==0 forward step in the origin
                        // region that contradicts the anchored prediction.
                        let weak_forward_origin = seq_value == 0
                            && raw_ts > clock.last_raw
                            && raw_ts <= RESTART_ORIGIN_MAX_US
                            && !self.anchored_forward_proven(&clock, raw_ts, host_now_s);
                        // A wrapped timeline can reboot with a nonzero first
                        // surviving sequence that only weakly regresses from
                        // the old watermark (rewind < 0x800, so classify as
                        // stale rather than strong_reset) while raw moves
                        // forward in the low-origin forward window, including
                        // values above the tight near-origin bound (for example
                        // 0x0300_0000 -> 0x0400_0000). Hold it as a restart
                        // candidate instead of emitting stale epoch-N-1 frames
                        // that never update the clock.
                        let regressed_origin_forward = seq_value != 0
                            && raw_ts > clock.last_raw
                            && raw_ts < RESTART_WEAK_FORWARD_MAX_US
                            && self.last_seq.is_some_and(|previous| {
                                seq_value < previous && !relation.natural_rollover
                            });
                        if (relation.strong_reset && raw_ts < 0x8000_0000)
                            || weak_forward_origin
                            || regressed_origin_forward
                            || (seq_value == 0
                                && raw_ts <= RESTART_ORIGIN_MAX_US
                                && timer_step(
                                    clock.last_raw,
                                    raw_ts,
                                    clock.last_host_s,
                                    host_now_s,
                                ) != TimerStep::Forward
                                && self.epoch_anchor.is_some()
                                && !self.anchor_predicts_raw(raw_ts, host_now_s))
                        {
                            let origin = if weak_forward_origin || regressed_origin_forward {
                                RestartOrigin::WeakForward
                            } else if relation.strong_reset {
                                RestartOrigin::StrongReset
                            } else {
                                RestartOrigin::WeakLow
                            };
                            self.pending[stream] = vec![PendingSdkFrame {
                                raw_ts,
                                host_s: host_now_s,
                                old_epoch: clock.epoch,
                                old_last_seq: self.last_seq,
                                kind: PendingKind::RestartConfirm {
                                    pre_drop_raw: clock.last_raw,
                                    origin,
                                },
                                packet,
                            }];
                            return out;
                        }
                    }
                    // A weak/nonzero rewind can still be a reboot whose first
                    // surviving packet is not seq 0 (lost boot packets), for
                    // example a long-pause origin frame. Ambiguous seq==0 has
                    // already gone through the pending candidates above and
                    // must not reset immediately.
                    if allow_forward_origin_restart
                        && seq_value != 0
                        && self.sample_restart(
                            seq_value,
                            raw_ts,
                            host_now_s,
                            allow_forward_origin_restart,
                        )
                    {
                        self.reset_timing_state();
                    }
                    // Otherwise: natural forward sequences wrap normally;
                    // stale duplicates and ambiguous origin lows are handled
                    // read-only by the forward/late-low guards below.
                } else if relation.forward_natural {
                    if near_rollover_wrap_contradicts {
                        // The sequence rolled over near 0xFFFF, but host time
                        // contradicts the timer crossing (for example 5000 s
                        // off against a ~66 ms span). This is a restart at
                        // epoch 0, not a forced epoch-1 wrap.
                        self.reset_timing_state();
                    }
                    // Otherwise: natural sequence forward/rollover, no restart.
                } else if relation.strong_reset {
                    // First-cycle sequence reset far from a near-0xFFFF
                    // rollover is reboot evidence and overrides host wrap proof.
                    self.reset_timing_state();
                } else if self.sample_restart(
                    seq_value,
                    raw_ts,
                    host_now_s,
                    allow_forward_origin_restart,
                ) {
                    self.reset_timing_state();
                }
            } else if self.trace_restart(raw_ts, host_now_s, allow_forward_origin_restart) {
                self.reset_timing_state();
            }
        }

        let sequence_stale = seq_relation.is_some_and(|relation| {
            relation.stale || (relation.strong_reset && raw_ts >= 0x8000_0000)
        });

        if !bypass_defer
            && !false_high_continuation
            && let Some(clock) = self.stream_clock(stream)
            && clock.epoch > 0
            && raw_ts >= clock.last_raw
        {
            let forward_ticks = (raw_ts - clock.last_raw) as u64;
            let elapsed = host_elapsed_s(clock.last_host_s, host_now_s);
            let confirmed_low = clock.last_raw < 0x8000_0000;
            // No-sequence trace streams deliberately treat every raw-forward
            // step inside the low-origin region as current-epoch progress,
            // including same-batch jumps whose host elapsed is zero.
            let trace_low_origin_forward = stream == 1
                && seq.is_none()
                && clock.epoch > 0
                && clock.last_raw <= RESTART_ORIGIN_MAX_US
                && raw_ts <= RESTART_ORIGIN_MAX_US;
            // Stale sequence numbers and unproven forward jumps are unsafe on
            // high frontiers too. Gating these checks on `confirmed_low` let a
            // late 0xA0000000 after an epoch-1 frontier 0x90000000 poison the
            // confirmed clock and later drop back to epoch 0.
            if seq.is_some() && sequence_stale {
                // A duplicate whose raw timestamp equals the current frontier
                // (low or high half, origin region or not) is a repeat of the
                // current wrapped frontier and belongs to the current epoch:
                // never flash a fake previous-epoch frame for the first
                // duplicate and then jump back. Stale frames at a different
                // raw value keep the previous read-only mapping.
                let stale_epoch = if raw_ts == clock.last_raw {
                    clock.epoch
                } else {
                    clock.epoch.saturating_sub(1)
                };
                out.push(Self::with_epoch(packet, raw_ts, stale_epoch));
                return out;
            }
            if !forward_plausible(forward_ticks, elapsed)
                && !trace_low_origin_forward
                && (raw_ts < TIMER_WRAP_HIGH || !incoming_forward_proven)
            {
                // A sequence-less trace frame jumping from an already wrapped
                // low frontier into the high half is ambiguous in isolation:
                // it is either current-epoch forward progress in one batch or
                // a late prior-epoch frame. Never emit the demoted timestamp
                // immediately; buffer it as a read-only candidate until the
                // following trace frame proves forward progress or a low-frame
                // continuation proves it was late.
                if stream == 1
                    && seq.is_none()
                    && clock.epoch > 0
                    && clock.last_raw < 0x8000_0000
                    && raw_ts >= TIMER_WRAP_HIGH
                {
                    self.pending[stream] = vec![PendingSdkFrame {
                        raw_ts,
                        host_s: host_now_s,
                        old_epoch: clock.epoch,
                        old_last_seq: self.last_seq,
                        kind: PendingKind::ForwardHigh,
                        packet,
                    }];
                    return out;
                }
                if confirmed_low && raw_ts >= TIMER_WRAP_HIGH {
                    // Direct late high frame: never buffer a >=0xC candidate
                    // from a confirmed low clock, so two increasing late high
                    // frames cannot forge a forward chain or a new epoch.
                    if let Some(seq_value) = seq {
                        self.advance_sample_sequence(seq_value);
                    }
                    out.push(Self::with_epoch(
                        packet,
                        raw_ts,
                        clock.epoch.saturating_sub(1),
                    ));
                    return out;
                }
                // Any other forward jump host time cannot explain (including
                // mid-range values such as 0x10000000 on a low frontier, and
                // any jump after a high frontier) is deferred until the next
                // frame resolves late-vs-forward without updating state.
                self.pending[stream] = vec![PendingSdkFrame {
                    raw_ts,
                    host_s: host_now_s,
                    old_epoch: clock.epoch,
                    old_last_seq: self.last_seq,
                    kind: PendingKind::ForwardHigh,
                    packet,
                }];
                return out;
            }
        }

        if !false_high_continuation
            && !force_natural_wrap
            && !rejected_restart_at_or_below_frontier
            && let Some(clock) = self.stream_clock(stream)
        {
            let wrapped = clock.epoch > 0 || self.wrap_epoch > 0;
            if wrapped
                && raw_ts <= RESTART_ORIGIN_MAX_US
                && raw_ts < clock.last_raw
                && timer_step(clock.last_raw, raw_ts, clock.last_host_s, host_now_s)
                    == TimerStep::Backward
                // A host-proven high frontier suppresses only ambiguous higher
                // origin-region late lows. An almost-exact origin timestamp is
                // allowed to open a lookahead candidate; low frontiers always do.
                && !(clock.last_raw >= 0x8000_0000
                    && raw_ts > RESTART_ZERO_MAX_US
                    && self.anchor_proves_reaching_raw(clock.last_raw, host_now_s))
            {
                self.pending[stream] = vec![PendingSdkFrame {
                    raw_ts,
                    host_s: host_now_s,
                    old_epoch: clock.epoch,
                    old_last_seq: self.last_seq,
                    kind: PendingKind::RestartLow {
                        pre_drop_raw: clock.last_raw,
                    },
                    packet,
                }];
                return out;
            }
        }

        let ts_us = self.unwrap_timestamp(
            stream,
            raw_ts,
            host_now_s,
            force_natural_wrap,
            sequence_stale,
        );
        if let Some(seq_value) = seq {
            self.advance_sample_sequence(seq_value);
        }
        out.push(Self::with_timestamp_us(packet, ts_us));
        out
    }

    pub fn feed_bytes(&mut self, bytes: &[u8]) -> Vec<TargetSdkPacket> {
        self.feed_bytes_at(bytes, None)
    }

    /// Feeds bytes together with the host's monotonic arrival time in seconds.
    /// Wall-clock elapsed time helps confirm long-gap natural timer wraps, but
    /// restart/wrap decisions remain primarily deterministic from the wire
    /// counter and sample sequence.
    /// Feeds bytes together with the host's monotonic arrival time in seconds.
    /// Wall-clock elapsed time helps confirm long-gap natural timer wraps, but
    /// restart/wrap decisions remain primarily deterministic from the wire
    /// counter and sample sequence.
    pub fn feed_bytes_at(&mut self, bytes: &[u8], host_now_s: Option<f64>) -> Vec<TargetSdkPacket> {
        let mut out = Vec::new();
        self.crc_work_budget = self
            .crc_work_budget
            .saturating_add((bytes.len() as u64).saturating_mul(SDK_CRC_WORK_PER_INPUT_BYTE))
            .min(MAX_SDK_CRC_WORK_BUDGET);
        if let Some(now) = host_now_s.filter(|now| now.is_finite()) {
            match self.last_crc_host_s {
                Some(previous) if now > previous => {
                    let elapsed = (now - previous).min(1.0);
                    self.crc_work_budget = self
                        .crc_work_budget
                        .saturating_add((elapsed * SDK_CRC_REFILL_PER_S) as u64)
                        .min(MAX_SDK_CRC_WORK_BUDGET);
                    self.last_crc_host_s = Some(now);
                }
                Some(_) => {}
                None => self.last_crc_host_s = Some(now),
            }
        } else {
            self.last_crc_host_s = None;
        }

        // Append/process bounded chunks so a single huge library call never
        // allocates the entire input on top of the retained search buffer.
        const SDK_FEED_CHUNK_BYTES: usize = 16 * 1024;
        let mut offset = 0usize;
        loop {
            let remaining = bytes.len().saturating_sub(offset);
            let take = remaining.min(SDK_FEED_CHUNK_BYTES);
            if take > 0 {
                self.buf
                    .extend_from_slice(&bytes[offset..offset.saturating_add(take)]);
                offset += take;
            }
            self.process_sdk_buffer(host_now_s, &mut out);
            if offset >= bytes.len()
                && self.last_budget_limited
                && self.buf.len() > MAX_SDK_FRAME_BYTES * 4
            {
                // The pass stopped on budget exhaustion while a long tail of
                // unverified noise remains ahead of a possibly valid trailing
                // frame. Compact immediately to head+tail complete-frame
                // windows so subsequent idle polls only scan ~2 frames instead
                // of tens of kilobytes of false sync candidates.
                self.compact_sdk_buffer();
            }
            if offset >= bytes.len() {
                break;
            }
        }
        out
    }

    /// Idle-time refill for callers waiting on CRC backlog without new bytes.
    /// The host clock is monotonic seconds; `None` grants no extra work.
    pub fn poll_idle_at(&mut self, host_now_s: Option<f64>) -> Vec<TargetSdkPacket> {
        self.feed_bytes_at(&[], host_now_s)
    }

    fn reserve_sdk_crc(&mut self, cost: u64) -> bool {
        if self.crc_work_budget >= cost {
            self.crc_work_budget -= cost;
            true
        } else {
            self.work_limited = self.work_limited.saturating_add(1);
            false
        }
    }

    /// Returns the length of a complete, CRC-valid, semantically valid SDK
    /// frame at `pos`, without mutating packet/stream state. Used only by
    /// bounded lookahead recovery after an incomplete false prefix.
    fn valid_sdk_frame_len_at(&mut self, pos: usize) -> SdkFrameCheck {
        if self.buf.len().saturating_sub(pos) < 4 {
            return SdkFrameCheck::Invalid;
        }
        let pkt_type = self.buf[pos + 2];
        let total_len = match pkt_type {
            PKT_SAMPLES => {
                let count = self.buf[pos + 3] as usize;
                if count == 0 {
                    return SdkFrameCheck::Invalid;
                }
                12 + count * 4
            }
            PKT_TRACE => 16,
            PKT_TRACE_META => {
                let name_len = self.buf[pos + 3] as usize;
                if name_len == 0 || name_len > MAX_TRACK_NAME_LEN {
                    return SdkFrameCheck::Invalid;
                }
                8 + name_len
            }
            _ => return SdkFrameCheck::Invalid,
        };
        if self.buf.len().saturating_sub(pos) < total_len {
            return SdkFrameCheck::Invalid;
        }
        let cost = (total_len - 4) as u64;
        if !self.reserve_sdk_crc(cost) {
            return SdkFrameCheck::BudgetExhausted;
        }
        let crc_calc = crc16_ccitt(&self.buf[pos + 2..pos + total_len - 2]);
        let crc_wire =
            u16::from_le_bytes([self.buf[pos + total_len - 2], self.buf[pos + total_len - 1]]);
        if crc_calc != crc_wire {
            return SdkFrameCheck::Invalid;
        }
        match pkt_type {
            PKT_SAMPLES => SdkFrameCheck::Valid(total_len),
            PKT_TRACE if (1..=4).contains(&self.buf[pos + 3]) => SdkFrameCheck::Valid(total_len),
            PKT_TRACE_META => {
                if std::str::from_utf8(&self.buf[pos + 6..pos + 6 + self.buf[pos + 3] as usize])
                    .is_ok()
                {
                    SdkFrameCheck::Valid(total_len)
                } else {
                    SdkFrameCheck::Invalid
                }
            }
            _ => SdkFrameCheck::Invalid,
        }
    }

    /// Look for a complete CRC-valid frame nested inside/after an incomplete
    /// candidate. A false header such as `53 57 01 FF` advertises ~1 KiB and
    /// must not hold back a perfectly valid trace frame that follows it.
    /// `Err(())` means the CRC budget was exhausted: the caller must retain
    /// the current candidate/tail so a later feed or idle refill can resume,
    /// rather than treating the scan as proof that no valid frame follows.
    fn find_next_valid_sdk_frame(&mut self, mut search: usize) -> Result<Option<usize>, ()> {
        while search < self.buf.len() {
            let Some(relative) = self.buf[search..]
                .windows(2)
                .position(|window| window == MAGIC)
            else {
                break;
            };
            let pos = search + relative;
            match self.valid_sdk_frame_len_at(pos) {
                SdkFrameCheck::Valid(_) => return Ok(Some(pos)),
                SdkFrameCheck::Invalid => {}
                SdkFrameCheck::BudgetExhausted => return Err(()),
            }
            search = pos.saturating_add(2);
        }
        Ok(None)
    }

    fn process_sdk_buffer(&mut self, host_now_s: Option<f64>, out: &mut Vec<TargetSdkPacket>) {
        self.last_budget_limited = false;
        let mut start = 0usize;
        loop {
            let Some(pos) = self.buf[start..].windows(2).position(|w| w == MAGIC) else {
                if self.buf.len().saturating_sub(start) > 1 {
                    start = self.buf.len() - 1;
                }
                break;
            };
            if pos > 0 {
                start += pos;
            }
            if self.buf.len().saturating_sub(start) < 4 {
                break;
            }
            let pkt_type = self.buf[start + 2];
            let total_len = match pkt_type {
                PKT_SAMPLES => {
                    // The C SDK's SWDSCOPE_MAX_CHANNELS is user-configurable
                    // (up to the wire format's u8 limit). Do not hard-code the
                    // default of 8 here or valid larger frames are silently
                    // scavenged byte-by-byte.
                    let count = self.buf[start + 3] as usize;
                    if count == 0 {
                        self.framing_errors = self.framing_errors.saturating_add(1);
                        start += 1;
                        continue;
                    }
                    12 + count * 4
                }
                PKT_TRACE => 16,
                PKT_TRACE_META => 8 + self.buf[start + 3] as usize,
                _ => {
                    self.framing_errors = self.framing_errors.saturating_add(1);
                    start += 1;
                    continue;
                }
            };
            debug_assert!(total_len <= MAX_SDK_FRAME_BYTES);
            if self.buf.len().saturating_sub(start) < total_len {
                match self.find_next_valid_sdk_frame(start.saturating_add(2)) {
                    Ok(Some(next_start)) => {
                        start = next_start;
                        continue;
                    }
                    Ok(None) => {}
                    Err(()) => self.last_budget_limited = true,
                }
                break;
            }
            let crc_cost = (total_len - 4) as u64;
            if !self.reserve_sdk_crc(crc_cost) {
                // Budget exhausted while a complete candidate is still
                // unverified. Keep it at the head of the buffer; a later feed
                // or idle poll replenishes the budget and continues from here.
                // Skipping one byte used to slide past the following genuine
                // frame while tokens were exhausted and lose it forever.
                self.last_budget_limited = true;
                break;
            }
            let crc_calc = crc16_ccitt(&self.buf[start + 2..start + total_len - 2]);
            let crc_wire = u16::from_le_bytes([
                self.buf[start + total_len - 2],
                self.buf[start + total_len - 1],
            ]);
            if crc_calc != crc_wire {
                self.crc_errors = self.crc_errors.saturating_add(1);
                start += 1;
                continue;
            }

            match pkt_type {
                PKT_SAMPLES => {
                    let seq = u16::from_le_bytes([self.buf[start + 4], self.buf[start + 5]]);
                    let ts_us_raw = u32::from_le_bytes([
                        self.buf[start + 6],
                        self.buf[start + 7],
                        self.buf[start + 8],
                        self.buf[start + 9],
                    ]);
                    let count = (total_len - 12) / 4;
                    let mut values = Vec::with_capacity(count);
                    for i in 0..count {
                        let off = start + 10 + i * 4;
                        values.push(f32::from_le_bytes([
                            self.buf[off],
                            self.buf[off + 1],
                            self.buf[off + 2],
                            self.buf[off + 3],
                        ]));
                    }
                    start += total_len;
                    self.packets_ok = self.packets_ok.saturating_add(1);
                    let packet = TargetSdkPacket::Samples {
                        seq,
                        timestamp_us: 0,
                        values,
                    };
                    out.extend(self.process_incoming(0, ts_us_raw, host_now_s, Some(seq), packet));
                }
                PKT_TRACE => {
                    let kind_num = self.buf[start + 3];
                    let kind = match kind_num {
                        1 => TraceEventKind::SliceBegin,
                        2 => TraceEventKind::SliceEnd,
                        3 => TraceEventKind::Instant,
                        4 => TraceEventKind::Counter,
                        _ => {
                            // CRC-valid but semantically invalid: consume the
                            // whole frame and make it visible in statistics.
                            self.framing_errors = self.framing_errors.saturating_add(1);
                            start += total_len;
                            continue;
                        }
                    };
                    let track_id =
                        u16::from_le_bytes([self.buf[start + 4], self.buf[start + 5]]) as u64;
                    let ts_us_raw = u32::from_le_bytes([
                        self.buf[start + 6],
                        self.buf[start + 7],
                        self.buf[start + 8],
                        self.buf[start + 9],
                    ]);
                    let val = f32::from_le_bytes([
                        self.buf[start + 10],
                        self.buf[start + 11],
                        self.buf[start + 12],
                        self.buf[start + 13],
                    ]);
                    start += total_len;
                    self.packets_ok = self.packets_ok.saturating_add(1);
                    let registered_name = self.track_names.get(&(track_id as u16)).cloned();
                    let (track_name, name) = match registered_name {
                        Some(name) => (name.clone(), name),
                        None => (format!("Track_{track_id}"), format!("Event_{track_id}")),
                    };
                    let packet = TargetSdkPacket::Trace(TraceEvent {
                        timestamp_ns: 0,
                        track_id,
                        track_name,
                        name,
                        kind,
                        value: (kind == TraceEventKind::Counter).then_some(val as f64),
                    });
                    out.extend(self.process_incoming(1, ts_us_raw, host_now_s, None, packet));
                }
                PKT_TRACE_META => {
                    // [0..2] magic, [2] type, [3] name_len, [4..6] track_id,
                    // [6..6+N] UTF-8 name bytes, [6+N..8+N] CRC16/CCITT over [2..6+N].
                    let name_len = self.buf[start + 3] as usize;
                    let frame_start = start;
                    start += total_len;
                    if name_len == 0 || name_len > MAX_TRACK_NAME_LEN {
                        self.framing_errors = self.framing_errors.saturating_add(1);
                        continue;
                    }
                    let track_id =
                        u16::from_le_bytes([self.buf[frame_start + 4], self.buf[frame_start + 5]]);
                    let name_start = frame_start + 6;
                    match std::str::from_utf8(&self.buf[name_start..name_start + name_len]) {
                        Ok(name) => {
                            self.track_names.insert(track_id, name.to_string());
                            self.packets_ok = self.packets_ok.saturating_add(1);
                        }
                        Err(_) => {
                            self.framing_errors = self.framing_errors.saturating_add(1);
                        }
                    }
                }
                _ => unreachable!("packet type matched above"),
            }
        }
        if start > 0 {
            self.buf.drain(..start);
        }
        if self.buf.len() > MAX_SDK_STREAM_BUF_BYTES {
            self.compact_sdk_buffer();
        }
    }

    /// Retain the unverified head candidate and a multi-frame maximum-size tail
    /// window; discard only the unverified middle and account every dropped
    /// byte explicitly.
    fn compact_sdk_buffer(&mut self) {
        let head_keep = MAX_SDK_FRAME_BYTES.min(self.buf.len());
        let tail_keep =
            (MAX_SDK_FRAME_BYTES * SDK_TAIL_WINDOW_FRAMES).min(self.buf.len() - head_keep);
        let tail_start = self.buf.len() - tail_keep;
        if tail_start > head_keep {
            let dropped = tail_start - head_keep;
            self.buf.drain(head_keep..tail_start);
            self.bytes_compacted = self.bytes_compacted.saturating_add(dropped as u64);
        }
        self.buffer_compactions = self.buffer_compactions.saturating_add(1);
        self.framing_errors = self.framing_errors.saturating_add(1);
    }
}

/// Advances a 16-bit sample sequence watermark and accounts for forward gaps.
/// Backward/duplicate/late sequences leave both watermark and drop count
/// untouched. Used for confirmed packets and to simulate tentative chains.
fn advance_sequence_state(last_seq: &mut Option<u16>, drops: &mut u64, seq: u16) {
    let mut seq_is_forward = true;
    if let Some(previous) = *last_seq {
        let expected = previous.wrapping_add(1);
        if seq != expected {
            let gap = seq.wrapping_sub(expected);
            if gap > 0 && gap < 0x8000 {
                *drops = drops.saturating_add(gap as u64);
            } else {
                seq_is_forward = false;
            }
        }
    }
    if seq_is_forward {
        *last_seq = Some(seq);
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct SeqRelation {
    /// Large rewind to a low sequence (for example 0x1001 -> 0): reboot
    /// evidence. Excludes natural rollover.
    strong_reset: bool,
    /// Late/duplicate/out-of-order sequence that must stay read-only.
    stale: bool,
    /// Non-stale forward sequence (contiguous or dropped-packet gap). Across a
    /// raw high->low timer transition it proves the timer wrapped naturally
    /// because a reboot would have restarted the sequence at a low value.
    forward_natural: bool,
    /// `forward_natural` specifically across a near-0xFFFF sequence rollover
    /// with at most `SEQ_ROLLOVER_MAX_DROPS` missing frames.
    natural_rollover: bool,
}

fn classify_sequence(previous: Option<u16>, current: u16) -> SeqRelation {
    let Some(previous) = previous else {
        return SeqRelation {
            forward_natural: true,
            ..SeqRelation::default()
        };
    };
    let delta = current.wrapping_sub(previous);
    let rewind = previous.wrapping_sub(current);
    // Number of sequence counts skipped from previous+1 up to current. A
    // natural 16-bit rollover is defined by one consistent rule: previous must
    // be near the top of the u16 range and the forward gap (lost frames) must
    // not exceed SEQ_ROLLOVER_MAX_DROPS. Do not separately truncate on
    // `current <= N`: that accepted 32 drops from 0xFFEF but rejected 17 drops
    // from 0xFFF0. The ordering check keeps the crossing strictly forward.
    let rollover_gap = current.wrapping_sub(previous.wrapping_add(1));
    let near_wrap = previous >= u16::MAX.saturating_sub(SEQ_ROLLOVER_MAX_DROPS);
    let natural_rollover = near_wrap && rollover_gap <= SEQ_ROLLOVER_MAX_DROPS && delta < 0x8000;
    let strong_reset = current < previous
        && !natural_rollover
        && rewind >= SEQ_RESET_REWIND_MIN
        && (current <= SEQ_RESET_LOW_MAX || rewind >= 0x4000);
    let raw_stale = current.wrapping_sub(previous.wrapping_add(1)) >= 0x8000;
    let stale = raw_stale && !strong_reset && !natural_rollover;
    let forward_natural = !raw_stale && !strong_reset;
    SeqRelation {
        strong_reset,
        stale,
        forward_natural,
        natural_rollover,
    }
}

fn host_elapsed_s(previous: Option<f64>, now: Option<f64>) -> Option<f64> {
    match (previous, now) {
        (Some(previous), Some(now)) if previous.is_finite() && now.is_finite() => {
            Some((now - previous).max(0.0))
        }
        _ => None,
    }
}

fn forward_plausible(forward_ticks: u64, elapsed: Option<f64>) -> bool {
    let forward_s = forward_ticks as f64 * 1e-6;
    match elapsed {
        Some(elapsed) => forward_s <= elapsed + (forward_s * 0.05).max(0.05),
        // Without host timing, only accept a modest local forward jump;
        // larger low-to-high jumps are handled by deterministic lookahead.
        None => forward_ticks <= 50_000,
    }
}

fn timer_step(
    previous_raw: u32,
    current_raw: u32,
    previous_host_s: Option<f64>,
    host_now_s: Option<f64>,
) -> TimerStep {
    if current_raw >= previous_raw {
        return TimerStep::Forward;
    }
    let forward_ticks = current_raw.wrapping_sub(previous_raw);
    if previous_raw >= TIMER_WRAP_HIGH
        && current_raw <= TIMER_WRAP_LOW
        && forward_ticks <= (1u32 << 31)
    {
        // The high->low heuristic is only a fallback for offline replay without
        // host timing. With live host elapsed, a high clock near the wrap and an
        // MCU restart both produce a high->low jump; require enough elapsed time
        // to cover the forward distance before calling it a natural wrap.
        return match host_elapsed_s(previous_host_s, host_now_s) {
            Some(elapsed) => {
                let forward_s = forward_ticks as f64 * 1e-6;
                if elapsed <= 0.0 {
                    // Multiple high->low boundary frames delivered in one feed
                    // share a single host timestamp. Within the existing
                    // high->low boundary heuristic this is the deterministic
                    // batch-wrap case, not a reboot.
                    return TimerStep::Wrap;
                }
                // Small boundary-adjacent crossings can arrive in the same host
                // tick/batch; allow up to 0.5 s of unobserved device time so those
                // deterministic wraps still work. A high clock near the end of
                // the cycle (hundreds of seconds from wrap) still needs host proof.
                if forward_s <= elapsed + (forward_s * 0.05).max(0.5) {
                    TimerStep::Wrap
                } else {
                    TimerStep::Backward
                }
            }
            None => TimerStep::Wrap,
        };
    }
    if let Some(elapsed) = host_elapsed_s(previous_host_s, host_now_s) {
        let forward_s = forward_ticks as f64 * 1e-6;
        if forward_s <= elapsed + (forward_s * 0.05).max(0.05) {
            return TimerStep::Wrap;
        }
    }
    TimerStep::Backward
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_c_sdk_sample_and_trace_packets() {
        // Construct exact binary packets matching swdscope_target.h
        let mut pkt = vec![0x53u8, 0x57, 0x01, 2];
        pkt.extend_from_slice(&0u16.to_le_bytes()); // seq = 0
        pkt.extend_from_slice(&12345u32.to_le_bytes()); // ts_us
        pkt.extend_from_slice(&1.5f32.to_le_bytes());
        pkt.extend_from_slice(&(-0.25f32).to_le_bytes());
        let crc = crc16_ccitt(&pkt[2..]);
        pkt.extend_from_slice(&crc.to_le_bytes());

        let mut trace_pkt = vec![0x53u8, 0x57, 0x02, 1]; // SliceBegin
        trace_pkt.extend_from_slice(&7u16.to_le_bytes());
        trace_pkt.extend_from_slice(&12350u32.to_le_bytes());
        trace_pkt.extend_from_slice(&0.0f32.to_le_bytes());
        let tcrc = crc16_ccitt(&trace_pkt[2..]);
        trace_pkt.extend_from_slice(&tcrc.to_le_bytes());

        let mut stream = vec![0xFF, 0x00]; // leading junk
        stream.extend_from_slice(&pkt);
        stream.extend_from_slice(&trace_pkt);

        let mut dec = TargetSdkDecoder::new();
        let res = dec.feed_bytes(&stream);
        assert_eq!(res.len(), 2);
        match &res[0] {
            TargetSdkPacket::Samples {
                seq,
                timestamp_us,
                values,
            } => {
                assert_eq!(*seq, 0);
                assert_eq!(*timestamp_us, 12345);
                assert_eq!(values, &[1.5, -0.25]);
            }
            _ => panic!("expected samples packet"),
        }
        match &res[1] {
            TargetSdkPacket::Trace(ev) => {
                assert_eq!(ev.track_id, 7);
                assert_eq!(ev.timestamp_ns, 12_350_000);
                assert_eq!(ev.kind, TraceEventKind::SliceBegin);
            }
            _ => panic!("expected trace packet"),
        }
    }

    fn sample_frame(seq: u16, ts_us: u32, values: &[f32]) -> Vec<u8> {
        let mut pkt = vec![0x53u8, 0x57, 0x01, values.len() as u8];
        pkt.extend_from_slice(&seq.to_le_bytes());
        pkt.extend_from_slice(&ts_us.to_le_bytes());
        for value in values {
            pkt.extend_from_slice(&value.to_le_bytes());
        }
        let crc = crc16_ccitt(&pkt[2..]);
        pkt.extend_from_slice(&crc.to_le_bytes());
        pkt
    }

    fn trace_frame(ts_us: u32, kind: u8, track_id: u16, value: f32) -> Vec<u8> {
        let mut pkt = vec![0x53u8, 0x57, 0x02, kind];
        pkt.extend_from_slice(&track_id.to_le_bytes());
        pkt.extend_from_slice(&ts_us.to_le_bytes());
        pkt.extend_from_slice(&value.to_le_bytes());
        let crc = crc16_ccitt(&pkt[2..]);
        pkt.extend_from_slice(&crc.to_le_bytes());
        pkt
    }

    fn trace_meta_frame(track_id: u16, name: &[u8]) -> Vec<u8> {
        let mut pkt = vec![0x53u8, 0x57, 0x03, name.len() as u8];
        pkt.extend_from_slice(&track_id.to_le_bytes());
        pkt.extend_from_slice(name);
        let crc = crc16_ccitt(&pkt[2..]);
        pkt.extend_from_slice(&crc.to_le_bytes());
        pkt
    }

    fn sample_ts(packets: &[TargetSdkPacket]) -> u64 {
        match &packets[0] {
            TargetSdkPacket::Samples { timestamp_us, .. } => *timestamp_us,
            other => panic!("expected samples, got {other:?}"),
        }
    }

    fn trace_ts_ns(packets: &[TargetSdkPacket]) -> u64 {
        match &packets[0] {
            TargetSdkPacket::Trace(event) => event.timestamp_ns,
            other => panic!("expected trace, got {other:?}"),
        }
    }

    #[test]
    fn accepts_nondefault_sdk_channel_counts_above_eight() {
        let values = (0..16).map(|v| v as f32).collect::<Vec<_>>();
        let mut dec = TargetSdkDecoder::new();
        let packets = dec.feed_bytes(&sample_frame(0, 1234, &values));
        assert_eq!(packets.len(), 1);
        assert_eq!(dec.packets_ok, 1);
        assert_eq!(dec.crc_errors, 0);
        match &packets[0] {
            TargetSdkPacket::Samples { values: got, .. } => {
                assert_eq!(got.len(), 16);
                assert_eq!(got[15], 15.0);
            }
            _ => panic!("expected samples"),
        }
    }

    #[test]
    fn sample_restart_from_high_sequence_and_timer_resets_to_zero_without_drops() {
        let mut dec = TargetSdkDecoder::new();
        let first = dec.feed_bytes(&sample_frame(0xF000, 0x9000_0000, &[1.0]));
        assert_eq!(sample_ts(&first), 0x9000_0000);

        // Device restarted: sequence and timestamp both start over. A sequence
        // near 0xF000 followed by 0 must not be mistaken for a rollover with
        // 4095 dropped frames when the timer also jumped back to the origin.
        let reset = dec.feed_bytes(&sample_frame(0, 0, &[2.0]));
        assert_eq!(sample_ts(&reset), 0);
        assert_eq!(dec.seq_drops, 0);

        let next = dec.feed_bytes(&sample_frame(1, 100, &[3.0]));
        assert_eq!(sample_ts(&next), 100);
        assert_eq!(dec.seq_drops, 0);

        // A restart very early in device uptime also resets both time axes.
        let mut early = TargetSdkDecoder::new();
        early.feed_bytes(&sample_frame(100, 0x5000_0000, &[1.0]));
        let restarted = early.feed_bytes(&sample_frame(0, 0x10, &[2.0]));
        assert_eq!(sample_ts(&restarted), 0x10);
        assert_eq!(early.seq_drops, 0);
    }

    #[test]
    fn trace_only_restart_resets_timestamp_to_zero() {
        let mut dec = TargetSdkDecoder::new();
        let first = dec.feed_bytes(&trace_frame(0x9000_0000, 4, 7, 1.0));
        assert_eq!(trace_ts_ns(&first), 0x9000_0000u64 * 1000);

        let reset = dec.feed_bytes(&trace_frame(0, 4, 7, 2.0));
        assert_eq!(trace_ts_ns(&reset), 0);
        let next = dec.feed_bytes(&trace_frame(250, 4, 7, 3.0));
        assert_eq!(trace_ts_ns(&next), 250_000);
    }

    #[test]
    fn restart_is_coordinated_across_interleaved_sample_and_trace_streams() {
        // Sample arrives first after the restart.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes(&sample_frame(0xF000, 0x9000_0000, &[1.0]));
        dec.feed_bytes(&trace_frame(0x9000_0100, 1, 7, 0.0));
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0, 0x20, &[2.0]))),
            0x20
        );
        assert_eq!(
            trace_ts_ns(&dec.feed_bytes(&trace_frame(0x40, 1, 7, 0.0))),
            64_000
        );
        assert_eq!(dec.seq_drops, 0);

        // Trace arrives first after the restart; sample sequence tracking must
        // also be cleared so the first post-restart sample charges no drops.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes(&sample_frame(0xF000, 0x9000_0000, &[1.0]));
        dec.feed_bytes(&trace_frame(0x9000_0100, 1, 7, 0.0));
        assert_eq!(
            trace_ts_ns(&dec.feed_bytes(&trace_frame(0x10, 1, 7, 0.0))),
            16_000
        );
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0, 0x30, &[2.0]))),
            0x30
        );
        assert_eq!(dec.seq_drops, 0);

        // Trace-only restart is detected immediately, and a following sample
        // starts in epoch 0 with no phantom drops.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes(&trace_frame(0x9000_0000, 1, 7, 0.0));
        assert_eq!(trace_ts_ns(&dec.feed_bytes(&trace_frame(0, 1, 7, 0.0))), 0);
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0, 0x50, &[2.0]))),
            0x50
        );
        assert_eq!(dec.seq_drops, 0);

        // Pre-restart trace seen before any sample, sample detects restart.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes(&trace_frame(0x9000_0000, 1, 7, 0.0));
        dec.feed_bytes(&sample_frame(0x9000, 0x9000_0100, &[1.0]));
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0, 0x10, &[2.0]))),
            0x10
        );
        assert_eq!(
            trace_ts_ns(&dec.feed_bytes(&trace_frame(0x20, 1, 7, 0.0))),
            32_000
        );
        assert_eq!(dec.seq_drops, 0);

        // Pre-restart trace + sample, then trace is first to arrive after the
        // restart: it must decode immediately as epoch 0, and clear the sample
        // sequence state so the following sample has zero drops.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes(&trace_frame(0x9000_0000, 1, 7, 0.0));
        dec.feed_bytes(&sample_frame(0x9000, 0x9000_0100, &[1.0]));
        assert_eq!(trace_ts_ns(&dec.feed_bytes(&trace_frame(0, 1, 7, 0.0))), 0);
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0, 0x20, &[2.0]))),
            0x20
        );
        assert_eq!(dec.seq_drops, 0);
    }

    #[test]
    fn sequence_rollover_and_real_drops_are_preserved() {
        let mut dec = TargetSdkDecoder::new();
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0xFFFE, 0x1000_0000, &[1.0]), Some(0.0))),
            0x1000_0000
        );
        // One frame (seq 0xFFFF) lost across the natural 16-bit rollover.
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0, 0x1000_1000, &[2.0]), Some(0.01))),
            0x1000_1000
        );
        assert_eq!(dec.seq_drops, 1);
        // Fifteen more frames lost in a forward gap after the rollover.
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0x0010, 0x1000_2000, &[3.0]), Some(0.02))),
            0x1000_2000
        );
        assert_eq!(dec.seq_drops, 16);

        // A duplicate/late packet must not move the watermark backwards or
        // create phantom drops when the normal stream resumes.
        let late = dec.feed_bytes_at(&sample_frame(0x000F, 0x1000_1F00, &[0.5]), Some(0.021));
        assert_eq!(sample_ts(&late), 0x1000_1F00);
        assert_eq!(dec.seq_drops, 16);
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0x0011, 0x1000_3000, &[4.0]), Some(0.03))),
            0x1000_3000
        );
        assert_eq!(dec.seq_drops, 16);
    }

    #[test]
    fn natural_timer_wrap_is_shared_across_streams() {
        let mut dec = TargetSdkDecoder::new();
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0xF000, 0xFFFF_0000, &[1.0]))),
            0xFFFF_0000
        );
        dec.feed_bytes(&trace_frame(0xFFFF_8000, 1, 7, 0.0));
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0xF001, 0x0000_0100, &[2.0]))),
            (1u64 << 32) | 0x100
        );
        // Trace sees the same wrap the sample stream already counted: it must
        // adopt epoch 1, not increment the shared epoch a second time.
        assert_eq!(
            trace_ts_ns(&dec.feed_bytes(&trace_frame(0x0000_0200, 1, 7, 0.0))),
            ((1u64 << 32) | 0x200) * 1000
        );
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0xF002, 0x0000_0300, &[3.0]))),
            (1u64 << 32) | 0x300
        );
        assert_eq!(dec.seq_drops, 0);
    }

    #[test]
    fn host_elapsed_confirms_long_gap_wrap_and_short_gap_restart() {
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes_at(&sample_frame(100, 0x7000_0000, &[1.0]), Some(0.0));
        let wrapped = dec.feed_bytes_at(&sample_frame(101, 0x10, &[2.0]), Some(2500.0));
        assert_eq!(sample_ts(&wrapped), (1u64 << 32) | 0x10);
        assert_eq!(dec.seq_drops, 0);

        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes_at(&trace_frame(0x7000_0000, 1, 7, 0.0), Some(0.0));
        let wrapped = trace.feed_bytes_at(&trace_frame(0x20, 1, 7, 0.0), Some(2500.0));
        assert_eq!(trace_ts_ns(&wrapped), ((1u64 << 32) | 0x20) * 1000);

        let mut restarted = TargetSdkDecoder::new();
        restarted.feed_bytes_at(&sample_frame(0xF000, 0x9000_0000, &[1.0]), Some(0.0));
        let reset = restarted.feed_bytes_at(&sample_frame(0, 0, &[2.0]), Some(1.0));
        assert_eq!(sample_ts(&reset), 0);
        assert_eq!(restarted.seq_drops, 0);
    }

    #[test]
    fn epoch_one_late_frames_do_not_clear_or_double_increment_epoch() {
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes(&sample_frame(0xF000, 0xFFFF_0000, &[1.0]));
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0xF001, 0x1000_0000, &[2.0]))),
            (1u64 << 32) | 0x1000_0000
        );
        // A late sample from just after the wrap (timer at origin, sequence one
        // behind) must stay in epoch 1 and must not create phantom drops.
        let late = dec.feed_bytes(&sample_frame(0xF000, 0, &[0.5]));
        assert!(late.is_empty());
        assert_eq!(dec.seq_drops, 0);
        let next = dec.feed_bytes(&sample_frame(0xF002, 0x1000_0100, &[3.0]));
        assert_eq!(next.len(), 2);
        assert_eq!(sample_ts(&next[..1]), 1u64 << 32);
        assert_eq!(sample_ts(&next[1..]), (1u64 << 32) | 0x1000_0100);
        assert_eq!(dec.seq_drops, 0);

        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes(&trace_frame(0xFFFF_8000, 1, 7, 0.0));
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes(&trace_frame(0x1000_0000, 1, 7, 0.0))),
            ((1u64 << 32) | 0x1000_0000) * 1000
        );
        // Trace has no sequence field; a large backward jump to the origin
        // while epoch 1 is established is still kept in epoch 1.
        assert!(trace.feed_bytes(&trace_frame(0, 1, 7, 0.0)).is_empty());
        let next_trace = trace.feed_bytes(&trace_frame(0x1000_0100, 1, 7, 0.0));
        assert_eq!(next_trace.len(), 2);
        assert_eq!(trace_ts_ns(&next_trace[..1]), (1u64 << 32) * 1000);
        assert_eq!(
            trace_ts_ns(&next_trace[1..]),
            ((1u64 << 32) | 0x1000_0100) * 1000
        );
    }

    #[test]
    fn sample_restart_after_wrap_resets_epoch_and_drops() {
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes(&sample_frame(0x9000, 0xFFFF_0000, &[1.0]));
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0x9001, 0x2000_0000, &[2.0]))),
            (1u64 << 32) | 0x2000_0000
        );
        // Sequence reset + non-wrap timer rewind is restart evidence even after
        // a natural wrap epoch was established. H5: the first low frame is held
        // pending; the next onward low frame confirms the persistent epoch-0
        // reset and releases both frames on epoch 0.
        let reset = dec.feed_bytes(&sample_frame(0, 0, &[3.0]));
        assert!(reset.is_empty());
        assert_eq!(dec.seq_drops, 0);
        let next = dec.feed_bytes(&sample_frame(1, 500, &[4.0]));
        assert_eq!(next.len(), 2);
        assert_eq!(sample_ts(&next[..1]), 0);
        assert_eq!(sample_ts(&next[1..]), 500);
        assert_eq!(dec.seq_drops, 0);
    }

    #[test]
    fn explicit_reset_timing_starts_fresh_epoch_for_both_streams() {
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes(&sample_frame(0xFFFF, 0xFFFF_0000, &[1.0]));
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0, 0x1000, &[2.0]))),
            (1u64 << 32) | 0x1000
        );
        dec.feed_bytes(&trace_frame(0x1000_0000, 1, 7, 0.0));
        dec.reset_timing();
        let sample = dec.feed_bytes(&sample_frame(0, 10, &[3.0]));
        assert_eq!(sample_ts(&sample), 10);
        let trace = dec.feed_bytes(&trace_frame(20, 1, 7, 0.0));
        assert_eq!(trace_ts_ns(&trace), 20_000);
        assert_eq!(dec.seq_drops, 0);

        let mut trace_only = TargetSdkDecoder::new();
        trace_only.feed_bytes(&trace_frame(0xFFFF_8000, 1, 7, 0.0));
        assert_eq!(
            trace_ts_ns(&trace_only.feed_bytes(&trace_frame(0x1000, 1, 7, 0.0))),
            ((1u64 << 32) | 0x1000) * 1000
        );
        trace_only.reset_timing();
        let fresh = trace_only.feed_bytes(&trace_frame(5, 1, 7, 0.0));
        assert_eq!(trace_ts_ns(&fresh), 5_000);
    }

    #[test]
    fn trace_metadata_registers_names_for_subsequent_events() {
        let mut dec = TargetSdkDecoder::new();
        // Streams without metadata keep the legacy fallback names.
        let before = dec.feed_bytes(&trace_frame(100, 3, 7, 0.0));
        match &before[0] {
            TargetSdkPacket::Trace(event) => {
                assert_eq!(event.track_name, "Track_7");
                assert_eq!(event.name, "Event_7");
            }
            other => panic!("expected trace, got {other:?}"),
        }

        // Metadata is consumed internally and applies to subsequent events.
        let mut batch = trace_meta_frame(7, b"motor_iq");
        batch.extend_from_slice(&trace_frame(200, 4, 7, 1.5));
        let named = dec.feed_bytes(&batch);
        assert_eq!(named.len(), 1);
        match &named[0] {
            TargetSdkPacket::Trace(event) => {
                assert_eq!(event.track_id, 7);
                assert_eq!(event.track_name, "motor_iq");
                assert_eq!(event.name, "motor_iq");
                assert_eq!(event.timestamp_ns, 200_000);
                assert_eq!(event.value, Some(1.5));
            }
            other => panic!("expected trace, got {other:?}"),
        }
        let fallback = dec.feed_bytes(&trace_frame(300, 1, 8, 0.0));
        match &fallback[0] {
            TargetSdkPacket::Trace(event) => {
                assert_eq!(event.track_name, "Track_8");
                assert_eq!(event.name, "Event_8");
            }
            other => panic!("expected trace, got {other:?}"),
        }

        // Metadata split across byte-by-byte chunks and a non-ASCII UTF-8 name.
        let utf8 = trace_meta_frame(9, "鐢垫満鐢垫祦".as_bytes());
        let mut metadata_output = Vec::new();
        for byte in utf8 {
            metadata_output.extend(dec.feed_bytes(&[byte]));
        }
        assert!(metadata_output.is_empty());
        let named_utf8 = dec.feed_bytes(&trace_frame(400, 4, 9, 2.0));
        match &named_utf8[0] {
            TargetSdkPacket::Trace(event) => {
                assert_eq!(event.track_name, "鐢垫満鐢垫祦");
                assert_eq!(event.name, "鐢垫満鐢垫祦");
            }
            other => panic!("expected trace, got {other:?}"),
        }

        // Re-registering a track id updates the displayed name.
        assert!(dec.feed_bytes(&trace_meta_frame(7, b"speed")).is_empty());
        let renamed = dec.feed_bytes(&trace_frame(500, 1, 7, 0.0));
        match &renamed[0] {
            TargetSdkPacket::Trace(event) => assert_eq!(event.track_name, "speed"),
            other => panic!("expected trace, got {other:?}"),
        }
        assert_eq!(dec.crc_errors, 0);
    }

    #[test]
    fn trace_metadata_rejects_invalid_utf8_length_and_crc() {
        let mut dec = TargetSdkDecoder::new();
        let invalid_utf8 = trace_meta_frame(20, &[0xFF, 0xFE]);
        assert!(dec.feed_bytes(&invalid_utf8).is_empty());
        let ev = dec.feed_bytes(&trace_frame(10, 1, 20, 0.0));
        match &ev[0] {
            TargetSdkPacket::Trace(event) => {
                assert_eq!(event.track_name, "Track_20");
                assert_eq!(event.name, "Event_20");
            }
            other => panic!("expected trace, got {other:?}"),
        }
        assert_eq!(dec.crc_errors, 0);

        assert!(dec.feed_bytes(&trace_meta_frame(21, b"")).is_empty());
        let empty = dec.feed_bytes(&trace_frame(20, 1, 21, 0.0));
        match &empty[0] {
            TargetSdkPacket::Trace(event) => assert_eq!(event.track_name, "Track_21"),
            other => panic!("expected trace, got {other:?}"),
        }

        let oversized = "x".repeat(MAX_TRACK_NAME_LEN + 1);
        assert!(
            dec.feed_bytes(&trace_meta_frame(22, oversized.as_bytes()))
                .is_empty()
        );
        let rejected = dec.feed_bytes(&trace_frame(30, 1, 22, 0.0));
        match &rejected[0] {
            TargetSdkPacket::Trace(event) => {
                assert_eq!(event.track_name, "Track_22");
                assert_eq!(event.name, "Event_22");
            }
            other => panic!("expected trace, got {other:?}"),
        }

        let exact_max = "y".repeat(MAX_TRACK_NAME_LEN);
        assert!(
            dec.feed_bytes(&trace_meta_frame(23, exact_max.as_bytes()))
                .is_empty()
        );
        let accepted = dec.feed_bytes(&trace_frame(40, 1, 23, 0.0));
        match &accepted[0] {
            TargetSdkPacket::Trace(event) => {
                assert_eq!(event.track_name, exact_max);
                assert_eq!(event.name, exact_max);
            }
            other => panic!("expected trace, got {other:?}"),
        }

        // Corrupt metadata CRC increments the error count and resynchronises.
        let mut bad_crc = trace_meta_frame(24, b"bad_crc");
        let last = bad_crc.len() - 1;
        bad_crc[last] ^= 0xFF;
        assert!(dec.feed_bytes(&bad_crc).is_empty());
        assert_eq!(dec.crc_errors, 1);
        let mut recovered = trace_meta_frame(25, b"recovered");
        recovered.extend_from_slice(&trace_frame(50, 1, 25, 0.0));
        let out = dec.feed_bytes(&recovered);
        assert_eq!(out.len(), 1);
        match &out[0] {
            TargetSdkPacket::Trace(event) => {
                assert_eq!(event.track_name, "recovered");
                assert_eq!(event.name, "recovered");
            }
            other => panic!("expected trace, got {other:?}"),
        }
        assert_eq!(dec.crc_errors, 1);
    }

    #[test]
    fn sample_late_high_frame_after_wrap_keeps_epoch_and_clock() {
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes(&sample_frame(0x100, 0xFFFF_0000, &[1.0]));
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0x101, 0x100, &[2.0]))),
            (1u64 << 32) | 0x100
        );

        // Sequence and timestamp both regress to the previous epoch. Decode it
        // on the epoch-0 timeline and keep the sample clock on the low raw 0x100.
        let late = dec.feed_bytes(&sample_frame(0x100, 0xFFFF_FF00, &[0.5]));
        assert_eq!(sample_ts(&late), 0xFFFF_FF00);

        let next = dec.feed_bytes(&sample_frame(0x102, 0x200, &[3.0]));
        assert_eq!(sample_ts(&next), (1u64 << 32) | 0x200);
        assert_eq!(dec.seq_drops, 0);
    }

    #[test]
    fn trace_late_high_frame_after_wrap_keeps_epoch_and_clock() {
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes(&trace_frame(0xFFFF_F000, 1, 7, 0.0));
        assert_eq!(
            trace_ts_ns(&dec.feed_bytes(&trace_frame(0x100, 1, 7, 0.0))),
            ((1u64 << 32) | 0x100) * 1000
        );

        // Ambiguous high trace frame is buffered until the following low frame
        // proves it was a late prior-epoch event; it is then released read-only.
        let late = dec.feed_bytes(&trace_frame(0xFFFF_FF00, 1, 7, 0.0));
        assert!(late.is_empty());
        let next = dec.feed_bytes(&trace_frame(0x200, 1, 7, 0.0));
        assert_eq!(next.len(), 2);
        assert_eq!(trace_ts_ns(&next[..1]), 0xFFFF_FF00u64 * 1000);
        assert_eq!(trace_ts_ns(&next[1..]), ((1u64 << 32) | 0x200) * 1000);
    }

    #[test]
    fn trace_only_same_batch_high_forward_stays_epoch_one() {
        for host in [None, Some(0.0), Some(0.020)] {
            let mut dec = TargetSdkDecoder::new();
            let feed = |dec: &mut TargetSdkDecoder, raw: u32, h: Option<f64>| {
                dec.feed_bytes_at(&trace_frame(raw, 1, 7, 0.0), h)
            };
            feed(&mut dec, 0xFFFF_0000, Some(0.0));
            assert_eq!(
                trace_ts_ns(&feed(&mut dec, 0x100, Some(0.07))),
                ((1u64 << 32) | 0x100) * 1000
            );
            assert!(feed(&mut dec, 0xC078_9680, host).is_empty());
            assert!(feed(&mut dec, 0xC078_9780, host).is_empty());
            let third = feed(&mut dec, 0xC078_9880, host);
            assert_eq!(third.len(), 3);
            assert_eq!(
                trace_ts_ns(&third[..1]),
                ((1u64 << 32) | 0xC078_9680) * 1000
            );
            assert_eq!(
                trace_ts_ns(&third[1..2]),
                ((1u64 << 32) | 0xC078_9780) * 1000
            );
            assert_eq!(
                trace_ts_ns(&third[2..]),
                ((1u64 << 32) | 0xC078_9880) * 1000
            );
        }
    }

    #[test]
    fn flushed_trace_high_candidate_never_poisons_epoch_one() {
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes_at(&trace_frame(0xFFFF_0000, 1, 7, 0.0), Some(0.0));
        assert_eq!(
            trace_ts_ns(&dec.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), Some(0.07))),
            ((1u64 << 32) | 0x100) * 1000
        );
        assert!(
            dec.feed_bytes_at(&trace_frame(0xFFFF_FF00, 1, 7, 0.0), Some(0.0701))
                .is_empty()
        );
        let flushed = dec.flush_pending(Some(2.0));
        assert_eq!(flushed.len(), 1);
        assert_eq!(trace_ts_ns(&flushed), 0xFFFF_FF00u64 * 1000);
        let next = dec.feed_bytes_at(&trace_frame(0x200, 1, 7, 0.0), Some(2.1));
        assert_eq!(next.len(), 1);
        assert_eq!(trace_ts_ns(&next), ((1u64 << 32) | 0x200) * 1000);
    }

    #[test]
    fn post_wrap_sample_restart_with_low_sequence_resets_to_zero() {
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes(&sample_frame(0xFFFF, 0xFFFF_0000, &[1.0]));
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0, 0, &[2.0]))),
            1u64 << 32
        );
        for i in 1..=0x100u32 {
            let out = dec.feed_bytes(&sample_frame(i as u16, i, &[3.0]));
            assert_eq!(sample_ts(&out), (1u64 << 32) | i as u64);
        }
        assert_eq!(dec.seq_drops, 0);

        // Wrapped epoch with seq=0x100 (well below 0x800), then restart to
        // seq=0/ts=0: held pending first, confirmed persistently by the next
        // onward low frame.
        let reset = dec.feed_bytes(&sample_frame(0, 0, &[4.0]));
        assert!(reset.is_empty());
        assert_eq!(dec.seq_drops, 0);
        let next = dec.feed_bytes(&sample_frame(1, 10, &[5.0]));
        assert_eq!(next.len(), 2);
        assert_eq!(sample_ts(&next[..1]), 0);
        assert_eq!(sample_ts(&next[1..]), 10);
        assert_eq!(dec.seq_drops, 0);
    }

    #[test]
    fn post_wrap_sample_restart_with_nonzero_low_sequence_confirms() {
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes(&sample_frame(0xFFFF, 0xFFFF_0000, &[1.0]));
        dec.feed_bytes(&sample_frame(0, 0, &[2.0]));
        for i in 1..=0x100u32 {
            dec.feed_bytes(&sample_frame(i as u16, i, &[3.0]));
        }

        // First observed post-restart frame already has seq=5, ts=5. The
        // single low frame is ambiguous; the next monotonic low frame confirms.
        assert!(dec.feed_bytes(&sample_frame(5, 5, &[4.0])).is_empty());
        let confirmed = dec.feed_bytes(&sample_frame(6, 10, &[5.0]));
        assert_eq!(confirmed.len(), 2);
        assert_eq!(sample_ts(&confirmed[..1]), 5);
        assert_eq!(sample_ts(&confirmed[1..]), 10);
        assert_eq!(dec.seq_drops, 0);
        let next = dec.feed_bytes(&sample_frame(7, 20, &[6.0]));
        assert_eq!(sample_ts(&next), 20);
        assert_eq!(dec.seq_drops, 0);
    }

    #[test]
    fn post_wrap_trace_restart_confirms_on_monotonic_low_frames() {
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes(&trace_frame(0xFFFF_F000, 1, 7, 0.0));
        assert_eq!(
            trace_ts_ns(&dec.feed_bytes(&trace_frame(0x100, 1, 7, 0.0))),
            ((1u64 << 32) | 0x100) * 1000
        );
        // The first low frame is buffered while it is ambiguous...
        assert!(dec.feed_bytes(&trace_frame(0, 1, 7, 0.0)).is_empty());
        // ...and the second monotonic low frame confirms the restart, releasing
        // both frames on the epoch-0 timeline.
        let confirmed = dec.feed_bytes(&trace_frame(10, 1, 7, 0.0));
        assert_eq!(confirmed.len(), 2);
        assert_eq!(trace_ts_ns(&confirmed[..1]), 0);
        assert_eq!(trace_ts_ns(&confirmed[1..]), 10_000);
        assert_eq!(
            trace_ts_ns(&dec.feed_bytes(&trace_frame(20, 1, 7, 0.0))),
            20_000
        );

        // Same confirmation path when the wrapped clock was at a larger low
        // timestamp before the reboot.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes(&trace_frame(0xFFFF_8000, 1, 7, 0.0));
        assert_eq!(
            trace_ts_ns(&dec.feed_bytes(&trace_frame(0x1000_0000, 1, 7, 0.0))),
            ((1u64 << 32) | 0x1000_0000) * 1000
        );
        dec.feed_bytes(&trace_frame(0, 1, 7, 0.0));
        let confirmed = dec.feed_bytes(&trace_frame(10, 1, 7, 0.0));
        assert_eq!(confirmed.len(), 2);
        assert_eq!(trace_ts_ns(&confirmed[..1]), 0);
        assert_eq!(trace_ts_ns(&confirmed[1..]), 10_000);
        assert_eq!(
            trace_ts_ns(&dec.feed_bytes(&trace_frame(20, 1, 7, 0.0))),
            20_000
        );
    }

    #[test]
    fn post_wrap_late_mid_high_frames_keep_epoch_sample_and_trace() {
        // Sample: seq stale gives immediate previous-epoch classification.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes(&sample_frame(0x100, 0xFFFF_0000, &[1.0]));
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0x101, 0x100, &[2.0]))),
            (1u64 << 32) | 0x100
        );
        let late = dec.feed_bytes(&sample_frame(0x100, 0xA000_0000, &[0.5]));
        assert_eq!(late.len(), 1);
        assert_eq!(sample_ts(&late), 0xA000_0000);
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0x102, 0x200, &[3.0]))),
            (1u64 << 32) | 0x200
        );
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0x103, 0x300, &[4.0]))),
            (1u64 << 32) | 0x300
        );
        assert_eq!(dec.seq_drops, 0);

        // Trace: no sequence, bounded lookahead resolves 0xA0000000 late.
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes(&trace_frame(0xFFFF_F000, 1, 7, 0.0));
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes(&trace_frame(0x100, 1, 7, 0.0))),
            ((1u64 << 32) | 0x100) * 1000
        );
        assert!(
            trace
                .feed_bytes(&trace_frame(0xA000_0000, 1, 7, 0.0))
                .is_empty()
        );
        let out = trace.feed_bytes(&trace_frame(0x200, 1, 7, 0.0));
        assert_eq!(out.len(), 2);
        assert_eq!(trace_ts_ns(&out[..1]), 0xA000_0000u64 * 1000);
        assert_eq!(trace_ts_ns(&out[1..]), ((1u64 << 32) | 0x200) * 1000);
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes(&trace_frame(0x300, 1, 7, 0.0))),
            ((1u64 << 32) | 0x300) * 1000
        );

        // Trace late 0x20000000 after a small low clock is also deferred and
        // then resolved onto the previous epoch without poisoning the clock.
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes(&trace_frame(0xFFFF_F000, 1, 7, 0.0));
        trace.feed_bytes(&trace_frame(0x100, 1, 7, 0.0));
        assert!(
            trace
                .feed_bytes(&trace_frame(0x2000_0000, 1, 7, 0.0))
                .is_empty()
        );
        let out = trace.feed_bytes(&trace_frame(0x200, 1, 7, 0.0));
        assert_eq!(out.len(), 2);
        assert_eq!(trace_ts_ns(&out[..1]), 0x2000_0000u64 * 1000);
        assert_eq!(trace_ts_ns(&out[1..]), ((1u64 << 32) | 0x200) * 1000);

        // Late 0xA0000000 followed by a large normal low 0x20000000.
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes(&trace_frame(0xFFFF_F000, 1, 7, 0.0));
        trace.feed_bytes(&trace_frame(0x100, 1, 7, 0.0));
        assert!(
            trace
                .feed_bytes(&trace_frame(0xA000_0000, 1, 7, 0.0))
                .is_empty()
        );
        let out = trace.feed_bytes(&trace_frame(0x2000_0000, 1, 7, 0.0));
        assert_eq!(out.len(), 2);
        assert_eq!(trace_ts_ns(&out[..1]), 0xA000_0000u64 * 1000);
        assert_eq!(trace_ts_ns(&out[1..]), ((1u64 << 32) | 0x2000_0000) * 1000);
    }

    #[test]
    fn same_batch_high_boundary_crossing_is_forward_sdk() {
        // Sample path: A crosses into the high half after a small low clock
        // and is deferred; B > A confirms both as epoch-1 forward progress.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes_at(&sample_frame(0xFFFF, 0xFFFF_0000, &[1.0]), Some(0.0));
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0, 0x100, &[2.0]), Some(0.0))),
            (1u64 << 32) | 0x100
        );
        assert!(
            dec.feed_bytes_at(&sample_frame(1, 0xBFFF_FF00, &[3.0]), Some(0.002))
                .is_empty()
        );
        let out = dec.feed_bytes_at(&sample_frame(2, 0xC010_0000, &[4.0]), Some(0.004));
        assert_eq!(out.len(), 2);
        assert_eq!(sample_ts(&out[..1]), (1u64 << 32) | 0xBFFF_FF00);
        assert_eq!(sample_ts(&out[1..]), (1u64 << 32) | 0xC010_0000);
        assert_eq!(dec.seq_drops, 0);

        // Trace path has no sequence field; the same lookahead accepts B.
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes_at(&trace_frame(0xFFFF_F000, 1, 7, 0.0), Some(0.0));
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), Some(0.0))),
            ((1u64 << 32) | 0x100) * 1000
        );
        assert!(
            trace
                .feed_bytes_at(&trace_frame(0xBFFF_FF00, 1, 7, 0.0), Some(0.002))
                .is_empty()
        );
        let out = trace.feed_bytes_at(&trace_frame(0xC010_0000, 1, 7, 0.0), Some(0.004));
        assert_eq!(out.len(), 2);
        assert_eq!(trace_ts_ns(&out[..1]), ((1u64 << 32) | 0xBFFF_FF00) * 1000);
        assert_eq!(trace_ts_ns(&out[1..]), ((1u64 << 32) | 0xC010_0000) * 1000);
    }

    #[test]
    fn flush_pending_releases_single_restart_event_and_resolves_forward_high() {
        // Single trace-only restart event: the first low frame is buffered, and
        // flush is the documented last-resort "assume restart" release (epoch 0).
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes(&trace_frame(0xFFFF_F000, 1, 7, 0.0));
        trace.feed_bytes(&trace_frame(0x100, 1, 7, 0.0));
        assert!(trace.feed_bytes(&trace_frame(0, 1, 7, 0.0)).is_empty());
        let flushed = trace.flush_pending(None);
        assert_eq!(flushed.len(), 1);
        assert_eq!(trace_ts_ns(&flushed), 0);
        // Flush was tentative: confirmed state still belongs to the old epoch,
        // so a normal continuation on the old timeline remains epoch 1.
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes(&trace_frame(0x200, 1, 7, 0.0))),
            ((1u64 << 32) | 0x200) * 1000
        );

        // Single post-wrap sample restart frame with low nonzero seq: buffered
        // first, flush releases it on epoch 0 and resets the seq watermark.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes(&sample_frame(0xFFFF, 0xFFFF_0000, &[1.0]));
        dec.feed_bytes(&sample_frame(0, 0, &[2.0]));
        for i in 1..=0x100u32 {
            dec.feed_bytes(&sample_frame(i as u16, i, &[3.0]));
        }
        assert!(dec.feed_bytes(&sample_frame(5, 5, &[4.0])).is_empty());
        let flushed = dec.flush_pending(None);
        assert_eq!(flushed.len(), 1);
        assert_eq!(sample_ts(&flushed), 5);
        assert_eq!(dec.seq_drops, 0);
        // Flush did not rewrite the sequence watermark or sample clock.
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0x101, 0x200, &[5.0]))),
            (1u64 << 32) | 0x200
        );
        assert_eq!(dec.seq_drops, 0);

        // ForwardHigh flush without host proof: tentative current-epoch view for
        // a [0x80000000, 0xC0000000) candidate, with no confirmed state change.
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes_at(&trace_frame(0xFFFF_F000, 1, 7, 0.0), Some(0.0));
        trace.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), Some(0.0));
        assert!(
            trace
                .feed_bytes_at(&trace_frame(0xA000_0000, 1, 7, 0.0), Some(0.002))
                .is_empty()
        );
        let late = trace.flush_pending(Some(0.004));
        assert_eq!(late.len(), 1);
        assert_eq!(trace_ts_ns(&late), ((1u64 << 32) | 0xA000_0000) * 1000);
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes(&trace_frame(0x200, 1, 7, 0.0))),
            ((1u64 << 32) | 0x200) * 1000
        );

        // ForwardHigh flush: sufficient host elapsed commits current-epoch forward.
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes_at(&trace_frame(0xFFFF_F000, 1, 7, 0.0), Some(0.0));
        trace.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), Some(0.0));
        assert!(
            trace
                .feed_bytes_at(&trace_frame(0xA000_0000, 1, 7, 0.0), Some(0.002))
                .is_empty()
        );
        let forward = trace.flush_pending(Some(3000.0));
        assert_eq!(forward.len(), 1);
        assert_eq!(trace_ts_ns(&forward), ((1u64 << 32) | 0xA000_0000) * 1000);
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes(&trace_frame(0xA000_0100, 1, 7, 0.0))),
            ((1u64 << 32) | 0xA000_0100) * 1000
        );

        // reset_timing discards pending candidates from the old session.
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes(&trace_frame(0xFFFF_F000, 1, 7, 0.0));
        trace.feed_bytes(&trace_frame(0x100, 1, 7, 0.0));
        assert!(
            trace
                .feed_bytes(&trace_frame(0xA000_0000, 1, 7, 0.0))
                .is_empty()
        );
        trace.reset_timing();
        assert!(trace.flush_pending(None).is_empty());
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes(&trace_frame(0x200, 1, 7, 0.0))),
            0x200 * 1000
        );
    }

    #[test]
    fn increasing_forward_sequence_high_frames_stay_in_current_epoch_sdk() {
        // A non-stale forward sample sequence is strong evidence that a high
        // raw timestamp above the frontier is current-epoch forward progress,
        // even when several frames were delivered in one host timestamp batch.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes(&sample_frame(0x100, 0xFFFF_0000, &[1.0]));
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0x101, 0x100, &[2.0]))),
            (1u64 << 32) | 0x100
        );
        for (seq, raw) in [(0x102u16, 0xFFFF_E000u32), (0x103, 0xFFFF_F000)] {
            let forward = dec.feed_bytes(&sample_frame(seq, raw, &[0.5]));
            assert_eq!(forward.len(), 1);
            assert_eq!(sample_ts(&forward), (1u64 << 32) | raw as u64);
        }
        for (seq, raw) in [(0x104u16, 0x200u32), (0x105, 0x300)] {
            let normal = dec.feed_bytes(&sample_frame(seq, raw, &[3.0]));
            assert_eq!(normal.len(), 1);
            assert_eq!(sample_ts(&normal), (2u64 << 32) | raw as u64);
        }
        assert_eq!(dec.seq_drops, 0);

        // Trace has no sequence; direct late >=0xC release prevents two
        // increasing high frames from becoming a fake forward chain.
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes(&trace_frame(0xFFFF_F000, 1, 7, 0.0));
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes(&trace_frame(0x100, 1, 7, 0.0))),
            ((1u64 << 32) | 0x100) * 1000
        );
        // Two increasing high trace frames are still ambiguous and must not
        // forge a forward chain; a following low frame releases both late.
        assert!(
            trace
                .feed_bytes(&trace_frame(0xFFFF_E000, 1, 7, 0.0))
                .is_empty()
        );
        let first_late = trace.feed_bytes(&trace_frame(0xFFFF_F000, 1, 7, 0.0));
        assert!(first_late.is_empty());
        let normal = trace.feed_bytes(&trace_frame(0x200, 1, 7, 0.0));
        assert_eq!(normal.len(), 3);
        assert_eq!(trace_ts_ns(&normal[..1]), 0xFFFF_E000u64 * 1000);
        assert_eq!(trace_ts_ns(&normal[1..2]), 0xFFFF_F000u64 * 1000);
        assert_eq!(trace_ts_ns(&normal[2..]), ((1u64 << 32) | 0x200) * 1000);
        let next = trace.feed_bytes(&trace_frame(0x300, 1, 7, 0.0));
        assert_eq!(next.len(), 1);
        assert_eq!(trace_ts_ns(&next), ((1u64 << 32) | 0x300) * 1000);
    }

    #[test]
    fn below_old_threshold_late_forward_is_buffered_and_cannot_reset_epoch_sdk() {
        // Trace: 0x10000000 is below the old threshold but is still deferred
        // because host time cannot prove a 268s forward jump.
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes(&trace_frame(0xFFFF_F000, 1, 7, 0.0));
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes(&trace_frame(0x100, 1, 7, 0.0))),
            ((1u64 << 32) | 0x100) * 1000
        );
        assert!(
            trace
                .feed_bytes(&trace_frame(0x1000_0000, 1, 7, 0.0))
                .is_empty()
        );
        let resolved = trace.feed_bytes(&trace_frame(0x200, 1, 7, 0.0));
        assert_eq!(resolved.len(), 2);
        assert_eq!(trace_ts_ns(&resolved[..1]), 0x1000_0000u64 * 1000);
        assert_eq!(trace_ts_ns(&resolved[1..]), ((1u64 << 32) | 0x200) * 1000);
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes(&trace_frame(0x300, 1, 7, 0.0))),
            ((1u64 << 32) | 0x300) * 1000
        );

        // Sample with stale sequence: sequence_stale takes priority and
        // releases the late frame immediately without touching the clock.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes(&sample_frame(0x100, 0xFFFF_0000, &[1.0]));
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0x101, 0x100, &[2.0]))),
            (1u64 << 32) | 0x100
        );
        let late = dec.feed_bytes(&sample_frame(0x100, 0x1000_0000, &[0.5]));
        assert_eq!(late.len(), 1);
        assert_eq!(sample_ts(&late), 0x1000_0000);
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0x102, 0x200, &[3.0]))),
            (1u64 << 32) | 0x200
        );
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0x103, 0x300, &[4.0]))),
            (1u64 << 32) | 0x300
        );
        assert_eq!(dec.seq_drops, 0);
    }

    #[test]
    fn tentative_flush_does_not_pollute_restart_or_forward_state() {
        // Trace high candidate A flushed silently without host proof: current
        // epoch tentative output, original low clock remains confirmed.
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes_at(&trace_frame(0xFFFF_F000, 1, 7, 0.0), Some(0.0));
        trace.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), Some(0.0));
        assert!(
            trace
                .feed_bytes_at(&trace_frame(0xBFFF_FF00, 1, 7, 0.0), Some(0.002))
                .is_empty()
        );
        let flushed = trace.flush_pending(Some(1.3));
        assert_eq!(flushed.len(), 1);
        assert_eq!(trace_ts_ns(&flushed), ((1u64 << 32) | 0xBFFF_FF00) * 1000);
        assert!(trace.flush_pending(Some(1.4)).is_empty());
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes_at(&trace_frame(0x200, 1, 7, 0.0), Some(1.31))),
            ((1u64 << 32) | 0x200) * 1000
        );

        // RestartLow flush is a tentative epoch-0 view only: no epoch/clock/seq
        // mutation, and discard_pending is completely side-effect free.
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes(&trace_frame(0xFFFF_F000, 1, 7, 0.0));
        trace.feed_bytes(&trace_frame(0x100, 1, 7, 0.0));
        assert!(trace.feed_bytes(&trace_frame(0, 1, 7, 0.0)).is_empty());
        let flushed = trace.flush_pending(None);
        assert_eq!(flushed.len(), 1);
        assert_eq!(trace_ts_ns(&flushed), 0);
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes(&trace_frame(0x200, 1, 7, 0.0))),
            ((1u64 << 32) | 0x200) * 1000
        );

        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes(&trace_frame(0xFFFF_F000, 1, 7, 0.0));
        trace.feed_bytes(&trace_frame(0x100, 1, 7, 0.0));
        assert!(trace.feed_bytes(&trace_frame(0, 1, 7, 0.0)).is_empty());
        trace.discard_pending();
        assert!(trace.flush_pending(None).is_empty());
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes(&trace_frame(0x200, 1, 7, 0.0))),
            ((1u64 << 32) | 0x200) * 1000
        );

        // Sample ForwardHigh discard leaves seq watermark and clock intact.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes(&sample_frame(0x100, 0xFFFF_0000, &[1.0]));
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0x101, 0x100, &[2.0]))),
            (1u64 << 32) | 0x100
        );
        assert!(
            dec.feed_bytes(&sample_frame(0x102, 0x1000_0000, &[0.5]))
                .is_empty()
        );
        dec.discard_pending();
        assert!(dec.flush_pending(None).is_empty());
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0x102, 0x200, &[3.0]))),
            (1u64 << 32) | 0x200
        );
        assert_eq!(dec.seq_drops, 0);
    }

    #[test]
    fn sdk_epoch_increment_requires_anchor_host_coverage() {
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes_at(&trace_frame(0xFFFF_F000, 1, 7, 0.0), Some(0.0));
        trace.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), Some(0.0));
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes_at(&trace_frame(0xC000_F000, 1, 7, 0.0), Some(4000.0))),
            ((1u64 << 32) | 0xC000_F000) * 1000
        );
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes_at(&trace_frame(0x200, 1, 7, 0.0), Some(4030.0))),
            ((1u64 << 32) | 0x200) * 1000
        );

        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes_at(&trace_frame(0xFFFF_F000, 1, 7, 0.0), Some(0.0));
        trace.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), Some(0.0));
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes_at(&trace_frame(0xC000_F000, 1, 7, 0.0), Some(4000.0))),
            ((1u64 << 32) | 0xC000_F000) * 1000
        );
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes_at(&trace_frame(0x200, 1, 7, 0.0), Some(4300.0))),
            ((2u64 << 32) | 0x200) * 1000
        );
    }

    #[test]
    fn tentative_flush_baseline_recovers_on_forward_extension_sdk() {
        // Trace: flushed tentative A is promoted by B > A, then C/D stay epoch 1.
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes_at(&trace_frame(0xFFFF_F000, 1, 7, 0.0), Some(0.0));
        trace.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), Some(0.0));
        assert!(
            trace
                .feed_bytes_at(&trace_frame(0xBFFF_FF00, 1, 7, 0.0), Some(0.002))
                .is_empty()
        );
        let flushed = trace.flush_pending(Some(1.3));
        assert_eq!(flushed.len(), 1);
        assert_eq!(trace_ts_ns(&flushed), ((1u64 << 32) | 0xBFFF_FF00) * 1000);
        for (raw, host) in [
            (0xC010_0000u32, 1.31),
            (0xC010_0100, 1.311),
            (0xC010_0200, 1.312),
        ] {
            let out = trace.feed_bytes_at(&trace_frame(raw, 1, 7, 0.0), Some(host));
            assert_eq!(out.len(), 1);
            assert_eq!(trace_ts_ns(&out), ((1u64 << 32) | raw as u64) * 1000);
        }

        // Sample: tentative baseline also restores the sample sequence watermark
        // on promotion, so B does not charge phantom drops.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes_at(&sample_frame(0xFFFF, 0xFFFF_0000, &[1.0]), Some(0.0));
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0, 0x100, &[2.0]), Some(0.0))),
            (1u64 << 32) | 0x100
        );
        assert!(
            dec.feed_bytes_at(&sample_frame(1, 0xBFFF_FF00, &[3.0]), Some(0.002))
                .is_empty()
        );
        let flushed = dec.flush_pending(Some(1.3));
        assert_eq!(flushed.len(), 1);
        assert_eq!(sample_ts(&flushed), (1u64 << 32) | 0xBFFF_FF00);
        assert!(dec.flush_pending(Some(1.4)).is_empty());
        let b = dec.feed_bytes_at(&sample_frame(2, 0xC010_0000, &[4.0]), Some(1.31));
        assert_eq!(b.len(), 1);
        assert_eq!(sample_ts(&b), (1u64 << 32) | 0xC010_0000);
        let c = dec.feed_bytes_at(&sample_frame(3, 0xC010_0100, &[5.0]), Some(1.311));
        assert_eq!(sample_ts(&c), (1u64 << 32) | 0xC010_0100);
        assert_eq!(dec.seq_drops, 0);
    }

    #[test]
    fn increasing_late_mid_high_chain_stays_pending_until_normal_low_sdk() {
        // Non-stale sample: A/B verified-increasing mid-high late frames remain
        // queued; a following normal low releases both on epoch 0 and continues
        // epoch 1.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes(&sample_frame(0x100, 0xFFFF_0000, &[1.0]));
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0x101, 0x100, &[2.0]))),
            (1u64 << 32) | 0x100
        );
        assert!(
            dec.feed_bytes(&sample_frame(0x102, 0xA000_0000, &[0.5]))
                .is_empty()
        );
        assert!(
            dec.feed_bytes(&sample_frame(0x103, 0xA000_0100, &[0.6]))
                .is_empty()
        );
        let out = dec.feed_bytes(&sample_frame(0x104, 0x200, &[3.0]));
        assert_eq!(out.len(), 3);
        assert_eq!(sample_ts(&out[..1]), 0xA000_0000);
        assert_eq!(sample_ts(&out[1..2]), 0xA000_0100);
        assert_eq!(sample_ts(&out[2..]), (1u64 << 32) | 0x200);
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0x105, 0x300, &[4.0]))),
            (1u64 << 32) | 0x300
        );
        assert_eq!(dec.seq_drops, 0);

        // Trace chain A/B followed by normal low 0x200.
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes(&trace_frame(0xFFFF_F000, 1, 7, 0.0));
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes(&trace_frame(0x100, 1, 7, 0.0))),
            ((1u64 << 32) | 0x100) * 1000
        );
        assert!(
            trace
                .feed_bytes(&trace_frame(0xA000_0000, 1, 7, 0.0))
                .is_empty()
        );
        assert!(
            trace
                .feed_bytes(&trace_frame(0xA000_0100, 1, 7, 0.0))
                .is_empty()
        );
        let out = trace.feed_bytes(&trace_frame(0x200, 1, 7, 0.0));
        assert_eq!(out.len(), 3);
        assert_eq!(trace_ts_ns(&out[..1]), 0xA000_0000u64 * 1000);
        assert_eq!(trace_ts_ns(&out[1..2]), 0xA000_0100u64 * 1000);
        assert_eq!(trace_ts_ns(&out[2..]), ((1u64 << 32) | 0x200) * 1000);
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes(&trace_frame(0x300, 1, 7, 0.0))),
            ((1u64 << 32) | 0x300) * 1000
        );
    }

    #[test]
    fn pending_high_followed_by_late_low_frontier_stays_epoch_one_sdk() {
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes(&trace_frame(0xFFFF_F000, 1, 7, 0.0));
        trace.feed_bytes(&trace_frame(0x100, 1, 7, 0.0));
        assert!(
            trace
                .feed_bytes(&trace_frame(0x2000_0000, 1, 7, 0.0))
                .is_empty()
        );
        let frontier = trace.feed_bytes(&trace_frame(0x100, 1, 7, 0.0));
        assert_eq!(frontier.len(), 2);
        // Audit H3: the pending high is read-only previous-epoch data; the
        // late/duplicate low remains on the current epoch and frontier.
        assert_eq!(trace_ts_ns(&frontier[..1]), 0x2000_0000u64 * 1000);
        assert_eq!(trace_ts_ns(&frontier[1..]), ((1u64 << 32) | 0x100) * 1000);
        assert!(
            trace
                .feed_bytes(&trace_frame(0x2000_0100, 1, 7, 0.0))
                .is_empty()
        );
        let next = trace.feed_bytes(&trace_frame(0x200, 1, 7, 0.0));
        assert_eq!(next.len(), 2);
        assert_eq!(trace_ts_ns(&next[..1]), 0x2000_0100u64 * 1000);
        assert_eq!(trace_ts_ns(&next[1..]), ((1u64 << 32) | 0x200) * 1000);
        let next_low = trace.feed_bytes(&trace_frame(0x300, 1, 7, 0.0));
        assert_eq!(trace_ts_ns(&next_low), ((1u64 << 32) | 0x300) * 1000);

        // Sample variant: the pending high is released on epoch 0, the late
        // low does not rewind the sequence watermark or clock, and the next
        // normal low continues epoch 1.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes(&sample_frame(0x100, 0xFFFF_0000, &[1.0]));
        assert_eq!(
            sample_ts(&dec.feed_bytes(&sample_frame(0x101, 0x100, &[2.0]))),
            (1u64 << 32) | 0x100
        );
        assert!(
            dec.feed_bytes(&sample_frame(0x102, 0x2000_0000, &[0.5]))
                .is_empty()
        );
        let frontier = dec.feed_bytes(&sample_frame(0x101, 0x100, &[0.4]));
        assert_eq!(frontier.len(), 2);
        assert_eq!(sample_ts(&frontier[..1]), 0x2000_0000);
        assert_eq!(sample_ts(&frontier[1..]), (1u64 << 32) | 0x100);
        assert!(
            dec.feed_bytes(&sample_frame(0x103, 0x2000_0100, &[3.0]))
                .is_empty()
        );
        let next = dec.feed_bytes(&sample_frame(0x104, 0x200, &[4.0]));
        assert_eq!(next.len(), 2);
        assert_eq!(sample_ts(&next[..1]), 0x2000_0100);
        assert_eq!(sample_ts(&next[1..]), (1u64 << 32) | 0x200);
        assert_eq!(dec.seq_drops, 0);
    }

    #[test]
    fn pending_chain_three_or_crossing_c_confirms_sdk_and_discard_clears_all() {
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes(&trace_frame(0xFFFF_F000, 1, 7, 0.0));
        trace.feed_bytes(&trace_frame(0x100, 1, 7, 0.0));
        assert!(
            trace
                .feed_bytes(&trace_frame(0x9000_0000, 1, 7, 0.0))
                .is_empty()
        );
        assert!(
            trace
                .feed_bytes(&trace_frame(0x9000_0100, 1, 7, 0.0))
                .is_empty()
        );
        let out = trace.feed_bytes(&trace_frame(0x9000_0200, 1, 7, 0.0));
        assert_eq!(out.len(), 3);
        for (i, raw) in [0x9000_0000u32, 0x9000_0100, 0x9000_0200]
            .into_iter()
            .enumerate()
        {
            assert_eq!(
                trace_ts_ns(&out[i..i + 1]),
                ((1u64 << 32) | raw as u64) * 1000
            );
        }

        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes(&trace_frame(0xFFFF_F000, 1, 7, 0.0));
        trace.feed_bytes(&trace_frame(0x100, 1, 7, 0.0));
        assert!(
            trace
                .feed_bytes(&trace_frame(0xA000_0000, 1, 7, 0.0))
                .is_empty()
        );
        assert!(
            trace
                .feed_bytes(&trace_frame(0xA000_0100, 1, 7, 0.0))
                .is_empty()
        );
        let out = trace.feed_bytes(&trace_frame(0xC000_0000, 1, 7, 0.0));
        assert_eq!(out.len(), 3);
        assert_eq!(trace_ts_ns(&out[2..]), ((1u64 << 32) | 0xC000_0000) * 1000);

        // discard clears both queued chain and tentative baseline.
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes(&trace_frame(0xFFFF_F000, 1, 7, 0.0));
        trace.feed_bytes(&trace_frame(0x100, 1, 7, 0.0));
        assert!(
            trace
                .feed_bytes(&trace_frame(0xA000_0000, 1, 7, 0.0))
                .is_empty()
        );
        assert!(
            trace
                .feed_bytes(&trace_frame(0xA000_0100, 1, 7, 0.0))
                .is_empty()
        );
        trace.discard_pending();
        assert!(trace.flush_pending(None).is_empty());
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes(&trace_frame(0x200, 1, 7, 0.0))),
            ((1u64 << 32) | 0x200) * 1000
        );

        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes_at(&trace_frame(0xFFFF_F000, 1, 7, 0.0), Some(0.0));
        trace.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), Some(0.0));
        assert!(
            trace
                .feed_bytes_at(&trace_frame(0xBFFF_FF00, 1, 7, 0.0), Some(0.002))
                .is_empty()
        );
        assert_eq!(trace.flush_pending(Some(1.3)).len(), 1);
        trace.discard_pending();
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes_at(&trace_frame(0x200, 1, 7, 0.0), Some(1.31))),
            ((1u64 << 32) | 0x200) * 1000
        );

        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes(&trace_frame(0xFFFF_F000, 1, 7, 0.0));
        trace.feed_bytes(&trace_frame(0x100, 1, 7, 0.0));
        assert!(
            trace
                .feed_bytes(&trace_frame(0xA000_0000, 1, 7, 0.0))
                .is_empty()
        );
        assert!(
            trace
                .feed_bytes(&trace_frame(0xA000_0100, 1, 7, 0.0))
                .is_empty()
        );
        trace.reset_timing();
        assert!(trace.flush_pending(None).is_empty());
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes(&trace_frame(0x200, 1, 7, 0.0))),
            0x200 * 1000
        );
    }

    #[test]
    fn epoch_zero_reordered_low_timestamp_without_strong_sequence_reset_is_not_restart() {
        let mut dec = TargetSdkDecoder::new();
        let first = dec.feed_bytes_at(&sample_frame(100, 10_000_000, &[1.0]), Some(0.0));
        assert_eq!(sample_ts(&first), 10_000_000);

        // Plausible delayed/reordered sample from early in the same pre-wrap
        // session: weak sequence rewind (100 -> 5), no sequence reset to origin.
        let late = dec.feed_bytes_at(&sample_frame(5, 1_000_000, &[0.5]), Some(0.001));
        assert_eq!(sample_ts(&late), 1_000_000);
        assert_eq!(dec.seq_drops, 0);

        // The reordered sample must not clear sequence/trace state or cause the
        // next in-order sample to be counted as 95 lost packets.
        let next = dec.feed_bytes_at(&sample_frame(101, 10_010_000, &[2.0]), Some(0.011));
        assert_eq!(sample_ts(&next), 10_010_000);
        assert_eq!(dec.seq_drops, 0);
    }

    #[test]
    fn first_stream_inherits_shared_wrap_epoch_when_other_stream_wrapped() {
        // Case 1: the second stream's raw value is >= its old raw value but
        // below 0x8000_0000; it is a post-wrap value in the shared epoch.
        let mut dec = TargetSdkDecoder::new();
        let pre = dec.feed_bytes_at(&sample_frame(0, 0x1000_0000, &[1.0]), Some(0.0));
        assert_eq!(sample_ts(&pre), 0x1000_0000);
        dec.feed_bytes_at(&trace_frame(0xFFFF_F000, 1, 7, 0.0), Some(0.0));
        let trace_wrap = dec.feed_bytes_at(&trace_frame(0x0000_1000, 1, 7, 0.0), Some(0.0));
        assert_eq!(trace_ts_ns(&trace_wrap), ((1u64 << 32) | 0x1000) * 1000);
        let post = dec.feed_bytes_at(&sample_frame(1, 0x2000_0000, &[2.0]), Some(5000.0));
        assert_eq!(sample_ts(&post), (1u64 << 32) | 0x2000_0000);

        // Case 2: the missed stream's next raw value is lower than its old raw
        // value (it missed the whole high half), but is still a low post-wrap
        // value; shared wrap_epoch must win over the stale per-stream epoch.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes_at(&sample_frame(0, 0x9000_0000, &[1.0]), Some(0.0));
        dec.feed_bytes_at(&trace_frame(0xFFFF_F000, 1, 7, 0.0), Some(0.0));
        let trace_wrap = dec.feed_bytes_at(&trace_frame(0x0000_1000, 1, 7, 0.0), Some(0.0));
        assert_eq!(trace_ts_ns(&trace_wrap), ((1u64 << 32) | 0x1000) * 1000);
        let post = dec.feed_bytes_at(&sample_frame(1, 0x0500_0000, &[2.0]), Some(5000.0));
        assert_eq!(sample_ts(&post), (1u64 << 32) | 0x0500_0000);
    }

    #[test]
    fn sdk_pending_mid_high_frame_not_confirmed_by_far_late_old_epoch_high_frame() {
        let mut dec = TargetSdkDecoder::new();
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0x100, 0xFFFF_F000, &[1.0]), Some(0.0))),
            0xFFFF_F000
        );
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0x101, 0x0000_0100, &[1.0]), Some(0.0))),
            (1u64 << 32) | 0x100
        );
        assert!(
            dec.feed_bytes_at(&sample_frame(0x102, 0x1000_0000, &[1.0]), Some(0.001))
                .is_empty()
        );
        let late = dec.feed_bytes_at(&sample_frame(0xFF, 0xFFFF_0000, &[0.5]), Some(0.002));
        assert_eq!(late.len(), 2);
        assert_eq!(sample_ts(&late[..1]), 0x1000_0000);
        assert_eq!(sample_ts(&late[1..]), 0xFFFF_0000);
        assert_eq!(dec.seq_drops, 0);
        let next = dec.feed_bytes_at(&sample_frame(0x103, 0x0000_0200, &[2.0]), Some(0.003));
        assert_eq!(sample_ts(&next), (1u64 << 32) | 0x200);
        assert_eq!(dec.seq_drops, 0);
    }

    #[test]
    fn sdk_high_clock_late_low_does_not_rewind_frontier() {
        let mut dec = TargetSdkDecoder::new();
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0x100, 0xFFFF_0000, &[1.0]), Some(0.0))),
            0xFFFF_0000
        );
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0x101, 0x1000, &[2.0]), Some(1.0))),
            (1u64 << 32) | 0x1000
        );
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0x102, 0xC100_0000, &[3.0]), Some(3241.0))),
            (1u64 << 32) | 0xC100_0000
        );
        // One late low frame after the confirmed high frontier must be emitted
        // read-only on the current epoch; the following real high frame stays there.
        let late = dec.feed_bytes_at(&sample_frame(0x92, 0x0200_0000, &[0.5]), Some(3241.1));
        assert_eq!(sample_ts(&late), (1u64 << 32) | 0x0200_0000);
        let next = dec.feed_bytes_at(&sample_frame(0x103, 0xC200_0000, &[4.0]), Some(3258.0));
        assert_eq!(sample_ts(&next), (1u64 << 32) | 0xC200_0000);

        // Trace-only variant (no sequence field).
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes_at(&trace_frame(0xFFFF_F000, 1, 7, 0.0), Some(0.0));
        trace.feed_bytes_at(&trace_frame(0x1000, 1, 7, 0.0), Some(1.0));
        trace.feed_bytes_at(&trace_frame(0xC100_0000, 1, 7, 0.0), Some(3241.0));
        let late = trace.feed_bytes_at(&trace_frame(0x0200_0000, 1, 7, 0.0), Some(3241.1));
        assert_eq!(trace_ts_ns(&late), ((1u64 << 32) | 0x0200_0000) * 1000);
        let next = trace.feed_bytes_at(&trace_frame(0xC200_0000, 1, 7, 0.0), Some(3258.0));
        assert_eq!(trace_ts_ns(&next), ((1u64 << 32) | 0xC200_0000) * 1000);
    }

    #[test]
    fn sdk_restart_during_high_clock_resets_timeline() {
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes_at(&sample_frame(0x100, 0xFFFF_0000, &[1.0]), Some(0.0));
        dec.feed_bytes_at(&sample_frame(0x101, 0x1000, &[2.0]), Some(1.0));
        dec.feed_bytes_at(&sample_frame(0x102, 0xC100_0000, &[3.0]), Some(3241.0));
        let reset = dec.feed_bytes_at(&sample_frame(0, 0, &[4.0]), Some(3242.0));
        assert!(
            reset.is_empty(),
            "seq->0 origin frame waits for confirmation"
        );
        let confirmed = dec.feed_bytes_at(&sample_frame(1, 5, &[5.0]), Some(3242.01));
        assert_eq!(confirmed.len(), 2);
        assert_eq!(sample_ts(&confirmed[..1]), 0);
        assert_eq!(sample_ts(&confirmed[1..]), 5);
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0x103, 6, &[6.0]), Some(3242.02))),
            6
        );

        // Even a long pause cannot excuse losing the reset: seq->0 at the timer
        // origin is a restart, whereas a natural wrap keeps the sequence going.
        let mut paused = TargetSdkDecoder::new();
        paused.feed_bytes_at(&sample_frame(0x100, 0xFFFF_0000, &[1.0]), Some(0.0));
        paused.feed_bytes_at(&sample_frame(0x101, 0x1000, &[2.0]), Some(1.0));
        paused.feed_bytes_at(&sample_frame(0x102, 0xC100_0000, &[3.0]), Some(3241.0));
        let reset = paused.feed_bytes_at(&sample_frame(0, 0, &[4.0]), Some(9000.0));
        assert!(reset.is_empty());
        let confirmed = paused.feed_bytes_at(&sample_frame(1, 5, &[5.0]), Some(9000.01));
        assert_eq!(confirmed.len(), 2);
        assert_eq!(sample_ts(&confirmed[..1]), 0);
        assert_eq!(sample_ts(&confirmed[1..]), 5);
    }

    #[test]
    fn sdk_live_host_trace_and_weak_sequence_restarts_reset_timeline() {
        // Trace-only restart after a wrap while the confirmed clock is still low.
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes_at(&trace_frame(0xFFFF_F000, 1, 7, 0.0), Some(0.0));
        trace.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), Some(1.0));
        // A low wrapped clock can start a trace restart with an early frame close
        // to the anchor; use the onward-increasing lookahead to confirm it.
        assert!(
            trace
                .feed_bytes_at(&trace_frame(0, 1, 7, 0.0), Some(1.1))
                .is_empty()
        );
        let confirmed = trace.feed_bytes_at(&trace_frame(10, 1, 7, 0.0), Some(1.11));
        assert_eq!(confirmed.len(), 2);
        assert_eq!(trace_ts_ns(&confirmed[..1]), 0);
        assert_eq!(trace_ts_ns(&confirmed[1..]), 10_000);
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes_at(&trace_frame(20, 1, 7, 0.0), Some(1.12))),
            20_000
        );

        // Trace-only restart at origin after a host-proven high frontier.
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes_at(&trace_frame(0xFFFF_F000, 1, 7, 0.0), Some(0.0));
        trace.feed_bytes_at(&trace_frame(0x1000, 1, 7, 0.0), Some(1.0));
        trace.feed_bytes_at(&trace_frame(0xC100_0000, 1, 7, 0.0), Some(3241.0));
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes_at(&trace_frame(0, 1, 7, 0.0), Some(3242.0))),
            0
        );
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes_at(&trace_frame(10, 1, 7, 0.0), Some(3242.01))),
            10_000
        );
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes_at(&trace_frame(20, 1, 7, 0.0), Some(3242.02))),
            20_000
        );

        // A live sample restart whose first packet has a nonzero weak sequence:
        // only the near-origin lookahead confirms it after an onward low frame.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes_at(&sample_frame(0x100, 0xFFFF_0000, &[1.0]), Some(0.0));
        dec.feed_bytes_at(&sample_frame(0x101, 0x100, &[2.0]), Some(1.0));
        assert!(
            dec.feed_bytes_at(&sample_frame(5, 5, &[3.0]), Some(1.2))
                .is_empty()
        );
        let second = dec.feed_bytes_at(&sample_frame(6, 10, &[4.0]), Some(1.21));
        assert_eq!(second.len(), 2);
        assert_eq!(sample_ts(&second[..1]), 5);
        assert_eq!(sample_ts(&second[1..]), 10);
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(7, 20, &[5.0]), Some(1.22))),
            20
        );

        // Packet loss around a long-pause reboot can make the first surviving
        // sequence nonzero as well; the origin jump contradicting the anchored
        // clock prediction is still a restart.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes_at(&sample_frame(0x100, 0xFFFF_0000, &[1.0]), Some(0.0));
        dec.feed_bytes_at(&sample_frame(0x101, 0x1000, &[2.0]), Some(1.0));
        dec.feed_bytes_at(&sample_frame(0x102, 0xC100_0000, &[3.0]), Some(3241.0));
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(5, 5, &[4.0]), Some(9000.0))),
            5
        );
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(6, 10, &[5.0]), Some(9001.0))),
            10
        );
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(7, 20, &[6.0]), Some(9002.0))),
            20
        );
    }

    #[test]
    fn sdk_same_host_batch_wrap_and_long_gap_restart_boundaries() {
        // Multiple frames in one feed share a host timestamp; a >0.5 s device
        // interval from the top of the timer must still be recognized as a wrap.
        let mut dec = TargetSdkDecoder::new();
        let mut batch = sample_frame(0x101, 0xFFF0_0000, &[1.0]);
        batch.extend_from_slice(&sample_frame(0x102, 0x0020_0000, &[2.0]));
        let out = dec.feed_bytes_at(&batch, Some(0.0));
        assert_eq!(out.len(), 2);
        assert_eq!(sample_ts(&out[..1]), 0xFFF0_0000);
        assert_eq!(sample_ts(&out[1..]), (1u64 << 32) | 0x0020_0000);
        let next = dec.feed_bytes_at(&sample_frame(0x103, 0x0020_0100, &[3.0]), Some(0.004));
        assert_eq!(sample_ts(&next), (1u64 << 32) | 0x0020_0100);

        let mut trace = TargetSdkDecoder::new();
        let mut batch = trace_frame(0xFFF0_0000, 1, 7, 0.0);
        batch.extend_from_slice(&trace_frame(0x0020_0000, 1, 7, 0.0));
        let out = trace.feed_bytes_at(&batch, Some(0.0));
        assert_eq!(out.len(), 2);
        assert_eq!(trace_ts_ns(&out[1..]), ((1u64 << 32) | 0x0020_0000) * 1000);
        for (first_raw, wrapped_raw) in
            [(0xFE00_0000u32, 0x0020_0000u32), (0xD000_0000, 0x0000_1000)]
        {
            let mut dec = TargetSdkDecoder::new();
            let mut batch = sample_frame(0x101, first_raw, &[1.0]);
            batch.extend_from_slice(&sample_frame(0x102, wrapped_raw, &[2.0]));
            let out = dec.feed_bytes_at(&batch, Some(0.0));
            assert_eq!(out.len(), 2);
            assert_eq!(sample_ts(&out[1..]), (1u64 << 32) | wrapped_raw as u64);
            let next = dec.feed_bytes_at(
                &sample_frame(0x103, wrapped_raw + 0x10, &[3.0]),
                Some(0.004),
            );
            assert_eq!(sample_ts(&next), (1u64 << 32) | (wrapped_raw as u64 + 0x10));
        }

        // Long host gap during which the anchored clock would have advanced far
        // past a second natural wrap: a reset to raw 0 is a restart, not epoch 2.
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes_at(&trace_frame(0xFFFF_F000, 1, 7, 0.0), Some(0.0));
        trace.feed_bytes_at(&trace_frame(0x1000, 1, 7, 0.0), Some(1.0));
        trace.feed_bytes_at(&trace_frame(0xC100_0000, 1, 7, 0.0), Some(3241.0));
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes_at(&trace_frame(0, 1, 7, 0.0), Some(9000.0))),
            0
        );
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes_at(&trace_frame(10, 1, 7, 0.0), Some(9001.0))),
            10_000
        );
    }

    #[test]
    fn sdk_natural_wrap_with_zero_sequence_after_dropped_packets_is_not_restart() {
        let mut dec = TargetSdkDecoder::new();
        let first = dec.feed_bytes_at(&sample_frame(0xFFFD, 0xFFFF_0000, &[1.0]), Some(0.0));
        assert_eq!(sample_ts(&first), 0xFFFF_0000);
        let wrapped = dec.feed_bytes_at(&sample_frame(0, 0x1000, &[2.0]), Some(1.0));
        assert_eq!(sample_ts(&wrapped), (1u64 << 32) | 0x1000);
        let next = dec.feed_bytes_at(&sample_frame(1, 0x1010, &[3.0]), Some(1.01));
        assert_eq!(sample_ts(&next), (1u64 << 32) | 0x1010);
    }

    #[test]
    fn sdk_shared_epoch_early_trace_frame_is_not_a_restart() {
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes_at(&sample_frame(0x100, 0xFFFF_0000, &[1.0]), Some(0.0));
        dec.feed_bytes_at(&trace_frame(0xFFFF_F000, 1, 7, 0.0), Some(0.0));
        let sample_wrap = dec.feed_bytes_at(&sample_frame(0x101, 0x1000, &[1.0]), Some(1.0));
        assert_eq!(sample_ts(&sample_wrap), (1u64 << 32) | 0x1000);
        let early = dec.feed_bytes_at(&trace_frame(0x50, 1, 7, 0.0), Some(1.001));
        assert_eq!(trace_ts_ns(&early), ((1u64 << 32) | 0x50) * 1000);
        let next = dec.feed_bytes_at(&trace_frame(0x60, 1, 7, 0.0), Some(1.002));
        assert_eq!(trace_ts_ns(&next), ((1u64 << 32) | 0x60) * 1000);
    }

    #[test]
    fn first_cycle_origin_seq_zero_is_restart_not_wrap_or_phantom_drops() {
        // Audit H2: first raw high half -> seq 0 at timer origin must restart
        // at epoch 0 with zero drops, not jump to 4294.967296 s and charge
        // 4095 dropped samples. Verify with host time, without host time, and
        // on the independent trace-only stream.
        for host_window in [Some((0.0, 1.0, 1.01)), None] {
            let mut dec = TargetSdkDecoder::new();
            match host_window {
                Some((h0, h1, h2)) => {
                    assert_eq!(
                        sample_ts(
                            &dec.feed_bytes_at(
                                &sample_frame(0xF000, 0xFFFF_0000, &[1.0]),
                                Some(h0)
                            )
                        ),
                        0xFFFF_0000
                    );
                    let reset = dec.feed_bytes_at(&sample_frame(0, 0, &[2.0]), Some(h1));
                    assert_eq!(sample_ts(&reset), 0);
                    assert_eq!(dec.seq_drops, 0);
                    let next = dec.feed_bytes_at(&sample_frame(1, 100, &[3.0]), Some(h2));
                    assert_eq!(sample_ts(&next), 100);
                    assert_eq!(dec.seq_drops, 0);
                }
                None => {
                    assert_eq!(
                        sample_ts(&dec.feed_bytes(&sample_frame(0xF000, 0xFFFF_0000, &[1.0]))),
                        0xFFFF_0000
                    );
                    assert_eq!(sample_ts(&dec.feed_bytes(&sample_frame(0, 0, &[2.0]))), 0);
                    assert_eq!(dec.seq_drops, 0);
                    assert_eq!(
                        sample_ts(&dec.feed_bytes(&sample_frame(1, 100, &[3.0]))),
                        100
                    );
                    assert_eq!(dec.seq_drops, 0);
                }
            }
        }

        for host_window in [Some((0.0, 1.0, 1.01)), None] {
            let mut trace = TargetSdkDecoder::new();
            match host_window {
                Some((h0, h1, h2)) => {
                    assert_eq!(
                        trace_ts_ns(
                            &trace.feed_bytes_at(&trace_frame(0xFFFF_F000, 1, 7, 0.0), Some(h0))
                        ),
                        0xFFFF_F000 * 1000
                    );
                    assert_eq!(
                        trace_ts_ns(&trace.feed_bytes_at(&trace_frame(0, 1, 7, 0.0), Some(h1))),
                        0
                    );
                    assert_eq!(
                        trace_ts_ns(&trace.feed_bytes_at(&trace_frame(100, 1, 7, 0.0), Some(h2))),
                        100_000
                    );
                }
                None => {
                    trace.feed_bytes(&trace_frame(0xFFFF_F000, 1, 7, 0.0));
                    assert_eq!(
                        trace_ts_ns(&trace.feed_bytes(&trace_frame(0, 1, 7, 0.0))),
                        0
                    );
                    assert_eq!(
                        trace_ts_ns(&trace.feed_bytes(&trace_frame(100, 1, 7, 0.0))),
                        100_000
                    );
                }
            }
        }
    }

    #[test]
    fn tentative_flush_counts_gaps_between_pending_samples_once() {
        // Audit L3: pending seq 2 then 5, tentative flush, then seq 6 must
        // finally report exactly two missing samples (3 and 4).
        let mut dec = TargetSdkDecoder::new();
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0, 0xFFFF_F000, &[0.0]), Some(0.0))),
            0xFFFF_F000
        );
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(1, 0x100, &[1.0]), Some(0.0))),
            (1u64 << 32) | 0x100
        );
        assert!(
            dec.feed_bytes_at(&sample_frame(2, 0x2000_0000, &[2.0]), Some(0.0))
                .is_empty()
        );
        assert!(
            dec.feed_bytes_at(&sample_frame(5, 0x2000_0100, &[5.0]), Some(0.0))
                .is_empty()
        );
        let flushed = dec.flush_pending(Some(0.1));
        assert_eq!(flushed.len(), 2);
        assert_eq!(sample_ts(&flushed[..1]), (1u64 << 32) | 0x2000_0000);
        assert_eq!(sample_ts(&flushed[1..]), (1u64 << 32) | 0x2000_0100);
        // The frames were already released to the caller, so their sequence
        // gaps are accounted at release time even though the timestamp baseline
        // stays tentative. A following low frame must not count them again.
        assert_eq!(dec.seq_drops, 2);
        let next = dec.feed_bytes_at(&sample_frame(6, 0x2000_0200, &[6.0]), Some(0.1));
        assert_eq!(next.len(), 1);
        assert_eq!(sample_ts(&next), (1u64 << 32) | 0x2000_0200);
        assert_eq!(dec.seq_drops, 2, "gap must be counted exactly once");
        assert_eq!(dec.last_seq, Some(6));

        // Contrasting low-resolution path: a low next frame after the flush
        // also keeps the same one-time accounting.
        let mut low = TargetSdkDecoder::new();
        for (seq, raw) in [
            (0u16, 0xFFFF_F000u32),
            (1, 0x100),
            (2, 0x2000_0000),
            (5, 0x2000_0100),
        ] {
            let out = low.feed_bytes_at(&sample_frame(seq, raw, &[1.0]), Some(0.0));
            if seq >= 2 {
                assert!(out.is_empty());
            }
        }
        assert_eq!(low.flush_pending(Some(0.1)).len(), 2);
        assert_eq!(low.seq_drops, 2);
        let out = low.feed_bytes_at(&sample_frame(6, 0x200, &[1.0]), Some(0.1));
        assert_eq!(out.len(), 1);
        assert_eq!(sample_ts(&out), (1u64 << 32) | 0x200);
        assert_eq!(low.seq_drops, 2, "low frame must not double-count gaps");
    }

    #[test]
    fn reset_timing_clears_track_metadata_for_new_session() {
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes(&trace_meta_frame(7, b"old_firmware_track"));
        dec.feed_bytes(&trace_frame(100, 3, 7, 1.0));
        dec.reset_timing();
        let packets = dec.feed_bytes(&trace_frame(200, 3, 7, 1.0));
        let TargetSdkPacket::Trace(event) = &packets[0] else {
            panic!("expected trace");
        };
        assert_eq!(event.track_name, "Track_7");
        assert_eq!(event.name, "Event_7");
    }

    #[test]
    fn crc_valid_unknown_kind_and_packet_type_are_counted_and_consumed() {
        let mut dec = TargetSdkDecoder::new();
        let unknown_kind = trace_frame(100, 99, 7, 1.0);
        assert!(dec.feed_bytes(&unknown_kind).is_empty());
        assert_eq!(dec.framing_errors, 1);
        assert_eq!(dec.crc_errors, 0);
        assert_eq!(dec.packets_ok, 0);
        // CRC-valid unknown packet type is rejected without losing a following
        // valid frame.
        let mut wire = vec![MAGIC[0], MAGIC[1], 0xEE, 0x00];
        wire.extend_from_slice(&trace_frame(200, 3, 7, 2.0));
        let out = dec.feed_bytes(&wire);
        assert_eq!(out.len(), 1);
        assert_eq!(trace_ts_ns(&out), 200_000);
        assert_eq!(dec.framing_errors, 2);
        assert_eq!(dec.crc_errors, 0);
    }

    #[test]
    fn false_header_does_not_block_following_valid_trace() {
        // Audit M5: fake SW 01 FF declares a 1032-byte sample frame. A valid
        // 16-byte trace frame immediately after must still be delivered now,
        // without waiting for ~1 KiB of nonexistent payload.
        let mut dec = TargetSdkDecoder::new();
        let mut wire = vec![MAGIC[0], MAGIC[1], PKT_SAMPLES, 0xFF];
        wire.extend_from_slice(&trace_frame(12345, 3, 7, 4.25));
        let out = dec.feed_bytes(&wire);
        assert_eq!(out.len(), 1);
        assert_eq!(trace_ts_ns(&out), 12_345_000);
        assert_eq!(dec.crc_errors, 0);
        assert!(dec.buf.is_empty());
    }

    #[test]
    fn dense_false_header_flood_is_work_budgeted_and_memory_bounded() {
        let mut wire = Vec::with_capacity(300_000 * 4);
        for _ in 0..300_000 {
            wire.extend_from_slice(&[MAGIC[0], MAGIC[1], PKT_SAMPLES, 0xFF]);
        }
        let mut dec = TargetSdkDecoder::new();
        let out = dec.feed_bytes_at(&wire, Some(0.0));
        assert!(out.is_empty());
        assert!(dec.crc_errors < 20_000, "crc_errors={}", dec.crc_errors);
        assert!(dec.work_limited > 0);
        assert!(dec.buf.len() <= MAX_SDK_STREAM_BUF_BYTES);
        assert!(dec.crc_work_budget <= MAX_SDK_CRC_WORK_BUDGET);
    }

    #[test]
    fn r1_sdk_high_frontier_stale_sequence_and_unproven_forward_are_read_only() {
        // Sample stream: epoch-1 high frontier 0x90000000. A late mid-high
        // timestamp with a stale sequence must stay on epoch 0 and must not
        // advance the confirmed clock or watermark.
        let mut dec = TargetSdkDecoder::new();
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0x0FFF, 0xFFFF_0000, &[1.0]), Some(0.0))),
            0xFFFF_0000
        );
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0x1000, 0x100, &[1.0]), Some(0.07))),
            (1u64 << 32) | 0x100
        );
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0x1001, 0x9000_0000, &[1.0]), Some(2500.0))),
            (1u64 << 32) | 0x9000_0000
        );
        let late = dec.feed_bytes_at(&sample_frame(0x150, 0xA000_0000, &[0.5]), Some(2500.01));
        assert_eq!(late.len(), 1);
        assert_eq!(sample_ts(&late), 0xA000_0000, "stale high frame is epoch 0");
        let real = dec.feed_bytes_at(&sample_frame(0x1002, 0x9000_0100, &[2.0]), Some(2500.02));
        assert_eq!(sample_ts(&real), (1u64 << 32) | 0x9000_0100);
        for (seq, raw) in [(0x1003u16, 0x9000_0200u32), (0x1004, 0x9000_0300)] {
            assert_eq!(
                sample_ts(&dec.feed_bytes_at(&sample_frame(seq, raw, &[2.0]), Some(2500.03))),
                (1u64 << 32) | raw as u64
            );
        }
        assert_eq!(dec.seq_drops, 0);

        // Trace stream: no sequence. An unproven forward jump from a high
        // frontier is deferred; the real continuation resolves it read-only on
        // epoch 0 and keeps the frontier monotonic on epoch 1.
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes_at(&trace_frame(0xFFFF_0000, 1, 7, 0.0), Some(0.0));
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), Some(0.07))),
            ((1u64 << 32) | 0x100) * 1000
        );
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes_at(&trace_frame(0x9000_0000, 1, 7, 0.0), Some(2500.0))),
            ((1u64 << 32) | 0x9000_0000) * 1000
        );
        assert!(
            trace
                .feed_bytes_at(&trace_frame(0xA000_0000, 1, 7, 0.0), Some(2500.01))
                .is_empty()
        );
        let out = trace.feed_bytes_at(&trace_frame(0x9000_0100, 1, 7, 0.0), Some(2500.02));
        assert_eq!(out.len(), 2);
        assert_eq!(trace_ts_ns(&out[..1]), 0xA000_0000u64 * 1000);
        assert_eq!(trace_ts_ns(&out[1..]), ((1u64 << 32) | 0x9000_0100) * 1000);
    }

    #[test]
    fn r1_first_cycle_origin_restart_covers_nonzero_small_raw_and_keeps_host_proven_wrap() {
        for (seq, raw) in [(0xF000u16, 0xFFFF_0000u32)] {
            for host_case in [None, Some((0.0, 0.0))] {
                for restart_raw in [0x100u32, 0x200] {
                    let mut dec = TargetSdkDecoder::new();
                    match host_case {
                        Some((h0, h1)) => {
                            dec.feed_bytes_at(&sample_frame(seq, raw, &[1.0]), Some(h0));
                            let out =
                                dec.feed_bytes_at(&sample_frame(0, restart_raw, &[2.0]), Some(h1));
                            assert_eq!(
                                sample_ts(&out),
                                restart_raw as u64,
                                "seq={seq:#x} host={host_case:?} raw={restart_raw:#x}"
                            );
                        }
                        None => {
                            dec.feed_bytes(&sample_frame(seq, raw, &[1.0]));
                            let out = dec.feed_bytes(&sample_frame(0, restart_raw, &[2.0]));
                            assert_eq!(
                                sample_ts(&out),
                                restart_raw as u64,
                                "offline restart must stay epoch 0"
                            );
                        }
                    }
                    assert_eq!(dec.seq_drops, 0);
                    let host2 = host_case.map_or(0.002, |(_, h1)| h1 + 0.001);
                    let next = match host_case {
                        Some(_) => dec.feed_bytes_at(
                            &sample_frame(1, restart_raw + 0x100, &[3.0]),
                            Some(host2),
                        ),
                        None => dec.feed_bytes(&sample_frame(1, restart_raw + 0x100, &[3.0])),
                    };
                    assert_eq!(sample_ts(&next), (restart_raw + 0x100) as u64);
                    assert_eq!(dec.seq_drops, 0);
                }
            }
        }

        // H1: seq 0xF000 is far from the 16-bit rollover; a jump to seq 0 is a
        // reboot (zero drops), not a 4095-frame natural rollover, even when
        // host time could cover a timer wrap.
        for host in [None, Some(1.0)] {
            let mut dec = TargetSdkDecoder::new();
            match host {
                Some(h) => {
                    dec.feed_bytes_at(&sample_frame(0xF000, 0xFFFF_0000, &[1.0]), Some(0.0));
                    let wrapped = dec.feed_bytes_at(&sample_frame(0, 0x1000, &[2.0]), Some(h));
                    assert_eq!(sample_ts(&wrapped), 0x1000);
                }
                None => {
                    dec.feed_bytes(&sample_frame(0xF000, 0xFFFF_0000, &[1.0]));
                    let wrapped = dec.feed_bytes(&sample_frame(0, 0x1000, &[2.0]));
                    assert_eq!(sample_ts(&wrapped), 0x1000);
                }
            }
            assert_eq!(dec.seq_drops, 0);
        }

        // Natural 16-bit rollover from a near-0xFFFF sequence keeps the timer
        // wrap on epoch 1 and accounts for the dropped frames (0xFFFE/0xFFFF).
        for host in [None, Some(0.0), Some(0.07), Some(1.0)] {
            for second_raw in [0x100u32, 0x1000u32] {
                let mut dec = TargetSdkDecoder::new();
                match host {
                    Some(h) => {
                        dec.feed_bytes_at(&sample_frame(0xFFFD, 0xFFFF_0000, &[1.0]), Some(0.0));
                        let wrapped =
                            dec.feed_bytes_at(&sample_frame(0, second_raw, &[2.0]), Some(h));
                        assert_eq!(sample_ts(&wrapped), (1u64 << 32) | second_raw as u64);
                    }
                    None => {
                        dec.feed_bytes(&sample_frame(0xFFFD, 0xFFFF_0000, &[1.0]));
                        let wrapped = dec.feed_bytes(&sample_frame(0, second_raw, &[2.0]));
                        assert_eq!(sample_ts(&wrapped), (1u64 << 32) | second_raw as u64);
                    }
                }
                assert_eq!(dec.seq_drops, 2);
            }
        }

        // Continuous sequence across the timer boundary is a natural wrap even
        // when the host elapsed lower bound is shorter than the device span.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes_at(&sample_frame(0xF000, 0xFFFF_0000, &[1.0]), Some(0.0));
        let wrapped = dec.feed_bytes_at(&sample_frame(0xF001, 0x1000, &[2.0]), Some(0.004));
        assert_eq!(sample_ts(&wrapped), (1u64 << 32) | 0x1000);
        assert_eq!(dec.seq_drops, 0);

        // Trace-only first-cycle boundary crossing is a natural wrap offline
        // and for short/batched host windows; a long host pause that strongly
        // contradicts the anchored modular prediction is a reboot.
        for low_raw in [0x80u32, 0x100, 0x200] {
            let mut trace = TargetSdkDecoder::new();
            trace.feed_bytes(&trace_frame(0xFFFF_0000, 1, 7, 0.0));
            let out = trace.feed_bytes(&trace_frame(low_raw, 1, 7, 0.0));
            assert_eq!(trace_ts_ns(&out), ((1u64 << 32) | low_raw as u64) * 1000);
            let next = trace.feed_bytes(&trace_frame(low_raw + 0x100, 1, 7, 0.0));
            assert_eq!(
                trace_ts_ns(&next),
                ((1u64 << 32) | (low_raw + 0x100) as u64) * 1000
            );
        }
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes_at(&trace_frame(0xFFFF_0000, 1, 7, 0.0), Some(0.0));
        let wrapped = trace.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), Some(0.1));
        assert_eq!(trace_ts_ns(&wrapped), ((1u64 << 32) | 0x100) * 1000);
        for host in [Some(0.02), Some(0.004)] {
            let mut trace = TargetSdkDecoder::new();
            trace.feed_bytes_at(&trace_frame(0xFFFF_0000, 1, 7, 0.0), Some(0.0));
            let out = trace.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), host);
            assert_eq!(trace_ts_ns(&out), ((1u64 << 32) | 0x100) * 1000);
        }
        for host in [1.01, 5000.0] {
            let mut trace = TargetSdkDecoder::new();
            trace.feed_bytes_at(&trace_frame(0xFFFF_0000, 1, 7, 0.0), Some(0.0));
            let out = trace.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), Some(host));
            assert_eq!(trace_ts_ns(&out), 0x100 * 1000, "host={host}");
            let next = trace.feed_bytes_at(&trace_frame(0x180, 1, 7, 0.0), Some(host + 0.001));
            assert_eq!(trace_ts_ns(&next), 0x180 * 1000);
        }
    }

    #[test]
    fn r1_post_wrap_forward_origin_reboot_resets_all_streams_and_seq_once() {
        // (a) High prior sequence 0xFF01 at the low epoch-1 frontier 0x100.
        for mode in ["none", "same", "one_second"] {
            let mut dec = TargetSdkDecoder::new();
            dec.feed_bytes_at(&sample_frame(0xFF00, 0xFFFF_0000, &[1.0]), Some(0.0));
            assert_eq!(
                sample_ts(&dec.feed_bytes_at(&sample_frame(0xFF01, 0x100, &[1.0]), Some(0.07))),
                (1u64 << 32) | 0x100
            );
            let host1 = match mode {
                "none" => None,
                "same" => Some(0.07),
                _ => Some(1.07),
            };
            let first = match host1 {
                Some(h) => dec.feed_bytes_at(&sample_frame(0, 0x200, &[2.0]), Some(h)),
                None => dec.feed_bytes(&sample_frame(0, 0x200, &[2.0])),
            };
            assert!(
                first.is_empty(),
                "mode={mode}: first reset frame is pending"
            );
            assert_eq!(dec.seq_drops, 0, "mode={mode}");
            let host2 = host1.map(|h| h + 0.001);
            let second = match host2 {
                Some(h) => dec.feed_bytes_at(&sample_frame(1, 0x300, &[2.0]), Some(h)),
                None => dec.feed_bytes(&sample_frame(1, 0x300, &[2.0])),
            };
            assert_eq!(second.len(), 2, "mode={mode}");
            assert_eq!(sample_ts(&second[..1]), 0x200, "mode={mode}");
            assert_eq!(sample_ts(&second[1..]), 0x300, "mode={mode}");
            assert_eq!(dec.seq_drops, 0, "mode={mode}");
            let third = dec.feed_bytes(&sample_frame(2, 0x400, &[2.0]));
            assert_eq!(sample_ts(&third), 0x400, "mode={mode}: reset persists");
        }

        // (b) Natural wrap to seq=0/raw=0x100, then seq=0/raw=0x200 restart:
        // duplicate zero sequence must not cause a transient epoch-1 first
        // frame followed by an epoch-0 second frame.
        for host1 in [None, Some(0.07)] {
            let mut dec = TargetSdkDecoder::new();
            dec.feed_bytes_at(&sample_frame(0xFFFF, 0xFFFF_0000, &[1.0]), Some(0.0));
            let wrapped = dec.feed_bytes_at(&sample_frame(0, 0x100, &[1.0]), Some(0.07));
            assert_eq!(sample_ts(&wrapped), (1u64 << 32) | 0x100);
            let out = match host1 {
                Some(h) => dec.feed_bytes_at(&sample_frame(0, 0x200, &[2.0]), Some(h)),
                None => dec.feed_bytes(&sample_frame(0, 0x200, &[2.0])),
            };
            assert!(out.is_empty());
            let next = dec.feed_bytes(&sample_frame(1, 0x300, &[3.0]));
            assert_eq!(next.len(), 2);
            assert_eq!(sample_ts(&next[..1]), 0x200);
            assert_eq!(sample_ts(&next[1..]), 0x300);
            let third = dec.feed_bytes(&sample_frame(2, 0x400, &[3.0]));
            assert_eq!(sample_ts(&third), 0x400);
            assert_eq!(dec.seq_drops, 0);
        }

        // Positive host time that matches the anchor proves forward progress:
        // the same low-to-low step stays on epoch 1 rather than rebooting.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes_at(&sample_frame(0xFF00, 0xFFFF_0000, &[1.0]), Some(0.0));
        dec.feed_bytes_at(&sample_frame(0xFF01, 0x100, &[1.0]), Some(0.07));
        let forward = dec.feed_bytes_at(&sample_frame(0xFF02, 0x200, &[2.0]), Some(0.0703));
        assert_eq!(sample_ts(&forward), (1u64 << 32) | 0x200);
        assert_eq!(dec.seq_drops, 0);

        // Trace-only mirror at epoch 1: there is no sequence field, so a
        // raw-forward step (0x100 -> 0x200) is ordinary epoch-1 progress even
        // after a one-second pause; a forward reboot at the same raw values is
        // mathematically indistinguishable on this wire format.
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes_at(&trace_frame(0xFFFF_0000, 1, 7, 0.0), Some(0.0));
        trace.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), Some(0.07));
        let forward = trace.feed_bytes_at(&trace_frame(0x200, 1, 7, 0.0), Some(0.0703));
        assert_eq!(trace_ts_ns(&forward), ((1u64 << 32) | 0x200) * 1000);

        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes_at(&trace_frame(0xFFFF_0000, 1, 7, 0.0), Some(0.0));
        trace.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), Some(0.07));
        let forward = trace.feed_bytes_at(&trace_frame(0x200, 1, 7, 0.0), Some(1.07));
        assert_eq!(trace_ts_ns(&forward), ((1u64 << 32) | 0x200) * 1000);
        let next = trace.feed_bytes_at(&trace_frame(0x300, 1, 7, 0.0), Some(1.071));
        assert_eq!(trace_ts_ns(&next), ((1u64 << 32) | 0x300) * 1000);
    }

    #[test]
    fn r1_sdk_budget_exhaustion_keeps_nested_valid_frame_until_poll_refill() {
        let mut dec = TargetSdkDecoder::new();
        let valid = trace_frame(12_345, 3, 7, 4.25);
        let mut wire = vec![MAGIC[0], MAGIC[1], PKT_SAMPLES, 0xFF];
        wire.extend_from_slice(&valid);
        wire.resize(1200, 0);
        // Reproduce a burst that has eight CRC bytes of budget left while the
        // enclosing fake sample header costs much more and the nested valid
        // trace costs twelve.
        dec.buf = wire;
        dec.crc_work_budget = 8;
        dec.last_crc_host_s = Some(0.0);
        let mut out = Vec::new();
        dec.process_sdk_buffer(Some(0.0), &mut out);
        assert!(out.is_empty());
        assert_eq!(dec.buf.first(), Some(&MAGIC[0]), "head must be retained");
        assert!(dec.work_limited > 0);
        // One idle refill restores tokens; the fake header fails CRC, scanning
        // proceeds byte-wise and finds the complete nested trace frame.
        let out = dec.poll_idle_at(Some(1.0));
        assert_eq!(out.len(), 1);
        assert_eq!(trace_ts_ns(&out), 12_345_000);
        assert_eq!(dec.packets_ok, 1);
    }
    #[test]
    fn h1_first_cycle_long_host_gap_restart_is_epoch0_and_anchor_predicts_wrap() {
        for host in [Some(1.01), Some(5000.0), Some(0.02), None] {
            let mut dec = TargetSdkDecoder::new();
            assert_eq!(
                sample_ts(
                    &dec.feed_bytes_at(&sample_frame(0xF000, 0xFFFF_0000, &[1.0]), Some(0.0))
                ),
                0xFFFF_0000
            );
            let reset = match host {
                Some(h) => dec.feed_bytes_at(&sample_frame(0, 0x100, &[2.0]), Some(h)),
                None => dec.feed_bytes(&sample_frame(0, 0x100, &[2.0])),
            };
            assert_eq!(sample_ts(&reset), 0x100, "host={host:?}");
            assert_eq!(dec.seq_drops, 0, "host={host:?}");
            let next_host = host.map(|h| h + 0.001);
            let next = match next_host {
                Some(h) => dec.feed_bytes_at(&sample_frame(1, 0x200, &[3.0]), Some(h)),
                None => dec.feed_bytes(&sample_frame(1, 0x200, &[3.0])),
            };
            assert_eq!(sample_ts(&next), 0x200, "host={host:?}");
            assert_eq!(dec.seq_drops, 0, "host={host:?}");
        }
        for host in [1.01, 5000.0] {
            let mut trace = TargetSdkDecoder::new();
            trace.feed_bytes_at(&trace_frame(0xFFFF_0000, 1, 7, 0.0), Some(0.0));
            let out = trace.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), Some(host));
            assert_eq!(trace_ts_ns(&out), 0x100 * 1000, "host={host}");
            let next = trace.feed_bytes_at(&trace_frame(0x200, 1, 7, 0.0), Some(host + 0.001));
            assert_eq!(trace_ts_ns(&next), 0x200 * 1000, "host={host}");
        }
        for host in [None, Some(0.0), Some(0.004), Some(0.02), Some(0.1)] {
            let mut trace = TargetSdkDecoder::new();
            match host {
                Some(h) => {
                    trace.feed_bytes_at(&trace_frame(0xFFFF_0000, 1, 7, 0.0), Some(0.0));
                    let out = trace.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), Some(h));
                    assert_eq!(trace_ts_ns(&out), ((1u64 << 32) | 0x100) * 1000);
                }
                None => {
                    trace.feed_bytes(&trace_frame(0xFFFF_0000, 1, 7, 0.0));
                    let out = trace.feed_bytes(&trace_frame(0x100, 1, 7, 0.0));
                    assert_eq!(trace_ts_ns(&out), ((1u64 << 32) | 0x100) * 1000);
                }
            }
        }
    }

    #[test]
    fn h2_post_wrap_origin_reboot_beyond_old_window_resets_persistently() {
        let cases = [
            (100_000u32, Some(0.17), 0.1701),
            (20_000_000u32, Some(20.07), 20.0701),
            (5_000u32, Some(10.0), 10.0001),
            (0x1100u32, Some(1.0), 1.0001),
        ];
        for (raw, host, cont) in cases {
            let mut dec = TargetSdkDecoder::new();
            dec.feed_bytes_at(&sample_frame(0x1000, 0xFFFF_0000, &[1.0]), Some(0.0));
            assert_eq!(
                sample_ts(&dec.feed_bytes_at(&sample_frame(0x1001, 0x100, &[1.0]), Some(0.07))),
                (1u64 << 32) | 0x100
            );
            let first = dec.feed_bytes_at(&sample_frame(0, raw, &[2.0]), host);
            assert!(
                first.is_empty(),
                "raw={raw}: first reset frame waits for confirmation"
            );
            let second = dec.feed_bytes_at(&sample_frame(1, raw + 0x100, &[2.0]), Some(cont));
            assert_eq!(second.len(), 2, "raw={raw}");
            assert_eq!(sample_ts(&second[..1]), raw as u64, "raw={raw}");
            assert_eq!(sample_ts(&second[1..]), (raw + 0x100) as u64, "raw={raw}");
            for (seq, delta) in [(2u16, 0x200u32), (3, 0x300)] {
                let out = dec.feed_bytes_at(
                    &sample_frame(seq, raw + delta, &[2.0]),
                    Some(cont + f64::from(seq) * 0.0001),
                );
                assert_eq!(sample_ts(&out), (raw + delta) as u64, "raw={raw}");
            }
            assert_eq!(dec.seq_drops, 0, "raw={raw}");
        }
        // Trace-only streams carry no sequence number: after a wrap every
        // raw-forward origin step (including large contradictory host pauses)
        // is deliberately kept on epoch 1. Forward reboots are undetectable
        // without a sequence or transport reconnect; raw-backward origin
        // restarts remain handled by the pending confirmation path.
        for (raw, host, cont) in cases {
            let mut trace = TargetSdkDecoder::new();
            trace.feed_bytes_at(&trace_frame(0xFFFF_0000, 1, 7, 0.0), Some(0.0));
            assert_eq!(
                trace_ts_ns(&trace.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), Some(0.07))),
                ((1u64 << 32) | 0x100) * 1000
            );
            let forward = trace.feed_bytes_at(&trace_frame(raw, 1, 7, 0.0), host);
            assert_eq!(
                trace_ts_ns(&forward),
                ((1u64 << 32) | raw as u64) * 1000,
                "trace forward step raw={raw} must stay epoch 1"
            );
            for (delta, h) in [
                (0x100u32, cont),
                (0x200, cont + 0.0001),
                (0x300, cont + 0.0002),
            ] {
                let out = trace.feed_bytes_at(&trace_frame(raw + delta, 1, 7, 0.0), Some(h));
                assert_eq!(
                    trace_ts_ns(&out),
                    ((1u64 << 32) | (raw + delta) as u64) * 1000,
                    "raw={raw}"
                );
            }
        }
    }

    #[test]
    fn m3_stale_sequence_wrap_candidate_is_read_only_and_never_mints_epoch2() {
        let mut dec = TargetSdkDecoder::new();
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0xFFFF, 0xFFFF_0000, &[1.0]), Some(0.0))),
            0xFFFF_0000
        );
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0, 0x100, &[1.0]), Some(0.07))),
            (1u64 << 32) | 0x100
        );
        let high_host = 0.07 + 4294.962944;
        let hi = dec.feed_bytes_at(&sample_frame(0x100, 0xFFFFF000, &[1.0]), Some(high_host));
        assert_eq!(sample_ts(&hi), (1u64 << 32) | 0xFFFFF000);
        let stale_host = high_host + 0.012;
        let late = dec.feed_bytes_at(&sample_frame(0x50, 0x100, &[0.5]), Some(stale_host));
        assert_eq!(late.len(), 1);
        let late_ts = sample_ts(&late);
        assert_eq!(late_ts, (1u64 << 32) | 0x100);
        assert!(late_ts < (2u64 << 32));
        assert_eq!(dec.wrap_epoch, 1);
        let real = dec.feed_bytes_at(
            &sample_frame(0x101, 0xFFFFF010, &[2.0]),
            Some(stale_host + 0.001),
        );
        assert_eq!(sample_ts(&real), (1u64 << 32) | 0xFFFFF010);
        assert_eq!(dec.wrap_epoch, 1);
    }

    #[test]
    fn h5_late_seq_zero_near_origin_never_resets_or_recharges_drops() {
        let mut dec = TargetSdkDecoder::new();
        let feed = |dec: &mut TargetSdkDecoder, seq, raw, h| {
            dec.feed_bytes_at(&sample_frame(seq, raw, &[1.0]), Some(h))
                .into_iter()
                .map(|p| match p {
                    TargetSdkPacket::Samples { timestamp_us, .. } => timestamp_us,
                    _ => 0,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(feed(&mut dec, 0xFFFF, 0xFFFF_0000, 0.0), vec![0xFFFF_0000]);
        assert_eq!(feed(&mut dec, 0, 0x100, 0.07), vec![(1u64 << 32) | 0x100]);
        assert_eq!(feed(&mut dec, 1, 0x120, 0.0701), vec![(1u64 << 32) | 0x120]);
        assert_eq!(
            feed(&mut dec, 0x101, 0x200, 0.0702),
            vec![(1u64 << 32) | 0x200]
        );
        assert_eq!(dec.seq_drops, 255);
        let late = feed(&mut dec, 0, 0x100, 0.0705);
        assert!(late.is_empty() || late == vec![(1u64 << 32) | 0x100]);
        assert_eq!(dec.wrap_epoch, 1);
        let real = feed(&mut dec, 0x102, 0x400, 0.071);
        assert_eq!(real, vec![(1u64 << 32) | 0x100, (1u64 << 32) | 0x400]);
        assert_eq!(dec.wrap_epoch, 1);
        assert_eq!(dec.seq_drops, 255, "drops must not be charged twice");
        assert_eq!(
            feed(&mut dec, 0x103, 0x500, 0.072),
            vec![(1u64 << 32) | 0x500]
        );
        assert_eq!(dec.wrap_epoch, 1);
        assert_eq!(dec.seq_drops, 255);
    }

    #[test]
    fn m2_continuous_sequence_and_natural_wrap_matrix() {
        for (first_raw, host) in [
            (0xC000_0000u32, Some(0.004)),
            (0xD000_0000, Some(0.1)),
            (0xFFFF_0000, None),
            (0xFFFF_0000, Some(0.0)),
            (0xFFFF_0000, Some(0.004)),
            (0xFFFF_0000, Some(0.1)),
        ] {
            let mut dec = TargetSdkDecoder::new();
            let a = dec.feed_bytes_at(&sample_frame(0x100, first_raw, &[1.0]), Some(0.0));
            assert_eq!(sample_ts(&a), first_raw as u64);
            let b = match host {
                Some(h) => dec.feed_bytes_at(&sample_frame(0x101, 0x100, &[2.0]), Some(h)),
                None => dec.feed_bytes(&sample_frame(0x101, 0x100, &[2.0])),
            };
            assert_eq!(
                sample_ts(&b),
                (1u64 << 32) | 0x100,
                "first={first_raw:#x} host={host:?}"
            );
            assert_eq!(dec.seq_drops, 0);
            let c = dec.feed_bytes(&sample_frame(0x102, 0x200, &[3.0]));
            assert_eq!(sample_ts(&c), (1u64 << 32) | 0x200);
        }
        for (prev_seq, drops) in [(0xFFFFu16, 0u64), (0xFFFE, 1), (0xFFFD, 2), (0xFFFC, 3)] {
            for host in [None, Some(0.0), Some(0.07), Some(1.0)] {
                let mut dec = TargetSdkDecoder::new();
                match host {
                    Some(h) => {
                        dec.feed_bytes_at(&sample_frame(prev_seq, 0xFFFF_0000, &[1.0]), Some(0.0));
                        let out = dec.feed_bytes_at(&sample_frame(0, 0x1000, &[2.0]), Some(h));
                        assert_eq!(sample_ts(&out), (1u64 << 32) | 0x1000);
                    }
                    None => {
                        dec.feed_bytes(&sample_frame(prev_seq, 0xFFFF_0000, &[1.0]));
                        let out = dec.feed_bytes(&sample_frame(0, 0x1000, &[2.0]));
                        assert_eq!(sample_ts(&out), (1u64 << 32) | 0x1000);
                    }
                }
                assert_eq!(dec.seq_drops, drops, "prev={prev_seq:#x} host={host:?}");
            }
        }
    }

    #[test]
    fn m1_sdk_noise_flood_beyond_cap_recovers_tail_frames_on_poll() {
        for noise_len in [20_000usize, 70_000, 130_000, 140_000, 200_000, 500_000] {
            for sample_tail in [false, true] {
                let mut wire = Vec::with_capacity(noise_len + 32);
                while wire.len() < noise_len {
                    wire.extend_from_slice(&[MAGIC[0], MAGIC[1], PKT_SAMPLES, 0xFF]);
                }
                wire.truncate(noise_len);
                let valid = if sample_tail {
                    sample_frame(42, 1234, &[1.5, -0.25])
                } else {
                    trace_frame(12_345, 3, 7, 4.25)
                };
                wire.extend_from_slice(&valid);
                let mut dec = TargetSdkDecoder::new();
                let mut out = dec.feed_bytes_at(&wire, Some(0.0));
                let mut t = 0.0;
                for _ in 0..30 {
                    if !out.is_empty() {
                        break;
                    }
                    t += 0.02;
                    out = dec.poll_idle_at(Some(t));
                }
                assert!(
                    !out.is_empty(),
                    "noise={noise_len} sample_tail={sample_tail} buf={} work_limited={}",
                    dec.buf.len(),
                    dec.work_limited
                );
                assert!(dec.buf.len() <= MAX_SDK_STREAM_BUF_BYTES);
                if sample_tail {
                    match &out[0] {
                        TargetSdkPacket::Samples {
                            seq,
                            timestamp_us,
                            values,
                        } => {
                            assert_eq!((*seq, *timestamp_us), (42, 1234));
                            assert_eq!(values, &[1.5, -0.25]);
                        }
                        other => panic!("expected recovered sample, got {other:?}"),
                    }
                } else {
                    assert_eq!(trace_ts_ns(&out), 12_345_000);
                }
            }
        }
    }

    fn sample_timestamps(packets: &[TargetSdkPacket]) -> Vec<u64> {
        packets
            .iter()
            .filter_map(|p| match p {
                TargetSdkPacket::Samples { timestamp_us, .. } => Some(*timestamp_us),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn r3_h3_duplicate_seq0_at_current_low_frontier_stays_epoch_one() {
        let mut dec = TargetSdkDecoder::new();
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0xFFFF, 0xFFFF_0000, &[1.0]), Some(0.0))),
            0xFFFF_0000
        );
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0, 0x100, &[2.0]), Some(0.07))),
            (1u64 << 32) | 0x100
        );
        // Repeating seq 0 / raw 0x100 is a current-epoch duplicate, not a
        // transient epoch-0 reboot that jumps back on the next packet.
        let duplicate = dec.feed_bytes_at(&sample_frame(0, 0x100, &[2.0]), Some(0.0701));
        assert!(!duplicate.is_empty());
        assert_eq!(sample_timestamps(&duplicate), vec![(1u64 << 32) | 0x100]);
        assert_eq!(dec.wrap_epoch, 1);
        assert_eq!(dec.seq_drops, 0);
        let next = dec.feed_bytes_at(&sample_frame(1, 0x120, &[3.0]), Some(0.0702));
        assert_eq!(sample_ts(&next), (1u64 << 32) | 0x120);
        assert_eq!(dec.wrap_epoch, 1);
        let third = dec.feed_bytes_at(&sample_frame(2, 0x140, &[4.0]), Some(0.0703));
        assert_eq!(sample_ts(&third), (1u64 << 32) | 0x140);
        assert_eq!(dec.wrap_epoch, 1);
    }

    #[test]
    fn r3_h1_trace_only_post_wrap_forward_matrix_stays_epoch_one() {
        // Initial natural-wrap acceptance keeps the reasonable 0..=1 s host
        // window (including exactly 1.0 s) while a 5000 s pause is a restart.
        for host in [None, Some(0.0), Some(0.07), Some(1.0)] {
            let mut trace = TargetSdkDecoder::new();
            if let Some(h) = host {
                trace.feed_bytes_at(&trace_frame(0xFFFF_0000, 1, 7, 0.0), Some(0.0));
                let out = trace.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), Some(h));
                assert_eq!(
                    trace_ts_ns(&out),
                    ((1u64 << 32) | 0x100) * 1000,
                    "initial trace wrap host={host:?}"
                );
            } else {
                trace.feed_bytes(&trace_frame(0xFFFF_0000, 1, 7, 0.0));
                let out = trace.feed_bytes(&trace_frame(0x100, 1, 7, 0.0));
                assert_eq!(
                    trace_ts_ns(&out),
                    ((1u64 << 32) | 0x100) * 1000,
                    "offline trace wrap"
                );
            }
        }
        let mut restarted = TargetSdkDecoder::new();
        restarted.feed_bytes_at(&trace_frame(0xFFFF_0000, 1, 7, 0.0), Some(0.0));
        let out = restarted.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), Some(5000.0));
        assert_eq!(trace_ts_ns(&out), 0x100 * 1000, "5000 s pause is a restart");
        for (wrap_host, next_host) in [
            (Some(0.020), Some(0.020)),
            (Some(0.020), Some(0.0201)),
            (Some(0.020), Some(0.021)),
            (Some(0.020), Some(0.030)),
            (Some(0.070), Some(0.0701)),
            (Some(0.070), Some(1.070)),
            (Some(0.070), Some(10.070)),
            (None, None),
        ] {
            let mut trace = TargetSdkDecoder::new();
            trace.feed_bytes_at(&trace_frame(0xFFFF_0000, 1, 7, 0.0), Some(0.0));
            let wrapped = trace.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), wrap_host);
            assert_eq!(
                trace_ts_ns(&wrapped),
                ((1u64 << 32) | 0x100) * 1000,
                "initial wrap host={wrap_host:?}"
            );
            let next = trace.feed_bytes_at(&trace_frame(0x200, 1, 7, 0.0), next_host);
            assert_eq!(
                trace_ts_ns(&next),
                ((1u64 << 32) | 0x200) * 1000,
                "post-wrap forward frame wrap_host={wrap_host:?} next_host={next_host:?}"
            );
            let follow = trace.feed_bytes_at(&trace_frame(0x300, 1, 7, 0.0), next_host);
            assert_eq!(
                trace_ts_ns(&follow),
                ((1u64 << 32) | 0x300) * 1000,
                "epoch 1 must persist wrap_host={wrap_host:?} next_host={next_host:?}"
            );
        }

        // Larger low-origin forward jumps in the same host batch are also
        // current-epoch progress, never deferred into a fake restart.
        let mut trace = TargetSdkDecoder::new();
        trace.feed_bytes_at(&trace_frame(0xFFFF_0000, 1, 7, 0.0), Some(0.020));
        assert_eq!(
            trace_ts_ns(&trace.feed_bytes_at(&trace_frame(0x100, 1, 7, 0.0), Some(0.020))),
            ((1u64 << 32) | 0x100) * 1000
        );
        for raw in [0x200u32, 0x1000, 0x0010_0000] {
            let out = trace.feed_bytes_at(&trace_frame(raw, 1, 7, 0.0), Some(0.020));
            assert_eq!(
                trace_ts_ns(&out),
                ((1u64 << 32) | raw as u64) * 1000,
                "same-batch origin forward raw={raw:#x}"
            );
        }
    }

    #[test]
    fn r3_h3_restart_low_confirms_when_seq1_passes_predrop_raw_and_persists() {
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes_at(&sample_frame(0xFFFF, 0xFFFF_0000, &[1.0]), Some(0.0));
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0, 0x100, &[1.0]), Some(0.07))),
            (1u64 << 32) | 0x100
        );
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(1, 0x120, &[1.0]), Some(0.0701))),
            (1u64 << 32) | 0x120
        );
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(2, 0x140, &[1.0]), Some(0.0702))),
            (1u64 << 32) | 0x140
        );
        let reset = dec.feed_bytes_at(&sample_frame(0, 0x100, &[2.0]), Some(0.0703));
        assert!(reset.is_empty(), "first reboot frame waits pending");
        // Next frame seq=1 is monotonic from pending raw 0x100 and has already
        // passed the pre-drop raw 0x140; it must still confirm and persist the
        // epoch-0 reset (no stale epoch-1 frame mixed with new epoch-0 frames).
        let confirmed = dec.feed_bytes_at(&sample_frame(1, 0x150, &[3.0]), Some(0.0704));
        assert_eq!(
            sample_timestamps(&confirmed),
            vec![0x100, 0x150],
            "pending and confirming frame must both be epoch 0"
        );
        for (seq, raw, host) in [(2u16, 0x180u32, 0.0705), (3, 0x1a0, 0.0706)] {
            let out = dec.feed_bytes_at(&sample_frame(seq, raw, &[4.0]), Some(host));
            assert_eq!(sample_timestamps(&out), vec![raw as u64]);
        }
        assert_eq!(dec.wrap_epoch, 0);
        assert_eq!(dec.seq_drops, 0);
    }

    #[test]
    fn r3_h5_old_stream_seq_after_pending_late_seq0_does_not_confirm_reset() {
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes_at(&sample_frame(0xFFFF, 0xFFFF_0000, &[1.0]), Some(0.0));
        dec.feed_bytes_at(&sample_frame(0, 0x100, &[1.0]), Some(0.07));
        dec.feed_bytes_at(&sample_frame(1, 0x120, &[1.0]), Some(0.0701));
        dec.feed_bytes_at(&sample_frame(2, 0x140, &[1.0]), Some(0.0702));
        let late = dec.feed_bytes_at(&sample_frame(0, 0x100, &[0.5]), Some(0.0703));
        assert!(late.is_empty());
        // Old stream resumes with a far sequence (0 -> 0x102), not seq 1: it
        // must not confirm a reboot. Pending is read-only epoch 1 and current
        // stays epoch 1 without resetting.
        let old = dec.feed_bytes_at(&sample_frame(0x102, 0x400, &[2.0]), Some(0.0704));
        assert_eq!(
            sample_timestamps(&old),
            vec![(1u64 << 32) | 0x100, (1u64 << 32) | 0x400]
        );
        assert_eq!(dec.wrap_epoch, 1);
        let next = dec.feed_bytes_at(&sample_frame(0x103, 0x500, &[3.0]), Some(0.0705));
        assert_eq!(sample_timestamps(&next), vec![(1u64 << 32) | 0x500]);
        assert_eq!(dec.wrap_epoch, 1);
    }

    #[test]
    fn r3_m1_sdk_pending_forward_release_does_not_bypass_restart_reset() {
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes_at(&sample_frame(0xFFFF, 0xFFFF_0000, &[1.0]), Some(0.0));
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0, 0x100, &[1.0]), Some(0.07))),
            (1u64 << 32) | 0x100
        );
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(1, 0x120, &[1.0]), Some(0.0701))),
            (1u64 << 32) | 0x120
        );
        assert!(
            dec.feed_bytes_at(&sample_frame(2, 0x2000_0000, &[1.0]), Some(0.0702))
                .is_empty()
        );
        let reboot = dec.feed_bytes_at(&sample_frame(0, 0x100, &[2.0]), Some(0.0703));
        // Pending high frame is released read-only on the previous epoch; the
        // current reboot frame becomes a pending restart candidate instead of
        // being emitted as epoch 1 (and bypassing reset classification).
        assert_eq!(sample_timestamps(&reboot), vec![0x2000_0000]);
        let confirmed = dec.feed_bytes_at(&sample_frame(1, 0x150, &[3.0]), Some(0.0704));
        assert_eq!(sample_timestamps(&confirmed), vec![0x100, 0x150]);
        let next = dec.feed_bytes_at(&sample_frame(2, 0x180, &[4.0]), Some(0.0705));
        assert_eq!(sample_timestamps(&next), vec![0x180]);
        assert_eq!(dec.wrap_epoch, 0);
        assert_eq!(dec.seq_drops, 0);
    }

    #[test]
    fn r3_m4_near_rollover_natural_wrap_respects_host_contradiction() {
        for host in [None, Some(0.0), Some(0.07), Some(1.0)] {
            let mut dec = TargetSdkDecoder::new();
            let first = match host {
                Some(_) => dec.feed_bytes_at(&sample_frame(0xFFFD, 0xFFFF_0000, &[1.0]), Some(0.0)),
                None => dec.feed_bytes(&sample_frame(0xFFFD, 0xFFFF_0000, &[1.0])),
            };
            assert_eq!(sample_ts(&first), 0xFFFF_0000);
            let wrapped = match host {
                Some(h) => dec.feed_bytes_at(&sample_frame(0, 0x1000, &[2.0]), Some(h)),
                None => dec.feed_bytes(&sample_frame(0, 0x1000, &[2.0])),
            };
            assert_eq!(
                sample_ts(&wrapped),
                (1u64 << 32) | 0x1000,
                "near-rollover natural wrap host={host:?}"
            );
            assert_eq!(dec.seq_drops, 2, "host={host:?}");
            let next_host = host.map(|h| h + 0.001);
            let next = match next_host {
                Some(h) => dec.feed_bytes_at(&sample_frame(1, 0x1010, &[3.0]), Some(h)),
                None => dec.feed_bytes(&sample_frame(1, 0x1010, &[3.0])),
            };
            assert_eq!(sample_ts(&next), (1u64 << 32) | 0x1010, "host={host:?}");
        }
        // A multi-second pause grossly contradicts the ~66 ms wrap span even
        // though the sequence rolls over naturally near 0xFFFF: restart epoch 0.
        for host in [2.0, 5000.0] {
            let mut dec = TargetSdkDecoder::new();
            assert_eq!(
                sample_ts(
                    &dec.feed_bytes_at(&sample_frame(0xFFFD, 0xFFFF_0000, &[1.0]), Some(0.0))
                ),
                0xFFFF_0000
            );
            let restarted = dec.feed_bytes_at(&sample_frame(0, 0x1000, &[2.0]), Some(host));
            assert_eq!(
                sample_ts(&restarted),
                0x1000,
                "host contradiction must not force epoch 1: host={host}"
            );
            assert_eq!(dec.seq_drops, 0, "host={host}");
            let next = dec.feed_bytes_at(&sample_frame(1, 0x1010, &[3.0]), Some(host + 0.001));
            assert_eq!(sample_ts(&next), 0x1010, "restart persists host={host}");
        }
    }

    #[test]
    fn r3_m3_sequence_rollover_gap_boundaries_are_consistent() {
        // Continuous rollover and gaps 0, 1, 2, 3, 16 are natural when the
        // previous sequence is near the top of u16; 17 and 32 are not.
        for (previous, current, gap) in [
            (0xFFFFu16, 0u16, 0u16),
            (0xFFFE, 0, 1),
            (0xFFFD, 0, 2),
            (0xFFFC, 0, 3),
            (0xFFEF, 0, 16),
            (0xFFFF, 0x10, 16),
        ] {
            let rel = classify_sequence(Some(previous), current);
            assert_eq!(
                current.wrapping_sub(previous.wrapping_add(1)),
                gap,
                "{previous:#x}->{current:#x}"
            );
            assert!(
                rel.natural_rollover && rel.forward_natural && !rel.strong_reset && !rel.stale,
                "gap {gap}: {previous:#x}->{current:#x} must be natural rollover"
            );
        }
        for (previous, current, gap) in [
            (0xFFFEu16, 0x10u16, 17u16),
            (0xFFFF, 0x11, 17),
            (0xFFF0, 0x11, 32),
            (0xFFEF, 0x10, 32),
        ] {
            let rel = classify_sequence(Some(previous), current);
            assert_eq!(
                current.wrapping_sub(previous.wrapping_add(1)),
                gap,
                "{previous:#x}->{current:#x}"
            );
            assert!(
                !rel.natural_rollover && !rel.forward_natural && rel.strong_reset && !rel.stale,
                "gap {gap}: {previous:#x}->{current:#x} must be a reset, not rollover"
            );
        }
    }

    fn poll_sdk_until(
        dec: &mut TargetSdkDecoder,
        target_packets: u64,
        max_polls: usize,
    ) -> Vec<TargetSdkPacket> {
        let mut all = Vec::new();
        let mut t = 0.0;
        for _ in 0..max_polls {
            if dec.packets_ok >= target_packets {
                break;
            }
            t += 0.02;
            all.extend(dec.poll_idle_at(Some(t)));
        }
        all
    }

    fn max_sdk_sample_frame(seq: u16, ts_us: u32, base: f32) -> Vec<u8> {
        let values: Vec<f32> = (0..255).map(|i| base + i as f32).collect();
        sample_frame(seq, ts_us, &values)
    }

    #[test]
    fn r3_m2_sdk_max_frame_plus_trailing_garbage_recovers_in_tail_window() {
        let valid = max_sdk_sample_frame(77, 999, 1.5);
        assert_eq!(valid.len(), 1032);
        let mut wire = Vec::new();
        while wire.len() < 140_000 {
            wire.extend_from_slice(&[MAGIC[0], MAGIC[1], PKT_SAMPLES, 0xFF]);
        }
        wire.truncate(140_000);
        wire.extend_from_slice(&valid);
        wire.push(0x7E);
        let mut dec = TargetSdkDecoder::new();
        let mut out = dec.feed_bytes_at(&wire, Some(0.0));
        if out.is_empty() {
            out = poll_sdk_until(&mut dec, 1, 160);
        }
        assert_eq!(out.len(), 1, "max frame + 1 trailing garbage byte");
        match &out[0] {
            TargetSdkPacket::Samples {
                seq,
                timestamp_us,
                values,
            } => {
                assert_eq!((*seq, *timestamp_us), (77, 999));
                assert_eq!(values.len(), 255);
                assert_eq!(values[254], 1.5 + 254.0);
            }
            other => panic!("expected recovered max sample frame, got {other:?}"),
        }
        assert!(
            dec.bytes_compacted > 0 && dec.buffer_compactions > 0,
            "SDK compaction must be explicitly counted"
        );
    }

    #[test]
    fn r3_m2_sdk_two_true_tail_frames_recover_from_tail_window() {
        let frame_a = max_sdk_sample_frame(10, 1000, 0.5);
        let frame_b = max_sdk_sample_frame(11, 2000, 50.5);
        let mut wire = Vec::new();
        while wire.len() < 140_000 {
            wire.extend_from_slice(&[MAGIC[0], MAGIC[1], PKT_SAMPLES, 0xFF]);
        }
        wire.truncate(140_000);
        wire.extend_from_slice(&frame_a);
        wire.extend_from_slice(&frame_b);
        let mut dec = TargetSdkDecoder::new();
        let mut out = dec.feed_bytes_at(&wire, Some(0.0));
        if dec.packets_ok < 2 {
            out.extend(poll_sdk_until(&mut dec, 2, 240));
        }
        let seqs: Vec<u16> = out
            .iter()
            .filter_map(|p| match p {
                TargetSdkPacket::Samples { seq, .. } => Some(*seq),
                _ => None,
            })
            .collect();
        assert_eq!(seqs, vec![10, 11], "two max tail frames must both recover");
        assert_eq!(dec.packets_ok, 2);
    }

    #[test]
    fn r3_m2_sdk_middle_frame_dropped_by_compaction_is_counted() {
        let middle = max_sdk_sample_frame(21, 2100, 0.25);
        let tail = max_sdk_sample_frame(22, 2200, 90.25);
        let mut wire = Vec::new();
        let push_noise = |wire: &mut Vec<u8>, len: usize| {
            while wire.len() < len {
                wire.extend_from_slice(&[MAGIC[0], MAGIC[1], PKT_SAMPLES, 0xFF]);
            }
            wire.truncate(len);
        };
        push_noise(&mut wire, 90_000);
        wire.extend_from_slice(&middle);
        push_noise(&mut wire, 260_000);
        wire.extend_from_slice(&tail);
        let mut dec = TargetSdkDecoder::new();
        let mut out = dec.feed_bytes_at(&wire, Some(0.0));
        if dec.packets_ok == 0 {
            out.extend(poll_sdk_until(&mut dec, 1, 240));
        }
        assert!(
            dec.bytes_compacted >= middle.len() as u64,
            "middle frame bytes must be explicitly counted: compacted={} frame={}",
            dec.bytes_compacted,
            middle.len()
        );
        let seqs: Vec<u16> = out
            .iter()
            .filter_map(|p| match p {
                TargetSdkPacket::Samples { seq, .. } => Some(*seq),
                _ => None,
            })
            .collect();
        assert_eq!(seqs, vec![22], "only the retained tail frame recovers");
    }

    #[test]
    fn r4_h1_old_stream_continuation_after_pending_late_frame_stays_epoch_one() {
        const E: u64 = 1u64 << 32;
        // old last_seq = 1: seq 0,1 at raw 0x100,0x120; late seq 0 pending,
        // then the old stream normally continues with seq 2 at raw 0x140.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes_at(&sample_frame(0xFFFF, 0xFFFF_0000, &[1.0]), Some(0.0));
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0, 0x100, &[1.0]), Some(0.07))),
            E | 0x100
        );
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(1, 0x120, &[1.0]), Some(0.0701))),
            E | 0x120
        );
        assert!(
            dec.feed_bytes_at(&sample_frame(0, 0x100, &[0.5]), Some(0.0702))
                .is_empty()
        );
        let out = dec.feed_bytes_at(&sample_frame(2, 0x140, &[2.0]), Some(0.0703));
        assert_eq!(sample_timestamps(&out), vec![E | 0x100, E | 0x140]);
        assert_eq!(dec.wrap_epoch, 1);
        assert_eq!(dec.seq_drops, 0);
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(3, 0x160, &[3.0]), Some(0.0704))),
            E | 0x160
        );
        assert_eq!(dec.wrap_epoch, 1);

        // old last_seq = 2: seq 3 at raw 0x160 is still the old stream, even
        // though it is also a small forward step from the pending late seq 0.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes_at(&sample_frame(0xFFFF, 0xFFFF_0000, &[1.0]), Some(0.0));
        dec.feed_bytes_at(&sample_frame(0, 0x100, &[1.0]), Some(0.07));
        dec.feed_bytes_at(&sample_frame(1, 0x120, &[1.0]), Some(0.0701));
        dec.feed_bytes_at(&sample_frame(2, 0x140, &[1.0]), Some(0.0702));
        assert!(
            dec.feed_bytes_at(&sample_frame(0, 0x100, &[0.5]), Some(0.0703))
                .is_empty()
        );
        let out = dec.feed_bytes_at(&sample_frame(3, 0x160, &[2.0]), Some(0.0704));
        assert_eq!(sample_timestamps(&out), vec![E | 0x100, E | 0x160]);
        assert_eq!(dec.wrap_epoch, 1);
        assert_eq!(dec.seq_drops, 0);
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(4, 0x180, &[3.0]), Some(0.0705))),
            E | 0x180
        );

        // old last_seq = 6: pending late seq 2 at raw 0x120, then the old
        // stream continues with seq 7 at raw 0x1C0 (> old frontier 0x1A0).
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes_at(&sample_frame(0xFFFF, 0xFFFF_0000, &[1.0]), Some(0.0));
        dec.feed_bytes_at(&sample_frame(0, 0xE0, &[1.0]), Some(0.07));
        for seq in 1..=6u16 {
            let raw = 0xE0 + u32::from(seq) * 0x20;
            dec.feed_bytes_at(
                &sample_frame(seq, raw, &[1.0]),
                Some(0.07 + f64::from(seq) * 0.0001),
            );
        }
        assert!(
            dec.feed_bytes_at(&sample_frame(2, 0x120, &[0.5]), Some(0.0708))
                .is_empty()
        );
        let out = dec.feed_bytes_at(&sample_frame(7, 0x1C0, &[2.0]), Some(0.0709));
        assert_eq!(sample_timestamps(&out), vec![E | 0x120, E | 0x1C0]);
        assert_eq!(dec.wrap_epoch, 1);
        assert_eq!(dec.seq_drops, 0);
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(8, 0x1E0, &[3.0]), Some(0.0710))),
            E | 0x1E0
        );
        assert_eq!(dec.wrap_epoch, 1);
    }

    #[test]
    fn r4_h1_true_restart_regressing_from_old_watermark_confirms_with_delta_bounds() {
        const E: u64 = 1u64 << 32;
        // Real reboot with new seq 0.. after a pending late seq 0, for old
        // watermarks 1, 2 and 6. The confirming seq regresses relative to the
        // old watermark, so it is a genuine restart rather than old-stream flow.
        for old_last in [1u16, 2, 6] {
            let mut dec = TargetSdkDecoder::new();
            dec.feed_bytes_at(&sample_frame(0xFFFF, 0xFFFF_0000, &[1.0]), Some(0.0));
            dec.feed_bytes_at(&sample_frame(0, 0x100, &[1.0]), Some(0.07));
            for seq in 1..=old_last {
                let raw = 0x100 + u32::from(seq) * 0x20;
                dec.feed_bytes_at(
                    &sample_frame(seq, raw, &[1.0]),
                    Some(0.07 + f64::from(seq) * 0.0001),
                );
            }
            let old_frontier = 0x100 + u32::from(old_last) * 0x20;
            assert!(
                dec.feed_bytes_at(
                    &sample_frame(0, 0x100, &[0.5]),
                    Some(0.071 + f64::from(old_last) * 0.0001)
                )
                .is_empty(),
                "old_last={old_last}: late seq 0 must be pending"
            );
            let confirm_host = 0.072 + f64::from(old_last) * 0.0001;
            let confirm = dec.feed_bytes_at(
                &sample_frame(1, old_frontier + 0x10, &[2.0]),
                Some(confirm_host),
            );
            assert_eq!(
                sample_timestamps(&confirm),
                vec![0x100, u64::from(old_frontier + 0x10)],
                "old_last={old_last}: new seq 1 after reboot confirms epoch 0"
            );
            assert_eq!(dec.wrap_epoch, 0, "old_last={old_last}");
            assert_eq!(dec.seq_drops, 0, "old_last={old_last}");
            let next = dec.feed_bytes_at(
                &sample_frame(2, old_frontier + 0x40, &[3.0]),
                Some(confirm_host + 0.0001),
            );
            assert_eq!(
                sample_timestamps(&next),
                vec![u64::from(old_frontier + 0x40)],
                "old_last={old_last}: reset persists"
            );
        }

        // Pending late seq 0 on a wrapped timeline whose old watermark is
        // 0x20. A genuine reboot's next seq at delta 1..=16 from the pending
        // frame still confirms epoch 0, but the confirming frame must truly
        // advance past the old frontier. (An earlier version of this matrix
        // fed historical old frames at seq delta / raw 0x100 + delta*0x10,
        // which are exact duplicates of already-delivered frames below
        // 0x300; treating those as reboot confirmation was a test design
        // error that contradicts the duplicate/frontier rule.) Delta 17 is
        // outside the ordinary boot-loss budget and must not reset.
        for (delta, expect_reset) in [
            (1u16, true),
            (2, true),
            (14, true),
            (15, true),
            (16, true),
            (17, false),
        ] {
            let mut dec = TargetSdkDecoder::new();
            dec.feed_bytes_at(&sample_frame(0xFFFF, 0xFFFF_0000, &[1.0]), Some(0.0));
            dec.feed_bytes_at(&sample_frame(0, 0x100, &[1.0]), Some(0.07));
            for seq in 1..=0x20u16 {
                let raw = 0x100 + u32::from(seq) * 0x10;
                dec.feed_bytes_at(
                    &sample_frame(seq, raw, &[1.0]),
                    Some(0.07 + f64::from(seq) * 0.00005),
                );
            }
            let frontier_host = 0.07 + 0x20 as f64 * 0.00005;
            // Late seq 0 pending frame at raw 0x100.
            assert!(
                dec.feed_bytes_at(&sample_frame(0, 0x100, &[0.5]), Some(frontier_host))
                    .is_empty(),
                "delta={delta}: late seq 0 pending"
            );
            let current_raw = 0x300 + u32::from(delta) * 0x10;
            let out = dec.feed_bytes_at(
                &sample_frame(delta, current_raw, &[2.0]),
                Some(frontier_host + 0.00001),
            );
            if expect_reset {
                assert_eq!(
                    sample_timestamps(&out),
                    vec![0x100, u64::from(current_raw)],
                    "delta={delta}: pending seq 0 plus delta within 1..=16 confirms epoch 0 after crossing the old frontier"
                );
                assert_eq!(dec.wrap_epoch, 0, "delta={delta}");
                let next = dec.feed_bytes_at(
                    &sample_frame(delta + 1, current_raw + 0x10, &[3.0]),
                    Some(frontier_host + 0.00002),
                );
                assert_eq!(
                    sample_timestamps(&next),
                    vec![u64::from(current_raw + 0x10)],
                    "delta={delta}: reset persists"
                );
            } else {
                assert_eq!(dec.wrap_epoch, 1, "delta={delta}: delta 17 must not reset");
                assert!(
                    sample_timestamps(&out).iter().all(|ts| *ts >= E),
                    "delta={delta}: no epoch-0 flash, got {:?}",
                    sample_timestamps(&out)
                );
            }
        }
    }

    #[test]
    fn r4_h2_wrapped_weak_nonzero_origin_reboot_confirms_epoch_zero_and_persists() {
        // Epoch-1 low frontier seq 0x103 / raw 0x0300_0000, then a reboot loses
        // its first five packets: first surviving seq 5 at raw 0x0400_0000 is
        // forward in the post-wrap low half but only weakly regresses from the
        // old watermark (rewind 0xFE < 0x800 -> classify as stale, not strong).
        let build_old = |old_last: u16| {
            let mut dec = TargetSdkDecoder::new();
            dec.feed_bytes_at(&sample_frame(old_last - 1, 0xFFFF_0000, &[1.0]), Some(0.0));
            let wrapped =
                dec.feed_bytes_at(&sample_frame(old_last, 0x0300_0000, &[1.0]), Some(0.1));
            assert_eq!(
                sample_ts(&wrapped),
                (1u64 << 32) | 0x0300_0000,
                "old_last={old_last:#x}: natural high->low wrap must keep epoch 1"
            );
            assert_eq!(dec.wrap_epoch, 1);
            assert_eq!(dec.seq_drops, 0);
            dec
        };

        let mut dec = build_old(0x103);
        let first = dec.feed_bytes_at(&sample_frame(5, 0x0400_0000, &[2.0]), Some(0.2));
        assert!(
            first.is_empty(),
            "weak nonzero reboot candidate must be pending"
        );
        assert_eq!(dec.wrap_epoch, 1, "no reset before confirmation");
        let confirmed = dec.feed_bytes_at(&sample_frame(6, 0x0400_0100, &[3.0]), Some(0.201));
        assert_eq!(
            sample_timestamps(&confirmed),
            vec![0x0400_0000, 0x0400_0100],
            "pending reboot frame and confirming frame are both epoch 0"
        );
        assert_eq!(dec.wrap_epoch, 0);
        assert_eq!(dec.seq_drops, 0);
        // Continue through the old watermark boundary (up to seq 0x104):
        // 255 frames must stay epoch 0 with no phantom epoch-1 jump or drops.
        for seq in 7..=0x104u32 {
            let raw = 0x0400_0100 + (seq - 6) * 0x100;
            let out = dec.feed_bytes_at(
                &sample_frame(seq as u16, raw, &[4.0]),
                Some(0.2 + f64::from(seq) * 0.0001),
            );
            assert_eq!(
                sample_timestamps(&out),
                vec![u64::from(raw)],
                "seq={seq:#x} must stay on the confirmed epoch 0 timeline"
            );
            assert_eq!(dec.wrap_epoch, 0, "seq={seq:#x}");
        }
        assert_eq!(
            dec.seq_drops, 0,
            "no phantom drops across the old watermark"
        );

        // Matrix: old watermarks 0x103 (weak rewind for small seqs) and 0x2000
        // (strong rewind), first surviving sequence 1..N nonzero.
        for old_last in [0x103u16, 0x2000] {
            for first_seq in [1u16, 2, 3, 5, 15, 16, 17, 0x100] {
                let mut dec = build_old(old_last);
                let first =
                    dec.feed_bytes_at(&sample_frame(first_seq, 0x0400_0000, &[2.0]), Some(0.2));
                assert!(
                    first.is_empty(),
                    "old={old_last:#x} first_seq={first_seq}: pending"
                );
                assert_eq!(dec.wrap_epoch, 1);
                let confirmed = dec.feed_bytes_at(
                    &sample_frame(first_seq + 1, 0x0400_0100, &[3.0]),
                    Some(0.201),
                );
                assert_eq!(
                    sample_timestamps(&confirmed),
                    vec![0x0400_0000, 0x0400_0100],
                    "old={old_last:#x} first_seq={first_seq}: epoch-0 reboot confirms"
                );
                assert_eq!(dec.wrap_epoch, 0, "old={old_last:#x} first_seq={first_seq}");
                assert_eq!(dec.seq_drops, 0, "old={old_last:#x} first_seq={first_seq}");
                let next = dec.feed_bytes_at(
                    &sample_frame(first_seq + 2, 0x0400_0200, &[4.0]),
                    Some(0.202),
                );
                assert_eq!(
                    sample_timestamps(&next),
                    vec![0x0400_0200],
                    "old={old_last:#x} first_seq={first_seq}: reset persists"
                );
            }
        }
    }

    #[test]
    fn r4_m1_low_half_backward_sequence_rollover_never_forces_new_epoch() {
        const E: u64 = 1u64 << 32;
        // First cycle: sequence rolls FFFF/FFFE -> 0 while raw steps backward
        // by only 16 us inside the low half (0x0300_0000 -> 0x02FF_FFF0).
        // This is not a high->low timer boundary and host time cannot prove a
        // complete wrap span, so it must stay read-only on epoch 0.
        for prev_seq in [0xFFFFu16, 0xFFFE] {
            for host_pair in [
                None,
                Some((0.0, 0.0)),
                Some((0.0, 0.001)),
                Some((0.0, 0.07)),
                Some((0.0, 5000.0)),
            ] {
                let mut dec = TargetSdkDecoder::new();
                match host_pair {
                    Some((h0, _)) => {
                        assert_eq!(
                            sample_ts(&dec.feed_bytes_at(
                                &sample_frame(prev_seq, 0x0300_0000, &[1.0]),
                                Some(h0)
                            )),
                            0x0300_0000
                        );
                    }
                    None => {
                        assert_eq!(
                            sample_ts(&dec.feed_bytes(&sample_frame(
                                prev_seq,
                                0x0300_0000,
                                &[1.0]
                            ))),
                            0x0300_0000
                        );
                    }
                }
                let back = match host_pair {
                    Some((_, h1)) => {
                        dec.feed_bytes_at(&sample_frame(0, 0x02FF_FFF0, &[2.0]), Some(h1))
                    }
                    None => dec.feed_bytes(&sample_frame(0, 0x02FF_FFF0, &[2.0])),
                };
                assert_eq!(
                    sample_timestamps(&back),
                    vec![0x02FF_FFF0],
                    "prev_seq={prev_seq:#x} host={host_pair:?}: low-half backstep is epoch 0"
                );
                assert_eq!(dec.wrap_epoch, 0, "prev_seq={prev_seq:#x}");
                let next = match host_pair {
                    Some((_, h1)) => {
                        dec.feed_bytes_at(&sample_frame(1, 0x0300_0010, &[3.0]), Some(h1 + 0.001))
                    }
                    None => dec.feed_bytes(&sample_frame(1, 0x0300_0010, &[3.0])),
                };
                assert_eq!(
                    sample_timestamps(&next),
                    vec![0x0300_0010],
                    "prev_seq={prev_seq:#x}: no epoch mint on continuation"
                );
                assert_eq!(dec.wrap_epoch, 0, "prev_seq={prev_seq:#x}");
                let expected_drops = if prev_seq == 0xFFFF { 0 } else { 1 };
                assert_eq!(dec.seq_drops, expected_drops, "prev_seq={prev_seq:#x}");
            }
        }

        // Already wrapped (epoch 1) with seq FFFF at the low-half frontier:
        // the same backstep must not mint epoch 2.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes_at(&sample_frame(0xFFFE, 0xFFFF_0000, &[1.0]), Some(0.0));
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0xFFFF, 0x0300_0000, &[1.0]), Some(0.1))),
            E | 0x0300_0000
        );
        let late = dec.feed_bytes_at(&sample_frame(0, 0x02FF_FFF0, &[0.5]), Some(0.2));
        assert_eq!(
            sample_timestamps(&late),
            vec![E | 0x02FF_FFF0],
            "wrapped low-half backstep stays read-only on epoch 1"
        );
        assert_eq!(dec.wrap_epoch, 1, "must not mint epoch 2");
        let next = dec.feed_bytes_at(&sample_frame(1, 0x0300_0010, &[2.0]), Some(0.201));
        assert_eq!(sample_timestamps(&next), vec![E | 0x0300_0010]);
        assert_eq!(dec.wrap_epoch, 1);
        assert_eq!(dec.seq_drops, 0);

        // Normal high->low natural wrap is preserved.
        for (prev_seq, drops) in [(0xFFFFu16, 0u64), (0xFFFE, 1)] {
            let mut dec = TargetSdkDecoder::new();
            dec.feed_bytes_at(&sample_frame(prev_seq, 0xFFFF_0000, &[1.0]), Some(0.0));
            let wrapped = dec.feed_bytes_at(&sample_frame(0, 0x1000, &[2.0]), Some(0.07));
            assert_eq!(
                sample_timestamps(&wrapped),
                vec![E | 0x1000],
                "boundary wrap prev_seq={prev_seq:#x}"
            );
            assert_eq!(dec.wrap_epoch, 1);
            assert_eq!(dec.seq_drops, drops);
            let next = dec.feed_bytes_at(&sample_frame(1, 0x1010, &[3.0]), Some(0.071));
            assert_eq!(sample_timestamps(&next), vec![E | 0x1010]);
        }

        // A low-half backward step is allowed to wrap only when host time
        // proves the complete anchored wrap span (here ~4294.967 s minus
        // 16 us) and the modular prediction agrees.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes_at(&sample_frame(0xFFFF, 0x0300_0000, &[1.0]), Some(0.0));
        let full_wrap_s = 4_294.967_280_f64;
        let proven = dec.feed_bytes_at(&sample_frame(0, 0x02FF_FFF0, &[2.0]), Some(full_wrap_s));
        assert_eq!(
            sample_timestamps(&proven),
            vec![E | 0x02FF_FFF0],
            "host-proven complete wrap span may force the wrap"
        );
        assert_eq!(dec.wrap_epoch, 1);
        let next = dec.feed_bytes_at(
            &sample_frame(1, 0x0300_0010, &[3.0]),
            Some(full_wrap_s + 0.0001),
        );
        assert_eq!(sample_timestamps(&next), vec![E | 0x0300_0010]);
        assert_eq!(dec.wrap_epoch, 1);
    }

    #[test]
    fn r4_m2_current_frontier_duplicates_keep_current_epoch_across_all_ranges() {
        const E: u64 = 1u64 << 32;
        for raw in [0x0100_0001u32, 0x0200_0000, 0x2000_0000] {
            let mut dec = TargetSdkDecoder::new();
            dec.feed_bytes_at(&sample_frame(499, 0xFFFF_0000, &[1.0]), Some(0.0));
            let wrapped = dec.feed_bytes_at(&sample_frame(500, raw, &[1.0]), Some(0.1));
            assert_eq!(
                sample_timestamps(&wrapped),
                vec![E | u64::from(raw)],
                "raw={raw:#x}: frontier must be epoch 1"
            );
            assert_eq!(dec.wrap_epoch, 1);
            let duplicate = dec.feed_bytes_at(&sample_frame(500, raw, &[1.5]), Some(0.1001));
            assert_eq!(
                sample_timestamps(&duplicate),
                vec![E | u64::from(raw)],
                "raw={raw:#x}: duplicate of the current frontier must stay epoch 1"
            );
            assert_eq!(dec.wrap_epoch, 1, "raw={raw:#x}");
            let next = dec.feed_bytes_at(&sample_frame(501, raw + 0x100, &[2.0]), Some(0.1002));
            assert_eq!(
                sample_timestamps(&next),
                vec![E | u64::from(raw + 0x100)],
                "raw={raw:#x}: next frame must not jump back after duplicate"
            );
            assert_eq!(dec.wrap_epoch, 1, "raw={raw:#x}");
            assert_eq!(dec.seq_drops, 0, "raw={raw:#x}");
        }

        // High-half (>= 0x8000_0000) current frontier: a real duplicate of the
        // current seq/raw pair belongs to the current epoch too.
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes_at(&sample_frame(0xFFFF, 0xFFFF_0000, &[1.0]), Some(0.0));
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0, 0x100, &[1.0]), Some(0.07))),
            E | 0x100
        );
        let high = dec.feed_bytes_at(&sample_frame(500, 0x9000_0000, &[1.0]), Some(2416.0));
        assert_eq!(sample_timestamps(&high), vec![E | 0x9000_0000]);
        assert_eq!(dec.wrap_epoch, 1);
        let duplicate = dec.feed_bytes_at(&sample_frame(500, 0x9000_0000, &[1.5]), Some(2416.001));
        assert_eq!(
            sample_timestamps(&duplicate),
            vec![E | 0x9000_0000],
            "high-half duplicate of the current frontier must stay epoch 1"
        );
        assert_eq!(dec.wrap_epoch, 1);
        let next = dec.feed_bytes_at(&sample_frame(501, 0x9000_0100, &[2.0]), Some(2416.002));
        assert_eq!(sample_timestamps(&next), vec![E | 0x9000_0100]);
        assert_eq!(dec.wrap_epoch, 1);
        assert_eq!(dec.seq_drops, 499);
    }

    #[test]
    fn fix8_h1_old_stream_duplicates_and_small_regressions_never_confirm_restart() {
        const E: u64 = 1u64 << 32;
        let build_old = |old_last: u16| {
            let mut dec = TargetSdkDecoder::new();
            dec.feed_bytes_at(&sample_frame(0xFFFF, 0xFFFF_0000, &[1.0]), Some(0.0));
            assert_eq!(
                sample_ts(&dec.feed_bytes_at(&sample_frame(0, 0x100, &[1.0]), Some(0.07))),
                E | 0x100
            );
            for seq in 1..=old_last {
                let raw = 0x100 + u32::from(seq) * 0x20;
                assert_eq!(
                    sample_ts(&dec.feed_bytes_at(
                        &sample_frame(seq, raw, &[1.0]),
                        Some(0.07 + f64::from(seq) * 0.0001),
                    )),
                    E | u64::from(raw)
                );
            }
            assert_eq!(dec.wrap_epoch, 1);
            assert_eq!(dec.seq_drops, 0);
            dec
        };

        // old_last=1: frontier seq1/raw0x120, late seq0/raw0x100 pending.
        // (a) exact duplicate of the current frontier (seq1/raw0x120).
        let mut dec = build_old(1);
        assert!(
            dec.feed_bytes_at(&sample_frame(0, 0x100, &[0.5]), Some(0.0702))
                .is_empty()
        );
        let dup = dec.feed_bytes_at(&sample_frame(1, 0x120, &[1.5]), Some(0.0703));
        assert_eq!(sample_timestamps(&dup), vec![E | 0x100, E | 0x120]);
        assert_eq!(dec.wrap_epoch, 1);
        assert_eq!(dec.seq_drops, 0);
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(2, 0x140, &[2.0]), Some(0.0704))),
            E | 0x140
        );
        assert_eq!(dec.wrap_epoch, 1);
        assert_eq!(dec.seq_drops, 0);

        // (b) old stream continues with seq2 at the same raw as the frontier.
        let mut dec = build_old(1);
        assert!(
            dec.feed_bytes_at(&sample_frame(0, 0x100, &[0.5]), Some(0.0702))
                .is_empty()
        );
        let same_raw = dec.feed_bytes_at(&sample_frame(2, 0x120, &[2.0]), Some(0.0703));
        assert_eq!(sample_timestamps(&same_raw), vec![E | 0x100, E | 0x120]);
        assert_eq!(dec.wrap_epoch, 1);
        assert_eq!(dec.seq_drops, 0);
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(3, 0x140, &[3.0]), Some(0.0704))),
            E | 0x140
        );
        assert_eq!(dec.wrap_epoch, 1);
        assert_eq!(dec.seq_drops, 0);

        // (c) old seq2 with an 8 us backward timer step (< jitter threshold).
        let mut dec = build_old(1);
        assert!(
            dec.feed_bytes_at(&sample_frame(0, 0x100, &[0.5]), Some(0.0702))
                .is_empty()
        );
        let jitter = dec.feed_bytes_at(&sample_frame(2, 0x118, &[2.0]), Some(0.0703));
        assert_eq!(sample_timestamps(&jitter), vec![E | 0x100, E | 0x118]);
        assert_eq!(dec.wrap_epoch, 1);
        assert_eq!(dec.seq_drops, 0);
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(3, 0x140, &[3.0]), Some(0.0704))),
            E | 0x140
        );
        assert_eq!(dec.wrap_epoch, 1);
        assert_eq!(dec.seq_drops, 0);

        // old_last=2: frontier seq2/raw0x140, late seq0/raw0x100 pending.
        // (d) old seq3 at raw0x120 (below the frontier, above the pending raw).
        let mut dec = build_old(2);
        assert!(
            dec.feed_bytes_at(&sample_frame(0, 0x100, &[0.5]), Some(0.0703))
                .is_empty()
        );
        let old3 = dec.feed_bytes_at(&sample_frame(3, 0x120, &[2.0]), Some(0.0704));
        assert_eq!(sample_timestamps(&old3), vec![E | 0x100, E | 0x120]);
        assert_eq!(dec.wrap_epoch, 1);
        assert_eq!(dec.seq_drops, 0);
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(4, 0x160, &[3.0]), Some(0.0705))),
            E | 0x160
        );
        assert_eq!(dec.wrap_epoch, 1);
        assert_eq!(dec.seq_drops, 0);

        // (e) duplicate of frontier seq2/raw0x140.
        let mut dec = build_old(2);
        assert!(
            dec.feed_bytes_at(&sample_frame(0, 0x100, &[0.5]), Some(0.0703))
                .is_empty()
        );
        let dup2 = dec.feed_bytes_at(&sample_frame(2, 0x140, &[1.5]), Some(0.0704));
        assert_eq!(sample_timestamps(&dup2), vec![E | 0x100, E | 0x140]);
        assert_eq!(dec.wrap_epoch, 1);
        assert_eq!(dec.seq_drops, 0);
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(3, 0x160, &[3.0]), Some(0.0705))),
            E | 0x160
        );
        assert_eq!(dec.wrap_epoch, 1);
        assert_eq!(dec.seq_drops, 0);

        // old_last=6: frontier seq6/raw0x1C0, pending late seq2/raw0x120; the
        // next old frame seq3/raw0x160 is below the frontier and must not reset
        // or charge phantom drops.
        let mut dec = build_old(6);
        assert!(
            dec.feed_bytes_at(&sample_frame(2, 0x120, &[0.5]), Some(0.0707))
                .is_empty()
        );
        let old3 = dec.feed_bytes_at(&sample_frame(3, 0x160, &[2.0]), Some(0.0708));
        assert_eq!(sample_timestamps(&old3), vec![E | 0x120, E | 0x160]);
        assert_eq!(dec.wrap_epoch, 1);
        assert_eq!(dec.seq_drops, 0);
        // A late old seq4/raw0x180 followed by the resumed old seq7/raw0x1E0
        // also stays on epoch 1 with no phantom drops.
        let _ = dec.feed_bytes_at(&sample_frame(4, 0x180, &[0.5]), Some(0.0709));
        let resumed = dec.feed_bytes_at(&sample_frame(7, 0x1E0, &[3.0]), Some(0.0710));
        assert!(
            sample_timestamps(&resumed).iter().all(|ts| *ts >= E),
            "late old frames must stay on epoch 1, got {:?}",
            sample_timestamps(&resumed)
        );
        assert_eq!(dec.wrap_epoch, 1);
        assert_eq!(dec.seq_drops, 0);
        let next = dec.feed_bytes_at(&sample_frame(8, 0x200, &[4.0]), Some(0.0711));
        assert_eq!(sample_timestamps(&next), vec![E | 0x200]);
        assert_eq!(dec.wrap_epoch, 1);
        assert_eq!(dec.seq_drops, 0);
    }

    #[test]
    fn fix8_h2_forward_origin_reboot_crossing_old_watermark_confirms_epoch_zero() {
        const E: u64 = 1u64 << 32;
        let build_old = |old_last: u16| {
            let mut dec = TargetSdkDecoder::new();
            dec.feed_bytes_at(
                &sample_frame(old_last.wrapping_sub(1), 0xFFFF_0000, &[1.0]),
                Some(0.0),
            );
            let wrapped =
                dec.feed_bytes_at(&sample_frame(old_last, 0x0300_0000, &[1.0]), Some(0.1));
            assert_eq!(
                sample_ts(&wrapped),
                E | 0x0300_0000,
                "old_last={old_last:#x}: natural wrap keeps epoch 1"
            );
            assert_eq!(dec.wrap_epoch, 1);
            assert_eq!(dec.seq_drops, 0);
            dec
        };

        // (old_last, first surviving seq, confirming seq, expected drops).
        // The confirming frame crosses the old watermark in sequence space
        // (e.g. 0x103 -> 0x104 or 0x2000 -> 0x2001) while raw stays far above
        // the old frontier: it is a genuine forward-origin reboot.
        for (old_last, first_seq, next_seq, expected_drops) in [
            (0x103u16, 0x102u16, 0x104u16, 1u64),
            (0x103, 0x102, 0x105, 2),
            (0x103, 0x100, 0x104, 3),
            (0x2000, 0x1fff, 0x2001, 1),
            (0x2000, 0x1ff0, 0x2001, 16),
        ] {
            let mut dec = build_old(old_last);
            let first = dec.feed_bytes_at(&sample_frame(first_seq, 0x0400_0000, &[2.0]), Some(0.2));
            assert!(
                first.is_empty(),
                "old={old_last:#x} first={first_seq:#x}: pending"
            );
            assert_eq!(dec.wrap_epoch, 1);
            let confirmed =
                dec.feed_bytes_at(&sample_frame(next_seq, 0x0400_0200, &[3.0]), Some(0.201));
            assert_eq!(
                sample_timestamps(&confirmed),
                vec![0x0400_0000, 0x0400_0200],
                "old={old_last:#x} first={first_seq:#x} next={next_seq:#x}: epoch-0 reboot confirms"
            );
            assert_eq!(dec.wrap_epoch, 0, "old={old_last:#x} first={first_seq:#x}");
            assert_eq!(
                dec.seq_drops, expected_drops,
                "old={old_last:#x} first={first_seq:#x}: new-stream drops are delta-1"
            );
            let next_raw = 0x0400_0400;
            let next = dec.feed_bytes_at(
                &sample_frame(next_seq.wrapping_add(1), next_raw, &[4.0]),
                Some(0.202),
            );
            assert_eq!(
                sample_timestamps(&next),
                vec![u64::from(next_raw)],
                "old={old_last:#x} first={first_seq:#x}: epoch-0 reset persists"
            );
            assert_eq!(dec.wrap_epoch, 0);
            assert_eq!(dec.seq_drops, expected_drops);
        }
    }

    #[test]
    fn fix8_reset_timing_discards_sdk_framing_buffer() {
        // Half of an old frame left in the resync buffer: after reset_timing
        // the first new frame must decode cleanly without a CRC error from the
        // stale prefix.
        let old = sample_frame(777, 123_456, &[1.0]);
        let mut dec = TargetSdkDecoder::new();
        assert!(
            dec.feed_bytes_at(&old[..old.len() / 2], Some(0.0))
                .is_empty()
        );
        assert!(!dec.buf.is_empty());
        dec.reset_timing();
        assert!(dec.buf.is_empty());
        let fresh = sample_frame(1, 100, &[2.0]);
        let out = dec.feed_bytes_at(&fresh, Some(1.0));
        assert_eq!(sample_timestamps(&out), vec![100]);
        assert_eq!(dec.crc_errors, 0);
        assert_eq!(dec.packets_ok, 1);

        // A complete old frame retained unparsed after CRC work-budget
        // exhaustion (as when a budget-limited tail poll was interrupted by a
        // session reset) must not be emitted alongside the new frame.
        let old = sample_frame(777, 123_456, &[1.0]);
        let mut dec = TargetSdkDecoder::new();
        dec.buf = old.clone();
        dec.crc_work_budget = 0;
        dec.last_crc_host_s = Some(0.0);
        let mut out = Vec::new();
        dec.process_sdk_buffer(Some(0.0), &mut out);
        assert!(out.is_empty());
        assert!(!dec.buf.is_empty(), "old frame is retained unparsed");
        assert!(dec.last_budget_limited);
        dec.reset_timing();
        assert!(dec.buf.is_empty());
        let fresh = sample_frame(1, 100, &[2.0]);
        let out = dec.feed_bytes_at(&fresh, Some(1.0));
        assert_eq!(sample_timestamps(&out), vec![100]);
        match &out[0] {
            TargetSdkPacket::Samples {
                seq, timestamp_us, ..
            } => {
                assert_eq!((*seq, *timestamp_us), (1, 100));
            }
            other => panic!("expected fresh sample only, got {other:?}"),
        }
        assert_eq!(dec.crc_errors, 0);
        assert_eq!(dec.packets_ok, 1);

        // Internal confirmed-restart state resets happen mid-parse and do not
        // clear the rest of the burst: frames following the confirming frame
        // are already on the new epoch-0 timeline and must still be decoded.
        const E: u64 = 1u64 << 32;
        let mut dec = TargetSdkDecoder::new();
        dec.feed_bytes_at(&sample_frame(0xFFFF, 0xFFFF_0000, &[1.0]), Some(0.0));
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(0, 0x100, &[1.0]), Some(0.07))),
            E | 0x100
        );
        assert_eq!(
            sample_ts(&dec.feed_bytes_at(&sample_frame(1, 0x120, &[1.0]), Some(0.0701))),
            E | 0x120
        );
        assert!(
            dec.feed_bytes_at(&sample_frame(0, 0x100, &[0.5]), Some(0.0702))
                .is_empty()
        );
        let mut burst = sample_frame(1, 0x130, &[2.0]);
        burst.extend_from_slice(&sample_frame(2, 0x140, &[3.0]));
        let out = dec.feed_bytes_at(&burst, Some(0.0703));
        assert_eq!(sample_timestamps(&out), vec![0x100, 0x130, 0x140]);
        assert_eq!(dec.wrap_epoch, 0);
        assert_eq!(dec.seq_drops, 0);
    }
}
