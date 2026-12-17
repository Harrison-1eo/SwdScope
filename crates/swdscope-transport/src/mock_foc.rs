use std::sync::Arc;

use swdscope_core::{
    ControlCmd, Endianness, LazyArrayDesc, MemoryRegion, MemoryRegionKind, Result, ScalarSpec,
    SwdScopeError, SymbolNode, SymbolNodeKind, SymbolTable, TerminalLine, TraceEvent,
    TraceEventKind, WatchVariable, WriteCommand,
};

use crate::coalescer::PlannedReadChunk;
use crate::probe_backend::TargetTransport;

const SRAM_BASE: u64 = 0x2000_0000;
const SRAM_SIZE: usize = 0x1_0000; // 64 KB simulated SRAM
const FLASH_BASE: u64 = 0x0800_0000;
const FLASH_SIZE: usize = 0x1000; // 4 KB simulated Flash (.rodata)

// Memory layout offsets inside SRAM_BASE (cleanly 4-byte aligned)
const OFF_FOC0_IQ: usize = 0x0000;
const OFF_FOC0_ID: usize = 0x0004;
const OFF_FOC0_TARGET_IQ: usize = 0x0008;
const OFF_FOC0_VBUS: usize = 0x000C;
const OFF_FOC0_ANGLE: usize = 0x0010;
const OFF_FOC0_RPM: usize = 0x0014;
const OFF_FOC0_TICK: usize = 0x0018;

const OFF_FOC1_IQ: usize = 0x001C;
const OFF_FOC1_ID: usize = 0x0020;
const OFF_FOC1_TARGET_IQ: usize = 0x0024;
const OFF_FOC1_VBUS: usize = 0x0028;
const OFF_FOC1_ANGLE: usize = 0x002C;
const OFF_FOC1_RPM: usize = 0x0030;
const OFF_FOC1_TICK: usize = 0x0034;

const OFF_ID_KP: usize = 0x0038;
const OFF_ID_KI: usize = 0x003C;
const OFF_ID_KD: usize = 0x0040;
const OFF_ID_INT: usize = 0x0044;
const OFF_ID_PREV: usize = 0x0048;

const OFF_IQ_KP: usize = 0x004C;
const OFF_IQ_KI: usize = 0x0050;
const OFF_IQ_KD: usize = 0x0054;
const OFF_IQ_INT: usize = 0x0058;
const OFF_IQ_PREV: usize = 0x005C;

const OFF_STATE: usize = 0x0060;
const OFF_FLAGS: usize = 0x0064;
const OFF_STEP_ENABLE: usize = 0x0068;
const OFF_ISR_COUNTER: usize = 0x006C;
const OFF_RX_BUF: usize = 0x0100; // 4096-byte ring/telemetry buffer

const OFF_FLASH_MAX_CURRENT: usize = 0x0000;

/// Dynamic SRAM/Flash offsets so `MockFocMotorTarget` can seamlessly bind to either
/// its built-in memory layout OR any loaded ARM ELF (`foc_motor.elf`) with matching symbol names!
#[derive(Debug, Clone)]
struct MockOffsets {
    foc0_iq: usize,
    foc0_id: usize,
    foc0_target_iq: usize,
    foc0_vbus: usize,
    foc0_angle: usize,
    foc0_rpm: usize,
    foc0_tick: usize,
    foc1_iq: usize,
    foc1_id: usize,
    foc1_target_iq: usize,
    foc1_vbus: usize,
    foc1_angle: usize,
    foc1_rpm: usize,
    foc1_tick: usize,
    id_kp: usize,
    id_ki: usize,
    id_kd: usize,
    id_int: usize,
    id_prev: usize,
    iq_kp: usize,
    iq_ki: usize,
    iq_kd: usize,
    iq_int: usize,
    iq_prev: usize,
    state: usize,
    flags: usize,
    step_enable: usize,
    isr_counter: usize,
    rx_buf: usize,
    flash_max_current: usize,
}

impl Default for MockOffsets {
    fn default() -> Self {
        Self {
            foc0_iq: OFF_FOC0_IQ,
            foc0_id: OFF_FOC0_ID,
            foc0_target_iq: OFF_FOC0_TARGET_IQ,
            foc0_vbus: OFF_FOC0_VBUS,
            foc0_angle: OFF_FOC0_ANGLE,
            foc0_rpm: OFF_FOC0_RPM,
            foc0_tick: OFF_FOC0_TICK,
            foc1_iq: OFF_FOC1_IQ,
            foc1_id: OFF_FOC1_ID,
            foc1_target_iq: OFF_FOC1_TARGET_IQ,
            foc1_vbus: OFF_FOC1_VBUS,
            foc1_angle: OFF_FOC1_ANGLE,
            foc1_rpm: OFF_FOC1_RPM,
            foc1_tick: OFF_FOC1_TICK,
            id_kp: OFF_ID_KP,
            id_ki: OFF_ID_KI,
            id_kd: OFF_ID_KD,
            id_int: OFF_ID_INT,
            id_prev: OFF_ID_PREV,
            iq_kp: OFF_IQ_KP,
            iq_ki: OFF_IQ_KI,
            iq_kd: OFF_IQ_KD,
            iq_int: OFF_IQ_INT,
            iq_prev: OFF_IQ_PREV,
            state: OFF_STATE,
            flags: OFF_FLAGS,
            step_enable: OFF_STEP_ENABLE,
            isr_counter: OFF_ISR_COUNTER,
            rx_buf: OFF_RX_BUF,
            flash_max_current: OFF_FLASH_MAX_CURRENT,
        }
    }
}

