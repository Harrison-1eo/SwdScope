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
pub struct MemoryRegion {
    pub name: String,
    pub start: u64,
    /// Inclusive end address (or exclusive? We use half-open `[start, end)`).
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
pub const CORTEX_M_SRAM_START: u64 = 0x2000_0000;
pub const CORTEX_M_SRAM_END: u64 = 0x4000_0000;
pub const CORTEX_M_CCM_START: u64 = 0x1000_0000;
pub const CORTEX_M_CCM_END: u64 = 0x2000_0000;

/// Returns `true` if `[addr, addr + len)` is safe for coalesced block reads (no read-to-clear side effects).
///
/// Safety rules (strict priority order):
/// 1. Any overlap with a custom `Peripheral` / `PrivatePeripheralBus` region is STRICTLY forbidden.
/// 2. If `custom_regions` declares explicit `Sram` regions (e.g. from ELF `.data`/`.bss` or
///    `swdscope.yaml` for STM32 / ESP32 / RISC-V), `[addr, addr + len)` is safe ONLY if fully
///    contained in an explicit `Sram` region (so ESP32 peripherals at `0x3FF0_0000` or RP2040 XIP
///    Flash at `0x1000_0000` are never misclassified, while ESP32-S3/C3 IRAM can be whitelisted).
/// 3. Otherwise (no explicit SRAM regions supplied), fall back to standard ARM Cortex-M SRAM
///    (`0x2000_0000..0x4000_0000`), strictly blocking Cortex-M peripherals
///    (`0x4000_0000..0x6000_0000`) and PPB (`>= 0xE000_0000`).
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

    // 2. If explicit SRAM regions were supplied, trust them strictly (after deny-list check).
    let has_custom_sram = custom_regions
        .iter()
        .any(|r| r.kind == MemoryRegionKind::Sram);
    if has_custom_sram {
        // Still guard ARM PPB unless explicitly within a declared SRAM region.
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
}
