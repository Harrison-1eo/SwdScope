use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use gimli::{
    AttributeValue, DebuggingInformationEntry, Dwarf, EndianSlice, Operation, RunTimeEndian,
    SectionId, Unit, UnitOffset,
};
use object::{
    Architecture, CompressionFormat, Object, ObjectKind, ObjectSection, ObjectSymbol, SectionFlags,
    SectionKind, SymbolKind,
};
use swdscope_core::{
    Endianness, LazyArrayDesc, MemoryRegion, MemoryRegionKind, Result, ScalarSpec, SwdScopeError,
    SymbolNode, SymbolNodeKind, SymbolTable, WatchVariable,
};

type Reader<'a> = EndianSlice<'a, RunTimeEndian>;
type EnumVariants = Arc<Vec<(i64, String)>>;

const MAX_TYPE_DEPTH: usize = 32;
const DEFAULT_EAGER_ARRAY_INDEX_LIMIT: usize = 64;
/// Upper bound on a firmware ELF accepted from disk or hot-reload.
pub(crate) const MAX_ELF_FILE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_DWARF_SECTION_BYTES: u64 = 128 * 1024 * 1024;
const MAX_TOTAL_DWARF_BYTES: u64 = 256 * 1024 * 1024;
const MAX_SCOPE_DEPTH: usize = 64;
const MAX_SCOPE_VISITS: usize = 2_000_000;
const MAX_SYMBOL_ROOTS: usize = 200_000;
/// Upper bounds for eagerly scanning/copying `.symtab`/`.dynsym` names. The input-file
/// limit alone is not enough: millions of tiny symbols otherwise amplify into GBs.
const MAX_ELF_SYMBOL_VISITS: usize = 1_000_000;
const MAX_ELF_SYMBOL_ENTRIES: usize = 200_000;
const MAX_ELF_SYMBOL_NAME_BYTES: usize = 16 * 1024;
const MAX_ELF_SYMBOL_TOTAL_NAME_BYTES: usize = 8 * 1024 * 1024;
const MAX_ARRAY_DIMS: usize = 32;
const MAX_ARRAY_TOTAL_ELEMENTS: u64 = 1 << 32;
/// Rejects hostile ELFs that make thousands of section headers share one huge name.
const MAX_SECTION_NAME_BYTES: usize = 4 * 1024;
const MAX_TOTAL_SECTION_NAME_BYTES: usize = 1024 * 1024;
/// Accounts for every owned copy of a DWARF-derived name or canonical path. The raw
/// section-size budgets cannot see copies produced by string concatenation and indexing.
const MAX_NAME_COPY_BYTES: usize = 32 * 1024 * 1024;
/// A single CU source path/comp_dir larger than this is not credible firmware DWARF
/// and must be rejected before the identity/path-normalisation copies are allocated.
const MAX_CU_NAME_BYTES: usize = 32 * 1024;
/// Shared across every compile unit and every recursive type expansion: bounds the
/// number of materialized AST nodes plus type/member/enumerator visits so that shared
/// recursive DWARF type DIEs cannot amplify into an exponential tree.
const MAX_TOTAL_AST_NODES: usize = 500_000;

type PResult<T> = std::result::Result<T, String>;
type ParsedEnumeration = Option<(ScalarSpec, Vec<(i64, String)>)>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SymbolBinding {
    Local,
    Global,
    Unknown,
}

#[derive(Debug, Clone)]
struct ElfSymInfo {
    address: u64,
    size: u64,
    is_local: bool,
}

#[derive(Debug, Clone)]
struct ScopedSymbol {
    node: SymbolNode,
    raw_name: String,
    /// Interned semantic scope used only to build a stable collision candidate.
    scope_key: Option<Arc<str>>,
    binding: SymbolBinding,
}

/// Reads a firmware ELF with a hard byte limit (also used by the hot-reload watcher).
pub(crate) fn read_elf_file_limited(path: &Path) -> Result<Vec<u8>> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    // ELF debug images can be tens of MiB. Pre-size from the regular-file length
    // (clamped to the limit) so `read_to_end` does not transiently allocate a
    // power-of-two capacity nearly twice the file size. Streams/pipes fall back
    // to ordinary growth and are still hard-limited below.
    let initial_capacity = file
        .metadata()
        .ok()
        .filter(|meta| meta.is_file())
        .map_or(0, |meta| {
            usize::try_from(meta.len().min(MAX_ELF_FILE_BYTES + 1)).unwrap_or(0)
        });
    let mut bytes = Vec::with_capacity(initial_capacity);
    file.take(MAX_ELF_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_ELF_FILE_BYTES {
        return Err(SwdScopeError::ElfParse(format!(
            "ELF file exceeds the {} MiB safety limit",
            MAX_ELF_FILE_BYTES / (1024 * 1024)
        )));
    }
    Ok(bytes)
}

/// Returns true only when the ELF's `.ARM.attributes` carries the EABI
/// `Tag_CPU_arch_profile = 'M'` (Microcontroller) evidence for an ARM file.
/// Missing, malformed, or non-M attributes deliberately fail closed: the caller
/// then treats every allocatable section as `Unknown` and emits the guard region.
fn arm_attributes_confirm_m_profile(file: &object::File<'_>) -> bool {
    let Some(section) = file.section_by_name(".ARM.attributes") else {
        return false;
    };
    let Ok(data) = section.data() else {
        return false;
    };
    let endian = if file.is_little_endian() {
        object::Endianness::Little
    } else {
        object::Endianness::Big
    };
    let Ok(attrs) = object::read::elf::AttributesSection::<
        object::elf::FileHeader32<object::Endianness>,
    >::new(endian, data) else {
        return false;
    };
    let Ok(mut subsections) = attrs.subsections() else {
        return false;
    };
    while let Ok(Some(subsection)) = subsections.next() {
        if subsection.vendor() != b"aeabi" {
            continue;
        }
        let mut subsubsections = subsection.subsubsections();
        while let Ok(Some(subsubsection)) = subsubsections.next() {
            if subsubsection.tag() != object::elf::Tag_File {
                continue;
            }
            let mut reader = subsubsection.attributes();
            while let Ok(Some(tag)) = reader.read_tag() {
                match tag {
                    // Tag_CPU_raw_name, Tag_CPU_name, Tag_also_compatible_with.
                    4 | 5 | 67 => {
                        if reader.read_string().is_err() {
                            break;
                        }
                    }
                    // Tag_compatibility = ULEB flag + NUL-terminated vendor name.
                    32 => {
                        if reader.read_integer().is_err() || reader.read_string().is_err() {
                            break;
                        }
                    }
                    _ => {
                        let Ok(value) = reader.read_integer() else {
                            break;
                        };
                        // Tag_CPU_arch_profile (7): 'M' = Microcontroller profile.
                        if tag == 7 {
                            return value == u64::from(b'M');
                        }
                    }
                }
            }
        }
    }
    false
}

/// Classifies an ELF `SHF_ALLOC` section without trusting an ELF file to whitelist MMIO.
///
/// Only an ARM ELF explicitly confirmed as Cortex-M profile via `.ARM.attributes`
/// may use the standard Cortex-M main-SRAM / code-Flash ranges. Every other file,
/// including ARM application-class or profile-unknown ELFs, is `Unknown` and requires
/// an explicit, trusted `memory_regions` declaration in the project.
fn classify_alloc_section(
    arch: Architecture,
    cortex_m_profile: bool,
    addr: u64,
    size: u64,
    writable: bool,
) -> Result<MemoryRegionKind> {
    let end = addr.checked_add(size).ok_or_else(|| {
        SwdScopeError::ElfParse(format!(
            "ELF allocatable section at 0x{addr:08X} has an overflowing address range"
        ))
    })?;
    // Only 32-bit ARM (Cortex-M) ELFs may use the standard Cortex-M address map.
    // Every other architecture is unclassified: its allocatable sections, including
    // writable ones at SRAM-looking addresses, must never be auto-whitelisted.
    let kind = if arch != Architecture::Arm || !cortex_m_profile {
        MemoryRegionKind::Unknown
    } else {
        if addr >= swdscope_core::CORTEX_M_SRAM_START && end <= swdscope_core::CORTEX_M_SRAM_END {
            MemoryRegionKind::Sram
        } else if !writable
            && ((addr >= 0x0800_0000 && end <= 0x1000_0000)
                || (addr < 0x0400_0000 && end <= 0x0400_0000))
        {
            // Only conventional on-chip Cortex-M Flash windows are inferred.
            // The old "any read-only alloc below SRAM" rule mislabeled vendor
            // FICR / XIP / device windows at 0x10000000+ as safe-to-read Flash.
            // Other memories (external QSPI, CCM, vendor ROM) require an explicit
            // project memory_regions declaration.
            MemoryRegionKind::Flash
        } else {
            MemoryRegionKind::Unknown
        }
    };
    Ok(kind)
}

fn dwarf_budget_message(section_name: &str, total_limited: bool) -> String {
    if total_limited {
        format!(
            "DWARF budget exceeded: section '{section_name}' expansion exceeds the remaining total {MAX_TOTAL_DWARF_BYTES}-byte uncompressed safety budget"
        )
    } else {
        format!(
            "DWARF budget exceeded: section '{section_name}' expands beyond the {MAX_DWARF_SECTION_BYTES}-byte uncompressed safety budget"
        )
    }
}

/// Reads at most `limit - out.len() + 1` bytes through `Read::take`, appending no more
/// than `limit` total bytes. Returns `Ok(true)` as soon as the output would exceed the
/// limit. Using a fixed-size scratch buffer avoids Vec's doubling growth overshooting
/// the budget by up to 2x right before the overflow is detected.
fn read_bounded_into<R: Read>(
    mut reader: R,
    out: &mut Vec<u8>,
    limit: u64,
) -> std::io::Result<bool> {
    let remaining = limit.saturating_sub(out.len() as u64);
    let mut reader = reader.by_ref().take(remaining.saturating_add(1));
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            return Ok(false);
        }
        if out.len() as u64 + n as u64 > limit {
            return Ok(true);
        }
        out.extend_from_slice(&buf[..n]);
    }
}

fn decompress_zlib_bounded(
    section_name: &str,
    data: &[u8],
    limit: u64,
    total_limited: bool,
) -> std::result::Result<Vec<u8>, String> {
    let mut decoder = flate2::read::ZlibDecoder::new(data);
    let mut out = Vec::new();
    let exceeded = read_bounded_into(&mut decoder, &mut out, limit)
        .map_err(|e| format!("failed to decompress DWARF section '{section_name}' (zlib): {e}"))?;
    if exceeded {
        return Err(dwarf_budget_message(section_name, total_limited));
    }
    Ok(out)
}

fn decompress_zstd_bounded(
    section_name: &str,
    data: &[u8],
    limit: u64,
    total_limited: bool,
) -> std::result::Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut input: &[u8] = data;
    // ruzstd reserves a ring buffer up to the frame window size. ruzstd >=0.9.1
    // bounds each decode block internally (RUSTSEC-2026-0344); the explicit window
    // ceiling additionally bounds allocator pressure before decoding starts.
    let max_window = limit.clamp(1024 * 1024, MAX_DWARF_SECTION_BYTES);

    while !input.is_empty() {
        if input.len() < 4 {
            return Err(format!(
                "failed to decompress DWARF section '{section_name}' (zstd): truncated frame magic"
            ));
        }
        let magic = u32::from_le_bytes([input[0], input[1], input[2], input[3]]);
        if (0x184D_2A50..=0x184D_2A5F).contains(&magic) {
            // Skippable frame: magic (4 bytes) + payload length (4 bytes) + payload.
            // ruzstd 0.9's initializer only accepts regular frames, so skip these here.
            if input.len() < 8 {
                return Err(format!(
                    "failed to decompress DWARF section '{section_name}' (zstd): truncated skippable frame header"
                ));
            }
            let skip_len = u32::from_le_bytes([input[4], input[5], input[6], input[7]]) as usize;
            let frame_len = 8usize.checked_add(skip_len).ok_or_else(|| {
                format!(
                    "failed to decompress DWARF section '{section_name}' (zstd): skippable frame length overflow"
                )
            })?;
            if frame_len > input.len() {
                return Err(format!(
                    "failed to decompress DWARF section '{section_name}' (zstd): truncated skippable frame payload"
                ));
            }
            input = &input[frame_len..];
            continue;
        }
        let before_len = input.len();
        let mut decoder = ruzstd::decoding::StreamingDecoder::new_with_max_window_size(
            &mut input, max_window,
        )
        .map_err(|e| {
            format!(
                "failed to decompress DWARF section '{section_name}' (zstd frame/window init): {e}"
            )
        })?;
        let exceeded = read_bounded_into(&mut decoder, &mut out, limit).map_err(|e| {
            format!("failed to decompress DWARF section '{section_name}' (zstd): {e}")
        })?;
        drop(decoder);
        if exceeded {
            return Err(dwarf_budget_message(section_name, total_limited));
        }
        // FrameDecoder consumes concatenated/skippable frames, and may stop after one
        // frame. If any input remains we construct a decoder for the next frame; a
        // decoder that consumed nothing is rejected to avoid a busy loop.
        if input.len() >= before_len {
            return Err(format!(
                "failed to decompress DWARF section '{section_name}' (zstd): decoder made no progress"
            ));
        }
    }
    Ok(out)
}

/// Decompresses one DWARF section under a hard output budget derived from the real
/// decompressed byte count. The ELF header's `ch_size` / `uncompressed_size` is only an
/// early-rejection hint: attackers can understate it and still emit a huge stream.
fn decompress_dwarf_section<'a>(
    section_name: &str,
    compressed: object::CompressedData<'a>,
    remaining_budget: u64,
) -> std::result::Result<Cow<'a, [u8]>, String> {
    let limit = remaining_budget.min(MAX_DWARF_SECTION_BYTES);
    let total_limited = remaining_budget < MAX_DWARF_SECTION_BYTES;
    if compressed.uncompressed_size > limit {
        return Err(dwarf_budget_message(section_name, total_limited));
    }
    match compressed.format {
        CompressionFormat::None => {
            if compressed.data.len() as u64 > limit {
                return Err(dwarf_budget_message(section_name, total_limited));
            }
            Ok(Cow::Borrowed(compressed.data))
        }
        CompressionFormat::Zlib => Ok(Cow::Owned(decompress_zlib_bounded(
            section_name,
            compressed.data,
            limit,
            total_limited,
        )?)),
        CompressionFormat::Zstandard => Ok(Cow::Owned(decompress_zstd_bounded(
            section_name,
            compressed.data,
            limit,
            total_limited,
        )?)),
        other => Err(format!(
            "failed to decompress DWARF section '{section_name}': unsupported compression format {other:?}"
        )),
    }
}

fn account_dwarf_section(size: u64, total: &mut u64) -> std::result::Result<(), String> {
    if size > MAX_DWARF_SECTION_BYTES {
        return Err(format!(
            "DWARF section would expand to {size} bytes (limit {MAX_DWARF_SECTION_BYTES})"
        ));
    }
    let next = total
        .checked_add(size)
        .ok_or_else(|| "total uncompressed DWARF size overflow".to_string())?;
    if next > MAX_TOTAL_DWARF_BYTES {
        return Err(format!(
            "DWARF debug data would expand to {next} bytes (limit {MAX_TOTAL_DWARF_BYTES})"
        ));
    }
    *total = next;
    Ok(())
}

#[cfg(test)]
fn validate_array_dims(dims: &[usize]) -> Option<u64> {
    if dims.is_empty() || dims.len() > MAX_ARRAY_DIMS {
        return None;
    }
    let mut total = 1u64;
    for &dim in dims {
        if dim == 0 {
            return None;
        }
        total = total.checked_mul(dim as u64)?;
        if total > MAX_ARRAY_TOTAL_ELEMENTS {
            return None;
        }
    }
    Some(total)
}

/// Array size validation used by the DWARF parser. Empty/zero-length, overly
/// dimensional or representational-limit-exceeding arrays return `Ok(None)` so the
/// parser skips that one unsupported variable instead of rejecting the whole ELF.
/// Arrays remain lazy (`LazyArrayDesc`) and are never materialized just to compute size.
fn checked_array_total_elements(dims: &[usize]) -> PResult<Option<u64>> {
    if dims.is_empty() || dims.len() > MAX_ARRAY_DIMS || dims.contains(&0) {
        return Ok(None);
    }
    let mut total = 1u64;
    for &dim in dims {
        let Some(next) = total.checked_mul(dim as u64) else {
            return Ok(None);
        };
        total = next;
        if total > MAX_ARRAY_TOTAL_ELEMENTS {
            return Ok(None);
        }
    }
    Ok(Some(total))
}

/// Conservative layout proof for aggregates that may contain invisible
/// full-storage-width bitfields and omitted unnamed padding.
///
/// For a member of size W bytes at `DW_AT_data_member_location = L`, Clang can
/// either mean an ordinary member starting at bit `L*8`, or an attribute-less
/// full-width bitfield starting anywhere in `[L*8, L*8+7]`. Hidden unnamed
/// bitfields can fill any non-negative gap before it. The forward pass tracks
/// the minimum possible end of the previous member; the backward pass tracks
/// the maximum end allowed by following anchors and the parent size. Only when
/// the feasible start interval collapses to exactly `L*8` is plain byte decoding
/// provably correct. Every other integral candidate is skipped.
fn prove_attr_less_layout(
    plans: &[LayoutMember],
    struct_size: u64,
    decisions: &mut [PlainDecision],
) -> bool {
    let Some(parent_bits) = struct_size.checked_mul(8) else {
        for (index, plan) in plans.iter().enumerate() {
            if let LayoutMember::Plain {
                integral_kind: IntegralKind::NonIntegral,
                ..
            } = plan
            {
                decisions[index] = PlainDecision::Plain;
            }
        }
        return false;
    };
    let count = plans.len();
    let mut prefix_min_end: Vec<Option<u64>> = vec![None; count];
    let mut state: Option<u64> = Some(0);
    let mut contradiction = false;
    for (index, plan) in plans.iter().enumerate() {
        prefix_min_end[index] = state;
        state = match plan {
            LayoutMember::ExplicitBitfield {
                field_start: Some(start),
                bit_width,
                ..
            } => start.checked_add(*bit_width),
            LayoutMember::ExplicitBitfield {
                field_start: None, ..
            }
            | LayoutMember::ZeroWidthBitfield
            | LayoutMember::Unknown => None,
            LayoutMember::Plain {
                byte_off,
                member_size,
                integral_kind,
                ..
            } => {
                let (Some(start_byte_bit), Some(size_bits)) =
                    (byte_off.checked_mul(8), member_size.checked_mul(8))
                else {
                    contradiction = true;
                    continue;
                };
                let Some(fixed_end) = start_byte_bit.checked_add(size_bits) else {
                    contradiction = true;
                    continue;
                };
                if matches!(integral_kind, IntegralKind::NonIntegral) {
                    if let Some(min_end) = state
                        && min_end > start_byte_bit
                    {
                        contradiction = true;
                    }
                    Some(fixed_end)
                } else {
                    match state {
                        Some(min_end) => {
                            let lowest_start = start_byte_bit.max(min_end);
                            if lowest_start <= start_byte_bit.saturating_add(7) {
                                lowest_start.checked_add(size_bits)
                            } else {
                                None
                            }
                        }
                        None => None,
                    }
                }
            }
        };
    }

    let mut suffix_max_end: Vec<Option<u64>> = vec![None; count];
    let mut limit: Option<u64> = Some(parent_bits);
    for index in (0..count).rev() {
        suffix_max_end[index] = limit;
        limit = match &plans[index] {
            LayoutMember::ExplicitBitfield {
                field_start: Some(start),
                ..
            } => Some(*start),
            LayoutMember::ExplicitBitfield {
                field_start: None, ..
            }
            | LayoutMember::ZeroWidthBitfield
            | LayoutMember::Unknown => None,
            LayoutMember::Plain {
                byte_off,
                member_size,
                integral_kind: IntegralKind::NonIntegral,
                ..
            } => {
                let Some(start_byte_bit) = byte_off.checked_mul(8) else {
                    contradiction = true;
                    continue;
                };
                let Some(end) = member_size
                    .checked_mul(8)
                    .and_then(|bits| start_byte_bit.checked_add(bits))
                else {
                    contradiction = true;
                    continue;
                };
                if let Some(max_end) = limit
                    && end > max_end
                {
                    contradiction = true;
                }
                Some(start_byte_bit)
            }
            LayoutMember::Plain {
                byte_off,
                member_size,
                integral_kind:
                    IntegralKind::SupportedIntegral
                    | IntegralKind::BoolCandidate
                    | IntegralKind::UnsupportedIntegral,
                ..
            } => {
                let (Some(start_byte_bit), Some(size_bits)) =
                    (byte_off.checked_mul(8), member_size.checked_mul(8))
                else {
                    contradiction = true;
                    continue;
                };
                match limit {
                    Some(max_end) if max_end >= size_bits => {
                        let highest_start =
                            start_byte_bit.saturating_add(7).min(max_end - size_bits);
                        if highest_start < start_byte_bit {
                            None
                        } else {
                            Some(highest_start)
                        }
                    }
                    _ => None,
                }
            }
        };
    }

    if contradiction {
        for (index, plan) in plans.iter().enumerate() {
            if let LayoutMember::Plain {
                integral_kind: IntegralKind::NonIntegral,
                ..
            } = plan
            {
                decisions[index] = PlainDecision::Plain;
            }
        }
        return false;
    }

    for (index, plan) in plans.iter().enumerate() {
        let LayoutMember::Plain {
            byte_off,
            member_size,
            integral_kind,
            ..
        } = plan
        else {
            continue;
        };
        if matches!(integral_kind, IntegralKind::NonIntegral) {
            decisions[index] = PlainDecision::Plain;
            continue;
        }
        let (Some(start_byte_bit), Some(size_bits)) =
            (byte_off.checked_mul(8), member_size.checked_mul(8))
        else {
            decisions[index] = PlainDecision::Skip;
            continue;
        };
        let feasible = match (prefix_min_end[index], suffix_max_end[index]) {
            (Some(min_end), Some(max_end)) if max_end >= size_bits => {
                let lowest = start_byte_bit.max(min_end);
                let highest = start_byte_bit.saturating_add(7).min(max_end - size_bits);
                if lowest <= highest {
                    Some((lowest, highest))
                } else {
                    None
                }
            }
            _ => None,
        };
        decisions[index] = match feasible {
            // The only layout consistent with every emitted anchor places this
            // member at exactly one bit position. Byte-aligned is an ordinary
            // member; a uniquely proven non-byte-aligned position is an
            // invisible full-width bitfield (never a cursor guess). Unsupported
            // integer storage is never emitted; booleans are never emitted as
            // a guessed bitfield either.
            Some((start, end)) if start == end => {
                if start == start_byte_bit {
                    match integral_kind {
                        IntegralKind::SupportedIntegral | IntegralKind::BoolCandidate => {
                            PlainDecision::Plain
                        }
                        IntegralKind::NonIntegral | IntegralKind::UnsupportedIntegral => {
                            PlainDecision::Skip
                        }
                    }
                } else {
                    match integral_kind {
                        IntegralKind::SupportedIntegral => PlainDecision::Bitfield(start),
                        IntegralKind::NonIntegral
                        | IntegralKind::BoolCandidate
                        | IntegralKind::UnsupportedIntegral => PlainDecision::Skip,
                    }
                }
            }
            _ => PlainDecision::Skip,
        };
    }
    matches!(state, Some(end) if end <= parent_bits)
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Fast integrity check before full ELF parsing (prevents reading half-written linker outputs).
pub fn validate_elf_bytes(bytes: &[u8]) -> Result<()> {
    if bytes.len() < 52 {
        return Err(SwdScopeError::ElfParse(
            "file too small to be a valid ELF binary".into(),
        ));
    }
    if &bytes[0..4] != b"\x7fELF" {
        return Err(SwdScopeError::ElfParse("missing ELF magic header".into()));
    }
    let class = bytes[4];
    let data = bytes[5];
    if class != 1 && class != 2 {
        return Err(SwdScopeError::ElfParse(format!(
            "unsupported ELF class {class}"
        )));
    }
    if data != 1 && data != 2 {
        return Err(SwdScopeError::ElfParse(format!(
            "unsupported ELF endianness {data}"
        )));
    }
    let is_le = data == 1;
    let (shoff, shentsize, shnum) = if class == 1 {
        let shoff = read_u32(bytes, 32, is_le) as u64;
        let shentsize = read_u16(bytes, 46, is_le) as u64;
        let shnum = read_u16(bytes, 48, is_le) as u64;
        (shoff, shentsize, shnum)
    } else {
        if bytes.len() < 64 {
            return Err(SwdScopeError::ElfParse("truncated ELF64 header".into()));
        }
        let shoff = read_u64(bytes, 40, is_le);
        let shentsize = read_u16(bytes, 58, is_le) as u64;
        let shnum = read_u16(bytes, 60, is_le) as u64;
        (shoff, shentsize, shnum)
    };
    if shoff > 0 && shnum > 0 {
        let table_end = shoff
            .checked_add(shentsize.saturating_mul(shnum))
            .ok_or_else(|| SwdScopeError::ElfParse("ELF section table overflow".into()))?;
        if table_end > bytes.len() as u64 {
            return Err(SwdScopeError::ElfParse(format!(
                "ELF appears truncated (section table ends at {table_end}, file len {})",
                bytes.len()
            )));
        }
    }
    // Confirm `object` can parse headers and sections cleanly.
    object::File::parse(bytes).map_err(|e| SwdScopeError::ElfParse(e.to_string()))?;
    Ok(())
}

fn read_u16(bytes: &[u8], off: usize, le: bool) -> u16 {
    let a = [bytes[off], bytes[off + 1]];
    if le {
        u16::from_le_bytes(a)
    } else {
        u16::from_be_bytes(a)
    }
}

fn read_u32(bytes: &[u8], off: usize, le: bool) -> u32 {
    let a = [bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]];
    if le {
        u32::from_le_bytes(a)
    } else {
        u32::from_be_bytes(a)
    }
}

fn read_u64(bytes: &[u8], off: usize, le: bool) -> u64 {
    let a: [u8; 8] = bytes[off..off + 8].try_into().unwrap();
    if le {
        u64::from_le_bytes(a)
    } else {
        u64::from_be_bytes(a)
    }
}

/// Parses an ELF file on disk into a hierarchical `SymbolTable`.
pub fn parse_elf_file(path: &Path) -> Result<SymbolTable> {
    let bytes = read_elf_file_limited(path)?;
    let mut table = parse_elf_bytes(&bytes)?;
    table.elf_path = Some(path.to_path_buf());
    Ok(table)
}