impl MockOffsets {
    fn from_symbol_table(table: &SymbolTable) -> Self {
        let mut o = Self::default();
        let sram_off = |path: &str, default_off: usize| -> usize {
            table
                .resolve_path(path)
                .and_then(|v| v.address.checked_sub(SRAM_BASE))
                .map(|d| d as usize)
                .filter(|&d| d + 8 <= SRAM_SIZE)
                .unwrap_or(default_off)
        };
        let flash_off = |path: &str, default_off: usize| -> usize {
            table
                .resolve_path(path)
                .and_then(|v| v.address.checked_sub(FLASH_BASE))
                .map(|d| d as usize)
                .filter(|&d| d + 4 <= FLASH_SIZE)
                .unwrap_or(default_off)
        };
        o.foc0_iq = sram_off("g_motor_ctrl.foc[0].i_q", o.foc0_iq);
        o.foc0_id = sram_off("g_motor_ctrl.foc[0].i_d", o.foc0_id);
        o.foc0_target_iq = sram_off("g_motor_ctrl.foc[0].target_iq", o.foc0_target_iq);
        o.foc0_vbus = sram_off("g_motor_ctrl.foc[0].v_bus", o.foc0_vbus);
        o.foc0_angle = sram_off("g_motor_ctrl.foc[0].angle_rad", o.foc0_angle);
        o.foc0_rpm = sram_off("g_motor_ctrl.foc[0].rpm", o.foc0_rpm);
        o.foc0_tick = sram_off("g_motor_ctrl.foc[0].pwm_tick", o.foc0_tick);
        o.foc1_iq = sram_off("g_motor_ctrl.foc[1].i_q", o.foc1_iq);
        o.foc1_id = sram_off("g_motor_ctrl.foc[1].i_d", o.foc1_id);
        o.foc1_target_iq = sram_off("g_motor_ctrl.foc[1].target_iq", o.foc1_target_iq);
        o.foc1_vbus = sram_off("g_motor_ctrl.foc[1].v_bus", o.foc1_vbus);
        o.foc1_angle = sram_off("g_motor_ctrl.foc[1].angle_rad", o.foc1_angle);
        o.foc1_rpm = sram_off("g_motor_ctrl.foc[1].rpm", o.foc1_rpm);
        o.foc1_tick = sram_off("g_motor_ctrl.foc[1].pwm_tick", o.foc1_tick);
        o.id_kp = sram_off("g_motor_ctrl.id_pid.kp", o.id_kp);
        o.id_ki = sram_off("g_motor_ctrl.id_pid.ki", o.id_ki);
        o.id_kd = sram_off("g_motor_ctrl.id_pid.kd", o.id_kd);
        o.id_int = sram_off("g_motor_ctrl.id_pid.integral", o.id_int);
        o.id_prev = sram_off("g_motor_ctrl.id_pid.prev_error", o.id_prev);
        o.iq_kp = sram_off("g_motor_ctrl.iq_pid.kp", o.iq_kp);
        o.iq_ki = sram_off("g_motor_ctrl.iq_pid.ki", o.iq_ki);
        o.iq_kd = sram_off("g_motor_ctrl.iq_pid.kd", o.iq_kd);
        o.iq_int = sram_off("g_motor_ctrl.iq_pid.integral", o.iq_int);
        o.iq_prev = sram_off("g_motor_ctrl.iq_pid.prev_error", o.iq_prev);
        o.state = sram_off("g_motor_ctrl.state", o.state);
        o.flags = sram_off("g_motor_ctrl.flags.pwm_enabled", o.flags);
        o.step_enable = sram_off("g_motor_ctrl.enable_step_test", o.step_enable);
        o.isr_counter = sram_off("s_isr_counter", o.isr_counter);
        o.rx_buf = sram_off("g_motor_ctrl.rx_buf[0]", o.rx_buf);
        o.flash_max_current = flash_off("g_max_current_limit", o.flash_max_current);
        o
    }
}

/// Virtual FOC Motor & PID Controller target with genuine memory-mapped SRAM/Flash.
///
/// Works identically through the real coalesced memory read/write pipeline so users
/// (and automated tests / AI MCP PID tuning demos) get a realistic kHz oscilloscope
/// and live tuning experience with zero physical hardware.
pub struct MockFocMotorTarget {
    offsets: MockOffsets,
    sram: Vec<u8>,
    flash: Vec<u8>,
    sim_time_s: f64,
    last_log_s: f64,
    last_trace_s: f64,
    last_step_toggle_s: f64,
    prng_state: u64,
    // Internal physical plant states (RL current loops + rotor inertia)
    iq_actual: f64,
    iq_rate: f64,
    id_actual: f64,
    id_rate: f64,
    rpm: f64,
    angle_rad: f64,
    isr_counter: u32,
    auto_step_cycle: bool,
    step_high: bool,
    glitch_enabled: bool,
    glitch_countdown: u32,
}

impl Default for MockFocMotorTarget {
    fn default() -> Self {
        Self::new()
    }
}

