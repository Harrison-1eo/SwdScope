use swdscope_core::{
    ActiveVar, Endianness, MemoryRegion, Result, SamplePoint, ScalarSpec, SwdScopeError,
    VariableId, is_safe_sram_region,
};

/// Describes how to slice a single watched variable out of a coalesced memory chunk.
#[derive(Debug, Clone)]
pub struct ChunkExtraction {
    pub var_id: VariableId,
    pub offset_in_chunk: usize,
    pub spec: ScalarSpec,
    pub endian: Endianness,
    pub scale: f64,
    pub offset: f64,
}

/// A single contiguous bus read transaction planned for the probe I/O loop.
#[derive(Debug, Clone)]
pub struct PlannedReadChunk {
    pub base_addr: u64,
    pub byte_len: usize,
    /// True if 4-byte aligned and safe for 32-bit MEM-AP auto-increment burst reads.
    pub aligned_32: bool,
    /// True if this chunk is in safe SRAM and allowed coalescing; false for exact-width peripheral reads.
    pub coalesced: bool,
    pub extractions: Vec<ChunkExtraction>,
}

/// Builds an optimal, hardware-safe coalesced read plan for active variables.
///
/// Safety guarantees:
/// - Peripheral registers (e.g. Cortex-M `0x4000_0000..0x6000_0000`, PPB `>= 0xE000_0000`,
///   or custom peripheral regions) are NEVER coalesced and NEVER widened/padded, preventing
///   read-to-clear / FIFO-pop hardware side effects.
/// - Safe SRAM variables within `max_gap` bytes are greedily merged up to `max_chunk` bytes
///   and 4-byte aligned when safe to maximize USB/MEM-AP throughput.
pub fn build_read_plan(
    vars: &[ActiveVar],
    max_gap: u64,
    max_chunk: usize,
    custom_regions: &[MemoryRegion],
) -> Vec<PlannedReadChunk> {
    if vars.is_empty() {
        return Vec::new();
    }
    let max_chunk = max_chunk.max(8);

    let mut sorted: Vec<&ActiveVar> = vars.iter().collect();
    sorted.sort_by_key(|v| (v.var.address, v.var.value_type.byte_size()));

    let mut chunks: Vec<PlannedReadChunk> = Vec::new();
    let mut open_sram: Option<(u64, u64, Vec<&ActiveVar>)> = None;

    let flush_sram = |open: &mut Option<(u64, u64, Vec<&ActiveVar>)>,
                      out: &mut Vec<PlannedReadChunk>| {
        if let Some((raw_start, raw_end, group)) = open.take() {
            // Try 4-byte alignment padding if the aligned range remains inside safe SRAM and <= max_chunk.
            let aligned_start = raw_start & !3u64;
            let aligned_end_opt = raw_end.checked_add(3).map(|v| v & !3u64);
            let (base_addr, byte_len, aligned_32) = if let Some(aligned_end) = aligned_end_opt
                && (aligned_end - aligned_start) <= max_chunk as u64
                && is_safe_sram_region(
                    aligned_start,
                    (aligned_end - aligned_start) as usize,
                    custom_regions,
                ) {
                (aligned_start, (aligned_end - aligned_start) as usize, true)
            } else {
                let len = (raw_end - raw_start) as usize;
                (
                    raw_start,
                    len,
                    raw_start.is_multiple_of(4) && len.is_multiple_of(4),
                )
            };

            let extractions = group
                .into_iter()
                .map(|av| ChunkExtraction {
                    var_id: av.id,
                    offset_in_chunk: (av.var.address - base_addr) as usize,
                    spec: av.var.value_type,
                    endian: av.var.endian,
                    scale: av.var.scale,
                    offset: av.var.offset,
                })
                .collect();

            out.push(PlannedReadChunk {
                base_addr,
                byte_len,
                aligned_32,
                coalesced: true,
                extractions,
            });
        }
    };

    for av in sorted {
        let addr = av.var.address;
        let sz = av.var.value_type.byte_size();
        let Some(end) = addr.checked_add(sz as u64) else {
            continue;
        };

        // Check if variable is in safe SRAM.
        if !is_safe_sram_region(addr, sz, custom_regions) {
            // Flush any open SRAM chunk and emit an exact-width, non-coalesced read.
            flush_sram(&mut open_sram, &mut chunks);
            chunks.push(PlannedReadChunk {
                base_addr: addr,
                byte_len: sz,
                aligned_32: false,
                coalesced: false,
                extractions: vec![ChunkExtraction {
                    var_id: av.id,
                    offset_in_chunk: 0,
                    spec: av.var.value_type,
                    endian: av.var.endian,
                    scale: av.var.scale,
                    offset: av.var.offset,
                }],
            });
            continue;
        }

        match &mut open_sram {
            Some((cur_start, cur_end, group)) => {
                let gap = addr.saturating_sub(*cur_end);
                let new_end = (*cur_end).max(end);
                let new_len_u64 = new_end - *cur_start;
                if gap <= max_gap
                    && new_len_u64 <= max_chunk as u64
                    && is_safe_sram_region(*cur_start, new_len_u64 as usize, custom_regions)
                {
                    *cur_end = new_end;
                    group.push(av);
                } else {
                    flush_sram(&mut open_sram, &mut chunks);
                    open_sram = Some((addr, end, vec![av]));
                }
            }
            None => {
                open_sram = Some((addr, end, vec![av]));
            }
        }
    }

    flush_sram(&mut open_sram, &mut chunks);
    chunks
}

