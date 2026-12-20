use serde::{Deserialize, Serialize};

/// Classification of target MCU address space regions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryRegionKind {
    Sram,
    Flash,
    Peripheral,
    PrivatePeripheralBus,
    Unknown,
}

/// A named physical memory range on the target MCU.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryRegion {
    pub name: String,
    pub start: u64,
    /// Exclusive upper bound: the region is the half-open range `[start, end)`.
    pub end: u64,
    pub kind: MemoryRegionKind,
    pub writable: bool,
}

impl MemoryRegion {
    pub fn contains_range(&self, addr: u64, len: usize) -> bool {
        let Some(range_end) = addr.checked_add(len as u64) else {
            return false;
        };
        addr >= self.start && range_end <= self.end
    }

    pub fn overlaps_range(&self, addr: u64, len: usize) -> bool {
        // A malformed reversed/empty region is not "outside every query"; treating
        // it as overlapping makes deny-list checks fail closed for direct API input.
        if self.start >= self.end {
            return true;
        }
        let Some(range_end) = addr.checked_add(len as u64) else {
            return true;
        };
        addr < self.end && range_end > self.start
    }
}

/// Returns `false` if `[addr, addr + len)` overlaps any declared read-only region.
///
/// `WatchVariable::read_only` covers const/Flash metadata from ELF debug info; this
/// helper additionally enforces explicit `MemoryRegion { writable: false }` entries
/// supplied by a project or ELF section table.
pub fn is_write_permitted(addr: u64, len: usize, regions: &[MemoryRegion]) -> bool {
    !regions
        .iter()
        .any(|r| !r.writable && r.overlaps_range(addr, len))
}

/// ARM Cortex-M standard peripheral region (`0x4000_0000 .. 0x6000_0000`).
pub const CORTEX_M_PERIPHERAL_START: u64 = 0x4000_0000;
pub const CORTEX_M_PERIPHERAL_END: u64 = 0x6000_0000;

/// ARM Cortex-M Private Peripheral Bus & System control (`0xE000_0000 ..= 0xFFFF_FFFF`).
pub const CORTEX_M_PPB_START: u64 = 0xE000_0000;

/// ARM Cortex-M standard SRAM (`0x2000_0000 .. 0x4000_0000`) and CCM/DTCM (`0x1000_0000 .. 0x2000_0000`).
///
/// The CCM/DTCM constants are provided for explicit project `memory_regions`;
/// they are intentionally **not** part of the no-map safety fallback because the
/// same address window is used by non-core memory (for example RP2040 XIP or
/// nRF52 FICR). Projects using CCMRAM must declare their actual SRAM ranges.
pub const CORTEX_M_SRAM_START: u64 = 0x2000_0000;
pub const CORTEX_M_SRAM_END: u64 = 0x4000_0000;
pub const CORTEX_M_CCM_START: u64 = 0x1000_0000;
pub const CORTEX_M_CCM_END: u64 = 0x2000_0000;