impl MockFocMotorTarget {
    pub fn new() -> Self {
        Self::with_offsets(MockOffsets::default())
    }

    /// Creates a `MockFocMotorTarget` whose simulated SRAM/Flash offsets match an ELF `SymbolTable`.
    pub fn from_symbol_table(table: &SymbolTable) -> Self {
        Self::with_offsets(MockOffsets::from_symbol_table(table))
    }

    fn with_offsets(offsets: MockOffsets) -> Self {
        let mut target = Self {
            offsets,
            sram: vec![0u8; SRAM_SIZE],
            flash: vec![0u8; FLASH_SIZE],
            sim_time_s: 0.0,
            last_log_s: -1.0,
            last_trace_s: 0.0,
            last_step_toggle_s: 0.0,
            prng_state: 0x5EED_C0DE_1234_5678,
            iq_actual: 0.0,
            iq_rate: 0.0,
            id_actual: 0.0,
            id_rate: 0.0,
            rpm: 1200.0,
            angle_rad: 0.0,
            isr_counter: 0,
            auto_step_cycle: true,
            step_high: false,
            glitch_enabled: true,
            glitch_countdown: 900,
        };
        target.reset_state();
        target
    }

    pub fn set_auto_step_cycle(&mut self, enabled: bool) {
        self.auto_step_cycle = enabled;
        self.sram[self.offsets.step_enable] = u8::from(enabled);
    }

    pub fn set_glitch_enabled(&mut self, enabled: bool) {
        self.glitch_enabled = enabled;
    }

    pub fn reset_state(&mut self) {
        self.sram.fill(0);
        self.flash.fill(0);
        self.sim_time_s = 0.0;
        self.last_log_s = -1.0;
        self.last_trace_s = 0.0;
        self.last_step_toggle_s = 0.0;
        self.iq_actual = 0.0;
        self.iq_rate = 0.0;
        self.id_actual = 0.0;
        self.id_rate = 0.0;
        self.rpm = 1200.0;
        self.angle_rad = 0.0;
        self.isr_counter = 0;
        self.step_high = false;

        // Initial PID parameters: intentionally slightly underdamped so users & AI can tune!
        let o = self.offsets.clone();
        self.write_f32_sram(o.foc0_target_iq, 3.0);
        self.write_f32_sram(o.foc0_vbus, 24.0);
        self.write_f32_sram(o.foc0_rpm, 1200.0);
        self.write_f32_sram(o.foc1_vbus, 24.0);

        self.write_f32_sram(o.id_kp, 0.90);
        self.write_f32_sram(o.id_ki, 14.0);
        self.write_f32_sram(o.id_kd, 0.02);

        self.write_f32_sram(o.iq_kp, 1.80);
        self.write_f32_sram(o.iq_ki, 35.0);
        self.write_f32_sram(o.iq_kd, 0.01);

        // State = MOTOR_CLOSED_LOOP (2)
        self.write_u32_sram(o.state, 2);
        // Flags: pwm_enabled=1, hall_ok=1, fault_code=0, trim_offset=-3
        let flags_word: u32 = 1 | (1 << 1) | (((-3i32 as u32) & 0x1F) << 8);
        self.write_u32_sram(o.flags, flags_word);
        self.sram[o.step_enable] = u8::from(self.auto_step_cycle);

        // Flash read-only calibration limit = 15.0 A
        self.flash[o.flash_max_current..o.flash_max_current + 4]
            .copy_from_slice(&15.0f32.to_le_bytes());

        // Populate telemetry buffer with a clean sine pattern for lazy array inspection
        for i in 0..4096usize {
            if o.rx_buf + i < SRAM_SIZE {
                let v = ((i as f64 * 0.05).sin() * 127.0 + 128.0) as u8;
                self.sram[o.rx_buf + i] = v;
            }
        }
    }