/// Zero-copy parses ELF + DWARF debug info bytes into a `SymbolTable`.
pub fn parse_elf_bytes(bytes: &[u8]) -> Result<SymbolTable> {
    if bytes.len() as u64 > MAX_ELF_FILE_BYTES {
        return Err(SwdScopeError::ElfParse(format!(
            "ELF input exceeds the {} MiB safety limit",
            MAX_ELF_FILE_BYTES / (1024 * 1024)
        )));
    }
    validate_elf_bytes(bytes)?;
    let file = object::File::parse(bytes).map_err(|e| SwdScopeError::ElfParse(e.to_string()))?;
    if file.kind() == ObjectKind::Relocatable {
        return Err(SwdScopeError::ElfParse(
            "relocatable ELF objects (.o) are not supported; link the firmware first".into(),
        ));
    }

    let (rt_endian, endian) = if file.is_little_endian() {
        (RunTimeEndian::Little, Endianness::Little)
    } else {
        (RunTimeEndian::Big, Endianness::Big)
    };

    // Collect memory regions from allocatable ELF sections to distinguish SRAM vs Flash/RO.
    let arch = file.architecture();
    // Only an explicit EABI build-attribute proof may enable the Cortex-M address
    // model. Architecture::Arm alone also matches application-class (A/R profile) ELFs.
    let is_arm_cortex_m = arch == Architecture::Arm && arm_attributes_confirm_m_profile(&file);
    let mut memory_regions = Vec::new();
    let mut ro_ranges: Vec<(u64, u64)> = Vec::new();
    let mut total_section_name_bytes = 0usize;
    for section in file.sections() {
        let size = section.size();
        let addr = section.address();
        if size == 0 {
            continue;
        }
        let writable = match section.flags() {
            SectionFlags::Elf { sh_flags, .. } => sh_flags.intersects(object::elf::SHF_WRITE),
            _ => matches!(
                section.kind(),
                SectionKind::Data | SectionKind::UninitializedData
            ),
        };
        let alloc = match section.flags() {
            SectionFlags::Elf { sh_flags, .. } => sh_flags.intersects(object::elf::SHF_ALLOC),
            _ => matches!(
                section.kind(),
                SectionKind::Text
                    | SectionKind::Data
                    | SectionKind::ReadOnlyData
                    | SectionKind::UninitializedData
            ),
        };
        if !alloc {
            continue;
        }
        // Name allocation is deliberately after the alloc filter and charged against a
        // strict budget: many section headers may share one arbitrarily long shstrtab name.
        // Check the raw name length before `String` allocation/lossy UTF-8 conversion;
        // a single huge shstrtab entry must not be able to allocate megabytes first.
        let raw_name = section.name_bytes().map_err(|e| {
            SwdScopeError::ElfParse(format!("failed to read ELF section name: {e}"))
        })?;
        if raw_name.len() > MAX_SECTION_NAME_BYTES {
            return Err(SwdScopeError::ElfParse(format!(
                "ELF section name is too long ({} bytes, limit {MAX_SECTION_NAME_BYTES})",
                raw_name.len()
            )));
        }
        let name_cow = String::from_utf8_lossy(raw_name);
        let name = name_cow.as_ref();
        total_section_name_bytes = total_section_name_bytes
            .checked_add(name.len())
            .ok_or_else(|| SwdScopeError::ElfParse("ELF section name budget overflow".into()))?;
        if total_section_name_bytes > MAX_TOTAL_SECTION_NAME_BYTES {
            return Err(SwdScopeError::ElfParse(format!(
                "ELF section names exceed the {} byte safety budget",
                MAX_TOTAL_SECTION_NAME_BYTES
            )));
        }
        let kind = classify_alloc_section(arch, is_arm_cortex_m, addr, size, writable)?;
        let end = addr.checked_add(size).ok_or_else(|| {
            SwdScopeError::ElfParse(format!(
                "ELF section '{}' has an overflowing address range",
                name
            ))
        })?;
        if !writable {
            ro_ranges.push((addr, end));
        }
        memory_regions.push(MemoryRegion {
            name: name.to_string(),
            start: addr,
            end,
            kind,
            writable,
        });
    }
    if is_arm_cortex_m {
        // Core now treats any non-empty project memory map as authoritative and only
        // grants reads inside explicit Sram regions. Keep standard Cortex-M SRAM usable
        // for ARM firmware that has no writable allocatable sections (e.g. .bss-only).
        if !memory_regions
            .iter()
            .any(|region| region.kind == MemoryRegionKind::Sram)
        {
            memory_regions.push(MemoryRegion {
                name: "CORTEX_M_DEFAULT_SRAM".into(),
                start: swdscope_core::CORTEX_M_SRAM_START,
                end: swdscope_core::CORTEX_M_SRAM_END,
                kind: MemoryRegionKind::Sram,
                writable: true,
            });
        }
    } else {
        // Non-ARM and unconfirmed ARM profile allocatable sections are never classified
        // as Sram/Flash. The guard makes the region list non-empty so core disables its
        // Cortex-M SRAM fallback.
        // It is Unknown (grants no read/write permission) but must be `writable: true`:
        // `is_write_permitted` denies overlaps with any non-writable region, and a
        // whole-address-space guard with `writable: false` would veto writes even to
        // explicitly trusted project Sram on non-ARM targets.
        memory_regions.push(MemoryRegion {
            name: "UNCLASSIFIED_ARCH_GUARD".into(),
            start: 0,
            end: u64::MAX,
            kind: MemoryRegionKind::Unknown,
            writable: true,
        });
    }

    // Build ELF symbol table map (name -> entries) as fallback / cross-check / binding
    // evidence. Keep bounded entries for a name because each CU's file-local static
    // appears as a separate STB_LOCAL symbol with the same name and a different address.
    // Every visited symbol, collected entry, and copied name byte is charged to a hard
    // budget before allocation so a dense symbol table cannot amplify 130 MiB to GBs.
    let mut elf_sym_addrs: HashMap<String, Vec<ElfSymInfo>> = HashMap::new();
    let mut symbol_visits = 0usize;
    let mut symbol_entries = 0usize;
    let mut symbol_name_bytes = 0usize;
    // Static tables carry local statics and ordinary globals; dynamic tables are the
    // only symbol source in stripped shared objects. Both share the same budgets.
    for sym in file.symbols().chain(file.dynamic_symbols()) {
        symbol_visits = symbol_visits
            .checked_add(1)
            .ok_or_else(|| SwdScopeError::ElfParse("ELF symbol visit counter overflow".into()))?;
        if symbol_visits > MAX_ELF_SYMBOL_VISITS {
            return Err(SwdScopeError::ElfParse(format!(
                "ELF symbol table has more than {MAX_ELF_SYMBOL_VISITS} symbols; refusing an unbounded scan"
            )));
        }
        if (sym.kind() == SymbolKind::Data || sym.kind() == SymbolKind::Unknown)
            && let Ok(name) = sym.name()
            && !name.is_empty()
            && sym.address() != 0
        {
            if name.len() > MAX_ELF_SYMBOL_NAME_BYTES {
                return Err(SwdScopeError::ElfParse(format!(
                    "ELF symbol name is too long ({} bytes, limit {MAX_ELF_SYMBOL_NAME_BYTES})",
                    name.len()
                )));
            }
            symbol_name_bytes = symbol_name_bytes.checked_add(name.len()).ok_or_else(|| {
                SwdScopeError::ElfParse("ELF symbol name byte counter overflow".into())
            })?;
            if symbol_name_bytes > MAX_ELF_SYMBOL_TOTAL_NAME_BYTES {
                return Err(SwdScopeError::ElfParse(format!(
                    "ELF symbol names exceed the {MAX_ELF_SYMBOL_TOTAL_NAME_BYTES}-byte safety budget"
                )));
            }
            symbol_entries = symbol_entries.checked_add(1).ok_or_else(|| {
                SwdScopeError::ElfParse("ELF symbol entry counter overflow".into())
            })?;
            if symbol_entries > MAX_ELF_SYMBOL_ENTRIES {
                return Err(SwdScopeError::ElfParse(format!(
                    "ELF symbol table has more than {MAX_ELF_SYMBOL_ENTRIES} addressable data symbols; refusing to retain them all"
                )));
            }
            elf_sym_addrs
                .entry(name.to_string())
                .or_default()
                .push(ElfSymInfo {
                    address: sym.address(),
                    size: sym.size(),
                    is_local: sym.is_local(),
                });
        }
    }
    for entries in elf_sym_addrs.values_mut() {
        // Lookup by (name, address) is frequent while walking DWARF. Keep the table
        // sorted so that lookup is logarithmic instead of quadratic when many static
        // variables share one name. For duplicate (name,address) entries prefer the
        // global binding over a local alias.
        entries.sort_by_key(|entry| (entry.address, entry.is_local));
        entries.dedup_by_key(|entry| entry.address);
    }

    // A non-empty .debug_info means DWARF is authoritative. Structural DWARF errors are
    // hard failures and a DWARF build with zero globals must not fall back to .symtab.
    let has_dwarf = file
        .section_by_name(".debug_info")
        .is_some_and(|section| section.size() > 0);

    // Load DWARF sections zero-copy. Decompression errors must never silently degrade to
    // the untyped .symtab fallback: that path can mis-type floats as integers and would
    // let live tuning write garbage into the target.
    let mut total_dwarf_bytes = 0u64;
    let mut dwarf_budget_error: Option<String> = None;
    let mut load_section = |id: SectionId| -> std::result::Result<Cow<'_, [u8]>, gimli::Error> {
        match file.section_by_name(id.name()) {
            Some(sec) => {
                let result = (|| -> std::result::Result<Cow<'_, [u8]>, String> {
                    let compressed = sec.compressed_data().map_err(|e| {
                        format!("failed to read DWARF section '{}': {e}", id.name())
                    })?;
                    let remaining_budget = MAX_TOTAL_DWARF_BYTES.saturating_sub(total_dwarf_bytes);
                    let data = decompress_dwarf_section(id.name(), compressed, remaining_budget)?;
                    account_dwarf_section(data.len() as u64, &mut total_dwarf_bytes)?;
                    Ok(data)
                })();
                match result {
                    Ok(data) => Ok(data),
                    Err(msg) => {
                        dwarf_budget_error = Some(msg);
                        Err(gimli::Error::Io)
                    }
                }
            }
            None => Ok(Cow::Borrowed(&[])),
        }
    };
    let owned_sections = gimli::DwarfSections::load(&mut load_section).map_err(|e| {
        SwdScopeError::ElfParse(if let Some(msg) = dwarf_budget_error {
            msg
        } else {
            format!("DWARF load/decompression error: {e} (try rebuilding without -gz)")
        })
    })?;
    let dwarf = owned_sections.borrow(|s| EndianSlice::new(s.as_ref(), rt_endian));

    let mut roots: Vec<SymbolNode> = Vec::new();
    let mut seen_key: HashSet<(String, u64)> = HashSet::new();

    // First pass: parse all compile units.
    let mut units_raw: Vec<(Arc<str>, ScopedSymbol)> = Vec::new();
    let mut ctx = ParseCtx {
        dwarf: &dwarf,
        endian,
        ro_ranges: &ro_ranges,
        elf_sym_addrs: &elf_sym_addrs,
        scope_visits: 0,
        variables_emitted: 0,
        ast_budget_used: 0,
        name_bytes_used: 0,
        limit_exceeded: false,
        spec_decls: HashMap::new(),
        variable_occurrences: HashMap::new(),
        scope_key_cache: HashMap::new(),
        strict_attr_less_layout: true,
    };
    let mut units = dwarf.units();
    let mut cu_identity_counts: HashMap<String, usize> = HashMap::new();
    loop {
        let header = units
            .next()
            .map_err(|e| SwdScopeError::ElfParse(format!("corrupt DWARF unit header: {e}")))?;
        let Some(header) = header else {
            break;
        };
        let unit = dwarf
            .unit(header)
            .map_err(|e| SwdScopeError::ElfParse(format!("corrupt DWARF unit: {e}")))?;
        if let Some(dwo_name) = ctx
            .split_dwarf_skeleton_name(&unit)
            .map_err(|e| SwdScopeError::ElfParse(format!("corrupt DWARF split-unit header: {e}")))?
        {
            return Err(SwdScopeError::ElfParse(format!(
                "split DWARF is not supported: this ELF references external .dwo file '{dwo_name}'. Rebuild without -gsplit-dwarf (or link the .dwo data into the ELF)"
            )));
        }
        let cu_identity =
            extract_cu_identity(&dwarf, &unit, &mut ctx.name_bytes_used).map_err(|e| {
                SwdScopeError::ElfParse(format!("corrupt DWARF compile-unit identity: {e}"))
            })?;
        let cu_label: Arc<str> = cu_identity
            .map_or_else(
                || Ok(Arc::<str>::from("")),
                |(file, id)| -> PResult<Arc<str>> {
                    ctx.consume_name_bytes(
                        file.len()
                            .saturating_mul(3)
                            .saturating_add(id.len().saturating_mul(3)),
                    )?;
                    let occurrence = cu_identity_counts.entry(id.clone()).or_insert(0);
                    ctx.consume_name_bytes(id.len())?;
                    let label = build_cu_label(&file, &id, *occurrence);
                    ctx.consume_name_bytes(label.len().saturating_mul(2))?;
                    *occurrence += 1;
                    Ok(Arc::<str>::from(label))
                },
            )
            .map_err(|e| {
                SwdScopeError::ElfParse(format!("corrupt DWARF compile-unit identity: {e}"))
            })?;
        let cu_vars = ctx.parse_unit_variables(&unit).map_err(|e| {
            SwdScopeError::ElfParse(format!("corrupt DWARF in CU '{}': {e}", cu_label.as_ref()))
        })?;
        if ctx.limit_exceeded {
            return Err(SwdScopeError::ElfParse(format!(
                "DWARF structural limits exceeded (structural visit budget for scope nesting/visits, >{MAX_SYMBOL_ROOTS} global variables, or >{MAX_TOTAL_AST_NODES} expanded AST/type budget entries)"
            )));
        }
        for symbol in cu_vars {
            let key = (symbol.node.canonical_path.clone(), symbol.node.address);
            if seen_key.insert(key) {
                units_raw.push((Arc::clone(&cu_label), symbol));
            }
        }
    }

    if !units_raw.is_empty() {
        // Resolve canonical-path collisions deterministically. A unique STB_GLOBAL symbol
        // keeps its original source path. Every colliding local/static/unknown symbol gets
        // a scope-qualified path (lexical blocks, overload linkage, or CU label).
        // Ordered map: path assignment must not depend on randomized HashMap iteration.
        let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (index, (_, symbol)) in units_raw.iter().enumerate() {
            groups
                .entry(symbol.node.canonical_path.clone())
                .or_default()
                .push(index);
        }
        let mut keep_indices: HashSet<usize> = HashSet::new();
        let mut used_paths: HashSet<String> = HashSet::new();
        for (path, indices) in &groups {
            if indices.len() == 1 {
                keep_indices.insert(indices[0]);
                used_paths.insert(path.clone());
            } else {
                let globals: Vec<usize> = indices
                    .iter()
                    .copied()
                    .filter(|&index| units_raw[index].1.binding == SymbolBinding::Global)
                    .collect();
                if globals.len() == 1 {
                    keep_indices.insert(globals[0]);
                    used_paths.insert(path.clone());
                }
            }
        }
        for (path, indices) in &groups {
            if indices.len() <= 1 {
                continue;
            }
            // First try source/lexical scopes for every non-kept member. Distinct
            // lexical blocks can disambiguate within one CU without any CU prefix
            // (`f::block0::x` / `f::block1::x`). Any localized base that is still
            // ambiguous (e.g. two CUs each declaring `helper::blk`) must be prefixed
            // with the stable CU label for *all* its members; never let link order
            // pick one member to keep the bare path.
            let mut pending: Vec<(usize, String)> = Vec::new();
            for &index in indices {
                if keep_indices.contains(&index) {
                    continue;
                }
                let (_, symbol) = &units_raw[index];
                let canonical_base = symbol.node.canonical_path.clone();
                let canonical_has_scope = symbol.scope_key.as_ref().is_some_and(|scope| {
                    canonical_base
                        .strip_prefix(scope.as_ref())
                        .is_some_and(|rest| rest.starts_with("::"))
                });
                let base = match (&symbol.scope_key, canonical_has_scope) {
                    (Some(scope), false) => {
                        ctx.consume_name_bytes(
                            scope
                                .len()
                                .saturating_add(symbol.raw_name.len())
                                .saturating_add(2),
                        )
                        .map_err(SwdScopeError::ElfParse)?;
                        format!("{scope}::{}", symbol.raw_name)
                    }
                    _ => canonical_base,
                };
                pending.push((index, base));
            }
            let mut base_counts: HashMap<String, usize> = HashMap::new();
            for (_, base) in &pending {
                ctx.consume_name_bytes(base.len().saturating_add(std::mem::size_of::<String>()))
                    .map_err(SwdScopeError::ElfParse)?;
                *base_counts.entry(base.clone()).or_insert(0) += 1;
            }
            for (index, base) in pending {
                let (cu_label, symbol) = &mut units_raw[index];
                let label_needed =
                    base_counts.get(&base).copied().unwrap_or(0) > 1 || used_paths.contains(&base);
                let use_label = label_needed && !cu_label.is_empty();
                let mut candidate = if use_label {
                    ctx.consume_name_bytes(
                        cu_label.len().saturating_add(base.len()).saturating_add(2),
                    )
                    .map_err(SwdScopeError::ElfParse)?;
                    format!("{}::{}", cu_label.as_ref(), base)
                } else {
                    base.clone()
                };
                if candidate.is_empty() {
                    candidate = path.clone();
                }
                let mut suffix = 2usize;
                while used_paths.contains(&candidate) {
                    // Charge every probe before allocating. Only stable CU/scope/ordinal
                    // evidence is used; addresses must never enter a canonical path.
                    ctx.consume_name_bytes(
                        base.len().saturating_add(cu_label.len()).saturating_add(24),
                    )
                    .map_err(SwdScopeError::ElfParse)?;
                    candidate = if use_label {
                        format!("{}::{base}#{suffix}", cu_label.as_ref())
                    } else {
                        format!("{base}#{suffix}")
                    };
                    suffix += 1;
                    if suffix > 1_000_000 {
                        return Err(SwdScopeError::ElfParse(format!(
                            "unable to assign a unique canonical path for colliding symbol '{path}'"
                        )));
                    }
                }
                ctx.consume_name_bytes(candidate.len().saturating_mul(2))
                    .map_err(SwdScopeError::ElfParse)?;
                used_paths.insert(candidate.clone());
                rename_root_node(&mut symbol.node, &candidate);
            }
        }
        for (_, symbol) in units_raw {
            roots.push(symbol.node);
        }
    }

    // If the ELF has no DWARF at all, expose `.symtab` data symbols as read-only raw values.
    // If DWARF exists, it is authoritative even when it declares zero globals.
    // Sizes alone cannot distinguish float/int/pointers, so these symbols MUST NOT be
    // live-tuned through a type-based write path.
    if roots.is_empty() && !has_dwarf && !elf_sym_addrs.is_empty() {
        for (name, infos) in &elf_sym_addrs {
            let Some(info) = infos.first() else {
                continue;
            };
            if roots.len() >= MAX_SYMBOL_ROOTS {
                return Err(SwdScopeError::ElfParse(format!(
                    "ELF .symtab has more than {MAX_SYMBOL_ROOTS} candidate data symbols"
                )));
            }
            if name.starts_with('$') || name.starts_with("__") {
                continue;
            }
            let spec = match info.size {
                1 => ScalarSpec::U8,
                2 => ScalarSpec::U16,
                4 => ScalarSpec::U32,
                8 => ScalarSpec::U64,
                _ => continue,
            };
            let var = WatchVariable {
                canonical_path: name.clone(),
                address: info.address,
                endian,
                value_type: spec,
                read_only: true,
                enum_variants: None,
                unit: None,
                scale: 1.0,
                offset: 0.0,
            };
            roots.push(SymbolNode {
                name: name.clone(),
                canonical_path: name.clone(),
                type_name: format!("{} (raw, untyped)", spec.type_label()),
                address: info.address,
                kind: SymbolNodeKind::Scalar(var),
            });
        }
    }

    roots.sort_by(|a, b| a.canonical_path.cmp(&b.canonical_path));
    let mut all_paths = HashSet::new();
    for root in &roots {
        validate_unique_canonical_paths(root, &mut all_paths)
            .map_err(|e| SwdScopeError::ElfParse(format!("duplicate symbol path: {e}")))?;
    }

    let mut table = SymbolTable {
        elf_path: None,
        endian,
        roots,
        flat_scalars: Default::default(),
        memory_regions,
    };
    table
        .try_rebuild_index(DEFAULT_EAGER_ARRAY_INDEX_LIMIT)
        .map_err(|e| {
            SwdScopeError::ElfParse(format!("symbol table index exceeds its safety budget: {e}"))
        })?;
    Ok(table)
}

fn is_addr_in_ranges(addr: u64, ranges: &[(u64, u64)]) -> bool {
    ranges
        .iter()
        .any(|(start, end)| addr >= *start && addr < *end)
}

fn validate_unique_canonical_paths(node: &SymbolNode, seen: &mut HashSet<String>) -> PResult<()> {
    if !seen.insert(node.canonical_path.clone()) {
        return Err(format!(
            "duplicate canonical_path '{}'",
            node.canonical_path
        ));
    }
    match &node.kind {
        SymbolNodeKind::Scalar(var) => {
            if var.canonical_path != node.canonical_path && !seen.insert(var.canonical_path.clone())
            {
                return Err(format!(
                    "duplicate scalar canonical_path '{}'",
                    var.canonical_path
                ));
            }
        }
        SymbolNodeKind::Struct { children } => {
            for child in children {
                validate_unique_canonical_paths(child, seen)?;
            }
        }
        SymbolNodeKind::Array(desc) => {
            if desc.canonical_path != node.canonical_path
                && !seen.insert(desc.canonical_path.clone())
            {
                return Err(format!(
                    "duplicate array canonical_path '{}'",
                    desc.canonical_path
                ));
            }
            validate_unique_canonical_paths(&desc.element_template, seen)?;
        }
    }
    Ok(())
}

fn extract_cu_identity(
    dwarf: &Dwarf<Reader<'_>>,
    unit: &Unit<Reader<'_>>,
    name_budget: &mut usize,
) -> PResult<Option<(String, String)>> {
    let mut entries = unit.entries();
    let Some((_, entry)) = entries
        .next_dfs()
        .map_err(|e| format!("malformed DWARF compile-unit root entry: {e}"))?
    else {
        return Ok(None);
    };
    let Some(name_attr) = entry
        .attr_value(gimli::DW_AT_name)
        .map_err(|e| format!("malformed DW_AT_name on DWARF compile unit: {e}"))?
    else {
        return Ok(None);
    };
    let name_reader = dwarf
        .attr_string(unit, name_attr)
        .map_err(|e| format!("malformed DWARF compile-unit DW_AT_name string: {e}"))?;
    let comp_reader = match entry
        .attr_value(gimli::DW_AT_comp_dir)
        .map_err(|e| format!("malformed DW_AT_comp_dir on DWARF compile unit: {e}"))?
    {
        Some(attr) => Some(
            dwarf
                .attr_string(unit, attr)
                .map_err(|e| format!("malformed DWARF compile-unit DW_AT_comp_dir string: {e}"))?,
        ),
        None => None,
    };
    // Check the raw DWARF byte lengths *before* UTF-8 conversion: lossy
    // conversion would expand every invalid byte to a 3-byte U+FFFD and could
    // allocate hundreds of MiB from a tiny compressed section before the cap.
    let raw_len = name_reader.len();
    let comp_len = comp_reader.as_ref().map_or(0, |r| r.len());
    if raw_len > MAX_CU_NAME_BYTES || comp_len > MAX_CU_NAME_BYTES {
        return Err(format!(
            "compile-unit name/comp_dir exceeds the {MAX_CU_NAME_BYTES}-byte per-name safety limit"
        ));
    }
    let raw = name_reader
        .to_string()
        .map_err(|_| "compile-unit DW_AT_name is not valid UTF-8".to_string())?;
    let comp_owned = match &comp_reader {
        Some(reader) => Some(
            reader
                .to_string()
                .map_err(|_| "compile-unit DW_AT_comp_dir is not valid UTF-8".to_string())?,
        ),
        None => None,
    };
    // Charge all intermediate/owned copies made below (UTF-8 normalisation, path
    // normalisation, source identity, sanitized label, occurrence key and error text).
    consume_name_budget(
        name_budget,
        raw_len
            .saturating_mul(8)
            .saturating_add(comp_len.saturating_mul(8)),
    )?;
    // EndianSlice::to_string() validates UTF-8 in place and borrows the slice,
    // so these are zero-copy views into the already-budgeted DWARF sections.
    let raw_ref: &str = raw;
    let comp_ref: &str = comp_owned.unwrap_or("");
    let file_name = Path::new(raw_ref)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| raw_ref.to_owned());
    let identity = stable_source_identity(raw_ref, comp_ref);
    consume_name_budget(name_budget, file_name.len().saturating_add(identity.len()))?;
    Ok(Some((file_name, identity)))
}

/// Builds a source identity from the compiler-provided relative source name.
/// Absolute build roots are deliberately excluded where possible so Debug →
/// Release rebuilds and moved worktrees keep the same canonical CU label.
fn normalize_dwarf_path(path: &str) -> String {
    let raw = path.replace('\\', "/");
    let bytes = raw.as_bytes();
    let drive =
        bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/';
    let unix_abs = bytes.first() == Some(&b'/');
    let unc = raw.starts_with("//");
    let absolute = drive || unix_abs;
    let mut components: Vec<&str> = Vec::new();
    let remainder = if drive {
        &raw[3..]
    } else if unix_abs {
        &raw[1..]
    } else {
        &raw[..]
    };
    for part in remainder.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            if components.last().is_some_and(|last| *last != "..") {
                components.pop();
            } else if !absolute {
                components.push(part);
            }
            continue;
        }
        components.push(part);
    }
    let joined = components.join("/");
    if drive {
        format!("{}:/{}", (bytes[0] as char).to_ascii_lowercase(), joined)
    } else if unc {
        format!("//{joined}")
    } else if unix_abs {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

fn dwarf_path_is_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.first() == Some(&b'/')
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\'))
}

/// Canonical source identity built from DW_AT_name and DW_AT_comp_dir. The old
/// basename-only fallback collapsed distinct directories and let link order swap
/// bindings; a lexically normalized full path is stable for a fixed source tree.
fn stable_source_identity(raw_name: &str, comp_dir: &str) -> String {
    let raw = raw_name.replace('\\', "/");
    let comp = comp_dir.replace('\\', "/");
    if raw.is_empty() {
        return normalize_dwarf_path(&comp);
    }
    if dwarf_path_is_absolute(&raw) || comp.is_empty() {
        normalize_dwarf_path(&raw)
    } else {
        normalize_dwarf_path(&format!("{comp}/{raw}"))
    }
}

/// Creates a readable CU prefix from the source identity and only the
/// occurrence count among CUs with that exact identity. Adding/removing
/// unrelated compilation units therefore does not rename existing variables.
fn build_cu_label(file_name: &str, source_identity: &str, occurrence: usize) -> String {
    let sanitized: String = file_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let identity = format!("{source_identity}\0{occurrence}");
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in identity.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{sanitized}_{hash:016x}")
}

fn rename_root_node(node: &mut SymbolNode, new_root: &str) {
    let old_prefix = node.canonical_path.clone();
    node.name = new_root.to_string();
    rename_prefix_recursive(node, &old_prefix, new_root);
}

fn rename_prefix_recursive(node: &mut SymbolNode, old_prefix: &str, new_prefix: &str) {
    if let Some(rest) = node.canonical_path.strip_prefix(old_prefix) {
        node.canonical_path = format!("{new_prefix}{rest}");
    }
    match &mut node.kind {
        SymbolNodeKind::Scalar(v) => {
            if let Some(rest) = v.canonical_path.strip_prefix(old_prefix) {
                v.canonical_path = format!("{new_prefix}{rest}");
            }
        }
        SymbolNodeKind::Struct { children } => {
            for c in children {
                rename_prefix_recursive(c, old_prefix, new_prefix);
            }
        }
        SymbolNodeKind::Array(desc) => {
            if let Some(rest) = desc.canonical_path.strip_prefix(old_prefix) {
                desc.canonical_path = format!("{new_prefix}{rest}");
            }
            rename_prefix_recursive(&mut desc.element_template, old_prefix, new_prefix);
        }
    }
}

/// Scope/name metadata of a DWARF declaration that a concrete variable or
/// subprogram can refer to with `DW_AT_specification` / `DW_AT_abstract_origin`.
/// Only declarations actually referenced by such a reference are retained.
#[derive(Debug, Default)]
struct SpecDecl {
    scope: Arc<Vec<String>>,
    name: Option<String>,
    linkage_name: Option<String>,
}