/// Returns `true` if `[addr, addr + len)` is safe for coalesced block reads (no read-to-clear side effects).
///
/// Safety rules (strict priority order):
/// 1. Any overlap with a custom `Peripheral` / `PrivatePeripheralBus` region is STRICTLY forbidden.
/// 2. If `custom_regions` declares explicit `Sram` regions, `[addr, addr + len)` is safe ONLY
///    if fully contained in such a region. These regions are a trusted device description:
///    they must come from the user's project configuration / a chip memory map, never
///    automatically from `SHF_WRITE` bits in an ELF file. (ELF-derived regions only describe
///    standard Cortex-M SRAM/Flash, so a malformed ELF cannot whitelist MMIO.)
/// 3. Only when **no** memory regions are supplied at all, fall back to the standard
///    32-bit ARM Cortex-M SRAM window (`0x2000_0000..0x4000_0000`), strictly blocking
///    peripherals (`0x4000_0000..0x6000_0000`) and PPB (`>= 0xE000_0000`). Supplying a
///    non-empty map (including an `Unknown` guard emitted for non-ARM ELFs, or Flash-only
///    regions) disables this heuristic so non-Cortex targets cannot be trusted by accident.
pub fn is_safe_sram_region(addr: u64, len: usize, custom_regions: &[MemoryRegion]) -> bool {
    if len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len as u64) else {
        return false;
    };

    // 1. Custom peripheral deny-list ALWAYS wins.
    for region in custom_regions {
        if matches!(
            region.kind,
            MemoryRegionKind::Peripheral | MemoryRegionKind::PrivatePeripheralBus
        ) && region.overlaps_range(addr, len)
        {
            return false;
        }
    }

    // 2. Any supplied memory map is authoritative: only its explicit Sram regions grant
    // access (after the deny-list check above). This includes non-ARM ELF guard regions
    // and maps that declare only Flash/Peripheral entries.
    if !custom_regions.is_empty() {
        return custom_regions
            .iter()
            .any(|r| r.kind == MemoryRegionKind::Sram && r.contains_range(addr, len));
    }

    // 3. Default Cortex-M safety fence: block peripheral & PPB spaces, allow main SRAM.
    if addr < CORTEX_M_PERIPHERAL_END && end > CORTEX_M_PERIPHERAL_START {
        return false;
    }
    if end > CORTEX_M_PPB_START {
        return false;
    }

    addr >= CORTEX_M_SRAM_START && end <= CORTEX_M_SRAM_END
}

/// Returns whether an automatically planned read of `[addr, addr + len)` has no known
/// peripheral side effects.
///
/// This is intentionally narrower than [`is_safe_sram_region`]:
/// - verified SRAM may be coalesced and read;
/// - a non-writable `Flash` region may be read only, at exact width, without coalescing;
/// - peripheral, PPB and unclassified/unknown regions are refused (no read at all).
///
/// Parser-produced `Flash` regions only cover standard Cortex-M code/Flash address space;
/// custom architectures must declare their Flash/SRAM layout explicitly in the project.
pub fn is_safe_read_region(addr: u64, len: usize, custom_regions: &[MemoryRegion]) -> bool {
    if len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len as u64) else {
        return false;
    };
    if custom_regions.iter().any(|r| {
        matches!(
            r.kind,
            MemoryRegionKind::Peripheral | MemoryRegionKind::PrivatePeripheralBus
        ) && r.overlaps_range(addr, len)
    }) {
        return false;
    }
    if is_safe_sram_region(addr, len, custom_regions) {
        return true;
    }
    custom_regions.iter().any(|r| {
        r.kind == MemoryRegionKind::Flash
            && !r.writable
            && r.contains_range(addr, len)
            && end <= r.end
    })
}