    /// Builds the complete hierarchical `SymbolTable` matching this virtual FOC target's RAM map.
    pub fn build_symbol_table() -> SymbolTable {
        let state_variants = Arc::new(vec![
            (0, "MOTOR_IDLE".to_string()),
            (1, "MOTOR_ALIGN".to_string()),
            (2, "MOTOR_CLOSED_LOOP".to_string()),
            (3, "MOTOR_FAULT".to_string()),
        ]);

        let scalar_node = |name: &str,
                           path: &str,
                           addr: u64,
                           spec: ScalarSpec,
                           ro: bool,
                           unit: Option<&str>,
                           enums: Option<Arc<Vec<(i64, String)>>>| {
            SymbolNode {
                name: name.to_string(),
                canonical_path: path.to_string(),
                type_name: spec.type_label(),
                address: addr,
                kind: SymbolNodeKind::Scalar(WatchVariable {
                    canonical_path: path.to_string(),
                    address: addr,
                    endian: Endianness::Little,
                    value_type: spec,
                    read_only: ro,
                    enum_variants: enums,
                    unit: unit.map(ToString::to_string),
                    scale: 1.0,
                    offset: 0.0,
                }),
            }
        };

        let make_foc_axis = |idx: usize, base_off: usize| {
            let prefix = format!("g_motor_ctrl.foc[{idx}]");
            let base = SRAM_BASE + base_off as u64;
            SymbolNode {
                name: format!("[{idx}]"),
                canonical_path: prefix.clone(),
                type_name: "FocAxis".into(),
                address: base,
                kind: SymbolNodeKind::Struct {
                    children: vec![
                        scalar_node(
                            "i_q",
                            &format!("{prefix}.i_q"),
                            base,
                            ScalarSpec::F32,
                            false,
                            Some("A"),
                            None,
                        ),
                        scalar_node(
                            "i_d",
                            &format!("{prefix}.i_d"),
                            base + 4,
                            ScalarSpec::F32,
                            false,
                            Some("A"),
                            None,
                        ),
                        scalar_node(
                            "target_iq",
                            &format!("{prefix}.target_iq"),
                            base + 8,
                            ScalarSpec::F32,
                            false,
                            Some("A"),
                            None,
                        ),
                        scalar_node(
                            "v_bus",
                            &format!("{prefix}.v_bus"),
                            base + 12,
                            ScalarSpec::F32,
                            false,
                            Some("V"),
                            None,
                        ),
                        scalar_node(
                            "angle_rad",
                            &format!("{prefix}.angle_rad"),
                            base + 16,
                            ScalarSpec::F32,
                            false,
                            Some("rad"),
                            None,
                        ),
                        scalar_node(
                            "rpm",
                            &format!("{prefix}.rpm"),
                            base + 20,
                            ScalarSpec::F32,
                            false,
                            Some("rpm"),
                            None,
                        ),
                        scalar_node(
                            "pwm_tick",
                            &format!("{prefix}.pwm_tick"),
                            base + 24,
                            ScalarSpec::U32,
                            false,
                            None,
                            None,
                        ),
                    ],
                },
            }
        };

        let make_pid = |name: &str, base_off: usize| {
            let prefix = format!("g_motor_ctrl.{name}");
            let base = SRAM_BASE + base_off as u64;
            SymbolNode {
                name: name.into(),
                canonical_path: prefix.clone(),
                type_name: "PidController".into(),
                address: base,
                kind: SymbolNodeKind::Struct {
                    children: vec![
                        scalar_node(
                            "kp",
                            &format!("{prefix}.kp"),
                            base,
                            ScalarSpec::F32,
                            false,
                            None,
                            None,
                        ),
                        scalar_node(
                            "ki",
                            &format!("{prefix}.ki"),
                            base + 4,
                            ScalarSpec::F32,
                            false,
                            None,
                            None,
                        ),
                        scalar_node(
                            "kd",
                            &format!("{prefix}.kd"),
                            base + 8,
                            ScalarSpec::F32,
                            false,
                            None,
                            None,
                        ),
                        scalar_node(
                            "integral",
                            &format!("{prefix}.integral"),
                            base + 12,
                            ScalarSpec::F32,
                            false,
                            None,
                            None,
                        ),
                        scalar_node(
                            "prev_error",
                            &format!("{prefix}.prev_error"),
                            base + 16,
                            ScalarSpec::F32,
                            false,
                            None,
                            None,
                        ),
                    ],
                },
            }
        };

        let foc_array = SymbolNode {
            name: "foc".into(),
            canonical_path: "g_motor_ctrl.foc".into(),
            type_name: "FocAxis[2]".into(),
            address: SRAM_BASE + OFF_FOC0_IQ as u64,
            kind: SymbolNodeKind::Array(LazyArrayDesc {
                canonical_path: "g_motor_ctrl.foc".into(),
                element_type_name: "FocAxis".into(),
                base_address: SRAM_BASE + OFF_FOC0_IQ as u64,
                element_stride: (OFF_FOC1_IQ - OFF_FOC0_IQ) as u64,
                len: 2,
                element_template: Box::new(make_foc_axis(0, OFF_FOC0_IQ)),
            }),
        };

        let flags_addr = SRAM_BASE + OFF_FLAGS as u64;
        let flags_struct = SymbolNode {
            name: "flags".into(),
            canonical_path: "g_motor_ctrl.flags".into(),
            type_name: "MotorStatusFlags".into(),
            address: flags_addr,
            kind: SymbolNodeKind::Struct {
                children: vec![
                    scalar_node(
                        "pwm_enabled",
                        "g_motor_ctrl.flags.pwm_enabled",
                        flags_addr,
                        ScalarSpec::Bitfield {
                            container_bytes: 4,
                            bit_offset: 0,
                            bit_width: 1,
                            signed: false,
                        },
                        false,
                        None,
                        None,
                    ),
                    scalar_node(
                        "hall_ok",
                        "g_motor_ctrl.flags.hall_ok",
                        flags_addr,
                        ScalarSpec::Bitfield {
                            container_bytes: 4,
                            bit_offset: 1,
                            bit_width: 1,
                            signed: false,
                        },
                        false,
                        None,
                        None,
                    ),
                    scalar_node(
                        "overcurrent",
                        "g_motor_ctrl.flags.overcurrent",
                        flags_addr,
                        ScalarSpec::Bitfield {
                            container_bytes: 4,
                            bit_offset: 2,
                            bit_width: 1,
                            signed: false,
                        },
                        false,
                        None,
                        None,
                    ),
                    scalar_node(
                        "overvoltage",
                        "g_motor_ctrl.flags.overvoltage",
                        flags_addr,
                        ScalarSpec::Bitfield {
                            container_bytes: 4,
                            bit_offset: 3,
                            bit_width: 1,
                            signed: false,
                        },
                        false,
                        None,
                        None,
                    ),
                    scalar_node(
                        "fault_code",
                        "g_motor_ctrl.flags.fault_code",
                        flags_addr,
                        ScalarSpec::Bitfield {
                            container_bytes: 4,
                            bit_offset: 4,
                            bit_width: 4,
                            signed: false,
                        },
                        false,
                        None,
                        None,
                    ),
                    scalar_node(
                        "trim_offset",
                        "g_motor_ctrl.flags.trim_offset",
                        flags_addr,
                        ScalarSpec::Bitfield {
                            container_bytes: 4,
                            bit_offset: 8,
                            bit_width: 5,
                            signed: true,
                        },
                        false,
                        None,
                        None,
                    ),
                ],
            },
        };

        let rx_elem = scalar_node(
            "[0]",
            "g_motor_ctrl.rx_buf[0]",
            SRAM_BASE + OFF_RX_BUF as u64,
            ScalarSpec::U8,
            false,
            None,
            None,
        );
        let rx_buf = SymbolNode {
            name: "rx_buf".into(),
            canonical_path: "g_motor_ctrl.rx_buf".into(),
            type_name: "u8[4096]".into(),
            address: SRAM_BASE + OFF_RX_BUF as u64,
            kind: SymbolNodeKind::Array(LazyArrayDesc {
                canonical_path: "g_motor_ctrl.rx_buf".into(),
                element_type_name: "u8".into(),
                base_address: SRAM_BASE + OFF_RX_BUF as u64,
                element_stride: 1,
                len: 4096,
                element_template: Box::new(rx_elem),
            }),
        };

        let motor_root = SymbolNode {
            name: "g_motor_ctrl".into(),
            canonical_path: "g_motor_ctrl".into(),
            type_name: "MotorControlBlock".into(),
            address: SRAM_BASE,
            kind: SymbolNodeKind::Struct {
                children: vec![
                    foc_array,
                    make_pid("id_pid", OFF_ID_KP),
                    make_pid("iq_pid", OFF_IQ_KP),
                    scalar_node(
                        "state",
                        "g_motor_ctrl.state",
                        SRAM_BASE + OFF_STATE as u64,
                        ScalarSpec::U32,
                        false,
                        None,
                        Some(state_variants),
                    ),
                    flags_struct,
                    scalar_node(
                        "enable_step_test",
                        "g_motor_ctrl.enable_step_test",
                        SRAM_BASE + OFF_STEP_ENABLE as u64,
                        ScalarSpec::Bool,
                        false,
                        None,
                        None,
                    ),
                    rx_buf,
                ],
            },
        };

        let isr_root = scalar_node(
            "s_isr_counter",
            "s_isr_counter",
            SRAM_BASE + OFF_ISR_COUNTER as u64,
            ScalarSpec::U32,
            false,
            None,
            None,
        );
        let max_cur_root = scalar_node(
            "g_max_current_limit",
            "g_max_current_limit",
            FLASH_BASE + OFF_FLASH_MAX_CURRENT as u64,
            ScalarSpec::F32,
            true,
            Some("A"),
            None,
        );

        let mut table = SymbolTable {
            elf_path: None,
            endian: Endianness::Little,
            roots: vec![motor_root, isr_root, max_cur_root],
            flat_scalars: Default::default(),
            memory_regions: vec![
                MemoryRegion {
                    name: "SRAM".into(),
                    start: SRAM_BASE,
                    end: SRAM_BASE + SRAM_SIZE as u64,
                    kind: MemoryRegionKind::Sram,
                    writable: true,
                },
                MemoryRegion {
                    name: "FLASH".into(),
                    start: FLASH_BASE,
                    end: FLASH_BASE + FLASH_SIZE as u64,
                    kind: MemoryRegionKind::Flash,
                    writable: false,
                },
            ],
        };
        table.rebuild_index(64);
        table
    }