/// Decodes all extracted variables out of raw bytes read for `chunk`.
pub fn extract_samples_from_chunk(
    chunk: &PlannedReadChunk,
    bytes: &[u8],
) -> Result<Vec<SamplePoint>> {
    if bytes.len() < chunk.byte_len {
        return Err(SwdScopeError::InvalidBufferLength {
            expected: chunk.byte_len,
            actual: bytes.len(),
        });
    }
    let mut out = Vec::with_capacity(chunk.extractions.len());
    for ext in &chunk.extractions {
        let end = ext.offset_in_chunk + ext.spec.byte_size();
        if end > bytes.len() {
            return Err(SwdScopeError::InvalidBufferLength {
                expected: end,
                actual: bytes.len(),
            });
        }
        let raw = ext
            .spec
            .decode_from_bytes(&bytes[ext.offset_in_chunk..end], ext.endian)?;
        let value = raw.as_f64() * ext.scale + ext.offset;
        out.push(SamplePoint {
            var_id: ext.var_id,
            value,
            raw,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use swdscope_core::{MemoryRegionKind, WatchVariable};

    fn make_var(id: u32, addr: u64, spec: ScalarSpec) -> ActiveVar {
        ActiveVar {
            id: VariableId(id),
            var: WatchVariable {
                canonical_path: format!("v{id}"),
                address: addr,
                endian: Endianness::Little,
                value_type: spec,
                read_only: false,
                enum_variants: None,
                unit: None,
                scale: 1.0,
                offset: 0.0,
            },
        }
    }

    #[test]
    fn coalesces_16_nearby_sram_floats_into_single_chunk() {
        let vars: Vec<ActiveVar> = (0..16)
            .map(|i| make_var(i, 0x2000_0100 + (i as u64) * 8, ScalarSpec::F32))
            .collect();
        let plan = build_read_plan(&vars, 64, 1024, &[]);
        assert_eq!(plan.len(), 1);
        assert!(plan[0].coalesced);
        assert!(plan[0].aligned_32);
        assert_eq!(plan[0].base_addr, 0x2000_0100);
        assert_eq!(plan[0].byte_len, 15 * 8 + 4);
        assert_eq!(plan[0].extractions.len(), 16);
    }

    #[test]
    fn splits_sram_vars_when_gap_exceeds_max_gap() {
        let vars = vec![
            make_var(0, 0x2000_0000, ScalarSpec::F32),
            make_var(1, 0x2000_0200, ScalarSpec::F32),
        ];
        let plan = build_read_plan(&vars, 64, 1024, &[]);
        assert_eq!(plan.len(), 2);
    }

    #[test]
    fn never_coalesces_peripheral_registers_even_when_adjacent() {
        // Adjacent USART_SR (0x4000_4400) and USART_DR (0x4000_4404)
        let vars = vec![
            make_var(0, 0x4000_4400, ScalarSpec::U16),
            make_var(1, 0x4000_4404, ScalarSpec::U8),
            make_var(2, 0x4000_4408, ScalarSpec::U32),
        ];
        let plan = build_read_plan(&vars, 64, 1024, &[]);
        assert_eq!(plan.len(), 3, "peripheral registers must NEVER coalesce");
        for (chunk, expected_len) in plan.iter().zip([2usize, 1, 4]) {
            assert!(!chunk.coalesced);
            assert_eq!(chunk.byte_len, expected_len);
            assert_eq!(chunk.extractions.len(), 1);
        }
    }

    #[test]
    fn never_coalesces_across_custom_peripheral_island() {
        let regions = vec![MemoryRegion {
            name: "MMIO_ISLAND".into(),
            start: 0x2000_0020,
            end: 0x2000_0030,
            kind: MemoryRegionKind::Peripheral,
            writable: true,
        }];
        let vars = vec![
            make_var(0, 0x2000_0000, ScalarSpec::U32),
            make_var(1, 0x2000_0040, ScalarSpec::U32),
        ];
        // Even though gap (0x3C = 60 <= 64) would normally merge, the MMIO island sits between them!
        let plan = build_read_plan(&vars, 64, 1024, &regions);
        assert_eq!(plan.len(), 2, "must not bridge across peripheral region");
    }

    #[test]
    fn overlapping_bitfields_in_same_container_share_one_chunk() {
        let bf0 = ScalarSpec::Bitfield {
            container_bytes: 4,
            bit_offset: 0,
            bit_width: 1,
            signed: false,
        };
        let bf1 = ScalarSpec::Bitfield {
            container_bytes: 4,
            bit_offset: 4,
            bit_width: 4,
            signed: false,
        };
        let vars = vec![make_var(0, 0x2000_0080, bf0), make_var(1, 0x2000_0080, bf1)];
        let plan = build_read_plan(&vars, 64, 1024, &[]);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].byte_len, 4);
        assert_eq!(plan[0].extractions.len(), 2);
    }
}