/// Checks if a single address belongs to a peripheral register space.
pub fn is_peripheral_address(addr: u64, custom_regions: &[MemoryRegion]) -> bool {
    if (CORTEX_M_PERIPHERAL_START..CORTEX_M_PERIPHERAL_END).contains(&addr)
        || addr >= CORTEX_M_PPB_START
    {
        return true;
    }
    custom_regions.iter().any(|r| {
        matches!(
            r.kind,
            MemoryRegionKind::Peripheral | MemoryRegionKind::PrivatePeripheralBus
        ) && r.contains_range(addr, 1)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cortex_m_sram_is_safe_and_peripherals_are_blocked() {
        assert!(is_safe_sram_region(0x2000_0000, 128, &[]));
        // 0x1000_0000 is RP2040 XIP Flash / nRF52 FICR so not assumed safe without explicit SRAM region
        assert!(!is_safe_sram_region(0x1000_0000, 64, &[]));
        assert!(!is_safe_sram_region(0x4000_4404, 4, &[])); // USART_DR
        assert!(!is_safe_sram_region(0x3FFF_FFF0, 32, &[])); // crosses into 0x4000_0000
        assert!(!is_safe_sram_region(0xE000_ED00, 4, &[])); // SCB
        assert!(!is_safe_sram_region(0x0800_0000, 4, &[])); // Flash
    }

    #[test]
    fn custom_sram_and_peripheral_regions_are_respected() {
        let regions = vec![
            MemoryRegion {
                name: "ESP32_DRAM".into(),
                start: 0x3FC8_0000,
                end: 0x3FD0_0000,
                kind: MemoryRegionKind::Sram,
                writable: true,
            },
            MemoryRegion {
                name: "ESP32_IRAM".into(),
                start: 0x4037_0000,
                end: 0x403E_0000,
                kind: MemoryRegionKind::Sram,
                writable: true,
            },
            MemoryRegion {
                name: "CUSTOM_MMIO".into(),
                start: 0x3FC9_0000,
                end: 0x3FC9_1000,
                kind: MemoryRegionKind::Peripheral,
                writable: true,
            },
        ];
        assert!(is_safe_sram_region(0x3FC8_0100, 64, &regions));
        // Explicitly declared ESP32 IRAM inside 0x4037_0000 is allowed
        assert!(is_safe_sram_region(0x4037_0100, 64, &regions));
        // Custom peripheral inside SRAM range must still be blocked!
        assert!(!is_safe_sram_region(0x3FC9_0004, 4, &regions));
        assert!(!is_safe_sram_region(0x3FC8_FFF0, 32, &regions));
        // Unlisted ESP32 peripheral at 0x3FF0_0000 is blocked when explicit SRAM regions exist
        assert!(!is_safe_sram_region(0x3FF0_0000, 4, &regions));
    }

    #[test]
    fn write_permission_denies_read_only_region_overlap() {
        let regions = [MemoryRegion {
            name: "RO_CONFIG".into(),
            start: 0x2000_0100,
            end: 0x2000_0104,
            kind: MemoryRegionKind::Flash,
            writable: false,
        }];
        assert!(is_write_permitted(0x2000_0000, 4, &regions));
        assert!(is_write_permitted(0x2000_0104, 4, &regions));
        assert!(!is_write_permitted(0x2000_00FC, 8, &regions));
        assert!(!is_write_permitted(0x2000_0103, 1, &regions));
        let writable = [MemoryRegion {
            name: "RW".into(),
            start: 0x2000_0100,
            end: 0x2000_0200,
            kind: MemoryRegionKind::Sram,
            writable: true,
        }];
        assert!(is_write_permitted(0x2000_0100, 4, &writable));
    }

    #[test]
    fn automatic_reads_require_sram_or_explicit_read_only_flash() {
        assert!(is_safe_read_region(0x2000_0000, 4, &[]));
        assert!(!is_safe_read_region(0x4000_4404, 4, &[]));
        assert!(!is_safe_read_region(0xE000_ED00, 4, &[]));
        let regions = [MemoryRegion {
            name: "FLASH".into(),
            start: 0x4200_0000,
            end: 0x4240_0000,
            kind: MemoryRegionKind::Flash,
            writable: false,
        }];
        assert!(is_safe_read_region(0x4200_1000, 16, &regions));
        let writable_flash = [MemoryRegion {
            name: "NOT_ROM".into(),
            start: 0x4200_0000,
            end: 0x4240_0000,
            kind: MemoryRegionKind::Flash,
            writable: true,
        }];
        assert!(!is_safe_read_region(0x4200_1000, 16, &writable_flash));
        // A non-empty map suppresses the default Cortex-M SRAM fallback: a Flash-only or
        // unclassified-architecture map must never whitelist 0x2000_0000 implicitly.
        assert!(!is_safe_sram_region(0x2000_0000, 4, &regions));
        assert!(!is_safe_read_region(0x2000_0000, 4, &regions));
        let guard = [MemoryRegion {
            name: "UNCLASSIFIED_ARCH_GUARD".into(),
            start: 0,
            end: u64::MAX,
            kind: MemoryRegionKind::Unknown,
            writable: false,
        }];
        assert!(!is_safe_sram_region(0x2000_0000, 4, &guard));
        assert!(!is_safe_read_region(0x2000_0000, 4, &guard));
    }
}