struct ParseCtx<'a> {
    dwarf: &'a Dwarf<Reader<'a>>,
    endian: Endianness,
    ro_ranges: &'a [(u64, u64)],
    elf_sym_addrs: &'a HashMap<String, Vec<ElfSymInfo>>,
    scope_visits: usize,
    variables_emitted: usize,
    ast_budget_used: usize,
    name_bytes_used: usize,
    limit_exceeded: bool,
    /// Referenced declaration DIEs of the current unit: enclosing named scope and,
    /// for subprogram declarations, name/linkage used by concrete definitions.
    spec_decls: HashMap<UnitOffset, Arc<SpecDecl>>,
    /// Per-unit `(scope_key, raw_name)` ordinal. Two block statics emitted by Clang
    /// directly under one subprogram get `blk` and `blk#2` instead of an address hash.
    variable_occurrences: HashMap<(Option<Arc<str>>, String), usize>,
    /// Interned `scope.join("::")` strings. Thousands of variables in one long
    /// namespace share one allocation instead of retaining a copy per variable.
    scope_key_cache: HashMap<Vec<String>, Arc<str>>,
    /// Only Clang <= 10 omitted DW_AT_bit_size/DW_AT_bit_offset for some
    /// full-width bitfields. Modern GCC/Clang explicit byte offsets must be kept.
    strict_attr_less_layout: bool,
}

/// Raw member layout collected before deciding which attribute-less integral
/// members are provably byte-aligned. Clang <= 10 can omit both the DIE of an
/// unnamed bitfield and the bit-size attributes of a full-storage-width
/// bitfield, so the emitted attributes alone are not enough to trust every
/// integer member.
enum LayoutMember {
    ExplicitBitfield {
        node: Option<SymbolNode>,
        field_start: Option<u64>,
        bit_width: u64,
    },
    ZeroWidthBitfield,
    Plain {
        offset: UnitOffset,
        member_type: UnitOffset,
        member_name: String,
        member_path: String,
        byte_off: u64,
        member_size: u64,
        integral_kind: IntegralKind,
    },
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IntegralKind {
    /// Floats, pointers, aggregates and arrays have a fixed byte address.
    NonIntegral,
    /// Supported scalar integer or enum with a supported integer underlying type.
    SupportedIntegral,
    /// Boolean storage: a movable candidate, but never emitted as a guessed bitfield.
    BoolCandidate,
    /// Integer-like storage the core cannot represent safely (for example
    /// integers wider than 64 bits, UTF character types or malformed
    /// boolean/enum types).
    /// It constrains neighbours but is never emitted.
    UnsupportedIntegral,
}

#[derive(Debug, Clone, Copy)]
enum PlainDecision {
    Plain,
    Bitfield(u64),
    Skip,
}

impl<'a> ParseCtx<'a> {
    /// Consumes `count` units from the single global type/AST expansion budget.
    /// Returns `false` (and latches `limit_exceeded`) when the budget is exhausted.
    fn consume_ast_budget(&mut self, count: usize) -> bool {
        if self.limit_exceeded {
            return false;
        }
        let Some(next) = self.ast_budget_used.checked_add(count) else {
            self.limit_exceeded = true;
            return false;
        };
        if next > MAX_TOTAL_AST_NODES {
            self.limit_exceeded = true;
            return false;
        }
        self.ast_budget_used = next;
        true
    }

    fn consume_name_bytes(&mut self, bytes: usize) -> PResult<()> {
        consume_name_budget(&mut self.name_bytes_used, bytes)
    }
}

fn consume_name_budget(name_bytes_used: &mut usize, bytes: usize) -> PResult<()> {
    let next = name_bytes_used
        .checked_add(bytes)
        .ok_or_else(|| "DWARF name/canonical-path byte budget overflow".to_string())?;
    if next > MAX_NAME_COPY_BYTES {
        return Err(format!(
            "DWARF name/canonical-path expansion exceeds the {MAX_NAME_COPY_BYTES}-byte safety budget"
        ));
    }
    *name_bytes_used = next;
    Ok(())
}

impl<'a> ParseCtx<'a> {
    fn producer_omits_implicit_bitfields(&mut self, unit: &Unit<Reader<'a>>) -> PResult<bool> {
        let mut entries = unit.entries();
        let Some((_, root)) = entries
            .next_dfs()
            .map_err(|e| format!("failed to read DWARF unit root: {e}"))?
        else {
            return Ok(true);
        };
        let Some(attr) = root
            .attr_value(gimli::DW_AT_producer)
            .map_err(|e| format!("failed to read DW_AT_producer: {e}"))?
        else {
            return Ok(true);
        };
        let producer_reader = self
            .dwarf
            .attr_string(unit, attr)
            .map_err(|e| format!("invalid DW_AT_producer string: {e}"))?;
        let producer_len = producer_reader.len();
        if producer_len > MAX_CU_NAME_BYTES {
            // Treat an implausibly large producer as unknown and retain the
            // conservative layout proof instead of allocating a lossy/lowercase
            // copy of up to the full .debug_str section.
            return Ok(true);
        }
        self.consume_name_bytes(producer_len.saturating_mul(2))?;
        let producer = producer_reader.to_string_lossy().to_ascii_lowercase();
        if let Some(pos) = producer.find("clang version ") {
            let version = producer[pos + "clang version ".len()..]
                .split('.')
                .next()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            return Ok(version > 0 && version <= 10);
        }
        // GCC and Rust emit explicit bitfield attributes. Unknown/synthetic
        // producers keep the conservative proof: it is only skipped for a
        // positively recognized modern compiler.
        Ok(!(producer.contains("gnu c")
            || producer.contains("rustc")
            || producer.contains("clang")))
    }

    fn split_dwarf_skeleton_name(&self, unit: &Unit<Reader<'a>>) -> PResult<Option<String>> {
        let mut entries = unit.entries();
        let Some((_, root)) = entries
            .next_dfs()
            .map_err(|e| format!("failed to read DWARF unit root: {e}"))?
        else {
            return Ok(None);
        };
        for attr_name in [gimli::DW_AT_dwo_name, gimli::DW_AT_GNU_dwo_name] {
            if let Some(attr) = root
                .attr_value(attr_name)
                .map_err(|e| format!("failed to read {:?}: {e}", attr_name))?
            {
                let name_reader = self
                    .dwarf
                    .attr_string(unit, attr)
                    .map_err(|e| format!("invalid dwo name string: {e}"))?;
                if name_reader.len() > MAX_CU_NAME_BYTES {
                    return Err(format!(
                        "split DWARF dwo name exceeds the {MAX_CU_NAME_BYTES}-byte limit"
                    ));
                }
                let name = name_reader.to_string_lossy().into_owned();
                return Ok(Some(name));
            }
        }
        Ok(None)
    }

    fn parse_unit_variables(&mut self, unit: &Unit<Reader<'a>>) -> PResult<Vec<ScopedSymbol>> {
        self.variable_occurrences.clear();
        self.strict_attr_less_layout = self.producer_omits_implicit_bitfields(unit)?;
        self.spec_decls = self.collect_referenced_declarations(unit)?;
        if self.limit_exceeded {
            return Ok(Vec::new());
        }
        let mut results = Vec::new();
        let mut tree = unit
            .entries_tree(None)
            .map_err(|e| format!("failed to build DWARF entry tree: {e}"))?;
        let root = tree
            .root()
            .map_err(|e| format!("failed to read DWARF root entry: {e}"))?;
        self.walk_scope_children(unit, root, &[], &[], false, 0, &mut results)?;
        Ok(results)
    }

    fn consume_scope_visit(&mut self) -> bool {
        if self.limit_exceeded {
            return false;
        }
        let Some(next) = self.scope_visits.checked_add(1) else {
            self.limit_exceeded = true;
            return false;
        };
        if next > MAX_SCOPE_VISITS {
            self.limit_exceeded = true;
            return false;
        }
        self.scope_visits = next;
        true
    }