    /// Advances the FOC motor physics & PID closed-loop controller by `dt_s` seconds.
    pub fn step(&mut self, dt_s: f64) {
        let dt = dt_s.clamp(1e-5, 0.01);
        self.sim_time_s += dt;
        self.isr_counter = self.isr_counter.wrapping_add(1);

        let o = self.offsets.clone();
        let state = self.read_u32_sram(o.state);
        let flags = self.read_u32_sram(o.flags);
        let pwm_enabled = (flags & 1) != 0;
        self.auto_step_cycle = self.sram[o.step_enable] != 0;

        // Optional periodic step excitation every 0.8s so Demo Mode immediately shows lively dynamics
        if self.auto_step_cycle && (self.sim_time_s - self.last_step_toggle_s) >= 0.8 {
            self.last_step_toggle_s = self.sim_time_s;
            self.step_high = !self.step_high;
            let new_target = if self.step_high { 5.0f32 } else { 1.5f32 };
            self.write_f32_sram(o.foc0_target_iq, new_target);
        }

        let target_iq = self.read_f32_sram(o.foc0_target_iq) as f64;
        let kp = (self.read_f32_sram(o.iq_kp) as f64).clamp(0.0, 25.0);
        let ki = (self.read_f32_sram(o.iq_ki) as f64).clamp(0.0, 500.0);
        let kd = (self.read_f32_sram(o.iq_kd) as f64).clamp(0.0, 2.0);

        let mut iq_int = self.read_f32_sram(o.iq_int) as f64;
        let iq_prev = self.read_f32_sram(o.iq_prev) as f64;

        let id_kp = (self.read_f32_sram(o.id_kp) as f64).clamp(0.0, 25.0);
        let id_ki = (self.read_f32_sram(o.id_ki) as f64).clamp(0.0, 500.0);
        let mut id_int = self.read_f32_sram(o.id_int) as f64;

        if state == 2 && pwm_enabled {
            // Closed-loop 2nd-order current plant driven by PID controller.
            // Natural damping & inductance chosen so:
            //   high kp/ki -> visible overshoot & ringing (~25-40% overshoot)
            //   balanced kp~2.2, ki~15, kd~0.04 -> crisp critically damped settling!
            let err_q = target_iq - self.iq_actual;
            iq_int = (iq_int + err_q * dt).clamp(-2.0, 2.0);
            let derr_q = (err_q - iq_prev) / dt;
            let u_q = (kp * err_q + ki * iq_int + kd * derr_q).clamp(-24.0, 24.0);

            // Second-order plant: L_eff * di'' + R_eff * di' + k_back * i = gain * u_q
            let accel_q = 480.0 * (u_q - 0.85 * self.iq_actual) - 22.0 * self.iq_rate;
            self.iq_rate += accel_q * dt;
            self.iq_actual = (self.iq_actual + self.iq_rate * dt).clamp(-15.0, 15.0);

            self.write_f32_sram(o.iq_int, iq_int as f32);
            self.write_f32_sram(o.iq_prev, err_q as f32);

            // d-axis flux current regulated near 0A with small cross-coupling disturbance
            let cross_disturb = 0.08 * (2.0 * std::f64::consts::PI * 120.0 * self.sim_time_s).sin()
                + 0.03 * self.iq_actual;
            let err_d = 0.0 - self.id_actual;
            id_int = (id_int + err_d * dt).clamp(-1.0, 1.0);
            let u_d = id_kp * err_d + id_ki * id_int - cross_disturb;
            let accel_d = 350.0 * (u_d - 1.2 * self.id_actual) - 35.0 * self.id_rate;
            self.id_rate += accel_d * dt;
            self.id_actual = (self.id_actual + self.id_rate * dt).clamp(-5.0, 5.0);
            self.write_f32_sram(o.id_int, id_int as f32);
            self.write_f32_sram(o.id_prev, err_d as f32);

            // Mechanical rotor speed & angle
            let target_rpm = 400.0 + self.iq_actual.max(0.0) * 420.0;
            self.rpm += (target_rpm - self.rpm) * (dt * 3.0).min(1.0);
            let omega = self.rpm * (2.0 * std::f64::consts::PI / 60.0);
            self.angle_rad = (self.angle_rad + omega * dt).rem_euclid(2.0 * std::f64::consts::PI);
        } else if state == 1 {
            // Align mode: steady alignment flux on d-axis
            self.id_actual += (1.5 - self.id_actual) * (dt * 20.0).min(1.0);
            self.iq_actual += (0.0 - self.iq_actual) * (dt * 20.0).min(1.0);
            self.rpm *= (1.0 - dt * 4.0).max(0.0);
        } else {
            // Idle or Fault: decay currents to 0
            self.iq_actual *= (1.0 - dt * 15.0).max(0.0);
            self.id_actual *= (1.0 - dt * 15.0).max(0.0);
            self.iq_rate = 0.0;
            self.id_rate = 0.0;
            self.rpm *= (1.0 - dt * 2.0).max(0.0);
        }

        // Add subtle PWM switching ripple (320 Hz harmonic + tiny noise) for FFT spectrum interest
        let ripple = 0.045 * (2.0 * std::f64::consts::PI * 320.0 * self.sim_time_s).sin()
            + 0.02 * (2.0 * std::f64::consts::PI * 640.0 * self.sim_time_s).sin();
        let noise = (self.next_rand_f64() - 0.5) * 0.02;

        // Occasional brief glitch spike to showcase LTTB spike retention!
        let mut glitch = 0.0;
        if self.glitch_enabled {
            if self.glitch_countdown == 0 {
                glitch = 1.35;
                self.glitch_countdown = 1400;
            } else {
                self.glitch_countdown -= 1;
            }
        }

        let measured_iq = self.iq_actual + ripple + noise + glitch;
        let measured_id = self.id_actual + ripple * 0.5 + (self.next_rand_f64() - 0.5) * 0.015;
        let v_bus = 24.0 - 0.14 * measured_iq.abs()
            + 0.08 * (2.0 * std::f64::consts::PI * 100.0 * self.sim_time_s).sin();

        // Write updated telemetry back into simulated SRAM
        self.write_f32_sram(o.foc0_iq, measured_iq as f32);
        self.write_f32_sram(o.foc0_id, measured_id as f32);
        self.write_f32_sram(o.foc0_vbus, v_bus as f32);
        self.write_f32_sram(o.foc0_angle, self.angle_rad as f32);
        self.write_f32_sram(o.foc0_rpm, self.rpm as f32);
        self.write_u32_sram(o.foc0_tick, self.isr_counter);

        // Secondary axis shows clean quadrature sine/cosine for XY Lissajous demo
        let liss_x = 2.0 * (2.0 * std::f64::consts::PI * 12.0 * self.sim_time_s).sin();
        let liss_y = 2.0 * (2.0 * std::f64::consts::PI * 18.0 * self.sim_time_s + 0.6).sin();
        self.write_f32_sram(o.foc1_iq, liss_x as f32);
        self.write_f32_sram(o.foc1_id, liss_y as f32);
        self.write_f32_sram(o.foc1_target_iq, 2.0);
        self.write_f32_sram(o.foc1_vbus, v_bus as f32);
        self.write_f32_sram(
            o.foc1_angle,
            ((self.sim_time_s * 12.0 * 2.0 * std::f64::consts::PI)
                .rem_euclid(2.0 * std::f64::consts::PI)) as f32,
        );
        self.write_f32_sram(o.foc1_rpm, 720.0);
        self.write_u32_sram(o.foc1_tick, self.isr_counter);

        self.write_u32_sram(o.isr_counter, self.isr_counter);
    }

    fn next_rand_f64(&mut self) -> f64 {
        // Xorshift64* deterministic fast PRNG
        let mut x = self.prng_state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.prng_state = x;
        let val = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        (val >> 11) as f64 * (1.0 / ((1u64 << 53) as f64))
    }

    fn read_f32_sram(&self, off: usize) -> f32 {
        f32::from_le_bytes(self.sram[off..off + 4].try_into().unwrap())
    }

    fn write_f32_sram(&mut self, off: usize, v: f32) {
        self.sram[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn read_u32_sram(&self, off: usize) -> u32 {
        u32::from_le_bytes(self.sram[off..off + 4].try_into().unwrap())
    }

    fn write_u32_sram(&mut self, off: usize, v: u32) {
        self.sram[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn read_raw(&self, addr: u64, dst: &mut [u8]) -> Result<()> {
        if addr >= SRAM_BASE && addr + dst.len() as u64 <= SRAM_BASE + SRAM_SIZE as u64 {
            let off = (addr - SRAM_BASE) as usize;
            dst.copy_from_slice(&self.sram[off..off + dst.len()]);
            return Ok(());
        }
        if addr >= FLASH_BASE && addr + dst.len() as u64 <= FLASH_BASE + FLASH_SIZE as u64 {
            let off = (addr - FLASH_BASE) as usize;
            dst.copy_from_slice(&self.flash[off..off + dst.len()]);
            return Ok(());
        }
        Err(SwdScopeError::Transport(format!(
            "Mock read outside simulated 64KB SRAM / 4KB Flash at 0x{addr:08X} (len {})",
            dst.len()
        )))
    }

    fn write_raw(&mut self, addr: u64, src: &[u8]) -> Result<()> {
        if addr >= SRAM_BASE && addr + src.len() as u64 <= SRAM_BASE + SRAM_SIZE as u64 {
            let off = (addr - SRAM_BASE) as usize;
            self.sram[off..off + src.len()].copy_from_slice(src);
            return Ok(());
        }
        Err(SwdScopeError::Transport(format!(
            "Mock write to non-SRAM address 0x{addr:08X} rejected"
        )))
    }
}

impl TargetTransport for MockFocMotorTarget {
    fn probe_name(&self) -> String {
        "Mock Probe (Virtual FOC Motor)".to_string()
    }

    fn target_name(&self) -> String {
        "STM32G474 (Simulated)".to_string()
    }

    fn swd_speed_khz(&self) -> u32 {
        12_000
    }

    fn tick(&mut self, dt_s: f64) {
        self.step(dt_s);
    }

    fn read_memory_chunk(&mut self, chunk: &PlannedReadChunk, buf: &mut [u8]) -> Result<()> {
        self.read_raw(chunk.base_addr, &mut buf[..chunk.byte_len])
    }

    fn write_variable(&mut self, cmd: &WriteCommand) -> Result<()> {
        if cmd.var.read_only {
            return Err(SwdScopeError::ReadOnlyVariable(
                cmd.var.canonical_path.clone(),
            ));
        }
        let raw_val = cmd
            .var
            .value_type
            .try_from_f64(cmd.var.unapply_scaling(cmd.value.as_f64()))?;
        let bytes = if cmd.var.value_type.is_bitfield() {
            let mut existing = vec![0u8; cmd.var.value_type.byte_size()];
            self.read_raw(cmd.var.address, &mut existing)?;
            cmd.var
                .value_type
                .apply_bitfield_rmw(&existing, raw_val, cmd.var.endian)?
        } else {
            cmd.var
                .value_type
                .encode_to_bytes(raw_val, cmd.var.endian)?
        };
        let target_iq_addr = SRAM_BASE + self.offsets.foc0_target_iq as u64;
        self.write_raw(cmd.var.address, &bytes)?;
        // A manual write to target_iq must stick; otherwise the demo's 0.8s auto-step
        // cycle would overwrite the user's tuning command almost immediately.
        if cmd.var.address == target_iq_addr {
            let o = self.offsets.clone();
            self.auto_step_cycle = false;
            self.sram[o.step_enable] = 0;
        }
        Ok(())
    }

    fn poll_auxiliary(
        &mut self,
        now_s: f64,
        logs: &mut Vec<TerminalLine>,
        traces: &mut Vec<TraceEvent>,
        _sdk_bytes: &mut Vec<u8>,
    ) {
        // Emit periodic RTT log line every ~1.2s
        if now_s - self.last_log_s >= 1.2 {
            self.last_log_s = now_s;
            let iq = self.read_f32_sram(self.offsets.foc0_iq);
            let target = self.read_f32_sram(self.offsets.foc0_target_iq);
            let kp = self.read_f32_sram(self.offsets.iq_kp);
            let ki = self.read_f32_sram(self.offsets.iq_ki);
            logs.push(TerminalLine {
                timestamp_s: now_s,
                source: "RTT Ch0".into(),
                text: format!(
                    "INFO: FOC CLOSED_LOOP iq={iq:.3}A (target={target:.2}A) rpm={:.0} kp={kp:.2} ki={ki:.1}",
                    self.rpm
                ),
            });
        }

        // Emit synthetic RTOS / ISR trace events every 2ms for instant Perfetto preview
        if now_s - self.last_trace_s >= 0.002 {
            self.last_trace_s = now_s;
            let base_ns = (now_s * 1e9) as u64;
            traces.push(TraceEvent {
                timestamp_ns: base_ns,
                track_id: 1,
                track_name: "PWM_FOC_ISR (20kHz)".into(),
                name: "FOC_CurrentLoop".into(),
                kind: TraceEventKind::SliceBegin,
                value: None,
            });
            traces.push(TraceEvent {
                timestamp_ns: base_ns + 18_500, // 18.5 us ISR execution
                track_id: 1,
                track_name: "PWM_FOC_ISR (20kHz)".into(),
                name: "FOC_CurrentLoop".into(),
                kind: TraceEventKind::SliceEnd,
                value: None,
            });
            traces.push(TraceEvent {
                timestamp_ns: base_ns + 25_000,
                track_id: 2,
                track_name: "RTOS_PID_Task".into(),
                name: "PID_SpeedLoop".into(),
                kind: TraceEventKind::SliceBegin,
                value: None,
            });
            traces.push(TraceEvent {
                timestamp_ns: base_ns + 95_000,
                track_id: 2,
                track_name: "RTOS_PID_Task".into(),
                name: "PID_SpeedLoop".into(),
                kind: TraceEventKind::SliceEnd,
                value: None,
            });
            traces.push(TraceEvent {
                timestamp_ns: base_ns + 20_000,
                track_id: 100,
                track_name: "motor.foc[0].i_q (A)".into(),
                name: "i_q".into(),
                kind: TraceEventKind::Counter,
                value: Some(self.iq_actual),
            });
        }
    }

    fn handle_special_cmd(&mut self, cmd: &ControlCmd) {
        match cmd {
            ControlCmd::TriggerStepResponse { target_iq } => {
                let o = self.offsets.clone();
                self.auto_step_cycle = false;
                self.sram[o.step_enable] = 0;
                // Reset to 0A first and step to target_iq cleanly
                self.iq_actual = 0.0;
                self.iq_rate = 0.0;
                self.write_f32_sram(o.iq_int, 0.0);
                self.write_f32_sram(o.iq_prev, 0.0);
                self.write_f32_sram(o.foc0_target_iq, *target_iq);
            }
            ControlCmd::ResetSimulation => {
                self.reset_state();
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coalescer::{build_read_plan, extract_samples_from_chunk};
    use swdscope_core::{ActiveVar, ScalarValue, VariableId};

    #[test]
    fn mock_foc_physics_responds_to_live_pid_tuning_writes() {
        let table = MockFocMotorTarget::build_symbol_table();
        let mut target = MockFocMotorTarget::new();
        target.set_auto_step_cycle(false);
        target.set_glitch_enabled(false);

        let iq_var = table.resolve_path("g_motor_ctrl.foc[0].i_q").unwrap();
        let target_var = table.resolve_path("g_motor_ctrl.foc[0].target_iq").unwrap();
        let kp_var = table.resolve_path("g_motor_ctrl.iq_pid.kp").unwrap();

        // Set target to 4.0 A and tune kp
        target
            .write_variable(&WriteCommand {
                var: target_var,
                value: ScalarValue::Float(4.0),
            })
            .unwrap();
        target
            .write_variable(&WriteCommand {
                var: kp_var,
                value: ScalarValue::Float(2.5),
            })
            .unwrap();

        // Step for 0.6s at 1kHz
        for _ in 0..600 {
            target.step(0.001);
        }

        // Read back through real coalesced read plan
        let plan = build_read_plan(
            &[ActiveVar {
                id: VariableId(0),
                var: iq_var,
            }],
            64,
            1024,
            &table.memory_regions,
        );
        let mut buf = vec![0u8; plan[0].byte_len];
        target.read_memory_chunk(&plan[0], &mut buf).unwrap();
        let samples = extract_samples_from_chunk(&plan[0], &buf).unwrap();
        let final_iq = samples[0].value;
        assert!(
            (final_iq - 4.0).abs() < 0.35,
            "expected iq to converge near 4.0A, got {final_iq}"
        );
    }

    #[test]
    fn mock_rejects_write_to_readonly_flash_constant() {
        let table = MockFocMotorTarget::build_symbol_table();
        let mut target = MockFocMotorTarget::new();
        let ro_var = table.resolve_path("g_max_current_limit").unwrap();
        let res = target.write_variable(&WriteCommand {
            var: ro_var,
            value: ScalarValue::Float(99.0),
        });
        assert!(matches!(res, Err(SwdScopeError::ReadOnlyVariable(_))));
    }
}