    /// Collects enclosing named scopes and subprogram names/linkage only for DIEs that
    /// are actually referenced by `DW_AT_specification` / `DW_AT_abstract_origin`.
    /// Cloning the scope stack for every variable declaration in a CU is an
    /// attacker-controlled amplification (thousands of globals inside one very long
    /// namespace); unreferenced declarations are never materialized here. Entries,
    /// visits and copied name bytes are charged to the parser's global budgets.
    fn collect_referenced_declarations(
        &mut self,
        unit: &Unit<Reader<'a>>,
    ) -> PResult<HashMap<UnitOffset, Arc<SpecDecl>>> {
        let mut result = HashMap::new();
        let mut targets: HashSet<UnitOffset> = HashSet::new();
        let mut cursor = unit.entries();
        while let Some((_delta_depth, entry)) = cursor
            .next_dfs()
            .map_err(|e| format!("malformed DWARF entries while finding specifications: {e}"))?
        {
            if !self.consume_scope_visit() {
                return Ok(HashMap::new());
            }
            if matches!(
                entry.tag(),
                gimli::DW_TAG_variable | gimli::DW_TAG_member | gimli::DW_TAG_subprogram
            ) {
                for attr_name in [gimli::DW_AT_specification, gimli::DW_AT_abstract_origin] {
                    if let Some(target) = self.resolve_unit_attr_ref(unit, entry, attr_name)?
                        && targets.insert(target)
                        && !self.consume_ast_budget(1)
                    {
                        return Ok(HashMap::new());
                    }
                }
            }
        }
        if targets.is_empty() || self.limit_exceeded {
            return Ok(result);
        }

        let mut cursor = unit.entries();
        let mut depth: isize = 0;
        // One slot per currently open DIE; only named scopes carry a string, so
        // anonymous lexical blocks and type DIEs cost no allocation.
        let mut stack: Vec<Option<String>> = Vec::new();
        while let Some((delta_depth, entry)) = cursor
            .next_dfs()
            .map_err(|e| format!("malformed DWARF entries while collecting scopes: {e}"))?
        {
            if !self.consume_scope_visit() {
                return Ok(HashMap::new());
            }
            depth = depth
                .checked_add(delta_depth)
                .ok_or_else(|| "DWARF entry depth overflows".to_string())?;
            let depth_usize = usize::try_from(depth)
                .map_err(|_| "DWARF entry depth became negative".to_string())?;
            if depth_usize > MAX_SCOPE_DEPTH * 4 + 16 {
                return Err("DWARF entry nesting exceeds the scope collection limit".to_string());
            }
            stack.truncate(depth_usize);
            if stack.len() != depth_usize {
                return Err("malformed DWARF entry depth sequence".to_string());
            }
            if targets.contains(&entry.offset()) {
                let scope_strings: usize = stack
                    .iter()
                    .flatten()
                    .fold(0usize, |sum, s| sum.saturating_add(s.len()));
                let scope_slots = stack
                    .iter()
                    .filter(|slot| slot.is_some())
                    .count()
                    .saturating_mul(std::mem::size_of::<String>());
                self.consume_name_bytes(
                    scope_strings
                        .saturating_add(scope_slots)
                        .saturating_add(std::mem::size_of::<SpecDecl>() + 48),
                )?;
                if !self.consume_ast_budget(1) {
                    return Ok(HashMap::new());
                }
                let (name, linkage_name) = if entry.tag() == gimli::DW_TAG_subprogram {
                    (
                        self.attr_string(unit, entry, gimli::DW_AT_name)?,
                        self.attr_string(unit, entry, gimli::DW_AT_linkage_name)?,
                    )
                } else {
                    (None, None)
                };
                let scope: Vec<String> = stack.iter().filter_map(Clone::clone).collect();
                result.insert(
                    entry.offset(),
                    Arc::new(SpecDecl {
                        scope: Arc::new(scope),
                        name,
                        linkage_name,
                    }),
                );
            }
            let named_scope = matches!(
                entry.tag(),
                gimli::DW_TAG_namespace
                    | gimli::DW_TAG_module
                    | gimli::DW_TAG_structure_type
                    | gimli::DW_TAG_class_type
                    | gimli::DW_TAG_union_type
                    | gimli::DW_TAG_subprogram
            );
            let name = if named_scope {
                self.attr_string(unit, entry, gimli::DW_AT_name)?
            } else {
                None
            };
            stack.push(name);
        }
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_scope_children(
        &mut self,
        unit: &Unit<Reader<'a>>,
        parent: gimli::EntriesTreeNode<Reader<'a>>,
        namespace_stack: &[String],
        scope_stack: &[String],
        in_subprogram: bool,
        depth: usize,
        out: &mut Vec<ScopedSymbol>,
    ) -> PResult<()> {
        if self.limit_exceeded {
            return Ok(());
        }
        if depth > MAX_SCOPE_DEPTH {
            self.limit_exceeded = true;
            return Ok(());
        }
        if !self.consume_scope_visit() {
            return Ok(());
        }
        let mut children = parent.children();
        let mut namespace_occurrences: HashMap<Option<String>, usize> = HashMap::new();
        let mut subprogram_occurrences: HashMap<Option<String>, usize> = HashMap::new();
        let mut lexical_block_occurrence = 0usize;
        while let Some(child) = children
            .next()
            .map_err(|e| format!("malformed DWARF scope child entry: {e}"))?
        {
            // Charge every visited sibling DIE, including ignored tags, so a huge flat
            // `.debug_info` cannot evade the visit budget by containing no scopes.
            if !self.consume_scope_visit() {
                return Ok(());
            }
            if self.limit_exceeded {
                return Ok(());
            }
            let entry = child.entry();
            match entry.tag() {
                gimli::DW_TAG_variable => {
                    if let Some(symbol) = self.extract_static_variable(
                        unit,
                        entry,
                        namespace_stack,
                        scope_stack,
                        in_subprogram,
                    )? {
                        if self.limit_exceeded {
                            return Ok(());
                        }
                        if self.variables_emitted >= MAX_SYMBOL_ROOTS {
                            self.limit_exceeded = true;
                            return Ok(());
                        }
                        self.variables_emitted += 1;
                        out.push(symbol);
                    }
                }
                gimli::DW_TAG_namespace | gimli::DW_TAG_module => {
                    let ns_name = self.attr_string(unit, entry, gimli::DW_AT_name)?;
                    let occurrence = {
                        let slot = namespace_occurrences.entry(ns_name.clone()).or_insert(0);
                        let occurrence = *slot;
                        *slot += 1;
                        occurrence
                    };
                    let mut next_ns = namespace_stack.to_vec();
                    let unique_segment = match &ns_name {
                        Some(name) => {
                            next_ns.push(name.clone());
                            if occurrence == 0 {
                                name.clone()
                            } else {
                                format!("{name}#{occurrence}")
                            }
                        }
                        None => format!("_anon_ns{occurrence}"),
                    };
                    let mut next_scope = scope_stack.to_vec();
                    next_scope.push(unique_segment);
                    self.walk_scope_children(
                        unit,
                        child,
                        &next_ns,
                        &next_scope,
                        in_subprogram,
                        depth + 1,
                        out,
                    )?;
                }
                gimli::DW_TAG_subprogram => {
                    // Static variables inside C functions also have `DW_OP_addr`,
                    // while stack/register locals must NEVER fall back to global `.symtab`!
                    let mut fn_name = self.attr_string(unit, entry, gimli::DW_AT_name)?;
                    let mut linkage_name =
                        self.attr_string(unit, entry, gimli::DW_AT_linkage_name)?;
                    let spec_offset = match self.resolve_unit_attr_ref(
                        unit,
                        entry,
                        gimli::DW_AT_specification,
                    )? {
                        Some(offset) => Some(offset),
                        None => {
                            self.resolve_unit_attr_ref(unit, entry, gimli::DW_AT_abstract_origin)?
                        }
                    };
                    let decl = spec_offset.and_then(|off| self.spec_decls.get(&off).cloned());
                    if let Some(decl) = &decl {
                        if fn_name.is_none() {
                            fn_name.clone_from(&decl.name);
                        }
                        if linkage_name.as_deref().is_none_or(str::is_empty) {
                            linkage_name.clone_from(&decl.linkage_name);
                        }
                    }
                    // Concrete out-of-line methods/lambdas often have only
                    // DW_AT_specification. Their declaration carries name, linkage and the
                    // enclosing namespace/class that the concrete DIE (at CU top level)
                    // no longer repeats. Prefer that more specific prefix when it extends
                    // the path we are already in; never replace a deeper function scope.
                    let inherited_scope = decl.as_ref().and_then(|decl| {
                        let inherited = decl.scope.as_slice();
                        (inherited.len() >= namespace_stack.len()
                            && inherited.len() >= scope_stack.len()
                            && inherited.starts_with(namespace_stack)
                            && inherited
                                .iter()
                                .zip(scope_stack)
                                .all(|(spec, current)| spec == current))
                        .then_some(inherited)
                    });
                    let occurrence = {
                        let slot = subprogram_occurrences.entry(fn_name.clone()).or_insert(0);
                        let occurrence = *slot;
                        *slot += 1;
                        occurrence
                    };
                    let mut next_ns = inherited_scope
                        .map(<[String]>::to_vec)
                        .unwrap_or_else(|| namespace_stack.to_vec());
                    if let Some(name) = &fn_name {
                        next_ns.push(name.clone());
                    }
                    let base = fn_name.unwrap_or_else(|| format!("_anon_fn{occurrence}"));
                    let unique_segment =
                        if let Some(linkage) = linkage_name.filter(|s| !s.is_empty()) {
                            format!("{base}#{:016x}", fnv1a_64(linkage.as_bytes()))
                        } else if occurrence == 0 {
                            base
                        } else {
                            format!("{base}#{occurrence}")
                        };
                    let mut next_scope = inherited_scope
                        .map(<[String]>::to_vec)
                        .unwrap_or_else(|| scope_stack.to_vec());
                    next_scope.push(unique_segment);
                    self.walk_scope_children(
                        unit,
                        child,
                        &next_ns,
                        &next_scope,
                        true,
                        depth + 1,
                        out,
                    )?;
                }
                gimli::DW_TAG_lexical_block => {
                    // Lexical blocks have no source name; a sibling ordinal gives each
                    // block a deterministic identity if two local statics collide.
                    let unique_segment = format!("block{lexical_block_occurrence}");
                    lexical_block_occurrence += 1;
                    let mut next_scope = scope_stack.to_vec();
                    next_scope.push(unique_segment);
                    self.walk_scope_children(
                        unit,
                        child,
                        namespace_stack,
                        &next_scope,
                        true,
                        depth + 1,
                        out,
                    )?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn lookup_symbol_binding(&self, name: &str, addr: u64) -> SymbolBinding {
        self.elf_sym_addrs
            .get(name)
            .and_then(|entries| {
                entries
                    .binary_search_by_key(&addr, |entry| entry.address)
                    .ok()
                    .map(|index| &entries[index])
            })
            .map(|entry| {
                if entry.is_local {
                    SymbolBinding::Local
                } else {
                    SymbolBinding::Global
                }
            })
            .unwrap_or(SymbolBinding::Unknown)
    }

    fn extract_static_variable(
        &mut self,
        unit: &Unit<Reader<'a>>,
        entry: &DebuggingInformationEntry<Reader<'a>>,
        namespace_stack: &[String],
        scope_stack: &[String],
        in_subprogram: bool,
    ) -> PResult<Option<ScopedSymbol>> {
        // Resolve DW_AT_specification / DW_AT_abstract_origin if attributes are split.
        let spec_offset =
            match self.resolve_unit_attr_ref(unit, entry, gimli::DW_AT_specification)? {
                Some(off) => Some(off),
                None => self.resolve_unit_attr_ref(unit, entry, gimli::DW_AT_abstract_origin)?,
            };
        let spec_entry =
            match spec_offset {
                Some(off) => Some(unit.entry(off).map_err(|e| {
                    format!("invalid DW_AT_specification/abstract_origin entry: {e}")
                })?),
                None => None,
            };

        // Must have a static address via DW_AT_location containing DW_OP_addr.
        let has_location_attr = self.attr_value(entry, gimli::DW_AT_location)?.is_some();
        let location_addr = self.eval_static_location(unit, entry)?;
        let addr = match location_addr {
            Some(addr) => addr,
            None => {
                // Never alias a stack/register local variable inside a function to a global `.symtab` symbol!
                // A declaration DIE and an optimized-out constant are not addressable
                // storage. Falling back to `.symtab` by a bare name can bind such a DIE
                // to an unrelated writable global in another CU and mark it read-only.
                let is_decl = self
                    .attr_flag(entry, gimli::DW_AT_declaration)?
                    .unwrap_or(false)
                    || match &spec_entry {
                        Some(spec) => self
                            .attr_flag(spec, gimli::DW_AT_declaration)?
                            .unwrap_or(false),
                        None => false,
                    };
                let has_const_value = self.attr_value(entry, gimli::DW_AT_const_value)?.is_some()
                    || match &spec_entry {
                        Some(spec) => self.attr_value(spec, gimli::DW_AT_const_value)?.is_some(),
                        None => false,
                    };
                if in_subprogram || has_location_attr || is_decl || has_const_value {
                    return Ok(None);
                }
                let link_name = match self.attr_string(unit, entry, gimli::DW_AT_linkage_name)? {
                    Some(name) if !name.is_empty() => Some(name),
                    _ => match self.attr_string(unit, entry, gimli::DW_AT_name)? {
                        Some(name) => Some(name),
                        None => match &spec_entry {
                            Some(spec) => self.attr_string(unit, spec, gimli::DW_AT_name)?,
                            None => None,
                        },
                    },
                };
                let Some(link_name) = link_name else {
                    return Ok(None);
                };
                // Only an unambiguous ELF symbol may be used. Picking the first of
                // several same-named file-local statics silently binds the wrong CU.
                let candidates: Vec<&ElfSymInfo> = self
                    .elf_sym_addrs
                    .get(&link_name)
                    .into_iter()
                    .flatten()
                    .filter(|entry| entry.address != 0)
                    .collect();
                let [info] = candidates.as_slice() else {
                    return Ok(None);
                };
                info.address
            }
        };

        let raw_name = match self.attr_string(unit, entry, gimli::DW_AT_name)? {
            Some(name) => name,
            None => match &spec_entry {
                Some(spec) => match self.attr_string(unit, spec, gimli::DW_AT_name)? {
                    Some(name) => name,
                    None => return Ok(None),
                },
                None => return Ok(None),
            },
        };

        let type_ref = match self.resolve_unit_attr_ref(unit, entry, gimli::DW_AT_type)? {
            Some(off) => Some(off),
            None => match &spec_entry {
                Some(spec) => self.resolve_unit_attr_ref(unit, spec, gimli::DW_AT_type)?,
                None => None,
            },
        };
        let Some(type_ref) = type_ref else {
            return Ok(None);
        };

        // Out-of-line C++ namespace/class static definitions carry their full scope
        // only on the specification DIE. Clang can emit the concrete definition inside
        // an enclosing namespace while omitting the inner class, so merge the current
        // path with the declaration's: when the declaration scope is a more specific
        // extension of what we are already inside, it wins (e.g. Clang `ns` -> `ns::C`).
        // Never replace a deeper function/lexical scope with a shorter declaration path.
        let spec_decl = spec_offset.and_then(|off| self.spec_decls.get(&off).cloned());
        let spec_scope = spec_decl.as_ref().and_then(|decl| {
            let inherited = decl.scope.as_slice();
            (inherited.len() >= namespace_stack.len()
                && inherited.len() >= scope_stack.len()
                && inherited.starts_with(namespace_stack)
                && inherited
                    .iter()
                    .zip(scope_stack)
                    .all(|(spec, current)| spec == current))
            .then_some(inherited)
        });
        let effective_namespace = spec_scope.unwrap_or(namespace_stack);
        let effective_scope = spec_scope.unwrap_or(scope_stack);
        let scope_key = if effective_scope.is_empty() {
            None
        } else if let Some(cached) = self.scope_key_cache.get(effective_scope) {
            Some(Arc::clone(cached))
        } else {
            let joined = effective_scope.join("::");
            let scope_slots = effective_scope
                .iter()
                .fold(0usize, |sum, segment| sum.saturating_add(segment.len()))
                .saturating_add(
                    effective_scope
                        .len()
                        .saturating_mul(std::mem::size_of::<String>()),
                )
                .saturating_add(std::mem::size_of::<Arc<str>>() + 32);
            // Charge both the cached Arc<str> and the cloned Vec<String> lookup key.
            self.consume_name_bytes(joined.len().saturating_add(scope_slots))?;
            let interned: Arc<str> = Arc::from(joined);
            self.scope_key_cache
                .insert(effective_scope.to_vec(), Arc::clone(&interned));
            Some(interned)
        };
        // The map retains an owned raw-name key for the whole unit; account for that
        // clone separately from the temporary DWARF name string.
        self.consume_name_bytes(raw_name.len())?;
        let occurrence = {
            let slot = self
                .variable_occurrences
                .entry((scope_key.clone(), raw_name.clone()))
                .or_insert(0);
            let occurrence = *slot;
            *slot += 1;
            occurrence
        };
        // Some compilers (notably Clang) emit two block-static variables directly
        // under one subprogram with no lexical_block DIE. A source-order ordinal is a
        // stable discriminator; addresses change on every relink and must never be
        // part of identity.
        let display_name = if occurrence == 0 {
            raw_name.clone()
        } else {
            let name = format!("{raw_name}#{}", occurrence + 1);
            self.consume_name_bytes(name.len())?;
            name
        };
        let full_name = if effective_namespace.is_empty() {
            let name = display_name.clone();
            self.consume_name_bytes(name.len())?;
            name
        } else {
            let prefix = effective_namespace.join("::");
            let needed = prefix.len() + 2 + display_name.len();
            self.consume_name_bytes(needed)?;
            format!("{prefix}::{display_name}")
        };
        let binding = if in_subprogram {
            SymbolBinding::Local
        } else {
            let mut linkage_name = self.attr_string(unit, entry, gimli::DW_AT_linkage_name)?;
            if linkage_name.as_deref().is_none_or(str::is_empty)
                && let Some(spec) = &spec_entry
            {
                linkage_name = self.attr_string(unit, spec, gimli::DW_AT_linkage_name)?;
            }
            let binding = linkage_name
                .as_deref()
                .filter(|name| !name.is_empty())
                .map(|name| self.lookup_symbol_binding(name, addr))
                .unwrap_or(SymbolBinding::Unknown);
            if binding != SymbolBinding::Unknown {
                binding
            } else {
                self.lookup_symbol_binding(&raw_name, addr)
            }
        };

        let in_ro_section = is_addr_in_ranges(addr, self.ro_ranges);
        let node = self.build_node_for_type(
            unit,
            type_ref,
            &full_name,
            &full_name,
            addr,
            in_ro_section,
            0,
            None,
            None,
        )?;
        Ok(node.map(|node| ScopedSymbol {
            node,
            raw_name,
            scope_key,
            binding,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn build_node_for_type(
        &mut self,
        unit: &Unit<Reader<'a>>,
        type_off: UnitOffset,
        name: &str,
        canonical_path: &str,
        base_addr: u64,
        mut read_only: bool,
        depth: usize,
        available_bytes: Option<u64>,
        mut inherited_endian: Option<Endianness>,
    ) -> PResult<Option<SymbolNode>> {
        if self.limit_exceeded {
            return Ok(None);
        }
        if depth > MAX_TYPE_DEPTH {
            self.limit_exceeded = true;
            return Ok(None);
        }
        if !self.consume_ast_budget(1) {
            return Ok(None);
        }
        let mut current_off = type_off;
        let mut typedef_name: Option<String> = None;

        // Peel transparent qualifiers (typedef, const, volatile, atomic, restrict).
        for _ in 0..MAX_TYPE_DEPTH {
            if !self.consume_ast_budget(1) {
                return Ok(None);
            }
            let entry = unit
                .entry(current_off)
                .map_err(|e| format!("invalid DWARF type entry at offset {current_off:?}: {e}"))?;
            if let Some(endian) = self.decode_endianity_attr(&entry)? {
                inherited_endian = Some(endian);
            }
            match entry.tag() {
                gimli::DW_TAG_const_type => {
                    read_only = true;
                    let next = self
                        .resolve_unit_attr_ref(unit, &entry, gimli::DW_AT_type)?
                        .ok_or_else(|| "const type is missing DW_AT_type".to_string())?;
                    current_off = next;
                    continue;
                }
                gimli::DW_TAG_volatile_type
                | gimli::DW_TAG_restrict_type
                | gimli::DW_TAG_atomic_type => {
                    let next = self
                        .resolve_unit_attr_ref(unit, &entry, gimli::DW_AT_type)?
                        .ok_or_else(|| "qualified type is missing DW_AT_type".to_string())?;
                    current_off = next;
                    continue;
                }
                gimli::DW_TAG_typedef => {
                    if typedef_name.is_none() {
                        typedef_name = self.attr_string(unit, &entry, gimli::DW_AT_name)?;
                    }
                    let next = self
                        .resolve_unit_attr_ref(unit, &entry, gimli::DW_AT_type)?
                        .ok_or_else(|| "typedef is missing DW_AT_type".to_string())?;
                    current_off = next;
                    continue;
                }
                _ => break,
            }
        }

        if self.limit_exceeded {
            return Ok(None);
        }
        let entry = unit
            .entry(current_off)
            .map_err(|e| format!("invalid DWARF type entry at offset {current_off:?}: {e}"))?;
        if let Some(endian) = self.decode_endianity_attr(&entry)? {
            inherited_endian = Some(endian);
        }
        let effective_endian = inherited_endian.unwrap_or(self.endian);
        match entry.tag() {
            gimli::DW_TAG_base_type => {
                let Some(spec) = self.decode_base_type_spec(&entry)? else {
                    return Ok(None);
                };
                if let Some(limit) = available_bytes
                    && spec.byte_size() as u64 > limit
                {
                    return Err(format!(
                        "scalar type '{}' ({} bytes) exceeds parent size {}",
                        name,
                        spec.byte_size(),
                        limit
                    ));
                }
                let type_name = match typedef_name {
                    Some(name) => name,
                    None => self
                        .attr_string(unit, &entry, gimli::DW_AT_name)?
                        .unwrap_or_else(|| spec.type_label()),
                };
                self.consume_name_bytes(
                    name.len()
                        .saturating_add(canonical_path.len().saturating_mul(2))
                        .saturating_add(type_name.len()),
                )?;
                Ok(Some(SymbolNode {
                    name: name.to_string(),
                    canonical_path: canonical_path.to_string(),
                    type_name,
                    address: base_addr,
                    kind: SymbolNodeKind::Scalar(WatchVariable {
                        canonical_path: canonical_path.to_string(),
                        address: base_addr,
                        endian: effective_endian,
                        value_type: spec,
                        read_only,
                        enum_variants: None,
                        unit: None,
                        scale: 1.0,
                        offset: 0.0,
                    }),
                }))
            }
            gimli::DW_TAG_pointer_type => {
                let ptr_size = match self.attr_u64(&entry, gimli::DW_AT_byte_size)? {
                    Some(size) => size,
                    None => u64::from(unit.header.address_size()),
                };
                let spec = match ptr_size {
                    4 => ScalarSpec::U32,
                    8 => ScalarSpec::U64,
                    other => {
                        return Err(format!(
                            "unsupported pointer byte size {other} for '{name}'"
                        ));
                    }
                };
                if let Some(limit) = available_bytes
                    && ptr_size > limit
                {
                    return Err(format!(
                        "pointer '{name}' ({ptr_size} bytes) exceeds parent size {limit}"
                    ));
                }
                let type_name = typedef_name.unwrap_or_else(|| "ptr".to_string());
                self.consume_name_bytes(
                    name.len()
                        .saturating_add(canonical_path.len().saturating_mul(2))
                        .saturating_add(type_name.len()),
                )?;
                Ok(Some(SymbolNode {
                    name: name.to_string(),
                    canonical_path: canonical_path.to_string(),
                    type_name,
                    address: base_addr,
                    kind: SymbolNodeKind::Scalar(WatchVariable {
                        canonical_path: canonical_path.to_string(),
                        address: base_addr,
                        endian: effective_endian,
                        value_type: spec,
                        read_only,
                        enum_variants: None,
                        unit: None,
                        scale: 1.0,
                        offset: 0.0,
                    }),
                }))
            }
            gimli::DW_TAG_enumeration_type => {
                let Some((spec, variants)) = self.decode_enumeration(unit, current_off, &entry)?
                else {
                    return Ok(None);
                };
                if let Some(limit) = available_bytes
                    && spec.byte_size() as u64 > limit
                {
                    return Err(format!(
                        "enum '{name}' ({} bytes) exceeds parent size {limit}",
                        spec.byte_size()
                    ));
                }
                let type_name = match typedef_name {
                    Some(name) => name,
                    None => match self.attr_string(unit, &entry, gimli::DW_AT_name)? {
                        Some(name) => name,
                        None => format!("enum({})", spec.type_label()),
                    },
                };
                self.consume_name_bytes(
                    name.len()
                        .saturating_add(canonical_path.len().saturating_mul(2))
                        .saturating_add(type_name.len()),
                )?;
                Ok(Some(SymbolNode {
                    name: name.to_string(),
                    canonical_path: canonical_path.to_string(),
                    type_name,
                    address: base_addr,
                    kind: SymbolNodeKind::Scalar(WatchVariable {
                        canonical_path: canonical_path.to_string(),
                        address: base_addr,
                        endian: effective_endian,
                        value_type: spec,
                        read_only,
                        enum_variants: (!variants.is_empty()).then(|| Arc::new(variants)),
                        unit: None,
                        scale: 1.0,
                        offset: 0.0,
                    }),
                }))
            }
            gimli::DW_TAG_structure_type | gimli::DW_TAG_class_type | gimli::DW_TAG_union_type => {
                let struct_size = self
                    .attr_u64(&entry, gimli::DW_AT_byte_size)?
                    .ok_or_else(|| format!("aggregate type '{name}' is missing DW_AT_byte_size"))?;
                if let Some(limit) = available_bytes
                    && struct_size > limit
                {
                    return Err(format!(
                        "aggregate '{name}' ({struct_size} bytes) exceeds parent size {limit}"
                    ));
                }
                let is_union = entry.tag() == gimli::DW_TAG_union_type;
                let type_name = match typedef_name {
                    Some(name) => name,
                    None => self
                        .attr_string(unit, &entry, gimli::DW_AT_name)?
                        .unwrap_or_else(|| "struct".to_string()),
                };
                let children = self.decode_struct_members(
                    unit,
                    current_off,
                    canonical_path,
                    base_addr,
                    struct_size,
                    is_union,
                    read_only,
                    depth + 1,
                    effective_endian,
                )?;
                if self.limit_exceeded {
                    return Ok(None);
                }
                self.consume_name_bytes(
                    name.len()
                        .saturating_add(canonical_path.len().saturating_mul(2))
                        .saturating_add(type_name.len()),
                )?;
                Ok(Some(SymbolNode {
                    name: name.to_string(),
                    canonical_path: canonical_path.to_string(),
                    type_name,
                    address: base_addr,
                    kind: SymbolNodeKind::Struct { children },
                }))
            }
            gimli::DW_TAG_array_type => self.decode_array_type(
                unit,
                current_off,
                &entry,
                name,
                canonical_path,
                base_addr,
                read_only,
                depth + 1,
                available_bytes,
                Some(effective_endian),
            ),
            _ => Ok(None),
        }
    }

    fn decode_base_type_spec(
        &self,
        entry: &DebuggingInformationEntry<Reader<'a>>,
    ) -> PResult<Option<ScalarSpec>> {
        let Some(byte_size) = self.attr_u64(entry, gimli::DW_AT_byte_size)? else {
            return Ok(None);
        };
        let encoding = match self.attr_value(entry, gimli::DW_AT_encoding)? {
            Some(AttributeValue::Encoding(enc)) => enc,
            Some(other) => {
                return Err(format!(
                    "DW_AT_encoding has unexpected attribute form {other:?}"
                ));
            }
            None => return Ok(None),
        };
        let spec = match (encoding, byte_size) {
            (gimli::DW_ATE_boolean, 1) => ScalarSpec::Bool,
            (gimli::DW_ATE_unsigned | gimli::DW_ATE_unsigned_char, 1) => ScalarSpec::U8,
            (gimli::DW_ATE_signed | gimli::DW_ATE_signed_char, 1) => ScalarSpec::I8,
            (gimli::DW_ATE_unsigned, 2) => ScalarSpec::U16,
            (gimli::DW_ATE_signed, 2) => ScalarSpec::I16,
            (gimli::DW_ATE_unsigned, 4) => ScalarSpec::U32,
            (gimli::DW_ATE_signed, 4) => ScalarSpec::I32,
            (gimli::DW_ATE_unsigned, 8) => ScalarSpec::U64,
            (gimli::DW_ATE_signed, 8) => ScalarSpec::I64,
            (gimli::DW_ATE_float, 4) => ScalarSpec::F32,
            (gimli::DW_ATE_float, 8) => ScalarSpec::F64,
            _ => return Ok(None),
        };
        Ok(Some(spec))
    }

    fn decode_enumeration(
        &mut self,
        unit: &Unit<Reader<'a>>,
        enum_off: UnitOffset,
        entry: &DebuggingInformationEntry<Reader<'a>>,
    ) -> PResult<ParsedEnumeration> {
        if self.limit_exceeded {
            return Ok(None);
        }
        let mut variants = Vec::new();
        let mut has_unrepresentable_variant = false;
        let mut tree = unit
            .entries_tree(Some(enum_off))
            .map_err(|e| format!("failed to build DWARF enum entry tree: {e}"))?;
        let root = tree
            .root()
            .map_err(|e| format!("failed to read DWARF enum root entry: {e}"))?;
        let mut children = root.children();
        while let Some(child) = children
            .next()
            .map_err(|e| format!("malformed DWARF enumerator child: {e}"))?
        {
            if !self.consume_ast_budget(1) {
                return Ok(None);
            }
            let e = child.entry();
            if e.tag() == gimli::DW_TAG_enumerator {
                let vname = self.attr_string(unit, e, gimli::DW_AT_name)?;
                let val = match self.attr_value(e, gimli::DW_AT_const_value)? {
                    Some(AttributeValue::Sdata(v)) => Some(v),
                    Some(AttributeValue::Data1(v)) => Some(i64::from(v)),
                    Some(AttributeValue::Data2(v)) => Some(i64::from(v)),
                    Some(AttributeValue::Data4(v)) => Some(i64::from(v)),
                    Some(AttributeValue::Data8(v)) => match i64::try_from(v) {
                        Ok(v) => Some(v),
                        Err(_) => {
                            has_unrepresentable_variant = true;
                            None
                        }
                    },
                    Some(AttributeValue::Udata(v)) => match i64::try_from(v) {
                        Ok(v) => Some(v),
                        Err(_) => {
                            has_unrepresentable_variant = true;
                            None
                        }
                    },
                    Some(other) => {
                        return Err(format!(
                            "DWARF enumerator has unexpected DW_AT_const_value form {other:?}"
                        ));
                    }
                    None => None,
                };
                if let (Some(vname), Some(val)) = (vname, val) {
                    self.consume_name_bytes(vname.len())?;
                    variants.push((val, vname));
                }
            }
        }
        if self.limit_exceeded {
            return Ok(None);
        }
        if has_unrepresentable_variant {
            // The scalar stays a valid U64 enum, but its name table cannot
            // represent constants above i64::MAX. Drop names so writes are not
            // falsely rejected; display falls back to the exact numeric value.
            variants.clear();
        }
        variants.sort_by_key(|(v, _)| *v);

        let underlying = match self.resolve_unit_attr_ref(unit, entry, gimli::DW_AT_type)? {
            Some(under_ref) => match self.resolve_scalar_spec(unit, under_ref, 0)? {
                Some(spec) => Some(spec),
                // An explicit but unsupported underlying type (for example
                // __int128, UTF character types or an unusual boolean) must
                // never fall back to a wrong-sized U32/I32 enum scalar.
                None => return Ok(None),
            },
            None => None,
        };
        let spec = match underlying {
            Some(spec) => spec,
            None => {
                // Without an underlying type, DW_AT_byte_size is the only evidence
                // for the storage width. A missing (or unsupported) size is an
                // unknown layout barrier, never a guessed 32-bit enum.
                let Some(sz) = self.attr_u64(entry, gimli::DW_AT_byte_size)? else {
                    return Ok(None);
                };
                let has_neg = variants.iter().any(|(v, _)| *v < 0);
                match (sz, has_neg) {
                    (1, false) => ScalarSpec::U8,
                    (1, true) => ScalarSpec::I8,
                    (2, false) => ScalarSpec::U16,
                    (2, true) => ScalarSpec::I16,
                    (4, false) => ScalarSpec::U32,
                    (4, true) => ScalarSpec::I32,
                    (8, false) => ScalarSpec::U64,
                    (8, true) => ScalarSpec::I64,
                    _ => return Ok(None),
                }
            }
        };
        Ok(Some((spec, variants)))
    }

    /// DW_AT_endianity values: 0 = default (use the enclosing/target order),
    /// 1 = big-endian, 2 = little-endian. Any other value is not decoded as a
    /// guess because doing so could silently byte-swap writable target fields.
    fn decode_endianity_attr(
        &self,
        entry: &DebuggingInformationEntry<Reader<'a>>,
    ) -> PResult<Option<Endianness>> {
        use gimli::constants::{DW_END_big, DW_END_default, DW_END_little};
        // gimli decodes DW_AT_endianity into AttributeValue::Endianity rather
        // than a plain Data*/Udata integer; attr_u64 therefore never saw it.
        match entry
            .attr_value(gimli::DW_AT_endianity)
            .map_err(|e| format!("failed to read DW_AT_endianity: {e}"))?
        {
            None => Ok(None),
            Some(AttributeValue::Endianity(value)) if value == DW_END_default => Ok(None),
            Some(AttributeValue::Endianity(value)) if value == DW_END_big => {
                Ok(Some(Endianness::Big))
            }
            Some(AttributeValue::Endianity(value)) if value == DW_END_little => {
                Ok(Some(Endianness::Little))
            }
            Some(AttributeValue::Endianity(value)) => Err(format!(
                "unsupported DW_AT_endianity value 0x{:x} (only default/big/little are defined)",
                value.0
            )),
            Some(other) => Err(format!(
                "malformed DW_AT_endianity attribute (unexpected {other:?})"
            )),
        }
    }

    /// Resolves an explicit byte order through typedefs and CV-qualifiers.
    /// `None` means no explicit order was found and the aggregate/file order
    /// should be inherited by the caller.
    fn resolve_type_endianity(
        &mut self,
        unit: &Unit<Reader<'a>>,
        type_off: UnitOffset,
        depth: usize,
    ) -> PResult<Option<Endianness>> {
        if depth > MAX_TYPE_DEPTH {
            self.limit_exceeded = true;
            return Ok(None);
        }
        if !self.consume_ast_budget(1) {
            return Ok(None);
        }
        let entry = unit
            .entry(type_off)
            .map_err(|e| format!("invalid DWARF endianity type entry at {type_off:?}: {e}"))?;
        if let Some(endian) = self.decode_endianity_attr(&entry)? {
            return Ok(Some(endian));
        }
        match entry.tag() {
            gimli::DW_TAG_typedef
            | gimli::DW_TAG_const_type
            | gimli::DW_TAG_volatile_type
            | gimli::DW_TAG_atomic_type
            | gimli::DW_TAG_restrict_type => {
                let Some(next) = self.resolve_unit_attr_ref(unit, &entry, gimli::DW_AT_type)?
                else {
                    return Ok(None);
                };
                self.resolve_type_endianity(unit, next, depth + 1)
            }
            _ => Ok(None),
        }
    }

    /// Signedness of a base integer type even when its full width (e.g. 128 bits)
    /// cannot be represented by the core. Used for narrow bitfields extracted
    /// from such a wider storage unit.
    fn resolve_integer_signedness(
        &mut self,
        unit: &Unit<Reader<'a>>,
        type_off: UnitOffset,
        depth: usize,
    ) -> PResult<Option<bool>> {
        if depth > MAX_TYPE_DEPTH {
            self.limit_exceeded = true;
            return Ok(None);
        }
        if !self.consume_ast_budget(1) {
            return Ok(None);
        }
        let entry = unit
            .entry(type_off)
            .map_err(|e| format!("invalid DWARF integer type entry at {type_off:?}: {e}"))?;
        match entry.tag() {
            gimli::DW_TAG_base_type => {
                let encoding = match self.attr_value(&entry, gimli::DW_AT_encoding)? {
                    Some(AttributeValue::Encoding(enc)) => enc,
                    _ => return Ok(None),
                };
                if encoding == gimli::DW_ATE_signed || encoding == gimli::DW_ATE_signed_char {
                    Ok(Some(true))
                } else if encoding == gimli::DW_ATE_unsigned
                    || encoding == gimli::DW_ATE_unsigned_char
                    || encoding == gimli::DW_ATE_boolean
                {
                    Ok(Some(false))
                } else {
                    Ok(None)
                }
            }
            gimli::DW_TAG_enumeration_type => {
                let Some(next) = self.resolve_unit_attr_ref(unit, &entry, gimli::DW_AT_type)?
                else {
                    return Ok(None);
                };
                self.resolve_integer_signedness(unit, next, depth + 1)
            }
            gimli::DW_TAG_typedef
            | gimli::DW_TAG_const_type
            | gimli::DW_TAG_volatile_type
            | gimli::DW_TAG_atomic_type
            | gimli::DW_TAG_restrict_type => {
                let Some(next) = self.resolve_unit_attr_ref(unit, &entry, gimli::DW_AT_type)?
                else {
                    return Ok(None);
                };
                self.resolve_integer_signedness(unit, next, depth + 1)
            }
            _ => Ok(None),
        }
    }

    fn resolve_scalar_spec(
        &mut self,
        unit: &Unit<Reader<'a>>,
        type_off: UnitOffset,
        depth: usize,
    ) -> PResult<Option<ScalarSpec>> {
        if self.limit_exceeded {
            return Ok(None);
        }
        if depth > MAX_TYPE_DEPTH {
            self.limit_exceeded = true;
            return Ok(None);
        }
        if !self.consume_ast_budget(1) {
            return Ok(None);
        }
        let entry = unit
            .entry(type_off)
            .map_err(|e| format!("invalid DWARF scalar type entry at {type_off:?}: {e}"))?;
        match entry.tag() {
            gimli::DW_TAG_base_type => self.decode_base_type_spec(&entry),
            gimli::DW_TAG_typedef
            | gimli::DW_TAG_const_type
            | gimli::DW_TAG_volatile_type
            | gimli::DW_TAG_atomic_type
            | gimli::DW_TAG_restrict_type => {
                let next = self
                    .resolve_unit_attr_ref(unit, &entry, gimli::DW_AT_type)?
                    .ok_or_else(|| "qualified scalar type is missing DW_AT_type".to_string())?;
                self.resolve_scalar_spec(unit, next, depth + 1)
            }
            _ => Ok(None),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_struct_members(
        &mut self,
        unit: &Unit<Reader<'a>>,
        struct_off: UnitOffset,
        parent_path: &str,
        struct_addr: u64,
        struct_size: u64,
        is_union: bool,
        parent_read_only: bool,
        depth: usize,
        struct_endian: Endianness,
    ) -> PResult<Vec<SymbolNode>> {
        if self.limit_exceeded {
            return Ok(Vec::new());
        }
        let mut tree = unit
            .entries_tree(Some(struct_off))
            .map_err(|e| format!("failed to build DWARF aggregate entry tree: {e}"))?;
        let root = tree
            .root()
            .map_err(|e| format!("failed to read DWARF aggregate root entry: {e}"))?;
        let mut anon_counter = 0usize;
        let mut plans: Vec<LayoutMember> = Vec::new();
        let mut children = root.children();
        while let Some(child) = children
            .next()
            .map_err(|e| format!("malformed DWARF aggregate child entry: {e}"))?
        {
            if !self.consume_ast_budget(1) {
                return Ok(Vec::new());
            }
            let e = child.entry();
            if e.tag() != gimli::DW_TAG_member && e.tag() != gimli::DW_TAG_inheritance {
                continue;
            }
            // Skip C++ static class member declarations (they live in static storage, not at struct offset 0).
            if self
                .attr_flag(e, gimli::DW_AT_declaration)?
                .unwrap_or(false)
            {
                continue;
            }
            let member_type = self
                .resolve_unit_attr_ref(unit, e, gimli::DW_AT_type)?
                .ok_or_else(|| {
                    format!("aggregate member in '{parent_path}' is missing DW_AT_type")
                })?;
            let explicit_member_name = self.attr_string(unit, e, gimli::DW_AT_name)?;
            let member_name = match explicit_member_name {
                Some(name) => name,
                None => {
                    // Angle brackets cannot occur in a C/C++ identifier, so a compiler-
                    // anonymous member can never collide with a real member named `_anon0`.
                    let n = format!("<anon{anon_counter}>");
                    anon_counter += 1;
                    n
                }
            };
            self.consume_name_bytes(
                parent_path
                    .len()
                    .saturating_add(1)
                    .saturating_add(member_name.len()),
            )?;
            let member_path = format!("{parent_path}.{member_name}");

            // Check if this member is a bitfield!
            if let Some(bit_size) = self.attr_u64(e, gimli::DW_AT_bit_size)? {
                if bit_size == 0 {
                    // Unnamed zero-width padding bitfield; it occupies no addressable bits.
                    // It still affects the following allocation unit, so layout
                    // analysis treats it as a barrier rather than an anchor.
                    plans.push(LayoutMember::ZeroWidthBitfield);
                    continue;
                }
                if bit_size > 64 {
                    return Err(format!(
                        "DW_AT_bit_size {bit_size} for member '{member_path}' exceeds 64 bits"
                    ));
                }
                let (node, field_start) = self.decode_bitfield_member(
                    unit,
                    e,
                    member_type,
                    &member_name,
                    &member_path,
                    struct_addr,
                    struct_size,
                    is_union,
                    bit_size,
                    parent_read_only,
                    None,
                    struct_endian,
                )?;
                plans.push(LayoutMember::ExplicitBitfield {
                    node,
                    field_start,
                    bit_width: bit_size,
                });
                if self.limit_exceeded {
                    return Ok(Vec::new());
                }
                continue;
            }

            let byte_off = match self.decode_member_byte_offset(unit, e)? {
                MemberOffset::Found(v) => v,
                MemberOffset::Missing => {
                    if is_union {
                        0
                    } else {
                        return Err(format!(
                            "member '{member_path}' is missing DW_AT_data_member_location in a non-union aggregate"
                        ));
                    }
                }
                // Virtual inheritance and other runtime-computed member locations must
                // never be guessed as offset 0 (that could overwrite a vptr/another field).
                MemberOffset::Unsupported => {
                    plans.push(LayoutMember::Unknown);
                    continue;
                }
            };
            let Some(member_size) = self.compute_type_byte_size(unit, member_type, 0)? else {
                // Unsupported member types are skipped rather than guessed. This
                // only makes following attribute-less *integer* members
                // unprovable; byte-addressed ordinary members keep their explicit
                // DW_AT_data_member_location anchors.
                plans.push(LayoutMember::Unknown);
                continue;
            };
            let member_end = byte_off
                .checked_add(member_size)
                .ok_or_else(|| format!("member '{member_path}' address range overflows u64"))?;
            if member_end > struct_size {
                return Err(format!(
                    "member '{member_path}' range [{byte_off}, {member_end}) exceeds parent size {struct_size}"
                ));
            }
            // Every integer-like member (including unsupported integers,
            // booleans and enums) can be an attribute-less full-width bitfield.
            // Only genuinely non-integral storage is a fixed byte anchor.
            let integral_kind = self.classify_integral_storage(unit, member_type, 0)?;
            plans.push(LayoutMember::Plain {
                offset: e.offset(),
                member_type,
                member_name,
                member_path,
                byte_off,
                member_size,
                integral_kind,
            });
            if self.limit_exceeded {
                return Ok(Vec::new());
            }
        }

        let mut decisions: Vec<PlainDecision> = if is_union {
            vec![PlainDecision::Plain; plans.len()]
        } else {
            vec![PlainDecision::Skip; plans.len()]
        };
        if !is_union {
            if self.strict_attr_less_layout {
                // Old Clang could omit both unnamed bitfield DIEs and bit-size
                // attributes. Only for those producers use the conservative
                // two-pass proof to avoid decoding a displaced bitfield as a
                // plain field.
                let _ = prove_attr_less_layout(&plans, struct_size, &mut decisions);
            } else {
                // GCC and modern Clang emit explicit bitfield attributes for
                // bitfields. An ordinary member's DW_AT_data_member_location is
                // therefore its real byte offset; running the old universal
                // proof silently dropped common pointer+int/tail-padding fields.
                for (index, plan) in plans.iter().enumerate() {
                    if let LayoutMember::Plain { .. } = plan {
                        decisions[index] = PlainDecision::Plain;
                    }
                }
            }
            if self.limit_exceeded {
                return Ok(Vec::new());
            }
        }

        let mut members = Vec::new();
        for (index, plan) in plans.into_iter().enumerate() {
            match plan {
                LayoutMember::ExplicitBitfield { node, .. } => {
                    if let Some(node) = node {
                        members.push(node);
                    }
                }
                LayoutMember::ZeroWidthBitfield | LayoutMember::Unknown => {}
                LayoutMember::Plain {
                    offset,
                    member_type,
                    member_name,
                    member_path,
                    byte_off,
                    member_size,
                    integral_kind,
                } => {
                    if matches!(integral_kind, IntegralKind::UnsupportedIntegral) {
                        // Unsupported integer storage is never emitted, even in
                        // a union or if a caller's decision vector was Plain.
                        continue;
                    }
                    match decisions[index] {
                        PlainDecision::Skip => {
                            // Ambiguous attribute-less full-width candidate: could be
                            // an ordinary field or an invisible bitfield displaced by
                            // omitted unnamed padding. Skipping is the only safe
                            // choice.
                            continue;
                        }
                        PlainDecision::Bitfield(bit_start) => {
                            let Some(bit_width) = member_size.checked_mul(8) else {
                                continue;
                            };
                            if bit_width == 0 || bit_width > 64 {
                                continue;
                            }
                            let entry = unit.entry(offset).map_err(|e| {
                                format!("invalid DWARF member entry at {offset:?}: {e}")
                            })?;
                            let (node, _) = self.decode_bitfield_member(
                                unit,
                                &entry,
                                member_type,
                                &member_name,
                                &member_path,
                                struct_addr,
                                struct_size,
                                false,
                                bit_width,
                                parent_read_only,
                                Some(bit_start),
                                struct_endian,
                            )?;
                            if let Some(node) = node {
                                members.push(node);
                            }
                            if self.limit_exceeded {
                                return Ok(members);
                            }
                            continue;
                        }
                        PlainDecision::Plain => {}
                    }
                    let member_addr = struct_addr
                        .checked_add(byte_off)
                        .ok_or_else(|| format!("member '{member_path}' address overflows u64"))?;
                    if let Some(node) = self.build_node_for_type(
                        unit,
                        member_type,
                        &member_name,
                        &member_path,
                        member_addr,
                        parent_read_only,
                        depth,
                        Some(struct_size - byte_off),
                        Some(struct_endian),
                    )? {
                        members.push(node);
                    }
                    if self.limit_exceeded {
                        return Ok(members);
                    }
                }
            }
        }
        Ok(members)
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_bitfield_member(
        &mut self,
        unit: &Unit<Reader<'a>>,
        entry: &DebuggingInformationEntry<Reader<'a>>,
        member_type: UnitOffset,
        member_name: &str,
        member_path: &str,
        struct_addr: u64,
        struct_size: u64,
        is_union: bool,
        bit_width: u64,
        parent_read_only: bool,
        inferred_bit_start: Option<u64>,
        inherited_endian: Endianness,
    ) -> PResult<(Option<SymbolNode>, Option<u64>)> {
        if self.limit_exceeded {
            return Ok((None, None));
        }
        if bit_width == 0 || bit_width > 64 {
            return Err(format!(
                "invalid DW_AT_bit_size {bit_width} for member '{member_path}'"
            ));
        }
        let bit_width_u8 = bit_width as u8;
        if !self.consume_ast_budget(1) {
            return Ok((None, None));
        }
        let (base_spec, enum_variants) = self.resolve_scalar_or_enum_spec(unit, member_type, 0)?;
        let field_endian = self
            .resolve_type_endianity(unit, member_type, 0)?
            .unwrap_or(inherited_endian);
        if self.limit_exceeded {
            return Ok((None, None));
        }
        if inferred_bit_start.is_some()
            && !matches!(
                base_spec,
                Some(
                    ScalarSpec::U8
                        | ScalarSpec::U16
                        | ScalarSpec::U32
                        | ScalarSpec::U64
                        | ScalarSpec::I8
                        | ScalarSpec::I16
                        | ScalarSpec::I32
                        | ScalarSpec::I64
                )
            )
        {
            return Ok((None, None));
        }
        let signed = match base_spec {
            Some(ScalarSpec::I8 | ScalarSpec::I16 | ScalarSpec::I32 | ScalarSpec::I64) => true,
            Some(ScalarSpec::U8 | ScalarSpec::U16 | ScalarSpec::U32 | ScalarSpec::U64) => false,
            // The field is narrow and fits the core, even if its underlying base
            // type is not representable as a whole (e.g. signed __int128 s:8).
            // Preserve the DWARF encoding's signedness instead of defaulting to
            // unsigned and displaying negative values as large positives.
            _ => self
                .resolve_integer_signedness(unit, member_type, 0)?
                .unwrap_or(false),
        };
        let is_const = self.type_is_const(unit, member_type, 0)?;
        if self.limit_exceeded {
            return Ok((None, None));
        }
        let read_only = parent_read_only || is_const;

        let raw_container_bytes = match self.attr_u64(entry, gimli::DW_AT_byte_size)? {
            Some(size) => size,
            None => base_spec.map(|s| s.byte_size() as u64).unwrap_or(4),
        };
        let declared_container_bytes: u8 = match raw_container_bytes {
            1 => 1,
            2 => 2,
            4 => 4,
            8 => 8,
            // GCC emits a 16-byte declared storage unit for a narrow bitfield
            // whose base type is __int128. It is used only to interpret DWARF4
            // bit_offset / DWARF5 data_bit_offset; access still uses a proven
            // <=8-byte container chosen below.
            16 => 16,
            other => {
                return Err(format!(
                    "unsupported bitfield container size {other} bytes for member '{member_path}'"
                ));
            }
        };
        let declared_bits = u64::from(declared_container_bytes) * 8;

        // Compute the field's absolute bit range inside the parent aggregate, plus the
        // compiler's declared container as a preferred read window when it is fully
        // inside the parent. Packed structs legitimately place fields across natural
        // storage-unit boundaries and may even place the tail of a negative-bit-offset
        // DWARF4 field beyond the declared unit; reject neither the field nor the ELF.
        let (field_bit_start, preferred_container) = if let Some(inferred_start) =
            inferred_bit_start
        {
            // Clang packs a full-storage-width bitfield immediately after another
            // bitfield without emitting DW_AT_bit_size/DW_AT_bit_offset at all. Its
            // position is unambiguous only from the preceding physical bit cursor;
            // the caller performs that check and passes the exact bit start here.
            (inferred_start, None)
        } else if let Some(data_bit_off) = self.attr_u64(entry, gimli::DW_AT_data_bit_offset)? {
            // DWARF 5: exact bit offset from the start of the aggregate.
            let unit_start = data_bit_off / declared_bits * u64::from(declared_container_bytes);
            (
                data_bit_off,
                matches!(declared_container_bytes, 1 | 2 | 4 | 8)
                    .then_some((declared_container_bytes, unit_start)),
            )
        } else {
            // DWARF 4: data_member_location gives the declared unit's byte offset and
            // bit_offset is measured from its MSB. It is signed in GCC/Clang output:
            // e.g. bit_offset=-1, width=40 in a 64-bit unit starts at bit 25.
            let member_byte_off = match self.decode_member_byte_offset(unit, entry)? {
                MemberOffset::Found(v) => v,
                MemberOffset::Missing => {
                    if is_union {
                        0
                    } else {
                        return Err(format!(
                            "bitfield member '{member_path}' is missing DW_AT_data_member_location in a non-union aggregate"
                        ));
                    }
                }
                MemberOffset::Unsupported => return Ok((None, None)),
            };
            let bit_off_from_msb = self.attr_bit_offset_i64(entry)?.unwrap_or(0);
            // Convert DWARF4's "offset from the unit's MSB" into the physical
            // bit numbering used by `choose_bitfield_container`: LSB-first for a
            // little-endian unit, MSB-first for a big-endian unit.
            let physical_in_declared = match field_endian {
                Endianness::Little => {
                    let value = i128::from(declared_bits)
                        - i128::from(bit_off_from_msb)
                        - i128::from(bit_width);
                    if value < 0 {
                        return Err(format!(
                            "DW_AT_bit_offset {bit_off_from_msb} + bit size {bit_width} exceeds container width {declared_bits} for '{member_path}'"
                        ));
                    }
                    u64::try_from(value)
                        .map_err(|_| format!("bitfield '{member_path}' bit position overflows"))?
                }
                Endianness::Big => {
                    // Negative sentinels describe a field starting before the unit
                    // in MSB-first order; they are not physically representable here.
                    let Ok(value) = u64::try_from(bit_off_from_msb) else {
                        // Do not guess. The caller marks following attribute-less
                        // integral members layout-ambiguous and skips them too.
                        return Ok((None, None));
                    };
                    value
                }
            };
            let field_start = member_byte_off
                .checked_mul(8)
                .and_then(|bits| bits.checked_add(physical_in_declared))
                .ok_or_else(|| format!("bitfield '{member_path}' bit range overflows"))?;
            (
                field_start,
                matches!(declared_container_bytes, 1 | 2 | 4 | 8)
                    .then_some((declared_container_bytes, member_byte_off)),
            )
        };

        // Prefer the compiler's unit when it contains the whole field and fits within
        // the parent; otherwise choose any power-of-two container that covers the
        // actual bits and lies wholly inside `struct_size` (so reads/RMW never touch
        // bytes outside the object). A field wider than 32 bits whose parent is smaller
        // than 8 bytes cannot be accessed safely with the core's fixed-width ScalarSpec;
        // skip that one member instead of rejecting the whole firmware image.
        let Some((container_bytes, container_start_byte, lsb_bit_offset)) =
            choose_bitfield_container(
                field_endian,
                struct_size,
                field_bit_start,
                bit_width,
                preferred_container,
            )
        else {
            return Ok((None, Some(field_bit_start)));
        };
        let container_addr = struct_addr
            .checked_add(container_start_byte)
            .ok_or_else(|| format!("bitfield '{member_path}' address overflows u64"))?;

        let spec = ScalarSpec::Bitfield {
            container_bytes,
            bit_offset: lsb_bit_offset,
            bit_width: bit_width_u8,
            signed,
        };
        let type_name = spec.type_label();
        self.consume_name_bytes(
            member_name
                .len()
                .saturating_add(member_path.len().saturating_mul(2))
                .saturating_add(type_name.len()),
        )?;
        Ok((
            Some(SymbolNode {
                name: member_name.to_string(),
                canonical_path: member_path.to_string(),
                type_name,
                address: container_addr,
                kind: SymbolNodeKind::Scalar(WatchVariable {
                    canonical_path: member_path.to_string(),
                    address: container_addr,
                    endian: field_endian,
                    value_type: spec,
                    read_only,
                    enum_variants,
                    unit: None,
                    scale: 1.0,
                    offset: 0.0,
                }),
            }),
            Some(field_bit_start),
        ))
    }

    /// Classifies a member type for layout proof purposes. Only genuinely
    /// non-integral storage is allowed to be a fixed byte-address anchor.
    /// All integer-like storage -- including values the core cannot represent
    /// (>64-bit integers, UTF character types) and booleans/enums -- remains a
    /// movable `[byte*8, byte*8+7]` candidate or an unknown barrier.
    fn classify_integral_storage(
        &mut self,
        unit: &Unit<Reader<'a>>,
        type_off: UnitOffset,
        depth: usize,
    ) -> PResult<IntegralKind> {
        if self.limit_exceeded {
            return Ok(IntegralKind::UnsupportedIntegral);
        }
        if depth > MAX_TYPE_DEPTH {
            self.limit_exceeded = true;
            return Ok(IntegralKind::UnsupportedIntegral);
        }
        if !self.consume_ast_budget(1) {
            return Ok(IntegralKind::UnsupportedIntegral);
        }
        let entry = unit
            .entry(type_off)
            .map_err(|e| format!("invalid DWARF type entry at {type_off:?}: {e}"))?;
        match entry.tag() {
            gimli::DW_TAG_base_type => {
                if let Some(spec) = self.decode_base_type_spec(&entry)? {
                    return Ok(match spec {
                        ScalarSpec::U8
                        | ScalarSpec::I8
                        | ScalarSpec::U16
                        | ScalarSpec::I16
                        | ScalarSpec::U32
                        | ScalarSpec::I32
                        | ScalarSpec::U64
                        | ScalarSpec::I64 => IntegralKind::SupportedIntegral,
                        ScalarSpec::Bool => IntegralKind::BoolCandidate,
                        ScalarSpec::F32 | ScalarSpec::F64 => IntegralKind::NonIntegral,
                        ScalarSpec::Bitfield { .. } => IntegralKind::UnsupportedIntegral,
                    });
                }
                // A base type the core cannot decode is still integer-like
                // unless its encoding is an actual floating type. This covers
                // __int128, char16_t/char32_t (DW_ATE_UTF), unusual booleans
                // and malformed encodings.
                let encoding = match self.attr_value(&entry, gimli::DW_AT_encoding)? {
                    Some(AttributeValue::Encoding(encoding)) => Some(encoding),
                    _ => None,
                };
                Ok(match encoding {
                    Some(gimli::DW_ATE_float) | Some(gimli::DW_ATE_complex_float) => {
                        IntegralKind::NonIntegral
                    }
                    _ => IntegralKind::UnsupportedIntegral,
                })
            }
            gimli::DW_TAG_enumeration_type => {
                // Enumerations are integer storage even when their declared
                // underlying type is unsupported (or malformed). Never let a
                // fallback spec turn them into a fixed anchor or emitted field.
                let underlying =
                    match self.resolve_unit_attr_ref(unit, &entry, gimli::DW_AT_type)? {
                        Some(under) => self.classify_integral_storage(unit, under, depth + 1)?,
                        None => match self.attr_u64(&entry, gimli::DW_AT_byte_size)? {
                            Some(1 | 2 | 4 | 8) => IntegralKind::SupportedIntegral,
                            _ => IntegralKind::UnsupportedIntegral,
                        },
                    };
                Ok(match underlying {
                    IntegralKind::SupportedIntegral => IntegralKind::SupportedIntegral,
                    IntegralKind::BoolCandidate => IntegralKind::BoolCandidate,
                    IntegralKind::NonIntegral | IntegralKind::UnsupportedIntegral => {
                        IntegralKind::UnsupportedIntegral
                    }
                })
            }
            gimli::DW_TAG_typedef
            | gimli::DW_TAG_const_type
            | gimli::DW_TAG_volatile_type
            | gimli::DW_TAG_atomic_type
            | gimli::DW_TAG_restrict_type => {
                let next = self
                    .resolve_unit_attr_ref(unit, &entry, gimli::DW_AT_type)?
                    .ok_or_else(|| "qualified type is missing DW_AT_type".to_string())?;
                self.classify_integral_storage(unit, next, depth + 1)
            }
            // Genuinely non-integral storage has a fixed byte address; C/C++
            // bitfields cannot have these types.
            gimli::DW_TAG_pointer_type
            | gimli::DW_TAG_reference_type
            | gimli::DW_TAG_rvalue_reference_type
            | gimli::DW_TAG_ptr_to_member_type
            | gimli::DW_TAG_array_type
            | gimli::DW_TAG_structure_type
            | gimli::DW_TAG_class_type
            | gimli::DW_TAG_union_type
            | gimli::DW_TAG_subroutine_type
            | gimli::DW_TAG_string_type => Ok(IntegralKind::NonIntegral),
            // Unknown/unhandled storage: conservatively treat it as an
            // unsupported integer-like candidate (never emitted, never a fixed
            // anchor), which is strictly safer than trusting its byte offset.
            _ => Ok(IntegralKind::UnsupportedIntegral),
        }
    }

    fn resolve_scalar_or_enum_spec(
        &mut self,
        unit: &Unit<Reader<'a>>,
        type_off: UnitOffset,
        depth: usize,
    ) -> PResult<(Option<ScalarSpec>, Option<EnumVariants>)> {
        if self.limit_exceeded {
            return Ok((None, None));
        }
        if depth > MAX_TYPE_DEPTH {
            self.limit_exceeded = true;
            return Ok((None, None));
        }
        if !self.consume_ast_budget(1) {
            return Ok((None, None));
        }
        let entry = unit
            .entry(type_off)
            .map_err(|e| format!("invalid DWARF scalar/enum type entry at {type_off:?}: {e}"))?;
        match entry.tag() {
            gimli::DW_TAG_base_type => Ok((self.decode_base_type_spec(&entry)?, None)),
            gimli::DW_TAG_enumeration_type => {
                Ok(match self.decode_enumeration(unit, type_off, &entry)? {
                    Some((spec, variants)) => (
                        Some(spec),
                        (!variants.is_empty()).then(|| Arc::new(variants)),
                    ),
                    None => (None, None),
                })
            }
            gimli::DW_TAG_typedef
            | gimli::DW_TAG_const_type
            | gimli::DW_TAG_volatile_type
            | gimli::DW_TAG_atomic_type
            | gimli::DW_TAG_restrict_type => {
                let next = self
                    .resolve_unit_attr_ref(unit, &entry, gimli::DW_AT_type)?
                    .ok_or_else(|| "qualified type is missing DW_AT_type".to_string())?;
                self.resolve_scalar_or_enum_spec(unit, next, depth + 1)
            }
            _ => Ok((None, None)),
        }
    }

    fn collect_array_dims(
        &mut self,
        unit: &Unit<Reader<'a>>,
        array_off: UnitOffset,
    ) -> PResult<(Vec<usize>, bool)> {
        let mut dims = Vec::new();
        let mut incomplete = false;
        if self.limit_exceeded {
            return Ok((dims, incomplete));
        }
        let mut tree = unit
            .entries_tree(Some(array_off))
            .map_err(|e| format!("failed to build DWARF array entry tree: {e}"))?;
        let root = tree
            .root()
            .map_err(|e| format!("failed to read DWARF array root entry: {e}"))?;
        let mut children = root.children();
        while let Some(child) = children
            .next()
            .map_err(|e| format!("malformed DWARF array subrange child: {e}"))?
        {
            if !self.consume_ast_budget(1) {
                return Ok((dims, incomplete));
            }
            let e = child.entry();
            if e.tag() != gimli::DW_TAG_subrange_type {
                continue;
            }
            if let Some(count) = self.attr_u64(e, gimli::DW_AT_count)? {
                let Ok(count) = usize::try_from(count) else {
                    return Ok((dims, true));
                };
                // Keep collecting all dimensions: `decode_array_type` rejects
                // >MAX_ARRAY_DIMS for symbol exposure, while layout analysis needs
                // the true byte span so an unsupported member does not hide its
                // siblings.
                dims.push(count);
            } else if let Some(upper) = self.attr_u64(e, gimli::DW_AT_upper_bound)? {
                let lower = self.attr_u64(e, gimli::DW_AT_lower_bound)?.unwrap_or(0);
                let Some(count) = upper.checked_sub(lower).and_then(|v| v.checked_add(1)) else {
                    // Malformed or overflowing bounds describe no valid dimension.
                    // Mark the array incomplete so its member becomes an Unknown
                    // layout barrier instead of rejecting the entire ELF.
                    return Ok((dims, true));
                };
                let Ok(count) = usize::try_from(count) else {
                    return Ok((dims, true));
                };
                dims.push(count);
            } else {
                // GCC emits a DW_TAG_subrange_type without count/upper_bound for
                // the omitted outer dimension of a flexible array such as
                // `u8 payload[][4]`. Keep the complete inner dims for diagnostics
                // but mark the type as incomplete (unaddressable by design).
                incomplete = true;
            }
        }
        Ok((dims, incomplete))
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_array_type(
        &mut self,
        unit: &Unit<Reader<'a>>,
        array_off: UnitOffset,
        entry: &DebuggingInformationEntry<Reader<'a>>,
        name: &str,
        canonical_path: &str,
        base_addr: u64,
        read_only: bool,
        depth: usize,
        available_bytes: Option<u64>,
        array_endian: Option<Endianness>,
    ) -> PResult<Option<SymbolNode>> {
        if self.limit_exceeded {
            return Ok(None);
        }
        let Some(elem_type_off) = self.resolve_unit_attr_ref(unit, entry, gimli::DW_AT_type)?
        else {
            return Err(format!(
                "array type '{canonical_path}' is missing DW_AT_type"
            ));
        };

        // Collect all subrange dimensions (handles 1D and multi-D arrays like `a[2][4]`).
        let (dims, incomplete) = self.collect_array_dims(unit, array_off)?;
        if self.limit_exceeded {
            return Ok(None);
        }
        if incomplete {
            // Flexible/incomplete array (including multi-dimensional forms whose
            // outer bound GCC omits): not an addressable scalar.
            return Ok(None);
        }
        let Some(total_elems) = checked_array_total_elements(&dims)? else {
            // Incomplete/flexible or zero-length array definitions are not addressable scalars.
            return Ok(None);
        };
        let Some(elem_size) = self.compute_type_byte_size(unit, elem_type_off, 0)? else {
            return Ok(None);
        };
        let leaf_stride = match self.attr_u64(entry, gimli::DW_AT_byte_stride)? {
            Some(stride) => stride,
            None => elem_size,
        };
        if leaf_stride < elem_size {
            return Ok(None);
        }
        let Some(total_bytes) = leaf_stride.checked_mul(total_elems) else {
            // Malformed/overflowing array sizes are skipped (and act as an
            // unknown layout barrier for their parent) instead of rejecting
            // the entire ELF.
            return Ok(None);
        };
        if let Some(declared) = self.attr_u64(entry, gimli::DW_AT_byte_size)?
            && declared != total_bytes
        {
            return Ok(None);
        }
        if let Some(limit) = available_bytes
            && total_bytes > limit
        {
            return Ok(None);
        }
        if self.limit_exceeded {
            return Ok(None);
        }

        // Build innermost element template and wrap from innermost dimension outward.
        let inner_path = {
            self.consume_name_bytes(
                canonical_path
                    .len()
                    .saturating_add(dims.len().saturating_mul(3)),
            )?;
            let mut p = canonical_path.to_string();
            for _ in 0..dims.len() {
                p.push_str("[0]");
            }
            p
        };
        let elem_node = self.build_node_for_type(
            unit,
            elem_type_off,
            "[0]",
            &inner_path,
            base_addr,
            read_only,
            depth,
            Some(leaf_stride),
            array_endian,
        )?;
        let Some(mut elem_node) = elem_node else {
            return Ok(None);
        };
        let mut stride = leaf_stride;

        for (dim_idx, &dim_len) in dims.iter().enumerate().rev() {
            if !self.consume_ast_budget(1) {
                return Ok(None);
            }
            let is_outermost = dim_idx == 0;
            let node_name = if is_outermost {
                name.to_string()
            } else {
                "[0]".to_string()
            };
            let node_path = if is_outermost {
                canonical_path.to_string()
            } else {
                let mut p = canonical_path.to_string();
                for _ in 0..dim_idx {
                    p.push_str("[0]");
                }
                p
            };
            let type_name = format!("{}[{}]", elem_node.type_name, dim_len);
            self.consume_name_bytes(
                node_name
                    .len()
                    .saturating_add(node_path.len().saturating_mul(2))
                    .saturating_add(type_name.len().saturating_mul(2)),
            )?;
            elem_node = SymbolNode {
                name: node_name,
                canonical_path: node_path.clone(),
                type_name: type_name.clone(),
                address: base_addr,
                kind: SymbolNodeKind::Array(LazyArrayDesc {
                    canonical_path: node_path,
                    element_type_name: elem_node.type_name.clone(),
                    base_address: base_addr,
                    element_stride: stride,
                    len: dim_len,
                    element_template: Box::new(elem_node),
                    element_overrides: Vec::new(),
                }),
            };
            let Some(next_stride) = stride.checked_mul(dim_len as u64) else {
                return Ok(None);
            };
            stride = next_stride;
        }

        Ok(Some(elem_node))
    }

    fn compute_type_byte_size(
        &mut self,
        unit: &Unit<Reader<'a>>,
        type_off: UnitOffset,
        depth: usize,
    ) -> PResult<Option<u64>> {
        if self.limit_exceeded {
            return Ok(None);
        }
        if depth > MAX_TYPE_DEPTH {
            self.limit_exceeded = true;
            return Ok(None);
        }
        if !self.consume_ast_budget(1) {
            return Ok(None);
        }
        let entry = unit
            .entry(type_off)
            .map_err(|e| format!("invalid DWARF type entry at {type_off:?}: {e}"))?;
        if matches!(
            entry.tag(),
            gimli::DW_TAG_typedef
                | gimli::DW_TAG_const_type
                | gimli::DW_TAG_volatile_type
                | gimli::DW_TAG_atomic_type
                | gimli::DW_TAG_restrict_type
        ) {
            // Never trust a byte_size on a qualified type without verifying
            // the underlying type: it could hide a malformed/overflowing array.
            let next = self
                .resolve_unit_attr_ref(unit, &entry, gimli::DW_AT_type)?
                .ok_or_else(|| "qualified type is missing DW_AT_type".to_string())?;
            return self.compute_type_byte_size(unit, next, depth + 1);
        }
        let declared_byte_size = self.attr_u64(&entry, gimli::DW_AT_byte_size)?;
        if entry.tag() != gimli::DW_TAG_array_type
            && let Some(sz) = declared_byte_size
        {
            return Ok(Some(sz));
        }
        match entry.tag() {
            gimli::DW_TAG_pointer_type => Ok(Some(u64::from(unit.header.address_size()))),
            gimli::DW_TAG_array_type => {
                let Some(elem_off) = self.resolve_unit_attr_ref(unit, &entry, gimli::DW_AT_type)?
                else {
                    return Ok(None);
                };
                let (dims, incomplete) = self.collect_array_dims(unit, type_off)?;
                if self.limit_exceeded {
                    return Ok(None);
                }
                if incomplete || dims.is_empty() {
                    return Ok(None);
                }
                // Layout sizing intentionally ignores MAX_ARRAY_DIMS and
                // MAX_ARRAY_TOTAL_ELEMENTS: an array that is too complex to expose
                // as symbols still has a well-defined byte span in its parent.
                // Zero-length arrays occupy zero bytes and must not invalidate the
                // offsets of following ordinary members.
                let mut total_elems = 1u64;
                for &dim in &dims {
                    let Some(next) = total_elems.checked_mul(dim as u64) else {
                        return Ok(None);
                    };
                    total_elems = next;
                }
                if total_elems == 0 {
                    if declared_byte_size.is_some_and(|declared| declared != 0) {
                        // A malformed declared byte size must never become a
                        // trusted layout anchor.
                        return Ok(None);
                    }
                    return Ok(Some(0));
                }
                let Some(elem_size) = self.compute_type_byte_size(unit, elem_off, depth + 1)?
                else {
                    return Ok(None);
                };
                let elem_stride = match self.attr_u64(&entry, gimli::DW_AT_byte_stride)? {
                    Some(stride) => stride,
                    None => elem_size,
                };
                if elem_stride < elem_size {
                    return Ok(None);
                }
                let Some(total) = elem_stride.checked_mul(total_elems) else {
                    // Overflowing/unsupported array spans are unknown barriers
                    // (skip the member), never a reason to reject the ELF and
                    // never trusted as a fixed byte offset anchor.
                    return Ok(None);
                };
                if let Some(declared) = declared_byte_size
                    && declared != total
                {
                    // Inconsistent/malformed DW_AT_byte_size on an array is not
                    // a trustworthy anchor; treat the member as Unknown.
                    return Ok(None);
                }
                Ok(Some(total))
            }
            gimli::DW_TAG_structure_type | gimli::DW_TAG_class_type | gimli::DW_TAG_union_type => {
                Err(
                    "aggregate type is missing DW_AT_byte_size; member bounds cannot be verified"
                        .to_string(),
                )
            }
            gimli::DW_TAG_enumeration_type => {
                let Some(under) = self.resolve_unit_attr_ref(unit, &entry, gimli::DW_AT_type)?
                else {
                    // No underlying type and no declared byte size (the sized case
                    // returned above): the member's width cannot be proven, so skip
                    // it as an Unknown layout barrier rather than guessing or
                    // rejecting the whole ELF.
                    return Ok(None);
                };
                self.compute_type_byte_size(unit, under, depth + 1)
            }
            _ => Ok(None),
        }
    }

    fn type_is_const(
        &mut self,
        unit: &Unit<Reader<'a>>,
        type_off: UnitOffset,
        depth: usize,
    ) -> PResult<bool> {
        if self.limit_exceeded {
            return Ok(false);
        }
        if depth > MAX_TYPE_DEPTH {
            self.limit_exceeded = true;
            return Ok(false);
        }
        if !self.consume_ast_budget(1) {
            return Ok(false);
        }
        let entry = unit
            .entry(type_off)
            .map_err(|e| format!("invalid DWARF type entry at {type_off:?}: {e}"))?;
        match entry.tag() {
            gimli::DW_TAG_const_type => Ok(true),
            gimli::DW_TAG_typedef
            | gimli::DW_TAG_volatile_type
            | gimli::DW_TAG_atomic_type
            | gimli::DW_TAG_restrict_type => {
                let next = self
                    .resolve_unit_attr_ref(unit, &entry, gimli::DW_AT_type)?
                    .ok_or_else(|| "qualified type is missing DW_AT_type".to_string())?;
                self.type_is_const(unit, next, depth + 1)
            }
            _ => Ok(false),
        }
    }

    fn eval_static_location(
        &self,
        unit: &Unit<Reader<'a>>,
        entry: &DebuggingInformationEntry<Reader<'a>>,
    ) -> PResult<Option<u64>> {
        let Some(attr) = self.attr_value(entry, gimli::DW_AT_location)? else {
            return Ok(None);
        };
        let Some(expr) = attr.exprloc_value() else {
            // Location lists or expressions stored in another form are not fixed static addresses.
            return Ok(None);
        };
        let mut ops = expr.operations(unit.encoding());
        let mut addr: Option<u64> = None;
        while let Some(op) = ops
            .next()
            .map_err(|e| format!("malformed DWARF location expression: {e}"))?
        {
            match op {
                Operation::Address { address } => addr = Some(address),
                Operation::PlusConstant { value } => {
                    if let Some(current) = addr {
                        addr = Some(current.checked_add(value).ok_or_else(|| {
                            "DWARF address expression constant overflows u64".to_string()
                        })?);
                    }
                }
                Operation::AddressIndex { index } => {
                    let a = self
                        .dwarf
                        .address(unit, index)
                        .map_err(|e| format!("invalid DWARF address index {index:?}: {e}"))?;
                    addr = Some(a);
                }
                // Any non-static DWARF operation (frame/register/deref/etc.) means NOT a fixed RAM address.
                _ => return Ok(None),
            }
        }
        Ok(addr)
    }

    fn decode_member_byte_offset(
        &self,
        unit: &Unit<Reader<'a>>,
        entry: &DebuggingInformationEntry<Reader<'a>>,
    ) -> PResult<MemberOffset> {
        let Some(attr) = self.attr_value(entry, gimli::DW_AT_data_member_location)? else {
            return Ok(MemberOffset::Missing);
        };
        if let Some(u) = attr.udata_value() {
            return Ok(MemberOffset::Found(u));
        }
        if let Some(s) = attr.sdata_value() {
            let u = u64::try_from(s)
                .map_err(|_| "negative DW_AT_data_member_location value".to_string())?;
            return Ok(MemberOffset::Found(u));
        }
        if let Some(expr) = attr.exprloc_value() {
            let mut ops = expr.operations(unit.encoding());
            let mut offset = 0u64;
            let mut saw_constant = false;
            while let Some(op) = ops
                .next()
                .map_err(|e| format!("malformed DW_AT_data_member_location expression: {e}"))?
            {
                if let Operation::PlusConstant { value } = op {
                    let next = offset.checked_add(value).ok_or_else(|| {
                        "DW_AT_data_member_location offset overflows u64".to_string()
                    })?;
                    offset = next;
                    saw_constant = true;
                } else {
                    // Any dereference/register/dup operation means the location is only
                    // known at runtime (e.g. virtual base) and cannot be used for tuning.
                    return Ok(MemberOffset::Unsupported);
                }
            }
            if saw_constant {
                return Ok(MemberOffset::Found(offset));
            }
        }
        Ok(MemberOffset::Unsupported)
    }

    fn attr_value(
        &self,
        entry: &DebuggingInformationEntry<Reader<'a>>,
        attr_name: gimli::DwAt,
    ) -> PResult<Option<AttributeValue<Reader<'a>>>> {
        entry
            .attr_value(attr_name)
            .map_err(|e| format!("malformed DWARF attribute {attr_name:?}: {e}"))
    }

    fn attr_flag(
        &self,
        entry: &DebuggingInformationEntry<Reader<'a>>,
        attr_name: gimli::DwAt,
    ) -> PResult<Option<bool>> {
        match self.attr_value(entry, attr_name)? {
            None => Ok(None),
            Some(AttributeValue::Flag(flag)) => Ok(Some(flag)),
            Some(other) => Err(format!(
                "DWARF attribute {attr_name:?} has non-flag form {other:?}"
            )),
        }
    }

    fn resolve_unit_attr_ref(
        &self,
        unit: &Unit<Reader<'a>>,
        entry: &DebuggingInformationEntry<Reader<'a>>,
        attr_name: gimli::DwAt,
    ) -> PResult<Option<UnitOffset>> {
        match self.attr_value(entry, attr_name)? {
            None => Ok(None),
            Some(AttributeValue::UnitRef(off)) => Ok(Some(off)),
            Some(AttributeValue::DebugInfoRef(di_off)) => {
                // Cross-unit references are not resolvable against this Unit's DIE tree.
                Ok(di_off.to_unit_offset(&unit.header))
            }
            Some(AttributeValue::DebugTypesRef(signature)) => Err(format!(
                "DWARF type units are not supported ({attr_name:?} references type signature {signature:?}); rebuild without -fdebug-types-section"
            )),
            Some(other) => Err(format!(
                "DWARF reference attribute {attr_name:?} has unexpected form {other:?}"
            )),
        }
    }

    fn attr_string(
        &mut self,
        unit: &Unit<Reader<'a>>,
        entry: &DebuggingInformationEntry<Reader<'a>>,
        attr_name: gimli::DwAt,
    ) -> PResult<Option<String>> {
        let Some(attr) = self.attr_value(entry, attr_name)? else {
            return Ok(None);
        };
        let s = self
            .dwarf
            .attr_string(unit, attr)
            .map_err(|e| format!("malformed DWARF string attribute {attr_name:?}: {e}"))?;
        // Copy budgets must be charged before allocating: invalid UTF-8 expands up to
        // 3x via U+FFFD in `to_string_lossy`, and a single DWARF string can otherwise
        // allocate hundreds of MiB before the post-allocation budget check runs.
        let raw_len = s.len();
        if raw_len > MAX_CU_NAME_BYTES {
            return Err(format!(
                "DWARF attribute {attr_name:?} name exceeds the {MAX_CU_NAME_BYTES}-byte per-name safety limit"
            ));
        }
        let remaining = MAX_NAME_COPY_BYTES.saturating_sub(self.name_bytes_used);
        if raw_len.saturating_mul(3) > remaining {
            return Err(format!(
                "DWARF name/canonical-path expansion exceeds the {MAX_NAME_COPY_BYTES}-byte safety budget"
            ));
        }
        let owned = s.to_string_lossy().into_owned();
        self.consume_name_bytes(owned.len())?;
        Ok(Some(owned))
    }

    fn attr_u64(
        &self,
        entry: &DebuggingInformationEntry<Reader<'a>>,
        attr_name: gimli::DwAt,
    ) -> PResult<Option<u64>> {
        match self.attr_value(entry, attr_name)? {
            None => Ok(None),
            Some(attr) => {
                if let Some(value) = attr.udata_value() {
                    Ok(Some(value))
                } else if let Some(value) = attr.sdata_value() {
                    let value = u64::try_from(value).map_err(|_| {
                        format!("DWARF attribute {attr_name:?} has negative value {value}")
                    })?;
                    Ok(Some(value))
                } else {
                    Err(format!(
                        "DWARF attribute {attr_name:?} is not an integer constant: {attr:?}"
                    ))
                }
            }
        }
    }

    #[allow(dead_code)]
    fn attr_i64(
        &self,
        entry: &DebuggingInformationEntry<Reader<'a>>,
        attr_name: gimli::DwAt,
    ) -> PResult<Option<i64>> {
        match self.attr_value(entry, attr_name)? {
            None => Ok(None),
            Some(attr) => {
                // DW_FORM_data1/2/4 are *unsigned* bit patterns. gimli's
                // `sdata_value()` sign-extends them, which corrupts GCC enumeration
                // constants such as 200 or 40000. Only DW_FORM_sdata is signed; data
                // forms must be taken at face value (negative constants use sdata).
                let value = match attr {
                    AttributeValue::Sdata(v) => Some(v),
                    AttributeValue::Data1(v) => Some(i64::from(v)),
                    AttributeValue::Data2(v) => Some(i64::from(v)),
                    AttributeValue::Data4(v) => Some(i64::from(v)),
                    AttributeValue::Data8(v) => i64::try_from(v).ok(),
                    AttributeValue::Udata(v) => i64::try_from(v).ok(),
                    _ => None,
                };
                value.map(Some).ok_or_else(|| {
                    format!(
                        "DWARF attribute {attr_name:?} is not a signed 64-bit integer: {attr:?}"
                    )
                })
            }
        }
    }

    /// Reads `DW_AT_bit_offset` signed. GCC emits negative values as `sdata`, while
    /// Clang encodes the same two's-complement sentinel in `data8` (e.g. 0xffff…f).
    /// `data1/2/4` are unusual for this attribute but are sign-extended from their
    /// own width to match DWARF4's historical signed bit-offset convention.
    fn attr_bit_offset_i64(
        &self,
        entry: &DebuggingInformationEntry<Reader<'a>>,
    ) -> PResult<Option<i64>> {
        let attr_name = gimli::DW_AT_bit_offset;
        match self.attr_value(entry, attr_name)? {
            None => Ok(None),
            Some(attr) => {
                let value = match attr {
                    AttributeValue::Sdata(v) => Some(v),
                    AttributeValue::Data1(v) => Some(i64::from(v as i8)),
                    AttributeValue::Data2(v) => Some(i64::from(v as i16)),
                    AttributeValue::Data4(v) => Some(i64::from(v as i32)),
                    AttributeValue::Data8(v) => Some(v as i64),
                    AttributeValue::Udata(v) => Some(v as i64),
                    _ => None,
                };
                value.map(Some).ok_or_else(|| {
                    format!("DWARF attribute {attr_name:?} is not an integer constant: {attr:?}")
                })
            }
        }
    }
}

/// Selects a fixed-width container wholly inside the parent aggregate that covers
/// `[bit_start, bit_start + width)`. The returned offset is from the container's
/// least-significant numeric bit so `ScalarSpec::Bitfield` can decode it unchanged.
fn choose_bitfield_container(
    endian: Endianness,
    parent_size: u64,
    bit_start: u64,
    width: u64,
    preferred: Option<(u8, u64)>,
) -> Option<(u8, u64, u8)> {
    if width == 0 || width > 64 || parent_size == 0 {
        return None;
    }
    let first_byte = bit_start / 8;
    let mut candidates = Vec::with_capacity(5);
    if let Some(preferred) = preferred {
        candidates.push(preferred);
    }
    for bytes in [1u8, 2, 4, 8] {
        // Prefer the latest possible start byte so a field near the end of the
        // aggregate can still fit by moving the container start backward.
        let Some(latest_start) = parent_size.checked_sub(u64::from(bytes)) else {
            continue;
        };
        candidates.push((bytes, first_byte.min(latest_start)));
    }
    for (bytes, start_byte) in candidates {
        let container_bits = u64::from(bytes) * 8;
        let Some(end_byte) = start_byte.checked_add(u64::from(bytes)) else {
            continue;
        };
        if end_byte > parent_size || container_bits < width {
            continue;
        }
        let Some(start_bit) = start_byte.checked_mul(8) else {
            continue;
        };
        let Some(offset_from_start) = bit_start.checked_sub(start_bit) else {
            continue;
        };
        let Some(end_in_container) = offset_from_start.checked_add(width) else {
            continue;
        };
        if end_in_container > container_bits {
            continue;
        }
        let lsb_offset = match endian {
            Endianness::Little => offset_from_start,
            Endianness::Big => container_bits - end_in_container,
        };
        let Ok(lsb_offset) = u8::try_from(lsb_offset) else {
            continue;
        };
        return Some((bytes, start_byte, lsb_offset));
    }
    None
}

#[derive(Debug, Clone, Copy)]
enum MemberOffset {
    Found(u64),
    Missing,
    Unsupported,
}

#[cfg(test)]
mod tests {
    use super::{
        IntegralKind, LayoutMember, MAX_ARRAY_DIMS, MAX_DWARF_SECTION_BYTES,
        MAX_ELF_SYMBOL_ENTRIES, MAX_ELF_SYMBOL_NAME_BYTES, MAX_SCOPE_VISITS, PlainDecision,
        account_dwarf_section, build_cu_label, classify_alloc_section, decompress_dwarf_section,
        parse_elf_bytes, prove_attr_less_layout, stable_source_identity, validate_array_dims,
    };
    use object::{Architecture, CompressionFormat};
    use swdscope_core::{MemoryRegionKind, ScalarSpec};

    #[test]
    fn writable_peripheral_sections_are_never_whitelisted_as_sram() {
        assert_eq!(
            classify_alloc_section(Architecture::Arm, true, 0x2000_0000, 0x1000, true).unwrap(),
            MemoryRegionKind::Sram
        );
        assert_eq!(
            classify_alloc_section(Architecture::Arm, true, 0x0800_0000, 0x1000, false).unwrap(),
            MemoryRegionKind::Flash
        );
        // A malformed/unusual ELF must not turn MMIO or PPB into a safe SRAM/Flash region.
        assert_eq!(
            classify_alloc_section(Architecture::Arm, true, 0x4000_4404, 4, true).unwrap(),
            MemoryRegionKind::Unknown
        );
        assert_eq!(
            classify_alloc_section(Architecture::Arm, true, 0x4000_0000, 0x1000, false).unwrap(),
            MemoryRegionKind::Unknown
        );
        assert_eq!(
            classify_alloc_section(Architecture::Arm, true, 0xE000_ED00, 4, true).unwrap(),
            MemoryRegionKind::Unknown
        );
        // CCM/DTCM share 0x1000_0000..0x2000_0000 with vendor-specific code/XIP
        // regions on other Cortex-M devices. They are never inferred as writable SRAM
        // from ELF attributes alone; projects using them must declare memory_regions.
        for ccm_address in [0x1000_0000, 0x1FFF_FF00] {
            assert_eq!(
                classify_alloc_section(Architecture::Arm, true, ccm_address, 0x100, true).unwrap(),
                MemoryRegionKind::Unknown
            );
        }
        assert!(classify_alloc_section(Architecture::Arm, true, u64::MAX - 3, 16, true).is_err());
        // ARM without confirmed M-profile evidence is never auto-whitelisted.
        assert_eq!(
            classify_alloc_section(Architecture::Arm, false, 0x2000_0000, 0x1000, true).unwrap(),
            MemoryRegionKind::Unknown
        );
        assert_eq!(
            classify_alloc_section(Architecture::Arm, false, 0x0800_0000, 0x1000, false).unwrap(),
            MemoryRegionKind::Unknown
        );
        // Non-ARM architectures never inherit Cortex-M SRAM/Flash classification.
        assert_eq!(
            classify_alloc_section(Architecture::Xtensa, false, 0x3FF0_0000, 0x1000, true).unwrap(),
            MemoryRegionKind::Unknown
        );
        assert_eq!(
            classify_alloc_section(Architecture::X86_64, false, 0x0800_0000, 0x1000, false)
                .unwrap(),
            MemoryRegionKind::Unknown
        );
        assert_eq!(
            classify_alloc_section(Architecture::Aarch64, false, 0x2000_0000, 0x1000, true)
                .unwrap(),
            MemoryRegionKind::Unknown
        );
    }

    #[test]
    fn dwarf_and_array_budgets_reject_resource_amplification() {
        let mut total = 0;
        assert!(account_dwarf_section(1 << 30, &mut total).is_err());
        assert!(account_dwarf_section(128, &mut total).is_ok());
        assert!(validate_array_dims(&[65536]).is_some());
        assert!(validate_array_dims(&[1; MAX_ARRAY_DIMS]).is_some());
        assert!(validate_array_dims(&[1; MAX_ARRAY_DIMS + 1]).is_none());
        assert!(validate_array_dims(&[0]).is_none());
        assert!(validate_array_dims(&[usize::MAX, 2]).is_none());
    }

    #[test]
    fn cu_labels_disambiguate_same_basename_from_different_directories() {
        let a = build_cu_label("foo.c", "a/foo.c", 0);
        let b = build_cu_label("foo.c", "b/foo.c", 0);
        assert_ne!(a, b);
        assert!(a.starts_with("foo_c_"));
        assert!(!a.contains('.'));
    }

    #[test]
    fn cu_labels_disambiguate_repeated_units_with_identical_paths() {
        let first = build_cu_label("foo.c", "a/foo.c", 0);
        let second = build_cu_label("foo.c", "a/foo.c", 1);
        assert_ne!(first, second);
    }

    #[test]
    fn cu_identity_is_canonical_and_never_collapses_common_suffix_paths() {
        assert_eq!(stable_source_identity("foo.c", "/work/a"), "/work/a/foo.c");
        assert_eq!(stable_source_identity("foo.c", "/work/b"), "/work/b/foo.c");
        assert_eq!(
            stable_source_identity("src/foo.c", "/work/project"),
            "/work/project/src/foo.c"
        );
        assert_eq!(
            stable_source_identity("src/foo.c", "/tmp/project"),
            "/tmp/project/src/foo.c"
        );
        assert_eq!(
            stable_source_identity("C:\\work\\project\\src\\foo.c", "C:/work/project"),
            "c:/work/project/src/foo.c"
        );
        assert_eq!(
            stable_source_identity("C:/work/a/foo.c", "C:/work/b"),
            "c:/work/a/foo.c"
        );
        assert_ne!(
            stable_source_identity("/d1/common/same.c", "/proj"),
            stable_source_identity("/d2/common/same.c", "/proj")
        );
        assert_ne!(
            stable_source_identity("common/same.c", "/d1"),
            stable_source_identity("common/same.c", "/d2")
        );
        assert_eq!(
            stable_source_identity("../common/same.c", "/d1/app"),
            "/d1/common/same.c"
        );
    }

    const ZSTD_RLE_BLOCK: usize = 128 * 1024;

    /// Builds a valid zstd frame whose single RLE block expands `output_len` bytes from
    /// one repeated byte. An omitted Frame_Content_Size keeps the header tiny.
    fn zstd_rle_frame(byte: u8, output_len: usize) -> Vec<u8> {
        let mut frame = vec![0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x38];
        if output_len == 0 {
            frame.extend_from_slice(&[1, 0, 0]); // last Raw block of size 0
            return frame;
        }
        let mut remaining = output_len;
        while remaining > 0 {
            let block_len = remaining.min(ZSTD_RLE_BLOCK);
            remaining -= block_len;
            let last = u32::from(remaining == 0);
            let header = last | (1 << 1) | ((block_len as u32) << 3);
            frame.extend_from_slice(&header.to_le_bytes()[..3]);
            frame.push(byte);
        }
        frame
    }

    fn zstd_skippable_frame(payload: &[u8]) -> Vec<u8> {
        let mut frame = Vec::new();
        frame.extend_from_slice(&0x184D_2A50u32.to_le_bytes());
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(payload);
        frame
    }

    #[test]
    fn zstd_rle_bomb_is_stopped_by_budget_even_when_header_understates_size() {
        // 4096 RLE blocks * 128 KiB = 512 MiB from a ~16 KiB input, matching the
        // independently reproduced ch_size=1024 decompression bomb.
        let bomb = zstd_rle_frame(0, 512 * 1024 * 1024);
        assert!(bomb.len() < 20 * 1024, "bomb len {}", bomb.len());
        let compressed = object::CompressedData {
            format: CompressionFormat::Zstandard,
            data: &bomb,
            uncompressed_size: 1024,
        };
        let err = decompress_dwarf_section(".debug_info", compressed, 64 * 1024)
            .expect_err("zstd bomb must hit the output budget");
        assert!(err.contains("DWARF budget exceeded"), "{err}");
        assert!(err.contains(".debug_info"), "{err}");
        assert!(err.contains("budget"), "{err}");
    }

    #[test]
    fn zstd_multiframe_and_skippable_frames_decode_in_order() {
        let mut stream = Vec::new();
        stream.extend_from_slice(&zstd_skippable_frame(b"unused metadata"));
        stream.extend_from_slice(&zstd_rle_frame(b'A', 10));
        stream.extend_from_slice(&zstd_skippable_frame(&[]));
        stream.extend_from_slice(&zstd_rle_frame(b'B', 5));
        let compressed = object::CompressedData {
            format: CompressionFormat::Zstandard,
            data: &stream,
            uncompressed_size: 15,
        };
        let out = decompress_dwarf_section(".debug_info", compressed, MAX_DWARF_SECTION_BYTES)
            .expect("valid multiframe zstd must decompress");
        assert_eq!(out.as_ref(), b"AAAAAAAAAABBBBB");
    }

    #[test]
    fn zlib_dwarf_decodes_normally_and_rejects_over_budget_expansion() {
        use std::io::Write;

        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(b"hello dwarf").unwrap();
        let small = encoder.finish().unwrap();
        let compressed = object::CompressedData {
            format: CompressionFormat::Zlib,
            data: &small,
            uncompressed_size: 11,
        };
        assert_eq!(
            decompress_dwarf_section(".debug_info", compressed, MAX_DWARF_SECTION_BYTES)
                .unwrap()
                .as_ref(),
            b"hello dwarf"
        );

        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(&vec![0u8; 1024 * 1024]).unwrap();
        let bomb = encoder.finish().unwrap();
        let compressed = object::CompressedData {
            format: CompressionFormat::Zlib,
            data: &bomb,
            uncompressed_size: 1024, // attacker-controlled, understated
        };
        let err = decompress_dwarf_section(".debug_info", compressed, 4096)
            .expect_err("zlib bomb must hit the output budget");
        assert!(err.contains("DWARF budget exceeded"), "{err}");
        assert!(err.contains(".debug_info"), "{err}");
    }

    struct TestElfSection {
        name: &'static str,
        addr: u32,
        flags: u32,
        sh_type: u32,
        link: u32,
        data: Vec<u8>,
    }

    impl TestElfSection {
        fn progbits(name: &'static str, addr: u32, flags: u32, data: Vec<u8>) -> Self {
            Self {
                name,
                addr,
                flags,
                sh_type: 1,
                link: 0,
                data,
            }
        }
    }

    fn arm_attributes_with_profile(profile: u8) -> Vec<u8> {
        // EABI .ARM.attributes: version 'A', one "aeabi" subsection containing one
        // Tag_File sub-subsection with Tag_CPU_arch_profile (7) = profile character.
        let subsubsection = [1u8, 7, 0, 0, 0, 7, profile];
        let subsection_len = (4 + 6 + subsubsection.len()) as u32;
        let mut out = vec![b'A'];
        out.extend_from_slice(&subsection_len.to_le_bytes());
        out.extend_from_slice(b"aeabi\0");
        out.extend_from_slice(&subsubsection);
        out
    }

    fn arm_attributes_section(profile: u8) -> TestElfSection {
        TestElfSection {
            name: ".ARM.attributes",
            addr: 0,
            flags: 0,
            sh_type: 0x7000_0003, // SHT_ARM_ATTRIBUTES
            link: 0,
            data: arm_attributes_with_profile(profile),
        }
    }

    /// Minimal linked ELF32 little-endian executable with a section table and no
    /// program headers. Used to exercise architecture classification and DWARF budgets
    /// deterministically without any external compiler/toolchain.
    fn build_elf32(machine: u16, sections: &[TestElfSection]) -> Vec<u8> {
        let mut shstrtab = vec![0u8];
        let mut name_offsets = Vec::with_capacity(sections.len());
        for section in sections {
            name_offsets.push(shstrtab.len() as u32);
            shstrtab.extend_from_slice(section.name.as_bytes());
            shstrtab.push(0);
        }
        let shstrtab_name_offset = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".shstrtab\0");

        let mut image = vec![0u8; 52];
        let mut data_offsets = Vec::with_capacity(sections.len());
        for section in sections {
            while !image.len().is_multiple_of(4) {
                image.push(0);
            }
            data_offsets.push(image.len() as u32);
            image.extend_from_slice(&section.data);
        }
        while !image.len().is_multiple_of(4) {
            image.push(0);
        }
        let shstrtab_offset = image.len() as u32;
        image.extend_from_slice(&shstrtab);
        while !image.len().is_multiple_of(4) {
            image.push(0);
        }

        let shoff = image.len() as u32;
        let shnum = sections.len() + 2;
        image.extend_from_slice(&[0u8; 40]); // SHT_NULL
        for (index, section) in sections.iter().enumerate() {
            image.extend_from_slice(&name_offsets[index].to_le_bytes());
            image.extend_from_slice(&section.sh_type.to_le_bytes());
            image.extend_from_slice(&section.flags.to_le_bytes());
            image.extend_from_slice(&section.addr.to_le_bytes());
            image.extend_from_slice(&data_offsets[index].to_le_bytes());
            image.extend_from_slice(&(section.data.len() as u32).to_le_bytes());
            image.extend_from_slice(&section.link.to_le_bytes()); // sh_link
            image.extend_from_slice(&0u32.to_le_bytes()); // sh_info
            image.extend_from_slice(&4u32.to_le_bytes()); // sh_addralign
            image.extend_from_slice(&0u32.to_le_bytes()); // sh_entsize
        }
        image.extend_from_slice(&shstrtab_name_offset.to_le_bytes());
        image.extend_from_slice(&3u32.to_le_bytes()); // SHT_STRTAB
        image.extend_from_slice(&0u32.to_le_bytes());
        image.extend_from_slice(&0u32.to_le_bytes());
        image.extend_from_slice(&shstrtab_offset.to_le_bytes());
        image.extend_from_slice(&(shstrtab.len() as u32).to_le_bytes());
        image.extend_from_slice(&0u32.to_le_bytes());
        image.extend_from_slice(&0u32.to_le_bytes());
        image.extend_from_slice(&1u32.to_le_bytes());
        image.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(image.len(), shoff as usize + shnum * 40);

        image[0..4].copy_from_slice(b"\x7fELF");
        image[4] = 1; // ELFCLASS32
        image[5] = 1; // little endian
        image[6] = 1; // EV_CURRENT
        image[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        image[18..20].copy_from_slice(&machine.to_le_bytes());
        image[20..24].copy_from_slice(&1u32.to_le_bytes());
        image[32..36].copy_from_slice(&shoff.to_le_bytes());
        image[40..42].copy_from_slice(&52u16.to_le_bytes());
        image[46..48].copy_from_slice(&40u16.to_le_bytes());
        image[48..50].copy_from_slice(&(shnum as u16).to_le_bytes());
        image[50..52].copy_from_slice(&((sections.len() + 1) as u16).to_le_bytes());
        image
    }

    fn dwarf_fanout_abbrev() -> Vec<u8> {
        vec![
            // 1: compile_unit (children), DW_AT_name string
            1, 0x11, 1, 0x03, 0x08, 0, 0, //
            // 2: variable, name string, type ref4, location exprloc
            2, 0x34, 0, 0x03, 0x08, 0x49, 0x13, 0x02, 0x18, 0, 0, //
            // 3: structure_type (children), name string, byte_size data1
            3, 0x13, 1, 0x03, 0x08, 0x0b, 0x0b, 0, 0, //
            // 4: member, name string, type ref4, data_member_location data1
            4, 0x0d, 0, 0x03, 0x08, 0x49, 0x13, 0x38, 0x0b, 0, 0, //
            // 5: base_type, name string, byte_size data1, encoding data1
            5, 0x24, 0, 0x03, 0x08, 0x0b, 0x0b, 0x3e, 0x0b, 0, 0, //
            0,
        ]
    }

    /// Hand-written DWARF4 CU with a single global variable whose type T_depth is a
    /// shared two-member tree: T0{u32 a,b;} T1{T0 a,b;} ... Tdepth{T(depth-1) a,b;}.
    /// Expanding it naively yields ~2^(depth+1) nodes from O(depth) DIEs.
    fn dwarf_fanout_info(depth: usize) -> Vec<u8> {
        let mut info = Vec::new();
        info.extend_from_slice(&[0u8; 4]); // unit_length patched later
        info.extend_from_slice(&4u16.to_le_bytes()); // DWARF version 4
        info.extend_from_slice(&0u32.to_le_bytes()); // abbrev offset
        info.push(4); // address size
        info.push(1); // compile_unit
        info.extend_from_slice(b"fanout.c\0");
        info.push(2); // variable
        info.extend_from_slice(b"g_fanout\0");
        let variable_type_ref_pos = info.len();
        info.extend_from_slice(&[0u8; 4]);
        info.push(5); // exprloc length
        info.push(0x03); // DW_OP_addr
        info.extend_from_slice(&0x2000_0000u32.to_le_bytes());

        let base_type_offset = info.len() as u32;
        info.push(5); // base_type u32
        info.extend_from_slice(b"unsigned int\0");
        info.push(4);
        info.push(0x07); // DW_ATE_unsigned

        let mut struct_offsets = Vec::with_capacity(depth + 1);
        for level in 0..=depth {
            struct_offsets.push(info.len() as u32);
            info.push(3); // structure_type
            info.extend_from_slice(format!("T{level}\0").as_bytes());
            info.push(8); // byte_size (not used for AST expansion)
            let child_offset = if level == 0 {
                base_type_offset
            } else {
                struct_offsets[level - 1]
            };
            for (member_index, member_name) in ["a", "b"].into_iter().enumerate() {
                info.push(4); // member
                info.extend_from_slice(format!("{member_name}\0").as_bytes());
                info.extend_from_slice(&child_offset.to_le_bytes());
                let member_offset = if level == 0 { member_index * 4 } else { 0 };
                info.push(member_offset as u8); // data_member_location
            }
            info.push(0); // end structure children
        }
        info.push(0); // end CU children
        info[variable_type_ref_pos..variable_type_ref_pos + 4]
            .copy_from_slice(&struct_offsets[depth].to_le_bytes());
        let unit_length = (info.len() - 4) as u32;
        info[0..4].copy_from_slice(&unit_length.to_le_bytes());
        info
    }

    fn fanout_dwarf_elf(depth: usize) -> Vec<u8> {
        build_elf32(
            40,
            &[
                TestElfSection::progbits(".debug_info", 0, 0, dwarf_fanout_info(depth)),
                TestElfSection::progbits(".debug_abbrev", 0, 0, dwarf_fanout_abbrev()),
            ],
        )
    }

    #[test]
    fn shared_type_dwarf_fixture_below_budget_still_parses() {
        let elf = fanout_dwarf_elf(3);
        let table = parse_elf_bytes(&elf).expect("small shared-type fixture must parse");
        let leaf = table
            .resolve_path("g_fanout.a.a.a.a")
            .expect("expanded member path missing");
        assert_eq!(leaf.value_type, ScalarSpec::U32);
        assert_eq!(leaf.address, 0x2000_0000);
    }

    #[test]
    fn shared_type_die_exponential_fanout_is_rejected_by_global_budget() {
        let elf = fanout_dwarf_elf(25);
        assert!(
            elf.len() < 16 * 1024,
            "exponential DWARF fixture should stay tiny, got {} bytes",
            elf.len()
        );
        let err = parse_elf_bytes(&elf)
            .expect_err("2^25 shared-type expansion must hit the global AST budget");
        let msg = err.to_string();
        assert!(msg.contains("structural limits exceeded"), "{msg}");
        assert!(msg.contains("expanded AST/type budget"), "{msg}");
    }

    fn proof_plain(byte_off: u64, member_size: u64, integral_kind: IntegralKind) -> LayoutMember {
        LayoutMember::Plain {
            offset: gimli::UnitOffset(0),
            member_type: gimli::UnitOffset(0),
            member_name: "m".to_string(),
            member_path: "g.m".to_string(),
            byte_off,
            member_size,
            integral_kind,
        }
    }

    fn proof_explicit(start: Option<u64>, bit_width: u64) -> LayoutMember {
        LayoutMember::ExplicitBitfield {
            node: None,
            field_start: start,
            bit_width,
        }
    }

    #[test]
    fn layout_proof_never_anchors_unsupported_integral_or_emits_bool_guess() {
        // y at byte 2 is only forced to byte 2 when the following 16-byte x is
        // wrongly treated as a fixed byte anchor (old NonIntegral behaviour).
        // An unsupported integer x is movable and the pair must both be skipped.
        let mut decisions = vec![PlainDecision::Skip; 3];
        let plans = vec![
            proof_explicit(Some(0), 3),
            proof_plain(2, 1, IntegralKind::SupportedIntegral),
            proof_plain(3, 16, IntegralKind::UnsupportedIntegral),
        ];
        let _ = prove_attr_less_layout(&plans, 20, &mut decisions);
        assert!(matches!(decisions[1], PlainDecision::Skip));
        assert!(matches!(decisions[2], PlainDecision::Skip));

        let mut anchor_decisions = vec![PlainDecision::Skip; 3];
        let anchor_plans = vec![
            proof_explicit(Some(0), 3),
            proof_plain(2, 1, IntegralKind::SupportedIntegral),
            proof_plain(3, 16, IntegralKind::NonIntegral),
        ];
        assert!(prove_attr_less_layout(
            &anchor_plans,
            20,
            &mut anchor_decisions
        ));
        assert!(matches!(anchor_decisions[1], PlainDecision::Plain));
        assert!(matches!(anchor_decisions[2], PlainDecision::Plain));

        // A unique but non-byte-aligned position is a proven invisible
        // bitfield for a supported integer, but must be skipped for boolean
        // and unsupported integral storage.
        for (kind, expected_bitfield) in [
            (IntegralKind::SupportedIntegral, true),
            (IntegralKind::BoolCandidate, false),
            (IntegralKind::UnsupportedIntegral, false),
        ] {
            let mut decisions = vec![PlainDecision::Skip; 3];
            let plans = vec![
                proof_explicit(Some(0), 1),
                proof_plain(0, 1, kind),
                proof_explicit(Some(9), 1),
            ];
            assert!(prove_attr_less_layout(&plans, 2, &mut decisions));
            assert_eq!(
                matches!(decisions[1], PlainDecision::Bitfield(1)),
                expected_bitfield,
                "{kind:?}: {decisions:?}"
            );
        }
    }

    #[test]
    fn layout_proof_only_plain_decodes_byte_exclusive_candidates() {
        // A byte-aligned Bool with no shared bits may stay ordinary; an
        // UnsupportedIntegral is never emitted even when uniquely placed.
        for (kind, expect_plain) in [
            (IntegralKind::SupportedIntegral, true),
            (IntegralKind::BoolCandidate, true),
            (IntegralKind::UnsupportedIntegral, false),
        ] {
            let mut decisions = vec![PlainDecision::Skip; 1];
            let plans = vec![proof_plain(0, 1, kind)];
            assert!(prove_attr_less_layout(&plans, 1, &mut decisions));
            assert_eq!(
                matches!(decisions[0], PlainDecision::Plain),
                expect_plain,
                "{kind:?}: {decisions:?}"
            );
        }
    }

    /// Minimal DWARF4 ELF with two structs whose array members have overflowing
    /// or inconsistent declared byte sizes. Neither array may reject the ELF or
    /// become a trusted anchor that exposes the following integer member.
    fn array_overflow_fixture() -> Vec<u8> {
        let abbrev = vec![
            1, 0x11, 1, 0x03, 0x08, 0, 0, // CU name
            2, 0x34, 0, 0x03, 0x08, 0x49, 0x13, 0x02, 0x18, 0, 0, // variable
            3, 0x13, 1, 0x03, 0x08, 0x0b, 0x0b, 0, 0, // struct name + size
            4, 0x0d, 0, 0x03, 0x08, 0x49, 0x13, 0x38, 0x0b, 0, 0, // member
            5, 0x24, 0, 0x03, 0x08, 0x0b, 0x0b, 0x3e, 0x0b, 0, 0, // u32 base
            6, 0x01, 1, 0x49, 0x13, 0x51, 0x07, 0, 0, // array stride data8
            7, 0x01, 1, 0x49, 0x13, 0x51, 0x07, 0x0b, 0x0b, 0, 0, // array + byte_size
            8, 0x21, 0, 0x2f, 0x07, 0, 0, // subrange upper_bound data8
            0,
        ];
        let mut info = vec![0u8; 4];
        info.extend(4u16.to_le_bytes());
        info.extend(0u32.to_le_bytes());
        info.push(4); // address size
        info.push(1);
        info.extend(b"arr.c\0");

        // g_ovf variable.
        info.push(2);
        info.extend(b"g_ovf\0");
        let g_ovf_type_patch = info.len();
        info.extend(0u32.to_le_bytes());
        info.extend([5, 0x03]);
        info.extend(0x2000_0000u32.to_le_bytes());

        // struct S { bad[]; u32 b@4; }.
        let s1_off = info.len() as u32;
        info.push(3);
        info.extend(b"S\0");
        info.extend([8, 4]);
        info.extend(b"bad\0");
        let s1_bad_type_patch = info.len();
        info.extend(0u32.to_le_bytes());
        info.push(0);
        info.push(4);
        info.extend(b"b\0");
        let s1_b_type_patch = info.len();
        info.extend(0u32.to_le_bytes());
        info.push(4);
        info.push(0); // end S children

        // g_bad variable.
        info.push(2);
        info.extend(b"g_bad\0");
        let g_bad_type_patch = info.len();
        info.extend(0u32.to_le_bytes());
        info.extend([5, 0x03]);
        info.extend(0x2000_0010u32.to_le_bytes());

        // struct S2 { bad2[]; u32 b@4; }.
        let s2_off = info.len() as u32;
        info.push(3);
        info.extend(b"S2\0");
        info.extend([8, 4]);
        info.extend(b"bad2\0");
        let s2_bad_type_patch = info.len();
        info.extend(0u32.to_le_bytes());
        info.push(0);
        info.push(4);
        info.extend(b"b\0");
        let s2_b_type_patch = info.len();
        info.extend(0u32.to_le_bytes());
        info.push(4);
        info.push(0); // end S2 children

        let base_off = info.len() as u32;
        info.push(5);
        info.extend(b"unsigned int\0");
        info.extend([4, 7]);

        let array_ovf_off = info.len() as u32;
        info.push(6);
        info.extend(base_off.to_le_bytes());
        info.extend(0x1_0000_0000u64.to_le_bytes()); // byte_stride
        info.push(8);
        info.extend(0xFFFF_FFFFu64.to_le_bytes()); // upper_bound => 2^32 elems
        info.push(0); // end array children

        let array_bad_off = info.len() as u32;
        info.push(7);
        info.extend(base_off.to_le_bytes());
        info.extend(4u64.to_le_bytes()); // byte_stride
        info.push(4); // inconsistent declared byte_size (actual span 8)
        info.push(8);
        info.extend(1u64.to_le_bytes()); // 2 elements
        info.push(0); // end array children

        info[g_ovf_type_patch..g_ovf_type_patch + 4].copy_from_slice(&s1_off.to_le_bytes());
        info[g_bad_type_patch..g_bad_type_patch + 4].copy_from_slice(&s2_off.to_le_bytes());
        info[s1_bad_type_patch..s1_bad_type_patch + 4]
            .copy_from_slice(&array_ovf_off.to_le_bytes());
        info[s1_b_type_patch..s1_b_type_patch + 4].copy_from_slice(&base_off.to_le_bytes());
        info[s2_bad_type_patch..s2_bad_type_patch + 4]
            .copy_from_slice(&array_bad_off.to_le_bytes());
        info[s2_b_type_patch..s2_b_type_patch + 4].copy_from_slice(&base_off.to_le_bytes());
        info.push(0); // end CU children
        patch_unit_length(&mut info);
        build_elf32(
            40,
            &[
                TestElfSection::progbits(".debug_info", 0, 0, info),
                TestElfSection::progbits(".debug_abbrev", 0, 0, abbrev),
            ],
        )
    }

    #[test]
    fn overflowing_and_inconsistent_arrays_are_unknown_barriers_not_errors() {
        let elf = array_overflow_fixture();
        let table = parse_elf_bytes(&elf)
            .expect("overflowing array sizes must skip the member, not reject the ELF");
        assert!(
            table.resolve_path("g_ovf.b").is_none(),
            "overflowing array became a trusted anchor and exposed following integer"
        );
        assert!(
            table.resolve_path("g_bad.b").is_none(),
            "inconsistent array byte_size became a trusted anchor"
        );
    }

    /// Minimal DWARF4 ELF with top-level enum variables and a struct member whose
    /// enumeration has neither an underlying DW_AT_type nor DW_AT_byte_size.
    fn enum_storage_fixture() -> Vec<u8> {
        let abbrev = vec![
            1, 0x11, 1, 0x03, 0x08, 0, 0, // CU name
            2, 0x34, 0, 0x03, 0x08, 0x49, 0x13, 0x02, 0x18, 0, 0, // variable
            3, 0x13, 1, 0x03, 0x08, 0x0b, 0x0b, 0, 0, // struct name + size
            4, 0x0d, 0, 0x03, 0x08, 0x49, 0x13, 0x38, 0x0b, 0, 0, // member
            5, 0x24, 0, 0x03, 0x08, 0x0b, 0x0b, 0x3e, 0x0b, 0, 0, // u32 base
            6, 0x04, 1, 0x03, 0x08, 0x0b, 0x0b, 0, 0, // sized enum
            7, 0x04, 1, 0x03, 0x08, 0, 0, // enum missing byte_size and DW_AT_type
            8, 0x28, 0, 0x03, 0x08, 0x1c, 0x0b, 0, 0, // enumerator data1
            9, 0x28, 0, 0x03, 0x08, 0x1c, 0x0d, 0, 0, // enumerator sdata
            0,
        ];
        let mut info = vec![0u8; 4];
        info.extend(4u16.to_le_bytes());
        info.extend(0u32.to_le_bytes());
        info.push(4);
        info.push(1);
        info.extend(b"enum.c\0");

        let vars = [
            ("g_miss", 0x2000_0000u32),
            ("g_u8", 0x2000_0010u32),
            ("g_u16", 0x2000_0020u32),
            ("g_u32", 0x2000_0030u32),
            ("g_u64", 0x2000_0040u32),
            ("g_b3", 0x2000_0050u32),
            ("g_b16", 0x2000_0060u32),
            ("g_neg", 0x2000_0070u32),
            ("g_bad", 0x2000_0080u32),
            ("g_ctrl", 0x2000_0090u32),
        ];
        let mut var_type_patches = Vec::new();
        for (name, addr) in vars {
            info.push(2);
            info.extend(name.as_bytes());
            info.push(0);
            var_type_patches.push(info.len());
            info.extend(0u32.to_le_bytes());
            info.extend([5, 0x03]);
            info.extend(addr.to_le_bytes());
        }

        // struct Sbad { enum E_missing e@0; u32 b@4; }.
        let bad_struct = info.len() as u32;
        info.push(3);
        info.extend(b"Sbad\0");
        info.push(8);
        info.push(4);
        info.extend(b"e\0");
        let bad_e_type_patch = info.len();
        info.extend(0u32.to_le_bytes());
        info.push(0);
        info.push(4);
        info.extend(b"b\0");
        let bad_b_type_patch = info.len();
        info.extend(0u32.to_le_bytes());
        info.push(4);
        info.push(0);

        // Control struct Sctrl { u32 ok@0; } to prove the base type and member
        // path used by Sbad are otherwise valid.
        let ctrl_struct = info.len() as u32;
        info.push(3);
        info.extend(b"Sctrl\0");
        info.push(4);
        info.push(4);
        info.extend(b"ok\0");
        let ctrl_ok_type_patch = info.len();
        info.extend(0u32.to_le_bytes());
        info.push(0);
        info.push(0);

        let base_off = info.len() as u32;
        info.push(5);
        info.extend(b"unsigned int\0");
        info.extend([4, 7]);

        fn push_enum(
            info: &mut Vec<u8>,
            name: &str,
            size: Option<u8>,
            enumerators: &[(&str, i64)],
        ) -> u32 {
            let off = info.len() as u32;
            info.push(if size.is_some() { 6 } else { 7 });
            info.extend(name.as_bytes());
            info.push(0);
            if let Some(size) = size {
                info.push(size);
            }
            for &(enumerator_name, value) in enumerators {
                if (0..=255).contains(&value) {
                    info.push(8);
                    info.extend(enumerator_name.as_bytes());
                    info.push(0);
                    info.push(value as u8);
                } else {
                    assert_eq!(value, -1, "fixture only encodes -1 as sdata");
                    info.push(9);
                    info.extend(enumerator_name.as_bytes());
                    info.push(0);
                    info.push(0x7f);
                }
            }
            info.push(0);
            off
        }

        let e_miss = push_enum(&mut info, "E_missing", None, &[("E_MISS", 1)]);
        let e_u8 = push_enum(&mut info, "E1", Some(1), &[("E_ONE", 1)]);
        let e_u16 = push_enum(&mut info, "E2", Some(2), &[("E_TWO", 2)]);
        let e_u32 = push_enum(&mut info, "E4", Some(4), &[("E_FOUR", 4)]);
        let e_u64 = push_enum(&mut info, "E8", Some(8), &[("E_EIGHT", 8)]);
        let e_b3 = push_enum(&mut info, "E3", Some(3), &[("E_ODD", 1)]);
        let e_b16 = push_enum(&mut info, "E16B", Some(16), &[("E_WIDE", 1)]);
        let e_neg = push_enum(&mut info, "ENeg", Some(2), &[("E_MINUS", -1)]);
        info.push(0); // end CU children
        patch_unit_length(&mut info);

        let mut set = |patch: usize, off: u32| {
            info[patch..patch + 4].copy_from_slice(&off.to_le_bytes());
        };
        set(var_type_patches[0], e_miss);
        set(var_type_patches[1], e_u8);
        set(var_type_patches[2], e_u16);
        set(var_type_patches[3], e_u32);
        set(var_type_patches[4], e_u64);
        set(var_type_patches[5], e_b3);
        set(var_type_patches[6], e_b16);
        set(var_type_patches[7], e_neg);
        set(var_type_patches[8], bad_struct);
        set(var_type_patches[9], ctrl_struct);
        set(bad_e_type_patch, e_miss);
        set(bad_b_type_patch, base_off);
        set(ctrl_ok_type_patch, base_off);

        build_elf32(
            40,
            &[
                TestElfSection::progbits(".debug_info", 0, 0, info),
                TestElfSection::progbits(".debug_abbrev", 0, 0, abbrev),
            ],
        )
    }

    #[test]
    fn enumeration_without_size_or_underlying_type_is_skipped_not_defaulted_u32() {
        let table = parse_elf_bytes(&enum_storage_fixture())
            .expect("enum without an underlying type or byte size must be skipped, not guessed");
        assert!(
            table.resolve_path("g_miss").is_none(),
            "missing-size enum was exposed with a guessed scalar width"
        );
        assert!(
            table.resolve_path("g_bad.e").is_none(),
            "missing-size enum struct member was exposed"
        );
        assert!(
            table.resolve_path("g_bad.b").is_none(),
            "unknown enum member did not act as a layout barrier for the following integer"
        );
        assert!(
            table.resolve_node_address("g_bad").is_some(),
            "the parent struct itself must remain parseable"
        );
        for (path, expected) in [
            ("g_u8", ScalarSpec::U8),
            ("g_u16", ScalarSpec::U16),
            ("g_u32", ScalarSpec::U32),
            ("g_u64", ScalarSpec::U64),
            ("g_neg", ScalarSpec::I16),
        ] {
            let var = table
                .resolve_path(path)
                .unwrap_or_else(|| panic!("sized enum variable {path} disappeared"));
            assert_eq!(var.value_type, expected, "{path}");
            let variants = var.enum_variants.expect("enum variants missing");
            assert_eq!(variants.len(), 1, "{path}");
        }
        let neg = table.resolve_path("g_neg").unwrap();
        assert_eq!(neg.enum_variants.unwrap()[0].0, -1);
        assert!(
            table.resolve_path("g_b3").is_none(),
            "3-byte enum must remain unsupported"
        );
        assert!(
            table.resolve_path("g_b16").is_none(),
            "16-byte enum must remain unsupported"
        );
        let ctrl = table
            .resolve_path("g_ctrl.ok")
            .expect("control u32 member missing");
        assert_eq!(ctrl.value_type, ScalarSpec::U32);
        assert_eq!(ctrl.address, 0x2000_0090);
    }

    /// Minimal DWARF4 ELF with array members whose subrange bounds are invalid
    /// (lower > upper, and upper == u64::MAX defaulting lower to 0), plus a
    /// control struct with a valid non-zero lower bound.
    fn array_invalid_bounds_fixture() -> Vec<u8> {
        let abbrev = vec![
            1, 0x11, 1, 0x03, 0x08, 0, 0, // CU name
            2, 0x34, 0, 0x03, 0x08, 0x49, 0x13, 0x02, 0x18, 0, 0, // variable
            3, 0x13, 1, 0x03, 0x08, 0x0b, 0x0b, 0, 0, // struct name + size
            4, 0x0d, 0, 0x03, 0x08, 0x49, 0x13, 0x38, 0x0b, 0, 0, // member
            5, 0x24, 0, 0x03, 0x08, 0x0b, 0x0b, 0x3e, 0x0b, 0, 0, // u32 base
            6, 0x01, 1, 0x49, 0x13, 0x51, 0x07, 0, 0, // array + byte_stride data8
            7, 0x21, 0, 0x22, 0x07, 0x2f, 0x07, 0, 0, // lower_bound + upper_bound data8
            8, 0x21, 0, 0x2f, 0x07, 0, 0, // upper_bound data8 only
            0,
        ];
        let mut info = vec![0u8; 4];
        info.extend(4u16.to_le_bytes());
        info.extend(0u32.to_le_bytes());
        info.push(4);
        info.push(1);
        info.extend(b"arrbounds.c\0");

        let vars = [
            ("g_bad", 0x2000_0000u32),
            ("g_ovf_bounds", 0x2000_0010u32),
            ("g_ok", 0x2000_0020u32),
        ];
        let mut var_type_patches = Vec::new();
        for (name, addr) in vars {
            info.push(2);
            info.extend(name.as_bytes());
            info.push(0);
            var_type_patches.push(info.len());
            info.extend(0u32.to_le_bytes());
            info.extend([5, 0x03]);
            info.extend(addr.to_le_bytes());
        }

        // struct S1 { bad[]; u32 b@4; }, struct S2 { bad2[]; u32 b@4; },
        // struct S3 { arr[2]; u32 b@8; }.
        let s1_off = info.len() as u32;
        info.push(3);
        info.extend(b"S1\0");
        info.push(8);
        info.push(4);
        info.extend(b"bad\0");
        let s1_bad_type = info.len();
        info.extend(0u32.to_le_bytes());
        info.push(0);
        info.push(4);
        info.extend(b"b\0");
        let s1_b_type = info.len();
        info.extend(0u32.to_le_bytes());
        info.push(4);
        info.push(0);

        let s2_off = info.len() as u32;
        info.push(3);
        info.extend(b"S2\0");
        info.push(8);
        info.push(4);
        info.extend(b"bad2\0");
        let s2_bad_type = info.len();
        info.extend(0u32.to_le_bytes());
        info.push(0);
        info.push(4);
        info.extend(b"b\0");
        let s2_b_type = info.len();
        info.extend(0u32.to_le_bytes());
        info.push(4);
        info.push(0);

        let s3_off = info.len() as u32;
        info.push(3);
        info.extend(b"S3\0");
        info.push(12);
        info.push(4);
        info.extend(b"arr\0");
        let s3_arr_type = info.len();
        info.extend(0u32.to_le_bytes());
        info.push(0);
        info.push(4);
        info.extend(b"b\0");
        let s3_b_type = info.len();
        info.extend(0u32.to_le_bytes());
        info.push(8);
        info.push(0);

        let base_off = info.len() as u32;
        info.push(5);
        info.extend(b"unsigned int\0");
        info.extend([4, 7]);

        let lower_gt_upper_off = info.len() as u32;
        info.push(6);
        info.extend(base_off.to_le_bytes());
        info.extend(4u64.to_le_bytes());
        info.push(7);
        info.extend(3u64.to_le_bytes()); // lower_bound
        info.extend(1u64.to_le_bytes()); // upper_bound < lower_bound
        info.push(0);

        let upper_overflow_off = info.len() as u32;
        info.push(6);
        info.extend(base_off.to_le_bytes());
        info.extend(4u64.to_le_bytes());
        info.push(8);
        info.extend(u64::MAX.to_le_bytes()); // upper_bound + 1 overflows u64
        info.push(0);

        let valid_off = info.len() as u32;
        info.push(6);
        info.extend(base_off.to_le_bytes());
        info.extend(4u64.to_le_bytes());
        info.push(7);
        info.extend(1u64.to_le_bytes()); // lower_bound 1
        info.extend(2u64.to_le_bytes()); // upper_bound 2 => 2 elements
        info.push(0);

        info.push(0); // end CU children
        patch_unit_length(&mut info);

        let mut set = |patch: usize, off: u32| {
            info[patch..patch + 4].copy_from_slice(&off.to_le_bytes());
        };
        set(var_type_patches[0], s1_off);
        set(var_type_patches[1], s2_off);
        set(var_type_patches[2], s3_off);
        set(s1_bad_type, lower_gt_upper_off);
        set(s1_b_type, base_off);
        set(s2_bad_type, upper_overflow_off);
        set(s2_b_type, base_off);
        set(s3_arr_type, valid_off);
        set(s3_b_type, base_off);

        build_elf32(
            40,
            &[
                TestElfSection::progbits(".debug_info", 0, 0, info),
                TestElfSection::progbits(".debug_abbrev", 0, 0, abbrev),
            ],
        )
    }

    #[test]
    fn invalid_array_bounds_are_unknown_barriers_not_errors() {
        let table = parse_elf_bytes(&array_invalid_bounds_fixture())
            .expect("malformed subrange bounds must skip the array member, not reject the ELF");
        assert!(
            table.resolve_path("g_bad.b").is_none(),
            "lower_bound > upper_bound array exposed following integer"
        );
        assert!(
            table.resolve_path("g_ovf_bounds.b").is_none(),
            "overflowing upper_bound array exposed following integer"
        );
        assert!(
            table.resolve_node_address("g_bad").is_some(),
            "the parent struct itself must remain parseable"
        );
        let first = table
            .resolve_path("g_ok.arr[0]")
            .expect("valid array element 0 missing");
        assert_eq!(first.value_type, ScalarSpec::U32);
        assert_eq!(first.address, 0x2000_0020);
        let second = table
            .resolve_path("g_ok.arr[1]")
            .expect("valid array element 1 missing");
        assert_eq!(second.value_type, ScalarSpec::U32);
        assert_eq!(second.address, 0x2000_0024);
        let after = table
            .resolve_path("g_ok.b")
            .expect("member after the valid array missing");
        assert_eq!(after.value_type, ScalarSpec::U32);
        assert_eq!(after.address, 0x2000_0028);
    }

    #[test]
    fn zstd_bomb_inside_elf_rejects_understated_ch_size_through_full_parser() {
        let bomb = zstd_rle_frame(0, 512 * 1024 * 1024);
        let mut section_data = Vec::new();
        section_data.extend_from_slice(&2u32.to_le_bytes()); // ELFCOMPRESS_ZSTD
        section_data.extend_from_slice(&1024u32.to_le_bytes()); // lying ch_size
        section_data.extend_from_slice(&4u32.to_le_bytes()); // ch_addralign
        section_data.extend_from_slice(&bomb);
        let elf = build_elf32(
            40,
            &[TestElfSection::progbits(
                ".debug_info",
                0,
                0x800, // SHF_COMPRESSED
                section_data,
            )],
        );
        assert!(elf.len() < 20 * 1024);
        let err = parse_elf_bytes(&elf)
            .expect_err("compressed DWARF bomb must abort through dwarf_budget_error");
        let msg = err.to_string();
        assert!(msg.contains("DWARF budget exceeded"), "{msg}");
        assert!(msg.contains(".debug_info"), "{msg}");
    }

    #[test]
    fn non_arm_elf_alloc_sections_are_unknown_and_guard_suppresses_sram_fallback() {
        let elf = build_elf32(
            94, // EM_XTENSA
            &[TestElfSection::progbits(
                ".data",
                0x3FF0_0000,
                0x1 | 0x2, // SHF_WRITE | SHF_ALLOC
                vec![0xAA; 16],
            )],
        );
        let table = parse_elf_bytes(&elf).expect("non-ARM ELF should parse without auto-regions");
        let data_region = table
            .memory_regions
            .iter()
            .find(|region| region.name == ".data")
            .expect("alloc section region missing");
        assert_eq!(data_region.kind, MemoryRegionKind::Unknown);
        let guard = table
            .memory_regions
            .iter()
            .find(|region| region.name == "UNCLASSIFIED_ARCH_GUARD")
            .expect("non-ARM ELF must emit UNCLASSIFIED_ARCH_GUARD");
        assert_eq!(guard.start, 0);
        assert_eq!(guard.end, u64::MAX);
        assert_eq!(guard.kind, MemoryRegionKind::Unknown);
        assert!(
            guard.writable,
            "guard must not act as a global read-only deny"
        );
        assert!(!table.memory_regions.iter().any(|region| matches!(
            region.kind,
            MemoryRegionKind::Sram | MemoryRegionKind::Flash
        )));
        assert!(
            !guard.contains_range(u64::MAX - 3, 16),
            "guard containment must not overflow"
        );
        assert!(!swdscope_core::is_safe_read_region(
            0x3FF0_0000,
            4,
            &table.memory_regions
        ));
        assert!(!swdscope_core::is_safe_sram_region(
            0x3FF0_0000,
            4,
            &table.memory_regions
        ));
        // `is_write_permitted` only checks read-only overlaps; the Unknown guard must
        // not veto writes here. Without an explicit Sram the actual write gate still
        // fails via `is_safe_sram_region` above.
        assert!(swdscope_core::is_write_permitted(
            0x3FF0_0000,
            4,
            &table.memory_regions
        ));
        // With the project's explicit trusted Sram, writes must be permitted despite
        // the full-address-space Unknown guard.
        let mut with_project_sram = table.memory_regions.clone();
        with_project_sram.push(swdscope_core::MemoryRegion {
            name: "ESP32_DRAM".into(),
            start: 0x3FC8_0000,
            end: 0x3FD0_0000,
            kind: MemoryRegionKind::Sram,
            writable: true,
        });
        assert!(swdscope_core::is_safe_sram_region(
            0x3FC8_0100,
            4,
            &with_project_sram
        ));
        assert!(swdscope_core::is_write_permitted(
            0x3FC8_0100,
            4,
            &with_project_sram
        ));

        // Even with no allocatable sections, non-ARM ELFs keep a non-empty Unknown map.
        let empty_table = parse_elf_bytes(&build_elf32(94, &[])).unwrap();
        assert_eq!(empty_table.memory_regions.len(), 1);
        assert_eq!(
            empty_table.memory_regions[0].name,
            "UNCLASSIFIED_ARCH_GUARD"
        );
    }

    #[test]
    fn arm_elf_classifies_text_flash_and_data_sram() {
        let elf = build_elf32(
            40, // EM_ARM
            &[
                TestElfSection::progbits(
                    ".text",
                    0x0800_0000,
                    0x2 | 0x4, // SHF_ALLOC | SHF_EXECINSTR
                    vec![0; 16],
                ),
                TestElfSection::progbits(
                    ".data",
                    0x2000_0000,
                    0x1 | 0x2, // SHF_WRITE | SHF_ALLOC
                    vec![0; 16],
                ),
                arm_attributes_section(b'M'),
            ],
        );
        let table = parse_elf_bytes(&elf).expect("ARM ELF should parse");
        let text = table
            .memory_regions
            .iter()
            .find(|region| region.name == ".text")
            .unwrap();
        assert_eq!(text.kind, MemoryRegionKind::Flash);
        assert!(!text.writable);
        let data = table
            .memory_regions
            .iter()
            .find(|region| region.name == ".data")
            .unwrap();
        assert_eq!(data.kind, MemoryRegionKind::Sram);
        assert!(data.writable);
        assert!(
            !table
                .memory_regions
                .iter()
                .any(|region| region.name == "UNCLASSIFIED_ARCH_GUARD")
        );
    }

    #[test]
    fn arm_elf_without_any_sram_section_gets_trusted_cortex_m_sram_fallback() {
        let elf = build_elf32(
            40,
            &[
                TestElfSection::progbits(".text", 0x0800_0000, 0x2 | 0x4, vec![0; 16]),
                arm_attributes_section(b'M'),
            ],
        );
        let table = parse_elf_bytes(&elf).expect("ARM flash-only ELF should parse");
        assert!(table.memory_regions.iter().any(|region| {
            region.kind == MemoryRegionKind::Sram
                && region.writable
                && region.start == swdscope_core::CORTEX_M_SRAM_START
                && region.end == swdscope_core::CORTEX_M_SRAM_END
        }));
        assert!(
            !table
                .memory_regions
                .iter()
                .any(|region| region.name == "UNCLASSIFIED_ARCH_GUARD")
        );
    }

    #[test]
    fn arm_elf_without_confirmed_m_profile_is_unclassified_and_has_no_sram_fallback() {
        for sections in [
            vec![
                TestElfSection::progbits(".text", 0x0800_0000, 0x2 | 0x4, vec![0; 16]),
                TestElfSection::progbits(".data", 0x2000_0000, 0x1 | 0x2, vec![0; 16]),
            ],
            vec![
                TestElfSection::progbits(".text", 0x0800_0000, 0x2 | 0x4, vec![0; 16]),
                TestElfSection::progbits(".data", 0x2000_0000, 0x1 | 0x2, vec![0; 16]),
                arm_attributes_section(b'A'), // application profile is not Cortex-M
            ],
            vec![
                TestElfSection::progbits(".text", 0x0800_0000, 0x2 | 0x4, vec![0; 16]),
                TestElfSection::progbits(".data", 0x2000_0000, 0x1 | 0x2, vec![0; 16]),
                TestElfSection {
                    name: ".ARM.attributes",
                    addr: 0,
                    flags: 0,
                    sh_type: 0x7000_0003,
                    link: 0,
                    data: b"A\xff\xff\xff\xffbad".to_vec(), // malformed attributes fail closed
                },
            ],
        ] {
            let table = parse_elf_bytes(&build_elf32(40, &sections)).unwrap();
            assert!(table.memory_regions.iter().all(|region| {
                region.name == "UNCLASSIFIED_ARCH_GUARD" || region.kind == MemoryRegionKind::Unknown
            }));
            assert!(table.memory_regions.iter().any(|region| {
                region.name == "UNCLASSIFIED_ARCH_GUARD"
                    && region.kind == MemoryRegionKind::Unknown
                    && region.start == 0
                    && region.end == u64::MAX
            }));
            assert!(!table.memory_regions.iter().any(|region| matches!(
                region.kind,
                MemoryRegionKind::Sram | MemoryRegionKind::Flash
            )));
        }
    }

    fn patch_unit_length(info: &mut [u8]) {
        let len = (info.len() - 4) as u32;
        info[0..4].copy_from_slice(&len.to_le_bytes());
    }

    /// Minimal DWARF4 executable with `struct/union S { u32 m; }` and one global `g`.
    fn aggregate_member_fixture(
        parent_tag: u8,
        include_location: bool,
        member_offset: u8,
        struct_size: u8,
        corrupt_type_ref: bool,
    ) -> Vec<u8> {
        let mut abbrev = Vec::new();
        abbrev.extend([1, 0x11, 1, 0x03, 0x08, 0, 0]); // CU name string
        abbrev.extend([2, 0x34, 0, 0x03, 0x08, 0x49, 0x13, 0x02, 0x18, 0, 0]); // var
        abbrev.push(3);
        abbrev.push(parent_tag);
        abbrev.extend([1, 0x03, 0x08, 0x0b, 0x0b, 0, 0]); // aggregate: name, byte_size
        abbrev.extend([4, 0x0d, 0, 0x03, 0x08, 0x49, 0x13]); // member: name, type
        if include_location {
            abbrev.extend([0x38, 0x0b]); // data_member_location data1
        }
        abbrev.extend([0, 0]);
        abbrev.extend([5, 0x24, 0, 0x03, 0x08, 0x0b, 0x0b, 0x3e, 0x0b, 0, 0]);
        abbrev.push(0);

        let mut info = vec![0u8; 4];
        info.extend(4u16.to_le_bytes());
        info.extend(0u32.to_le_bytes());
        info.push(4);
        info.push(1);
        info.extend(b"t.c\0");
        info.push(2);
        info.extend(b"g\0");
        let variable_type_ref = info.len();
        info.extend([0u8; 4]);
        info.extend([5, 0x03]);
        info.extend(0x2000_0000u32.to_le_bytes());
        let aggregate_offset = info.len() as u32;
        info.push(3);
        info.extend(b"S\0");
        info.push(struct_size);
        info.push(4);
        info.extend(b"m\0");
        let member_type_ref = info.len();
        info.extend([0u8; 4]);
        if include_location {
            info.push(member_offset);
        }
        info.push(0); // end aggregate children
        let base_offset = info.len() as u32;
        info.push(5);
        info.extend(b"unsigned int\0");
        info.extend([4, 7]);
        info.push(0); // end CU children
        let variable_type = if corrupt_type_ref {
            0xFFFF_FFF0u32
        } else {
            aggregate_offset
        };
        info[variable_type_ref..variable_type_ref + 4]
            .copy_from_slice(&variable_type.to_le_bytes());
        info[member_type_ref..member_type_ref + 4].copy_from_slice(&base_offset.to_le_bytes());
        patch_unit_length(&mut info);
        build_elf32(
            40,
            &[
                TestElfSection::progbits(".debug_info", 0, 0, info),
                TestElfSection::progbits(".debug_abbrev", 0, 0, abbrev),
            ],
        )
    }

    #[test]
    fn malformed_dwarf_structure_errors_are_propagated_not_swallowed() {
        let elf = aggregate_member_fixture(0x13, true, 0, 8, true);
        let err = parse_elf_bytes(&elf).expect_err("out-of-range DWARF type reference must fail");
        let msg = err.to_string();
        assert!(msg.contains("corrupt DWARF"), "{msg}");
        assert!(msg.contains("invalid DWARF type entry"), "{msg}");
    }

    #[test]
    fn missing_member_location_requires_a_union_and_member_stays_inside_parent() {
        // A plain struct with a member lacking DW_AT_data_member_location must be rejected.
        let elf = aggregate_member_fixture(0x13, false, 0, 8, false);
        let err = parse_elf_bytes(&elf).expect_err("non-union missing member location must fail");
        assert!(
            err.to_string()
                .contains("missing DW_AT_data_member_location"),
            "{err}"
        );

        // The identical layout is valid for a union (all members start at offset 0).
        let elf = aggregate_member_fixture(0x17, false, 0, 8, false);
        let table = parse_elf_bytes(&elf).expect("union member without location should parse");
        let member = table.resolve_path("g.m").expect("union member missing");
        assert_eq!(member.address, 0x2000_0000);

        // A normal member extending past the parent's DW_AT_byte_size is rejected.
        let elf = aggregate_member_fixture(0x13, true, 8, 8, false);
        let err = parse_elf_bytes(&elf).expect_err("member beyond parent size must fail");
        let msg = err.to_string();
        assert!(msg.contains("exceeds parent size"), "{msg}");
    }

    #[test]
    fn corrupt_dwarf_with_zero_variables_does_not_fall_back_to_symtab() {
        let abbrev = vec![1, 0x11, 1, 0x03, 0x08, 0, 0, 0]; // CU with no children
        let mut info = vec![0u8; 4];
        info.extend(4u16.to_le_bytes());
        info.extend(0u32.to_le_bytes());
        info.push(4);
        info.push(1);
        info.extend(b"empty.c\0");
        info.push(0);
        patch_unit_length(&mut info);
        let name = b"g_sym\0";
        let mut strtab = vec![0u8];
        strtab.extend_from_slice(name);
        let mut symtab = vec![0u8; 16]; // null symbol
        symtab.extend(1u32.to_le_bytes());
        symtab.extend(0x2000_0000u32.to_le_bytes());
        symtab.extend(4u32.to_le_bytes());
        symtab.push(0x11); // STB_GLOBAL | STT_OBJECT
        symtab.push(0);
        symtab.extend(1u16.to_le_bytes());
        let elf = build_elf32(
            40,
            &[
                TestElfSection::progbits(".debug_info", 0, 0, info),
                TestElfSection::progbits(".debug_abbrev", 0, 0, abbrev),
                TestElfSection {
                    name: ".symtab",
                    addr: 0,
                    flags: 0,
                    sh_type: 2,
                    link: 4,
                    data: symtab,
                },
                TestElfSection {
                    name: ".strtab",
                    addr: 0,
                    flags: 0,
                    sh_type: 3,
                    link: 0,
                    data: strtab,
                },
            ],
        );
        let table = parse_elf_bytes(&elf).expect("empty but valid DWARF should parse");
        assert!(
            table.roots.is_empty(),
            "DWARF-present ELF must not expose symtab fallback"
        );
        assert!(table.flat_scalars.is_empty());
    }

    #[test]
    fn oversized_or_cumulative_section_names_are_rejected() {
        let long_name: &'static str = Box::leak("S".repeat(5000).into_boxed_str());
        let elf = build_elf32(
            40,
            &[TestElfSection::progbits(
                long_name,
                0x2000_0000,
                0x3,
                vec![0; 4],
            )],
        );
        let err = parse_elf_bytes(&elf).expect_err("oversized section name must be rejected");
        assert!(
            err.to_string().contains("section name is too long"),
            "{err}"
        );
    }

    fn dup_nested_elf() -> Vec<u8> {
        let abbrev = vec![
            1, 0x11, 1, 0x03, 0x0e, 0, 0, // CU: name strp
            2, 0x2e, 1, 0x03, 0x08, 0, 0, // subprogram: name string
            3, 0x0b, 1, 0, 0, // lexical_block
            4, 0x34, 0, 0x03, 0x08, 0x49, 0x13, 0x02, 0x18, 0, 0, // variable
            5, 0x24, 0, 0x03, 0x08, 0x0b, 0x0b, 0x3e, 0x0b, 0, 0, // base_type
            0,
        ];
        let mut info = vec![0u8; 4];
        info.extend(4u16.to_le_bytes());
        info.extend(0u32.to_le_bytes());
        info.push(4);
        info.push(1);
        info.extend(0u32.to_le_bytes());
        info.push(2);
        info.extend(b"f\0");
        let mut patches = Vec::new();
        for addr in [0x2000_0000u32, 0x2000_0004] {
            info.push(3);
            info.push(4);
            info.extend(b"x\0");
            let patch = info.len();
            info.extend(0u32.to_le_bytes());
            patches.push(patch);
            info.extend([5, 0x03]);
            info.extend(addr.to_le_bytes());
            info.push(0); // end lexical block
        }
        info.push(0); // end subprogram
        let base_offset = info.len() as u32;
        info.push(5);
        info.extend(b"unsigned int\0");
        info.extend([4, 7]);
        info.push(0); // end CU children
        for patch in patches {
            info[patch..patch + 4].copy_from_slice(&base_offset.to_le_bytes());
        }
        patch_unit_length(&mut info);
        build_elf32(
            40,
            &[
                TestElfSection::progbits(".debug_info", 0, 0, info),
                TestElfSection::progbits(".debug_abbrev", 0, 0, abbrev),
                TestElfSection::progbits(".debug_str", 0, 0, b"a.c\0".to_vec()),
            ],
        )
    }

    #[test]
    fn nested_block_static_collisions_get_stable_unique_paths() {
        let elf = dup_nested_elf();
        let first = parse_elf_bytes(&elf).expect("valid nested-block DWARF must parse");
        let second = parse_elf_bytes(&elf).expect("reparse must succeed");
        let mut paths: Vec<String> = first
            .roots
            .iter()
            .map(|root| root.canonical_path.clone())
            .collect();
        paths.sort();
        assert_eq!(
            paths,
            vec!["f::block0::x".to_string(), "f::block1::x".to_string()]
        );
        assert_eq!(first.flat_scalars.len(), 2);
        for root in &first.roots {
            let resolved = first
                .resolve_path(&root.canonical_path)
                .expect("root path must resolve");
            assert_eq!(resolved.address, root.address);
            assert!(second.flat_scalars.contains_key(&root.canonical_path));
        }
        let second_paths: Vec<String> = second
            .roots
            .iter()
            .map(|root| root.canonical_path.clone())
            .collect();
        assert_eq!(first.roots.len(), second_paths.len());
        for root in &first.roots {
            assert!(second_paths.contains(&root.canonical_path));
        }
    }

    fn simple_cu(source_name: &[u8], variable_name: &[u8], address: u32) -> Vec<u8> {
        let mut info = vec![0u8; 4];
        info.extend(4u16.to_le_bytes());
        info.extend(0u32.to_le_bytes());
        info.push(4);
        info.push(1);
        info.extend(source_name);
        info.push(0);
        info.push(2);
        info.extend(variable_name);
        info.push(0);
        let patch = info.len();
        info.extend(0u32.to_le_bytes());
        info.extend([5, 0x03]);
        info.extend(address.to_le_bytes());
        let base_offset = info.len() as u32;
        info.push(3);
        info.extend(b"unsigned int\0");
        info.extend([4, 7]);
        info.push(0); // end CU children
        info[patch..patch + 4].copy_from_slice(&base_offset.to_le_bytes());
        patch_unit_length(&mut info);
        info
    }

    #[test]
    fn global_symbol_keeps_plain_path_when_another_cu_has_same_named_static() {
        let abbrev = vec![
            1, 0x11, 1, 0x03, 0x08, 0, 0, // CU name string
            2, 0x34, 0, 0x03, 0x08, 0x49, 0x13, 0x02, 0x18, 0, 0, // variable
            3, 0x24, 0, 0x03, 0x08, 0x0b, 0x0b, 0x3e, 0x0b, 0, 0, // base_type
            0,
        ];
        let mut info = simple_cu(b"a.c", b"x", 0x2000_0000);
        info.extend(simple_cu(b"b.c", b"x", 0x2000_0004));
        let name = b"x\0";
        let mut strtab = vec![0u8];
        strtab.extend_from_slice(name);
        let mut symtab = vec![0u8; 16];
        for (address, info_byte) in [(0x2000_0000u32, 0x11u8), (0x2000_0004u32, 0x01u8)] {
            symtab.extend(1u32.to_le_bytes());
            symtab.extend(address.to_le_bytes());
            symtab.extend(4u32.to_le_bytes());
            symtab.push(info_byte);
            symtab.push(0);
            symtab.extend(1u16.to_le_bytes());
        }
        let elf = build_elf32(
            40,
            &[
                TestElfSection::progbits(".debug_info", 0, 0, info),
                TestElfSection::progbits(".debug_abbrev", 0, 0, abbrev),
                TestElfSection {
                    name: ".symtab",
                    addr: 0,
                    flags: 0,
                    sh_type: 2,
                    link: 4,
                    data: symtab,
                },
                TestElfSection {
                    name: ".strtab",
                    addr: 0,
                    flags: 0,
                    sh_type: 3,
                    link: 0,
                    data: strtab,
                },
            ],
        );
        let table = parse_elf_bytes(&elf).expect("two-CU fixture should parse");
        assert_eq!(table.roots.len(), 2);
        assert_eq!(
            table
                .resolve_path("x")
                .expect("global path must remain")
                .address,
            0x2000_0000
        );
        let static_root = table
            .roots
            .iter()
            .find(|root| root.address == 0x2000_0004)
            .expect("static root missing");
        assert_ne!(static_root.canonical_path, "x");
        assert!(static_root.canonical_path.starts_with("b_c_"));
        assert_eq!(table.flat_scalars.len(), 2);
    }

    fn bitfield_fixture(bit_size: u8, bit_offset: u8, struct_size: u8) -> Vec<u8> {
        let abbrev = vec![
            1, 0x11, 1, 0x03, 0x08, 0, 0, 2, 0x34, 0, 0x03, 0x08, 0x49, 0x13, 0x02, 0x18, 0, 0, 3,
            0x13, 1, 0x03, 0x08, 0x0b, 0x0b, 0, 0, 4, 0x0d, 0, 0x03, 0x08, 0x49, 0x13, 0x38, 0x0b,
            0x0c, 0x0b, 0x0d, 0x0b, 0, 0, 5, 0x24, 0, 0x03, 0x08, 0x0b, 0x0b, 0x3e, 0x0b, 0, 0, 0,
        ];
        let mut info = vec![0u8; 4];
        info.extend(4u16.to_le_bytes());
        info.extend(0u32.to_le_bytes());
        info.push(4);
        info.push(1);
        info.extend(b"b.c\0");
        info.push(2);
        info.extend(b"g\0");
        let var_type = info.len();
        info.extend(0u32.to_le_bytes());
        info.extend([5, 0x03]);
        info.extend(0x2000_0000u32.to_le_bytes());
        let struct_off = info.len() as u32;
        info.push(3);
        info.extend(b"S\0");
        info.push(struct_size);
        info.push(4);
        info.extend(b"m\0");
        let member_type = info.len();
        info.extend(0u32.to_le_bytes());
        info.push(0); // data_member_location
        // bit_offset/bit_size order is attribute name 0x0c/0x0d; value data1.
        info.push(bit_offset);
        info.push(bit_size);
        info.push(0);
        let base_off = info.len() as u32;
        info.push(5);
        info.extend(b"unsigned int\0");
        info.extend([4, 7]);
        info.push(0);
        info[var_type..var_type + 4].copy_from_slice(&struct_off.to_le_bytes());
        info[member_type..member_type + 4].copy_from_slice(&base_off.to_le_bytes());
        patch_unit_length(&mut info);
        build_elf32(
            40,
            &[
                TestElfSection::progbits(".debug_info", 0, 0, info),
                TestElfSection::progbits(".debug_abbrev", 0, 0, abbrev),
            ],
        )
    }

    #[test]
    fn bitfield_width_offset_and_container_bounds_are_strict() {
        // u32 bit_offset=27 (from MSB), width=5 => valid low 5 bits.
        let valid = parse_elf_bytes(&bitfield_fixture(5, 27, 4)).expect("valid bitfield parses");
        let member = valid.resolve_path("g.m").expect("bitfield member missing");
        assert!(matches!(
            member.value_type,
            ScalarSpec::Bitfield {
                container_bytes: 4,
                bit_offset: 0,
                bit_width: 5,
                signed: false
            }
        ));

        let too_wide = parse_elf_bytes(&bitfield_fixture(65, 0, 8))
            .expect_err("bit_size > 64 must be rejected, not truncated to u8");
        assert!(
            too_wide.to_string().contains("exceeds 64 bits"),
            "{too_wide}"
        );

        let bad_offset = parse_elf_bytes(&bitfield_fixture(5, 60, 8))
            .expect_err("bit_offset + bit_size beyond container must be rejected");
        assert!(
            bad_offset.to_string().contains("exceeds container width"),
            "{bad_offset}"
        );

        // A packed struct may legitimately declare a wider natural container than its
        // byte_size (e.g. uint32_t:5 in a 2-byte packed struct). The field's actual
        // bits [0,5) are inside the parent, so choose a safe 1-byte container rather
        // than rejecting the entire ELF. No access beyond parent byte_size is needed.
        let narrow_parent = parse_elf_bytes(&bitfield_fixture(5, 27, 2))
            .expect("packed bitfield inside parent must parse");
        let nested = narrow_parent
            .resolve_path("g.m")
            .expect("packed member missing");
        assert!(matches!(
            nested.value_type,
            ScalarSpec::Bitfield {
                container_bytes: 1,
                bit_offset: 0,
                bit_width: 5,
                signed: false
            }
        ));
    }

    #[test]
    fn elf_symbol_table_entries_and_names_are_budgeted() {
        let mut strtab = vec![0u8];
        strtab.extend_from_slice(b"x\0");
        let mut symtab = vec![0u8; 16];
        for index in 0..=MAX_ELF_SYMBOL_ENTRIES {
            symtab.extend_from_slice(&1u32.to_le_bytes());
            symtab.extend_from_slice(
                &(0x2000_0000u32.wrapping_add((index as u32).wrapping_mul(4))).to_le_bytes(),
            );
            symtab.extend_from_slice(&4u32.to_le_bytes());
            symtab.push(0x11);
            symtab.push(0);
            symtab.extend_from_slice(&1u16.to_le_bytes());
        }
        let too_many = build_elf32(
            40,
            &[
                TestElfSection {
                    name: ".symtab",
                    addr: 0,
                    flags: 0,
                    sh_type: 2,
                    link: 2,
                    data: symtab,
                },
                TestElfSection {
                    name: ".strtab",
                    addr: 0,
                    flags: 0,
                    sh_type: 3,
                    link: 0,
                    data: strtab,
                },
            ],
        );
        let err = parse_elf_bytes(&too_many)
            .expect_err("an unbounded .symtab must be rejected by the entry budget");
        assert!(
            err.to_string().contains("addressable data symbols"),
            "{err}"
        );

        let long_name = vec![b'V'; MAX_ELF_SYMBOL_NAME_BYTES + 1];
        let mut strtab = vec![0u8];
        let name_offset = strtab.len() as u32;
        strtab.extend_from_slice(&long_name);
        strtab.push(0);
        let mut symtab = vec![0u8; 16];
        symtab.extend_from_slice(&name_offset.to_le_bytes());
        symtab.extend_from_slice(&0x2000_0000u32.to_le_bytes());
        symtab.extend_from_slice(&4u32.to_le_bytes());
        symtab.extend_from_slice(&[0x11, 0, 1, 0]);
        let long_symbol = build_elf32(
            40,
            &[
                TestElfSection {
                    name: ".symtab",
                    addr: 0,
                    flags: 0,
                    sh_type: 2,
                    link: 2,
                    data: symtab,
                },
                TestElfSection {
                    name: ".strtab",
                    addr: 0,
                    flags: 0,
                    sh_type: 3,
                    link: 0,
                    data: strtab,
                },
            ],
        );
        let err = parse_elf_bytes(&long_symbol)
            .expect_err("an oversized ELF symbol name must be rejected");
        assert!(err.to_string().contains("symbol name is too long"), "{err}");
    }

    #[test]
    fn ignored_sibling_dies_still_consume_the_structural_visit_budget() {
        // Abbrev 1: compile_unit with children + DW_AT_name string.
        // Abbrev 2: an otherwise ignored DW_TAG_member with no attributes.
        let abbrev = vec![
            1, 0x11, 1, 0x03, 0x08, 0, 0, //
            2, 0x0d, 0, 0, 0, //
            0,
        ];
        let mut info = vec![0u8; 4];
        info.extend(4u16.to_le_bytes());
        info.extend(0u32.to_le_bytes());
        info.push(4); // address size
        info.push(1);
        info.extend(b"b.c\0");
        // The old walker counted only scopes, so ignored flat siblings could be
        // visited without bound. The oversize tail must now hit the hard budget.
        info.resize(info.len() + MAX_SCOPE_VISITS + 16, 2);
        patch_unit_length(&mut info);
        let elf = build_elf32(
            40,
            &[
                TestElfSection::progbits(".debug_info", 0, 0, info),
                TestElfSection::progbits(".debug_abbrev", 0, 0, abbrev),
            ],
        );
        let err = parse_elf_bytes(&elf)
            .expect_err("millions of ignored sibling DIEs must hit the visit budget");
        assert!(err.to_string().contains("structural visit budget"), "{err}");
    }

    #[test]
    fn shared_long_dwarf_names_are_rejected_by_name_copy_budget() {
        let abbrev = vec![
            1, 0x11, 1, 0x03, 0x0e, 0, 0, 2, 0x34, 0, 0x03, 0x0e, 0x49, 0x13, 0x02, 0x18, 0, 0, 3,
            0x24, 0, 0x03, 0x08, 0x0b, 0x0b, 0x3e, 0x0b, 0, 0, 0,
        ];
        let long_name = "V".repeat(32768);
        let mut debug_str = b"a.c\0".to_vec();
        debug_str.extend_from_slice(long_name.as_bytes());
        debug_str.push(0);
        let mut info = vec![0u8; 4];
        info.extend(4u16.to_le_bytes());
        info.extend(0u32.to_le_bytes());
        info.push(4);
        info.push(1);
        info.extend(0u32.to_le_bytes());
        let mut patches = Vec::new();
        for i in 0..500u32 {
            info.push(2);
            info.extend(4u32.to_le_bytes()); // strp offset of shared long name
            let patch = info.len();
            info.extend(0u32.to_le_bytes());
            patches.push(patch);
            info.extend([5, 0x03]);
            info.extend((0x2000_0000u32 + i * 4).to_le_bytes());
        }
        let base_off = info.len() as u32;
        info.push(3);
        info.extend(b"unsigned int\0");
        info.extend([4, 7]);
        info.push(0);
        for patch in patches {
            info[patch..patch + 4].copy_from_slice(&base_off.to_le_bytes());
        }
        patch_unit_length(&mut info);
        let elf = build_elf32(
            40,
            &[
                TestElfSection::progbits(".debug_info", 0, 0, info),
                TestElfSection::progbits(".debug_abbrev", 0, 0, abbrev),
                TestElfSection::progbits(".debug_str", 0, 0, debug_str),
            ],
        );
        let err = parse_elf_bytes(&elf).expect_err("shared long DWARF names must hit the budget");
        assert!(
            err.to_string().contains("name/canonical-path expansion"),
            "{err}"
        );
    }
}
