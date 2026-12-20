use std::sync::Arc;

use swdscope_core::{
    ControlCmd, Endianness, LazyArrayDesc, MemoryRegion, MemoryRegionKind, Result, ScalarSpec,
    SwdScopeError, SymbolNode, SymbolNodeKind, SymbolTable, TerminalLine, TraceEvent,
    TraceEventKind, WatchVariable, WriteCommand, is_safe_sram_region, is_write_permitted,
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

/// Computes the q-axis integrator that holds `baseline_iq` at the simulated plant's
/// physical equilibrium, rejecting unreachable operating points.
///
/// The plant requires `u_q = 0.85 * i_q`, while the PID output at zero error is
/// `ki * integral` with `integral` clamped to `[-2, 2]`.  Therefore a non-zero baseline
/// is only steady-state if `ki > 0` and `|0.85 * baseline / ki| <= 2`.  With `ki == 0`
/// only the zero-current equilibrium is physically realizable.  The plant also clamps
/// physical current to `[-15, 15] A`, so the requested baseline and target must share
/// that domain rather than writing an unreachable target and clamping the actual state.
///
/// This is the single source of truth shared by validation and initialization: whenever
/// validation accepts `(baseline, ki)`, initialization uses exactly this finite
/// integrator (and for `ki == 0` both only accept the zero baseline/integrator pair).
/// No arbitrary `ki` threshold is applied, so subnormal and tiny positive gains are held
/// at equilibrium by the same `0.85 * baseline / ki` law as ordinary gains.
fn mock_step_baseline_integrator(baseline_iq: f32, ki: f64) -> Result<f64> {
    let baseline = baseline_iq as f64;
    if !baseline_iq.is_finite() {
        return Err(SwdScopeError::InvalidValue(format!(
            "Mock step baseline {baseline_iq} A is not finite; refusing to initialize \
             an unreachable operating point"
        )));
    }
    if baseline.abs() > 15.0 {
        return Err(SwdScopeError::InvalidValue(format!(
            "Mock step baseline {baseline_iq} A is outside the simulated plant's physical \
             current range [-15, 15] A; target and actual current must remain in the same domain"
        )));
    }
    if !ki.is_finite() || ki < 0.0 {
        return Err(SwdScopeError::InvalidValue(format!(
            "Mock step baseline {baseline_iq} A cannot be held at equilibrium with \
             invalid iq_pid.ki={ki}: ki must be finite and non-negative"
        )));
    }
    if ki == 0.0 {
        if baseline != 0.0 {
            return Err(SwdScopeError::InvalidValue(format!(
                "Mock step baseline {baseline_iq} A cannot be held at equilibrium with \
                 iq_pid.ki=0: a non-zero baseline requires ki > 0 (with ki == 0 the \
                 integrator cannot hold a non-zero steady-state current)"
            )));
        }
        return Ok(0.0);
    }
    // baseline is finite and |baseline| <= 15, ki is finite and > 0, so both the
    // product and quotient below are finite or overflow to +/-inf, which the check
    // rejects. Tiny/subnormal ki therefore cannot panic or produce a non-finite state.
    let integrator = (0.85 * baseline) / ki;
    if !integrator.is_finite() || integrator.abs() > 2.0 {
        let max_stable = (2.0 * ki / 0.85).min(15.0);
        return Err(SwdScopeError::InvalidValue(format!(
            "Mock step baseline {baseline_iq} A is not steady-state with iq_pid.ki={ki}: \
             required integrator {integrator:.6} is outside the simulated clamp [-2, 2]; \
             use |baseline| <= {max_stable:.6} A at this ki or raise ki"
        )));
    }
    Ok(integrator)
}

fn validate_mock_step_baseline(baseline_iq: f32, ki: f64) -> Result<()> {
    mock_step_baseline_integrator(baseline_iq, ki).map(|_| ())
}

/// Dynamic SRAM/Flash offsets so `MockFocMotorTarget` can seamlessly bind to either
/// its built-in memory layout OR any loaded ARM ELF (`foc_motor.elf`) with matching symbol names!
#[derive(Debug, Clone)]
struct MockOffsets {
    foc0_iq: Option<usize>,
    foc0_id: Option<usize>,
    foc0_target_iq: Option<usize>,
    foc0_vbus: Option<usize>,
    foc0_angle: Option<usize>,
    foc0_rpm: Option<usize>,
    foc0_tick: Option<usize>,
    foc1_iq: Option<usize>,
    foc1_id: Option<usize>,
    foc1_target_iq: Option<usize>,
    foc1_vbus: Option<usize>,
    foc1_angle: Option<usize>,
    foc1_rpm: Option<usize>,
    foc1_tick: Option<usize>,
    id_kp: Option<usize>,
    id_ki: Option<usize>,
    id_kd: Option<usize>,
    id_int: Option<usize>,
    id_prev: Option<usize>,
    iq_kp: Option<usize>,
    iq_ki: Option<usize>,
    iq_kd: Option<usize>,
    iq_int: Option<usize>,
    iq_prev: Option<usize>,
    state: Option<usize>,
    flags: Option<usize>,
    step_enable: Option<usize>,
    isr_counter: Option<usize>,
    rx_buf: Option<usize>,
    rx_buf_len: usize,
    flash_max_current: Option<usize>,
}

impl Default for MockOffsets {
    fn default() -> Self {
        Self {
            foc0_iq: Some(OFF_FOC0_IQ),
            foc0_id: Some(OFF_FOC0_ID),
            foc0_target_iq: Some(OFF_FOC0_TARGET_IQ),
            foc0_vbus: Some(OFF_FOC0_VBUS),
            foc0_angle: Some(OFF_FOC0_ANGLE),
            foc0_rpm: Some(OFF_FOC0_RPM),
            foc0_tick: Some(OFF_FOC0_TICK),
            foc1_iq: Some(OFF_FOC1_IQ),
            foc1_id: Some(OFF_FOC1_ID),
            foc1_target_iq: Some(OFF_FOC1_TARGET_IQ),
            foc1_vbus: Some(OFF_FOC1_VBUS),
            foc1_angle: Some(OFF_FOC1_ANGLE),
            foc1_rpm: Some(OFF_FOC1_RPM),
            foc1_tick: Some(OFF_FOC1_TICK),
            id_kp: Some(OFF_ID_KP),
            id_ki: Some(OFF_ID_KI),
            id_kd: Some(OFF_ID_KD),
            id_int: Some(OFF_ID_INT),
            id_prev: Some(OFF_ID_PREV),
            iq_kp: Some(OFF_IQ_KP),
            iq_ki: Some(OFF_IQ_KI),
            iq_kd: Some(OFF_IQ_KD),
            iq_int: Some(OFF_IQ_INT),
            iq_prev: Some(OFF_IQ_PREV),
            state: Some(OFF_STATE),
            flags: Some(OFF_FLAGS),
            step_enable: Some(OFF_STEP_ENABLE),
            isr_counter: Some(OFF_ISR_COUNTER),
            rx_buf: Some(OFF_RX_BUF),
            rx_buf_len: 4096,
            flash_max_current: Some(OFF_FLASH_MAX_CURRENT),
        }
    }
}

impl MockOffsets {
    fn unresolved() -> Self {
        Self {
            foc0_iq: None,
            foc0_id: None,
            foc0_target_iq: None,
            foc0_vbus: None,
            foc0_angle: None,
            foc0_rpm: None,
            foc0_tick: None,
            foc1_iq: None,
            foc1_id: None,
            foc1_target_iq: None,
            foc1_vbus: None,
            foc1_angle: None,
            foc1_rpm: None,
            foc1_tick: None,
            id_kp: None,
            id_ki: None,
            id_kd: None,
            id_int: None,
            id_prev: None,
            iq_kp: None,
            iq_ki: None,
            iq_kd: None,
            iq_int: None,
            iq_prev: None,
            state: None,
            flags: None,
            step_enable: None,
            isr_counter: None,
            rx_buf: None,
            rx_buf_len: 0,
            flash_max_current: None,
        }
    }

    fn from_symbol_table(table: &SymbolTable) -> Self {
        // Never fall back to a hard-coded built-in offset here: a partial ELF may place one
        // of its real symbols exactly where a missing built-in field used to live. Unresolved
        // simulated fields stay unmapped so reset/step never fabricates memory writes for them.
        let mut o = Self::unresolved();
        let sram_off =
            |path: &str, expected: fn(&ScalarSpec) -> bool, width: usize| -> Option<usize> {
                table
                    .resolve_path(path)
                    .filter(|v| expected(&v.value_type))
                    .and_then(|v| v.address.checked_sub(SRAM_BASE))
                    .map(|d| d as usize)
                    .filter(|&d| d.checked_add(width).is_some_and(|end| end <= SRAM_SIZE))
            };
        let flash_off =
            |path: &str, expected: fn(&ScalarSpec) -> bool, width: usize| -> Option<usize> {
                table
                    .resolve_path(path)
                    .filter(|v| expected(&v.value_type))
                    .and_then(|v| v.address.checked_sub(FLASH_BASE))
                    .map(|d| d as usize)
                    .filter(|&d| d.checked_add(width).is_some_and(|end| end <= FLASH_SIZE))
            };
        let is_f32 = |t: &ScalarSpec| matches!(t, ScalarSpec::F32);
        let is_u32 = |t: &ScalarSpec| matches!(t, ScalarSpec::U32);
        let is_bool = |t: &ScalarSpec| matches!(t, ScalarSpec::Bool);
        let is_u32_container = |t: &ScalarSpec| {
            matches!(
                t,
                ScalarSpec::Bitfield {
                    container_bytes: 4,
                    bit_offset: 0,
                    bit_width: 1,
                    signed: false,
                }
            )
        };
        let f32_sram = |path: &str| sram_off(path, is_f32, 4);
        let u32_sram = |path: &str| sram_off(path, is_u32, 4);
        o.foc0_iq = f32_sram("g_motor_ctrl.foc[0].i_q");
        o.foc0_id = f32_sram("g_motor_ctrl.foc[0].i_d");
        o.foc0_target_iq = f32_sram("g_motor_ctrl.foc[0].target_iq");
        o.foc0_vbus = f32_sram("g_motor_ctrl.foc[0].v_bus");
        o.foc0_angle = f32_sram("g_motor_ctrl.foc[0].angle_rad");
        o.foc0_rpm = f32_sram("g_motor_ctrl.foc[0].rpm");
        o.foc0_tick = u32_sram("g_motor_ctrl.foc[0].pwm_tick");
        o.foc1_iq = f32_sram("g_motor_ctrl.foc[1].i_q");
        o.foc1_id = f32_sram("g_motor_ctrl.foc[1].i_d");
        o.foc1_target_iq = f32_sram("g_motor_ctrl.foc[1].target_iq");
        o.foc1_vbus = f32_sram("g_motor_ctrl.foc[1].v_bus");
        o.foc1_angle = f32_sram("g_motor_ctrl.foc[1].angle_rad");
        o.foc1_rpm = f32_sram("g_motor_ctrl.foc[1].rpm");
        o.foc1_tick = u32_sram("g_motor_ctrl.foc[1].pwm_tick");
        o.id_kp = f32_sram("g_motor_ctrl.id_pid.kp");
        o.id_ki = f32_sram("g_motor_ctrl.id_pid.ki");
        o.id_kd = f32_sram("g_motor_ctrl.id_pid.kd");
        o.id_int = f32_sram("g_motor_ctrl.id_pid.integral");
        o.id_prev = f32_sram("g_motor_ctrl.id_pid.prev_error");
        o.iq_kp = f32_sram("g_motor_ctrl.iq_pid.kp");
        o.iq_ki = f32_sram("g_motor_ctrl.iq_pid.ki");
        o.iq_kd = f32_sram("g_motor_ctrl.iq_pid.kd");
        o.iq_int = f32_sram("g_motor_ctrl.iq_pid.integral");
        o.iq_prev = f32_sram("g_motor_ctrl.iq_pid.prev_error");
        o.state = u32_sram("g_motor_ctrl.state");
        o.flags = sram_off("g_motor_ctrl.flags.pwm_enabled", is_u32_container, 4);
        o.step_enable = sram_off("g_motor_ctrl.enable_step_test", is_bool, 1);
        o.isr_counter = u32_sram("s_isr_counter");
        o.flash_max_current = flash_off("g_max_current_limit", is_f32, 4);
        // A telemetry buffer is simulated only when it is a real u8 array with stride 1;
        // fill exactly its declared length, never a hard-coded 4096 bytes past the symbol.
        if let Some(node) = find_symbol_node(table, "g_motor_ctrl.rx_buf")
            && let SymbolNodeKind::Array(desc) = &node.kind
            && desc.element_stride == 1
            && desc.len > 0
        {
            let elem_ok = table
                .resolve_path("g_motor_ctrl.rx_buf[0]")
                .filter(|v| v.value_type == ScalarSpec::U8 && v.address == desc.base_address)
                .is_some();
            let off = desc
                .base_address
                .checked_sub(SRAM_BASE)
                .map(|d| d as usize)
                .filter(|&d| d.checked_add(desc.len).is_some_and(|end| end <= SRAM_SIZE));
            if elem_ok && let Some(off) = off {
                o.rx_buf = Some(off);
                o.rx_buf_len = desc.len;
            }
        }
        o
    }
}

fn find_symbol_node<'a>(table: &'a SymbolTable, canonical_path: &str) -> Option<&'a SymbolNode> {
    fn visit<'a>(node: &'a SymbolNode, path: &str) -> Option<&'a SymbolNode> {
        if node.canonical_path == path {
            return Some(node);
        }
        match &node.kind {
            SymbolNodeKind::Struct { children } => {
                children.iter().find_map(|child| visit(child, path))
            }
            SymbolNodeKind::Array(desc) => visit(&desc.element_template, path),
            SymbolNodeKind::Scalar(_) => None,
        }
    }
    table
        .roots
        .iter()
        .find_map(|root| visit(root, canonical_path))
}

/// Virtual FOC Motor & PID Controller target with genuine memory-mapped SRAM/Flash.
///
/// Works identically through the real coalesced memory read/write pipeline so users
/// (and automated tests / AI MCP PID tuning demos) get a realistic kHz oscilloscope
/// and live tuning experience with zero physical hardware.
pub struct MockFocMotorTarget {
    offsets: MockOffsets,
    /// Byte order of the loaded symbol table. Simulation registers are encoded and
    /// decoded with this order, so a big-endian ELF is not silently interpreted as LE.
    endian: Endianness,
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
    // Internal fallbacks for simulated fields that are not mapped by a partial ELF table.
    fallback_target_iq: f32,
    fallback_iq_int: f32,
    fallback_iq_prev: f32,
    fallback_id_int: f32,
    fallback_id_prev: f32,
    auto_step_cycle: bool,
    step_high: bool,
    glitch_enabled: bool,
    glitch_countdown: u32,
    /// Last observable error from an accepted command entry point (for example a
    /// rejected TriggerStepResponse baseline). `handle_special_cmd` is infallible in
    /// the core command enum, so this records why a simulated command was not applied.
    last_error: Option<String>,
}

impl Default for MockFocMotorTarget {
    fn default() -> Self {
        Self::new()
    }
}

impl MockFocMotorTarget {
    pub fn new() -> Self {
        Self::with_offsets(MockOffsets::default(), Endianness::Little)
    }

    /// Creates a `MockFocMotorTarget` whose simulated SRAM/Flash offsets match an ELF `SymbolTable`.
    pub fn from_symbol_table(table: &SymbolTable) -> Self {
        Self::with_offsets(MockOffsets::from_symbol_table(table), table.endian)
    }

    fn with_offsets(offsets: MockOffsets, endian: Endianness) -> Self {
        let mut target = Self {
            offsets,
            endian,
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
            fallback_target_iq: 3.0,
            fallback_iq_int: 0.0,
            fallback_iq_prev: 0.0,
            fallback_id_int: 0.0,
            fallback_id_prev: 0.0,
            auto_step_cycle: true,
            step_high: false,
            glitch_enabled: true,
            glitch_countdown: 900,
            last_error: None,
        };
        target.reset_state();
        target
    }

    pub fn set_auto_step_cycle(&mut self, enabled: bool) {
        self.auto_step_cycle = enabled;
        if let Some(off) = self.offsets.step_enable {
            self.sram[off] = u8::from(enabled);
        }
    }

    pub fn set_glitch_enabled(&mut self, enabled: bool) {
        self.glitch_enabled = enabled;
    }

    /// Last error recorded by a rejected Mock command entry point (for example an
    /// unsteady `TriggerStepResponse` baseline).
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Validates that `baseline_iq` is a steady-state operating point for the current
    /// simulated `iq_pid.ki` and physical current domain. Also available through the
    /// `TargetTransport::validate_step_baseline` trait method.
    pub fn validate_step_baseline(&self, baseline_iq: f32) -> Result<()> {
        validate_mock_step_baseline(baseline_iq, self.effective_iq_ki())
    }

    pub fn reset_state(&mut self) {
        self.sram.fill(0);
        self.flash.fill(0);
        self.sim_time_s = 0.0;
        self.last_log_s = -1.0;
        self.last_trace_s = 0.0;
        self.last_step_toggle_s = 0.0;
        // ResetSimulation is a full deterministic rewind: include PRNG, glitch timer and
        // automatic excitation state, not only the visible analog plant variables.
        self.prng_state = 0x5EED_C0DE_1234_5678;
        self.auto_step_cycle = true;
        self.step_high = false;
        self.glitch_enabled = true;
        self.glitch_countdown = 900;
        self.last_error = None;
        self.iq_actual = 0.0;
        self.iq_rate = 0.0;
        self.id_actual = 0.0;
        self.id_rate = 0.0;
        self.rpm = 1200.0;
        self.angle_rad = 0.0;
        self.isr_counter = 0;
        self.fallback_target_iq = 3.0;
        self.fallback_iq_int = 0.0;
        self.fallback_iq_prev = 0.0;
        self.fallback_id_int = 0.0;
        self.fallback_id_prev = 0.0;
        self.step_high = false;

        // Initial PID parameters: intentionally slightly underdamped so users & AI can tune!
        let o = self.offsets.clone();
        self.write_f32_opt(o.foc0_target_iq, 3.0);
        self.write_f32_opt(o.foc0_vbus, 24.0);
        self.write_f32_opt(o.foc0_rpm, 1200.0);
        self.write_f32_opt(o.foc1_vbus, 24.0);

        self.write_f32_opt(o.id_kp, 0.90);
        self.write_f32_opt(o.id_ki, 14.0);
        self.write_f32_opt(o.id_kd, 0.02);

        self.write_f32_opt(o.iq_kp, 1.80);
        self.write_f32_opt(o.iq_ki, 35.0);
        self.write_f32_opt(o.iq_kd, 0.01);

        // State = MOTOR_CLOSED_LOOP (2)
        self.write_u32_opt(o.state, 2);
        // Flags: pwm_enabled=1, hall_ok=1, fault_code=0, trim_offset=-3
        let flags_word: u32 = 1 | (1 << 1) | (((-3i32 as u32) & 0x1F) << 8);
        self.write_u32_opt(o.flags, flags_word);
        if let Some(off) = o.step_enable {
            self.sram[off] = u8::from(self.auto_step_cycle);
        }

        // Flash read-only calibration limit = 15.0 A
        if let Some(off) = o.flash_max_current {
            let bytes = match self.endian {
                Endianness::Little => 15.0f32.to_le_bytes(),
                Endianness::Big => 15.0f32.to_be_bytes(),
            };
            self.flash[off..off + 4].copy_from_slice(&bytes);
        }

        // Populate telemetry buffer with a clean sine pattern for lazy array inspection
        if let Some(rx_buf) = o.rx_buf {
            for i in 0..o.rx_buf_len.min(SRAM_SIZE - rx_buf) {
                let v = ((i as f64 * 0.05).sin() * 127.0 + 128.0) as u8;
                self.sram[rx_buf + i] = v;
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
                            true,
                            Some("A"),
                            None,
                        ),
                        scalar_node(
                            "i_d",
                            &format!("{prefix}.i_d"),
                            base + 4,
                            ScalarSpec::F32,
                            true,
                            Some("A"),
                            None,
                        ),
                        scalar_node(
                            "target_iq",
                            &format!("{prefix}.target_iq"),
                            base + 8,
                            ScalarSpec::F32,
                            idx != 0,
                            Some("A"),
                            None,
                        ),
                        scalar_node(
                            "v_bus",
                            &format!("{prefix}.v_bus"),
                            base + 12,
                            ScalarSpec::F32,
                            true,
                            Some("V"),
                            None,
                        ),
                        scalar_node(
                            "angle_rad",
                            &format!("{prefix}.angle_rad"),
                            base + 16,
                            ScalarSpec::F32,
                            true,
                            Some("rad"),
                            None,
                        ),
                        scalar_node(
                            "rpm",
                            &format!("{prefix}.rpm"),
                            base + 20,
                            ScalarSpec::F32,
                            true,
                            Some("rpm"),
                            None,
                        ),
                        scalar_node(
                            "pwm_tick",
                            &format!("{prefix}.pwm_tick"),
                            base + 24,
                            ScalarSpec::U32,
                            true,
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
                            name == "id_pid",
                            None,
                            None,
                        ),
                        scalar_node(
                            "integral",
                            &format!("{prefix}.integral"),
                            base + 12,
                            ScalarSpec::F32,
                            true,
                            None,
                            None,
                        ),
                        scalar_node(
                            "prev_error",
                            &format!("{prefix}.prev_error"),
                            base + 16,
                            ScalarSpec::F32,
                            true,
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
                element_overrides: vec![swdscope_core::LazyArrayElementOverride {
                    index: 1,
                    // Same base coordinates as index 0; materialization applies
                    // the array stride, while target_iq stays read-only on axis 1.
                    template: Box::new(make_foc_axis(1, OFF_FOC0_IQ)),
                }],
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
            true,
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
                element_overrides: Vec::new(),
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
            true,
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

    /// Advances the simulation by `dt_s` wall seconds, integrating `dt_s` in
    /// bounded substeps instead of silently discarding everything above 10 ms.
    pub fn step(&mut self, dt_s: f64) {
        if !dt_s.is_finite() || dt_s <= 0.0 {
            return;
        }
        let total = dt_s.min(1.0);
        let steps = ((total / 0.01).ceil() as usize).max(1);
        let sub_dt = total / steps as f64;
        for _ in 0..steps {
            self.step_once(sub_dt);
        }
    }

    /// One bounded simulation substep (10 ms or less).
    fn step_once(&mut self, dt_s: f64) {
        let dt = dt_s.clamp(1e-5, 0.01);
        self.sim_time_s += dt;
        self.isr_counter = self.isr_counter.wrapping_add(1);

        let o = self.offsets.clone();
        let state = self.read_u32_opt(o.state, 2);
        let flags = self.read_u32_opt(o.flags, 1);
        let pwm_enabled = (flags & 1) != 0;
        if let Some(off) = o.step_enable {
            self.auto_step_cycle = self.sram[off] != 0;
        }

        // Optional periodic step excitation every 0.8s so Demo Mode immediately shows lively dynamics
        if self.auto_step_cycle && (self.sim_time_s - self.last_step_toggle_s) >= 0.8 {
            self.last_step_toggle_s = self.sim_time_s;
            self.step_high = !self.step_high;
            let new_target = if self.step_high { 5.0f32 } else { 1.5f32 };
            self.fallback_target_iq = new_target;
            self.write_f32_opt(o.foc0_target_iq, new_target);
        }

        let target_iq = self.read_f32_opt(o.foc0_target_iq, self.fallback_target_iq) as f64;
        let kp = (self.read_f32_opt(o.iq_kp, 1.8) as f64).clamp(0.0, 25.0);
        let ki = self.effective_iq_ki();
        let kd = (self.read_f32_opt(o.iq_kd, 0.01) as f64).clamp(0.0, 2.0);

        let mut iq_int = self.read_f32_opt(o.iq_int, self.fallback_iq_int) as f64;
        let iq_prev = self.read_f32_opt(o.iq_prev, self.fallback_iq_prev) as f64;

        let id_kp = (self.read_f32_opt(o.id_kp, 0.9) as f64).clamp(0.0, 25.0);
        let id_ki = (self.read_f32_opt(o.id_ki, 14.0) as f64).clamp(0.0, 500.0);
        let mut id_int = self.read_f32_opt(o.id_int, self.fallback_id_int) as f64;

        if state == 2 && pwm_enabled {
            // Closed-loop 2nd-order current plant driven by PID controller.
            // Natural damping & inductance chosen so:
            //   high kp/ki -> visible overshoot & ringing (~25-40% overshoot)
            //   balanced kp~2.2, ki~15, kd~0.04 -> crisp critically damped settling!
            let err_q = target_iq - self.iq_actual;
            let derr_q = (err_q - iq_prev) / dt;
            // Conditional integration prevents integrator windup while the
            // actuator is railed in the direction of the error.
            let candidate_int = (iq_int + err_q * dt).clamp(-2.0, 2.0);
            let predicted_u = kp * err_q + ki * candidate_int + kd * derr_q;
            if !(predicted_u.abs() > 24.0 && predicted_u.signum() == err_q.signum()) {
                iq_int = candidate_int;
            }
            let u_q = (kp * err_q + ki * iq_int + kd * derr_q).clamp(-24.0, 24.0);

            // Second-order plant: L_eff * di'' + R_eff * di' + k_back * i = gain * u_q
            let accel_q = 480.0 * (u_q - 0.85 * self.iq_actual) - 22.0 * self.iq_rate;
            self.iq_rate += accel_q * dt;
            let next_iq = self.iq_actual + self.iq_rate * dt;
            if next_iq.abs() >= 15.0 && next_iq.signum() == self.iq_rate.signum() {
                self.iq_actual = next_iq.clamp(-15.0, 15.0);
                self.iq_rate = 0.0;
            } else {
                self.iq_actual = next_iq.clamp(-15.0, 15.0);
            }

            self.fallback_iq_int = iq_int as f32;
            self.fallback_iq_prev = err_q as f32;
            self.write_f32_opt(o.iq_int, iq_int as f32);
            self.write_f32_opt(o.iq_prev, err_q as f32);

            // d-axis flux current regulated near 0A with small cross-coupling disturbance
            let cross_disturb = 0.08 * (2.0 * std::f64::consts::PI * 120.0 * self.sim_time_s).sin()
                + 0.03 * self.iq_actual;
            let err_d = 0.0 - self.id_actual;
            id_int = (id_int + err_d * dt).clamp(-1.0, 1.0);
            let u_d = id_kp * err_d + id_ki * id_int - cross_disturb;
            let accel_d = 350.0 * (u_d - 1.2 * self.id_actual) - 35.0 * self.id_rate;
            self.id_rate += accel_d * dt;
            self.id_actual = (self.id_actual + self.id_rate * dt).clamp(-5.0, 5.0);
            self.fallback_id_int = id_int as f32;
            self.fallback_id_prev = err_d as f32;
            self.write_f32_opt(o.id_int, id_int as f32);
            self.write_f32_opt(o.id_prev, err_d as f32);

            // Mechanical rotor speed & angle
            let target_rpm = 400.0 + self.iq_actual.max(0.0) * 420.0;
            self.rpm += (target_rpm - self.rpm) * (dt * 3.0).min(1.0);
            let omega = self.rpm * (2.0 * std::f64::consts::PI / 60.0);
            self.angle_rad = (self.angle_rad + omega * dt).rem_euclid(2.0 * std::f64::consts::PI);
        } else if state == 1 {
            // Align mode: steady alignment flux on d-axis. Clear stale PID
            // derivative/integral state so returning to closed loop cannot kick
            // the plant with a rate frozen from an earlier operating point.
            self.id_actual += (1.5 - self.id_actual) * (dt * 20.0).min(1.0);
            self.iq_actual += (0.0 - self.iq_actual) * (dt * 20.0).min(1.0);
            self.rpm *= (1.0 - dt * 4.0).max(0.0);
            self.iq_rate = 0.0;
            self.id_rate = 0.0;
            self.fallback_iq_int = 0.0;
            self.fallback_iq_prev = 0.0;
            self.fallback_id_int = 0.0;
            self.fallback_id_prev = 0.0;
            self.write_f32_opt(o.iq_int, 0.0);
            self.write_f32_opt(o.iq_prev, 0.0);
            self.write_f32_opt(o.id_int, 0.0);
            self.write_f32_opt(o.id_prev, 0.0);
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
        self.write_f32_opt(o.foc0_iq, measured_iq as f32);
        self.write_f32_opt(o.foc0_id, measured_id as f32);
        self.write_f32_opt(o.foc0_vbus, v_bus as f32);
        self.write_f32_opt(o.foc0_angle, self.angle_rad as f32);
        self.write_f32_opt(o.foc0_rpm, self.rpm as f32);
        self.write_u32_opt(o.foc0_tick, self.isr_counter);

        // Secondary axis shows clean quadrature sine/cosine for XY Lissajous demo
        let liss_x = 2.0 * (2.0 * std::f64::consts::PI * 12.0 * self.sim_time_s).sin();
        let liss_y = 2.0 * (2.0 * std::f64::consts::PI * 18.0 * self.sim_time_s + 0.6).sin();
        self.write_f32_opt(o.foc1_iq, liss_x as f32);
        self.write_f32_opt(o.foc1_id, liss_y as f32);
        self.write_f32_opt(o.foc1_target_iq, 2.0);
        self.write_f32_opt(o.foc1_vbus, v_bus as f32);
        self.write_f32_opt(
            o.foc1_angle,
            ((self.sim_time_s * 12.0 * 2.0 * std::f64::consts::PI)
                .rem_euclid(2.0 * std::f64::consts::PI)) as f32,
        );
        self.write_f32_opt(o.foc1_rpm, 720.0);
        self.write_u32_opt(o.foc1_tick, self.isr_counter);

        self.write_u32_opt(o.isr_counter, self.isr_counter);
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
        let bytes: [u8; 4] = self.sram[off..off + 4].try_into().unwrap();
        match self.endian {
            Endianness::Little => f32::from_le_bytes(bytes),
            Endianness::Big => f32::from_be_bytes(bytes),
        }
    }

    fn write_f32_sram(&mut self, off: usize, v: f32) {
        let bytes = match self.endian {
            Endianness::Little => v.to_le_bytes(),
            Endianness::Big => v.to_be_bytes(),
        };
        self.sram[off..off + 4].copy_from_slice(&bytes);
    }

    fn read_u32_sram(&self, off: usize) -> u32 {
        let bytes: [u8; 4] = self.sram[off..off + 4].try_into().unwrap();
        match self.endian {
            Endianness::Little => u32::from_le_bytes(bytes),
            Endianness::Big => u32::from_be_bytes(bytes),
        }
    }

    fn write_u32_sram(&mut self, off: usize, v: u32) {
        let bytes = match self.endian {
            Endianness::Little => v.to_le_bytes(),
            Endianness::Big => v.to_be_bytes(),
        };
        self.sram[off..off + 4].copy_from_slice(&bytes);
    }

    fn read_f32_opt(&self, off: Option<usize>, fallback: f32) -> f32 {
        off.map_or(fallback, |off| self.read_f32_sram(off))
    }

    fn write_f32_opt(&mut self, off: Option<usize>, v: f32) {
        if let Some(off) = off {
            self.write_f32_sram(off, v);
        }
    }

    /// Places the q-axis current loop at the steady-state equilibrium for `baseline`.
    ///
    /// At equilibrium `i_q == target`, `di_q/dt == 0`, the speed error/integrator is
    /// zero, and the plant needs `u_q = 0.85 * i_q`. With zero proportional/derivative
    /// error the PID output is `ki * integral`, so the matching integrator state is
    /// `0.85 * baseline / ki`. Without this initialization a non-zero step baseline
    /// started from 0 A and the five pre-step MCP samples reflected only a transient
    /// (~0.02 A for a 4 A baseline) rather than the requested operating point.
    /// Effective q-axis integral gain exactly as `step()` uses it. Non-finite values are
    /// treated as zero rather than propagating NaN through the simulated PID/plant.
    fn effective_iq_ki(&self) -> f64 {
        let raw = self.read_f32_opt(self.offsets.iq_ki, 35.0) as f64;
        if raw.is_finite() {
            raw.clamp(0.0, 500.0)
        } else {
            0.0
        }
    }

    /// Places the q-axis current loop at the steady-state equilibrium for `baseline`.
    ///
    /// At equilibrium `i_q == target`, `di_q/dt == 0`, the speed error/integrator is
    /// zero, and the plant needs `u_q = 0.85 * i_q`. With zero proportional/derivative
    /// error the PID output is `ki * integral`, so the matching integrator state is
    /// `0.85 * baseline / ki`. Without this initialization a non-zero step baseline
    /// started from 0 A and the five pre-step MCP samples reflected only a transient
    /// (~0.02 A for a 4 A baseline) rather than the requested operating point.
    ///
    /// Returns an explicit error and leaves all plant/target state untouched when the
    /// requested baseline is non-finite, outside `[-15, 15] A`, or cannot be held inside
    /// the simulated integrator clamp `[-2, 2]` for the current `ki`.
    fn initialize_iq_baseline(&mut self, baseline: f32) -> Result<()> {
        let o = self.offsets.clone();
        let ki = self.effective_iq_ki();
        // Use the exact same equilibrium predicate/value as validation. For ki == 0 it
        // only succeeds with baseline == 0 and integrator == 0; for every ki > 0
        // (including tiny and subnormal gains) it returns the finite held integrator.
        let integrator = mock_step_baseline_integrator(baseline, ki)?;
        // Validation guarantees baseline is finite and within [-15, 15]; target and
        // physical actual therefore stay in exactly the same domain (no untruncated target
        // paired with a clamped plant/integrator).
        let actual = baseline as f64;
        self.iq_actual = actual;
        self.iq_rate = 0.0;
        self.fallback_iq_int = integrator as f32;
        self.fallback_iq_prev = 0.0;
        self.fallback_target_iq = baseline;
        self.write_f32_opt(o.iq_int, integrator as f32);
        self.write_f32_opt(o.iq_prev, 0.0);
        self.write_f32_opt(o.foc0_target_iq, baseline);
        Ok(())
    }

    fn read_u32_opt(&self, off: Option<usize>, fallback: u32) -> u32 {
        off.map_or(fallback, |off| self.read_u32_sram(off))
    }

    fn write_u32_opt(&mut self, off: Option<usize>, v: u32) {
        if let Some(off) = off {
            self.write_u32_sram(off, v);
        }
    }

    fn read_raw(&self, addr: u64, dst: &mut [u8]) -> Result<()> {
        let len = dst.len() as u64;
        if addr >= SRAM_BASE
            && addr
                .checked_add(len)
                .is_some_and(|end| end <= SRAM_BASE + SRAM_SIZE as u64)
        {
            let off = (addr - SRAM_BASE) as usize;
            dst.copy_from_slice(&self.sram[off..off + dst.len()]);
            return Ok(());
        }
        if addr >= FLASH_BASE
            && addr
                .checked_add(len)
                .is_some_and(|end| end <= FLASH_BASE + FLASH_SIZE as u64)
        {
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
        let len = src.len() as u64;
        if addr >= SRAM_BASE
            && addr
                .checked_add(len)
                .is_some_and(|end| end <= SRAM_BASE + SRAM_SIZE as u64)
        {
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

    fn requires_exclusive_session(&self) -> bool {
        false
    }

    fn tick(&mut self, dt_s: f64) {
        self.step(dt_s);
    }

    fn read_memory_chunk(&mut self, chunk: &PlannedReadChunk, buf: &mut [u8]) -> Result<()> {
        if buf.len() < chunk.byte_len {
            return Err(SwdScopeError::Transport(format!(
                "Mock read buffer too small for chunk at 0x{:08X}: need {} bytes, got {}",
                chunk.base_addr,
                chunk.byte_len,
                buf.len()
            )));
        }
        self.read_raw(chunk.base_addr, &mut buf[..chunk.byte_len])
    }

    fn write_variable(&mut self, cmd: &WriteCommand, regions: &[MemoryRegion]) -> Result<()> {
        if cmd.var.read_only {
            return Err(SwdScopeError::ReadOnlyVariable(
                cmd.var.canonical_path.clone(),
            ));
        }
        if !is_write_permitted(cmd.var.address, cmd.var.value_type.byte_size(), regions) {
            return Err(SwdScopeError::Transport(format!(
                "refusing write to '{}': address overlaps a read-only memory region",
                cmd.var.canonical_path
            )));
        }
        if !is_safe_sram_region(cmd.var.address, cmd.var.value_type.byte_size(), regions) {
            return Err(SwdScopeError::Transport(format!(
                "refusing live write to '{}' at 0x{:08X}: online tuning is restricted to verified safe SRAM",
                cmd.var.canonical_path, cmd.var.address
            )));
        }
        if cmd.var.endian != self.endian {
            return Err(SwdScopeError::Transport(format!(
                "Mock target has {:?} byte order from its symbol table, but variable '{}' \
                 was encoded as {:?}; refusing an inconsistent write",
                self.endian, cmd.var.canonical_path, cmd.var.endian
            )));
        }
        let raw_val = crate::write_guard::prepare_write_value(cmd)?.typed;
        let o = self.offsets.clone();
        let at = |off: Option<usize>| off.is_some_and(|o| cmd.var.address == SRAM_BASE + o as u64);
        // The simulator clamps gains internally for numerical stability. Reject
        // values outside that effective range instead of reporting success for
        // a write whose physics ignores the stored SRAM number.
        let gain_limit = if at(o.iq_kp) || at(o.id_kp) {
            Some((0.0, 25.0, "proportional gain"))
        } else if at(o.iq_kd) {
            Some((0.0, 2.0, "derivative gain"))
        } else if at(o.iq_ki) || at(o.id_ki) {
            Some((0.0, 500.0, "integral gain"))
        } else {
            None
        };
        if let Some((lo, hi, label)) = gain_limit {
            let value = raw_val.as_f64();
            if !value.is_finite() || value < lo || value > hi {
                return Err(SwdScopeError::InvalidValue(format!(
                    "Mock FOC {label} for '{}' must be within {lo}..={hi}; received {value} (the simulator will not silently clamp it)",
                    cmd.var.canonical_path
                )));
            }
        }
        // Physical measurements and derived PID state are outputs of each
        // simulation tick. Accepting a write that is overwritten immediately
        // produces a misleading "verified" receipt, so reject these as read-only.
        let telemetry = at(o.foc0_iq)
            || at(o.foc0_id)
            || at(o.foc0_vbus)
            || at(o.foc0_angle)
            || at(o.foc0_rpm)
            || at(o.foc0_tick)
            || at(o.foc1_iq)
            || at(o.foc1_id)
            || at(o.foc1_target_iq)
            || at(o.foc1_vbus)
            || at(o.foc1_angle)
            || at(o.foc1_rpm)
            || at(o.foc1_tick)
            || at(o.id_int)
            || at(o.id_prev)
            || at(o.id_kd)
            || at(o.iq_int)
            || at(o.iq_prev)
            || at(o.isr_counter);
        if telemetry {
            return Err(SwdScopeError::ReadOnlyVariable(format!(
                "{} (Mock simulation output is overwritten every control tick)",
                cmd.var.canonical_path
            )));
        }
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
        self.write_raw(cmd.var.address, &bytes)?;
        // A manual write to target_iq must stick; otherwise the demo's 0.8s auto-step
        // cycle would overwrite the user's tuning command almost immediately.
        if self
            .offsets
            .foc0_target_iq
            .is_some_and(|off| cmd.var.address == SRAM_BASE + off as u64)
        {
            self.auto_step_cycle = false;
            if let Some(step_enable) = self.offsets.step_enable {
                self.sram[step_enable] = 0;
            }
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
            let iq = self.read_f32_opt(self.offsets.foc0_iq, self.iq_actual as f32);
            let target = self.read_f32_opt(self.offsets.foc0_target_iq, self.fallback_target_iq);
            let kp = self.read_f32_opt(self.offsets.iq_kp, 1.8);
            let ki = self.read_f32_opt(self.offsets.iq_ki, 35.0);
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

    fn validate_step_baseline(&self, baseline_iq: f32) -> Result<()> {
        validate_mock_step_baseline(baseline_iq, self.effective_iq_ki())
    }

    fn handle_special_cmd(&mut self, cmd: &ControlCmd) {
        match cmd {
            ControlCmd::TriggerStepResponse { target_iq } => {
                // This command establishes a pre-step operating point (baseline); a
                // subsequent validated target write produces the actual step while the
                // plant continues continuously from this equilibrium.
                //
                // If the requested baseline cannot be held at physical equilibrium, do
                // not touch the plant, integrator, target or auto-step state: record the
                // error for direct callers (worker/MCP validate before calling too).
                match self.initialize_iq_baseline(*target_iq) {
                    Ok(()) => {
                        self.last_error = None;
                        self.auto_step_cycle = false;
                        if let Some(step_enable) = self.offsets.step_enable {
                            self.sram[step_enable] = 0;
                        }
                    }
                    Err(error) => {
                        self.last_error = Some(error.to_string());
                    }
                }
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
    fn mock_array_override_keeps_axis_two_target_read_only_with_shifted_address() {
        let table = MockFocMotorTarget::build_symbol_table();
        let axis0 = table.resolve_path("g_motor_ctrl.foc[0].target_iq").unwrap();
        let axis1 = table.resolve_path("g_motor_ctrl.foc[1].target_iq").unwrap();
        assert!(!axis0.read_only);
        assert!(axis1.read_only);
        assert_eq!(axis1.canonical_path, "g_motor_ctrl.foc[1].target_iq");
        assert_eq!(
            axis1.address - axis0.address,
            (OFF_FOC1_IQ - OFF_FOC0_IQ) as u64
        );
        assert!(table.resolve_path("s_isr_counter").unwrap().read_only);
        assert!(
            table
                .resolve_path("g_motor_ctrl.id_pid.kd")
                .unwrap()
                .read_only
        );

        let mut target = MockFocMotorTarget::from_symbol_table(&table);
        target.set_auto_step_cycle(false);
        let error = target
            .write_variable(
                &WriteCommand {
                    var_id: VariableId(0),
                    var: axis1,
                    value: ScalarValue::Float(2.0),
                    allowed_range: None,
                },
                &table.memory_regions,
            )
            .unwrap_err();
        assert!(
            error.to_string().to_ascii_lowercase().contains("read"),
            "{error}"
        );
    }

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
            .write_variable(
                &WriteCommand {
                    var_id: VariableId(0),
                    var: target_var,
                    value: ScalarValue::Float(4.0),
                    allowed_range: None,
                },
                &table.memory_regions,
            )
            .unwrap();
        target
            .write_variable(
                &WriteCommand {
                    var_id: VariableId(0),
                    var: kp_var,
                    value: ScalarValue::Float(2.5),
                    allowed_range: None,
                },
                &table.memory_regions,
            )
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
        let res = target.write_variable(
            &WriteCommand {
                var_id: VariableId(0),
                var: ro_var,
                value: ScalarValue::Float(99.0),
                allowed_range: None,
            },
            &table.memory_regions,
        );
        assert!(matches!(res, Err(SwdScopeError::ReadOnlyVariable(_))));
    }

    #[test]
    fn partial_elf_does_not_overwrite_resolved_kp_with_builtin_offsets() {
        let builtin = MockFocMotorTarget::build_symbol_table();
        let mut kp = builtin.resolve_path("g_motor_ctrl.iq_pid.kp").unwrap();
        // Put kp at offset 0, exactly where the built-in foc0_iq field lives. The old
        // per-field fallback kept writing measured iq there and clobbered kp every tick.
        kp.address = SRAM_BASE;
        let mut partial = SymbolTable {
            memory_regions: builtin.memory_regions.clone(),
            ..Default::default()
        };
        partial
            .flat_scalars
            .insert(kp.canonical_path.clone(), kp.clone());

        let mut target = MockFocMotorTarget::from_symbol_table(&partial);
        target.set_auto_step_cycle(false);
        target.set_glitch_enabled(false);
        for _ in 0..100 {
            target.step(0.001);
        }

        let plan = build_read_plan(
            &[ActiveVar {
                id: VariableId(1),
                var: kp.clone(),
            }],
            64,
            1024,
            &partial.memory_regions,
        );
        let mut buf = vec![0u8; plan[0].byte_len];
        target.read_memory_chunk(&plan[0], &mut buf).unwrap();
        let initial = extract_samples_from_chunk(&plan[0], &buf).unwrap();
        assert_eq!(initial[0].raw, ScalarValue::Float(1.8_f32 as f64));

        target
            .write_variable(
                &WriteCommand {
                    var_id: VariableId(1),
                    var: kp.clone(),
                    value: ScalarValue::Float(2.5),
                    allowed_range: Some((0.0, 5.0)),
                },
                &partial.memory_regions,
            )
            .unwrap();
        for _ in 0..100 {
            target.step(0.001);
        }
        target.read_memory_chunk(&plan[0], &mut buf).unwrap();
        let tuned = extract_samples_from_chunk(&plan[0], &buf).unwrap();
        assert_eq!(tuned[0].raw, ScalarValue::Float(2.5));
    }

    #[test]
    fn full_symbol_table_binding_still_responds_to_physics() {
        let table = MockFocMotorTarget::build_symbol_table();
        let mut target = MockFocMotorTarget::from_symbol_table(&table);
        target.set_auto_step_cycle(false);
        target.set_glitch_enabled(false);
        let iq_var = table.resolve_path("g_motor_ctrl.foc[0].i_q").unwrap();
        let target_var = table.resolve_path("g_motor_ctrl.foc[0].target_iq").unwrap();
        let kp_var = table.resolve_path("g_motor_ctrl.iq_pid.kp").unwrap();
        target
            .write_variable(
                &WriteCommand {
                    var_id: VariableId(0),
                    var: target_var,
                    value: ScalarValue::Float(4.0),
                    allowed_range: None,
                },
                &table.memory_regions,
            )
            .unwrap();
        target
            .write_variable(
                &WriteCommand {
                    var_id: VariableId(0),
                    var: kp_var,
                    value: ScalarValue::Float(2.5),
                    allowed_range: None,
                },
                &table.memory_regions,
            )
            .unwrap();
        for _ in 0..600 {
            target.step(0.001);
        }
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
        let final_iq = extract_samples_from_chunk(&plan[0], &buf).unwrap()[0].value;
        assert!(
            (final_iq - 4.0).abs() < 0.35,
            "full table binding should converge near 4.0A, got {final_iq}"
        );
    }

    #[test]
    fn mock_does_not_clobber_neighbors_when_symbol_types_do_not_match() {
        let builtin = MockFocMotorTarget::build_symbol_table();
        let scalar = |name: &str, addr: u64| WatchVariable {
            canonical_path: name.into(),
            address: addr,
            endian: Endianness::Little,
            value_type: ScalarSpec::U8,
            read_only: false,
            enum_variants: None,
            unit: None,
            scale: 1.0,
            offset: 0.0,
        };
        // A U8 counter at the built-in u32 isr-counter address used to be written
        // with four bytes by the simulator, destroying the adjacent victim.
        let isr = scalar("s_isr_counter", SRAM_BASE + OFF_ISR_COUNTER as u64);
        let victim = scalar("victim", SRAM_BASE + OFF_ISR_COUNTER as u64 + 1);
        let mut partial = SymbolTable {
            memory_regions: builtin.memory_regions.clone(),
            ..Default::default()
        };
        for var in [&isr, &victim] {
            partial
                .flat_scalars
                .insert(var.canonical_path.clone(), var.clone());
        }
        let mut target = MockFocMotorTarget::from_symbol_table(&partial);
        target.set_auto_step_cycle(false);
        target.set_glitch_enabled(false);
        target
            .write_variable(
                &WriteCommand {
                    var_id: VariableId(0),
                    var: victim.clone(),
                    value: ScalarValue::Unsigned(0xAA),
                    allowed_range: None,
                },
                &partial.memory_regions,
            )
            .unwrap();
        for _ in 0..10 {
            target.step(0.001);
        }
        let plan = build_read_plan(
            &[ActiveVar {
                id: VariableId(0),
                var: victim.clone(),
            }],
            64,
            1024,
            &partial.memory_regions,
        );
        let mut buf = vec![0u8; plan[0].byte_len];
        target.read_memory_chunk(&plan[0], &mut buf).unwrap();
        let samples = extract_samples_from_chunk(&plan[0], &buf).unwrap();
        assert_eq!(samples[0].raw, ScalarValue::Unsigned(0xAA));
    }

    fn force_endian(node: &mut SymbolNode, endian: Endianness) {
        match &mut node.kind {
            SymbolNodeKind::Scalar(var) => var.endian = endian,
            SymbolNodeKind::Array(desc) => force_endian(&mut desc.element_template, endian),
            SymbolNodeKind::Struct { children } => {
                for child in children {
                    force_endian(child, endian);
                }
            }
        }
    }

    fn read_sample(
        target: &mut MockFocMotorTarget,
        var: &WatchVariable,
        regions: &[MemoryRegion],
    ) -> ScalarValue {
        let plan = build_read_plan(
            &[ActiveVar {
                id: VariableId(0),
                var: var.clone(),
            }],
            64,
            1024,
            regions,
        );
        let mut buf = vec![0u8; plan[0].byte_len];
        target.read_memory_chunk(&plan[0], &mut buf).unwrap();
        extract_samples_from_chunk(&plan[0], &buf).unwrap()[0].raw
    }

    #[test]
    fn mock_big_endian_symbol_table_roundtrips_and_simulates_in_big_endian() {
        let mut table = MockFocMotorTarget::build_symbol_table();
        table.endian = Endianness::Big;
        for root in &mut table.roots {
            force_endian(root, Endianness::Big);
        }
        table.flat_scalars.clear();
        table.rebuild_index(64);
        let target_var = table.resolve_path("g_motor_ctrl.foc[0].target_iq").unwrap();
        let iq_var = table.resolve_path("g_motor_ctrl.foc[0].i_q").unwrap();
        assert_eq!(target_var.endian, Endianness::Big);

        let mut target = MockFocMotorTarget::from_symbol_table(&table);
        target.set_auto_step_cycle(false);
        target.set_glitch_enabled(false);
        target
            .write_variable(
                &WriteCommand {
                    var_id: VariableId(0),
                    var: target_var.clone(),
                    value: ScalarValue::Float(4.0),
                    allowed_range: None,
                },
                &table.memory_regions,
            )
            .unwrap();
        assert_eq!(
            read_sample(&mut target, &target_var, &table.memory_regions),
            ScalarValue::Float(4.0)
        );
        for _ in 0..600 {
            target.step(0.001);
        }
        let iq = read_sample(&mut target, &iq_var, &table.memory_regions).as_f64();
        assert!(
            iq.is_finite() && iq.abs() < 20.0,
            "big-endian Mock physics decoded nonsensical current {iq}"
        );

        // A Big-endian symbol table must reject a mismatched Little-endian write rather
        // than silently encode bytes that the simulated plant will misread.
        let mut wrong = target_var;
        wrong.endian = Endianness::Little;
        let err = target
            .write_variable(
                &WriteCommand {
                    var_id: VariableId(0),
                    var: wrong,
                    value: ScalarValue::Float(4.0),
                    allowed_range: None,
                },
                &table.memory_regions,
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("inconsistent write"), "{err}");
    }

    #[test]
    fn reset_simulation_rewinds_prng_glitch_and_auto_step_state() {
        let mut target = MockFocMotorTarget::new();
        target.set_auto_step_cycle(false);
        target.set_glitch_enabled(false);
        for _ in 0..20 {
            target.step(0.001);
        }
        target.glitch_countdown = 3;
        target.prng_state = 42;
        target.reset_state();
        assert!(target.auto_step_cycle);
        assert!(target.glitch_enabled);
        assert_eq!(target.glitch_countdown, 900);
        assert_eq!(target.prng_state, 0x5EED_C0DE_1234_5678);
        assert_eq!(target.sim_time_s, 0.0);
        let mut first = Vec::new();
        for _ in 0..25 {
            target.step(0.001);
            first.push(target.iq_actual);
        }
        target.reset_state();
        let mut second = Vec::new();
        for _ in 0..25 {
            target.step(0.001);
            second.push(target.iq_actual);
        }
        assert_eq!(
            first, second,
            "ResetSimulation must replay the same initial trajectory"
        );
    }

    #[test]
    fn direct_mock_api_rejects_short_buffers_and_overflowing_addresses() {
        let table = MockFocMotorTarget::build_symbol_table();
        let var = table.resolve_path("g_motor_ctrl.iq_pid.kp").unwrap();
        let plan = build_read_plan(
            &[ActiveVar {
                id: VariableId(0),
                var,
            }],
            64,
            1024,
            &table.memory_regions,
        );
        let mut mock = MockFocMotorTarget::new();
        let mut tiny = [0u8; 1];
        let err = mock.read_memory_chunk(&plan[0], &mut tiny).unwrap_err();
        assert!(err.to_string().contains("buffer too small"), "{err}");
        let mut buf = [0u8; 4];
        assert!(mock.read_raw(u64::MAX - 1, &mut buf).is_err());
        assert!(mock.write_raw(u64::MAX - 1, &buf).is_err());
        assert!(
            mock.write_raw(SRAM_BASE + SRAM_SIZE as u64 - 2, &buf)
                .is_err()
        );
    }

    #[test]
    fn trigger_step_baseline_initializes_steady_state_and_next_target_steps_continuously() {
        let table = MockFocMotorTarget::build_symbol_table();
        let iq_var = table.resolve_path("g_motor_ctrl.foc[0].i_q").unwrap();
        let target_var = table.resolve_path("g_motor_ctrl.foc[0].target_iq").unwrap();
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

        for baseline in [0.0f32, 1.0, 4.0] {
            let mut target = MockFocMotorTarget::new();
            target.set_auto_step_cycle(false);
            target.set_glitch_enabled(false);
            target.handle_special_cmd(&ControlCmd::TriggerStepResponse {
                target_iq: baseline,
            });

            // The physical state itself is at equilibrium, not merely the visible target.
            assert!(
                (target.iq_actual - baseline as f64).abs() < 1e-9,
                "baseline {baseline}: iq_actual={}",
                target.iq_actual
            );
            assert_eq!(
                target.iq_rate, 0.0,
                "baseline {baseline}: rate must be zero"
            );
            let expected_integrator = 0.85 * (baseline as f64) / 35.0;
            let stored_integrator = target.read_f32_opt(target.offsets.iq_int, 0.0) as f64;
            assert!(
                (stored_integrator - expected_integrator).abs() < 1e-5,
                "baseline {baseline}: integrator={stored_integrator}, expected={expected_integrator}"
            );

            // Simulate the five MCP pre-step reads (1 ms ticks). Measured i_q includes small
            // ripple/noise but must stay near the chosen operating point.
            let mut pre = Vec::new();
            for _ in 0..5 {
                target.step(0.001);
                target.read_memory_chunk(&plan[0], &mut buf).unwrap();
                let points = extract_samples_from_chunk(&plan[0], &buf).unwrap();
                pre.push(points[0].value);
            }
            let pre_average = pre.iter().sum::<f64>() / pre.len() as f64;
            assert!(
                (pre_average - baseline as f64).abs() < 0.12,
                "baseline {baseline}: pre-step i_q={pre:?} average={pre_average}"
            );
            assert_eq!(
                target.read_f32_opt(target.offsets.foc0_target_iq, 0.0),
                baseline,
                "baseline {baseline}: SRAM target must match the requested baseline"
            );

            // The actual step is then applied through the normal validated write path.
            target
                .write_variable(
                    &WriteCommand {
                        var_id: VariableId(0),
                        var: target_var.clone(),
                        value: ScalarValue::Float(5.0),
                        allowed_range: None,
                    },
                    &table.memory_regions,
                )
                .unwrap();
            target.step(0.001);
            target.read_memory_chunk(&plan[0], &mut buf).unwrap();
            let first_after_step = extract_samples_from_chunk(&plan[0], &buf).unwrap()[0].value;
            assert!(
                (first_after_step - baseline as f64).abs() < 0.3,
                "baseline {baseline}: plant must transition continuously from the baseline, \
                 first post-step i_q={first_after_step}"
            );
            assert!(
                target.iq_actual >= (baseline as f64) - 1e-3,
                "baseline {baseline}: physical current must not restart near zero"
            );
        }
    }

    fn set_mock_iq_ki(target: &mut MockFocMotorTarget, table: &SymbolTable, ki: f32) {
        let var = table.resolve_path("g_motor_ctrl.iq_pid.ki").unwrap();
        target
            .write_variable(
                &WriteCommand {
                    var_id: VariableId(0),
                    var,
                    value: ScalarValue::Float(ki as f64),
                    allowed_range: None,
                },
                &table.memory_regions,
            )
            .expect("set Mock iq_pid.ki");
    }

    fn trigger_mock_baseline(target: &mut MockFocMotorTarget, baseline: f32) -> Result<()> {
        target.handle_special_cmd(&ControlCmd::TriggerStepResponse {
            target_iq: baseline,
        });
        if let Some(error) = target.last_error() {
            Err(SwdScopeError::InvalidValue(error.to_string()))
        } else {
            Ok(())
        }
    }

    #[test]
    fn mock_step_baseline_validation_is_parameterized_over_ki_domain_and_finiteness() {
        let table = MockFocMotorTarget::build_symbol_table();
        let next_above_two = f32::from_bits(2.0f32.to_bits() + 1);
        let mut cases: Vec<(f32, f32, bool)> = vec![
            // Default/high ki: physical +-15 A range is the binding constraint.
            (35.0, 0.0, true),
            (35.0, 15.0, true),
            (35.0, -15.0, true),
            (500.0, 15.0, true),
            (500.0, -15.0, true),
            (35.0, 15.001, false),
            (35.0, -15.001, false),
            (35.0, 16.0, false),
            (35.0, f32::NAN, false),
            (35.0, f32::INFINITY, false),
            (35.0, f32::NEG_INFINITY, false),
            // ki == 0: only the zero-current equilibrium is physically holdable.
            (0.0, 0.0, true),
            (0.0, 0.001, false),
            (0.0, 4.0, false),
            (0.0, -4.0, false),
            // Low ki: integrator clamp |0.85*b/ki| <= 2 is the binding constraint.
            (0.5, 1.0, true),
            (0.5, -1.0, true),
            (0.5, 1.176, true),
            (0.5, 1.178, false),
            (0.5, 4.0, false),
            // Exact integrator boundary at ki = 0.85 => b = 2 A gives |integral| ~= 2.
            (0.85, 2.0, true),
            (0.85, -2.0, true),
            (0.85, next_above_two, false),
            (0.85, -next_above_two, false),
            // ki boundary for a 1 A baseline: |0.85 * 1 / ki| <= 2 requires ki >= 0.425.
            (0.425, 1.0, true),
            (0.425, -1.0, true),
            // Half that boundary cannot hold 1 A (required integrator is 4).
            (0.2125, 1.0, false),
            (0.2125, -1.0, false),
        ];
        let next_below_ki_boundary = f32::from_bits(0.425f32.to_bits() - 1);
        cases.push((next_below_ki_boundary, 1.0, false));
        cases.push((next_below_ki_boundary, -1.0, false));

        // Tiny positive and subnormal ki values used to be accepted by validation but
        // initialized with a zero integrator (and debug-asserted) because of a 1e-9
        // magic threshold. Every positive ki must follow the same 0.85*b/ki law.
        for tiny_ki in [1e-45f32, 1e-12, 1e-10, 5e-10, 1e-9] {
            let effective_ki = tiny_ki as f64;
            cases.push((tiny_ki, 0.0, true));
            cases.push((tiny_ki, tiny_ki, true));
            cases.push((tiny_ki, -tiny_ki, true));
            // Largest f32 baseline whose required integrator stays within [-2, 2],
            // plus the next representable magnitude (which must be rejected).
            let target_boundary = 2.0 * effective_ki / 0.85;
            let mut boundary = target_boundary as f32;
            while ((0.85 * (boundary as f64)) / effective_ki).abs() > 2.0 {
                boundary = f32::from_bits(boundary.to_bits() - 1);
            }
            let next_boundary = f32::from_bits(boundary.to_bits() + 1);
            assert!(((0.85 * (boundary as f64)) / effective_ki).abs() <= 2.0);
            assert!(((0.85 * (next_boundary as f64)) / effective_ki).abs() > 2.0);
            cases.push((tiny_ki, boundary, true));
            cases.push((tiny_ki, -boundary, true));
            cases.push((tiny_ki, next_boundary, false));
            cases.push((tiny_ki, -next_boundary, false));

            // Baselines spanning the old 1e-9 threshold, both signs.
            for baseline in [1e-12f32, 1e-10, 5e-10, 1e-9] {
                let integrator = (0.85 * (baseline as f64)) / effective_ki;
                let should_accept = integrator.is_finite() && integrator.abs() <= 2.0;
                cases.push((tiny_ki, baseline, should_accept));
                cases.push((tiny_ki, -baseline, should_accept));
            }
        }

        for &(ki, baseline, should_accept) in &cases {
            let mut target = MockFocMotorTarget::new();
            target.set_auto_step_cycle(false);
            target.set_glitch_enabled(false);
            set_mock_iq_ki(&mut target, &table, ki);
            let before_actual = target.iq_actual;
            let before_rate = target.iq_rate;
            let before_target = target.read_f32_opt(target.offsets.foc0_target_iq, 0.0);
            let before_integrator = target.read_f32_opt(target.offsets.iq_int, 0.0);

            let validation = target.validate_step_baseline(baseline);
            assert_eq!(
                validation.is_ok(),
                should_accept,
                "validate ki={ki}, baseline={baseline}: {validation:?}"
            );
            // The same validation is reachable through the dyn TargetTransport boundary
            // used by MCP/worker code.
            let transport_view: &dyn TargetTransport = &target;
            assert_eq!(
                transport_view.validate_step_baseline(baseline).is_ok(),
                should_accept,
                "trait validate ki={ki}, baseline={baseline}"
            );

            let applied = trigger_mock_baseline(&mut target, baseline);
            assert_eq!(
                applied.is_ok(),
                should_accept,
                "TriggerStepResponse ki={ki}, baseline={baseline}: {applied:?}"
            );
            if should_accept {
                assert!(target.last_error().is_none());
                assert!(
                    (target.iq_actual - baseline as f64).abs() < 1e-9,
                    "ki={ki}, baseline={baseline}: actual={}",
                    target.iq_actual
                );
                assert_eq!(
                    target.read_f32_opt(target.offsets.foc0_target_iq, 0.0),
                    baseline,
                    "target and actual must share the same domain"
                );
                let expected_integrator = if baseline == 0.0 {
                    0.0
                } else {
                    (0.85 * baseline as f64) / ki as f64
                };
                let stored = target.read_f32_opt(target.offsets.iq_int, 0.0) as f64;
                assert!(
                    (stored - expected_integrator).abs() < 1e-5,
                    "ki={ki}, baseline={baseline}: integrator={stored}, expected={expected_integrator}"
                );
                assert!(stored.abs() <= 2.0 + 1e-5);
            } else {
                let error = target.last_error().expect("rejection must be observable");
                assert!(
                    error.contains("Mock step baseline"),
                    "ki={ki}, baseline={baseline}: {error}"
                );
                // Rejected baseline must not pretend to initialize or corrupt the plant.
                assert_eq!(target.iq_actual, before_actual);
                assert_eq!(target.iq_rate, before_rate);
                assert_eq!(
                    target.read_f32_opt(target.offsets.foc0_target_iq, 0.0),
                    before_target
                );
                assert_eq!(
                    target.read_f32_opt(target.offsets.iq_int, 0.0),
                    before_integrator
                );
            }
        }

        // An invalid request must also leave automatic excitation enabled rather than
        // half-applying the command.
        let mut auto_target = MockFocMotorTarget::new();
        set_mock_iq_ki(&mut auto_target, &table, 0.0);
        assert!(auto_target.auto_step_cycle);
        assert!(trigger_mock_baseline(&mut auto_target, 4.0).is_err());
        assert!(auto_target.auto_step_cycle);
        assert_eq!(auto_target.iq_actual, 0.0);
        assert_eq!(
            auto_target.read_f32_opt(auto_target.offsets.foc0_target_iq, 0.0),
            3.0
        );
    }

    #[test]
    fn mock_valid_baselines_stay_at_equilibrium_over_long_trajectory() {
        let table = MockFocMotorTarget::build_symbol_table();
        let iq_var = table.resolve_path("g_motor_ctrl.foc[0].i_q").unwrap();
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
        let trajectories: &[(f32, f32)] = &[
            (35.0, 0.0),
            (35.0, 15.0),
            (35.0, -15.0),
            (500.0, 15.0),
            (0.0, 0.0),
            (0.5, 1.0),
            (0.5, -1.1),
            (0.85, 2.0),
            (0.85, -2.0),
            // Tiny positive / subnormal gains must hold small baselines over time just
            // like ordinary gains, with no 1e-9 cutoff resetting the integrator to zero.
            (1e-45, 1e-45),
            (1e-45, -1e-45),
            (1e-12, 1e-12),
            (1e-12, -1e-12),
            (1e-10, 1e-10),
            (1e-10, -2e-10),
            (5e-10, 5e-10),
            (5e-10, -1e-9),
            (1e-9, 1e-9),
            (1e-9, -2e-9),
        ];
        for &(ki, baseline) in trajectories {
            let mut target = MockFocMotorTarget::new();
            target.set_auto_step_cycle(false);
            target.set_glitch_enabled(false);
            set_mock_iq_ki(&mut target, &table, ki);
            trigger_mock_baseline(&mut target, baseline)
                .unwrap_or_else(|e| panic!("ki={ki}, baseline={baseline}: {e}"));
            assert_eq!(target.iq_actual, baseline as f64);
            assert_eq!(
                target.read_f32_opt(target.offsets.foc0_target_iq, 0.0),
                baseline
            );

            // 15 seconds at 1 kHz: a saturated/clamped-but-not-steady initialization would
            // visibly drift away from the requested baseline instead of holding it.
            let mut max_actual_deviation = 0.0f64;
            for _ in 0..15_000 {
                target.step(0.001);
                max_actual_deviation =
                    max_actual_deviation.max((target.iq_actual - baseline as f64).abs());
            }
            assert!(
                max_actual_deviation < 0.05,
                "ki={ki}, baseline={baseline}: actual drifted by {max_actual_deviation} A \
                 over 15s (final actual={})",
                target.iq_actual
            );
            assert_eq!(
                target.read_f32_opt(target.offsets.foc0_target_iq, 0.0),
                baseline,
                "ki={ki}, baseline={baseline}: target must stay in the physical domain"
            );
            target.read_memory_chunk(&plan[0], &mut buf).unwrap();
            let measured = extract_samples_from_chunk(&plan[0], &buf).unwrap()[0].value;
            assert!(
                (measured - baseline as f64).abs() < 0.2,
                "ki={ki}, baseline={baseline}: measured i_q={measured} after 15s"
            );

            // A later unsteady request is rejected without changing the already-running
            // operating point.
            let actual_before = target.iq_actual;
            let target_before = target.read_f32_opt(target.offsets.foc0_target_iq, 0.0);
            let bad_baseline = if ki == 0.0 {
                1.0
            } else if (0.85 * 15.0 / ki as f64).abs() > 2.0 {
                15.0
            } else {
                // High ki can hold 15 A, so use a baseline beyond the physical +-15 A range.
                16.0
            };
            assert!(target.validate_step_baseline(bad_baseline).is_err());
            assert!(trigger_mock_baseline(&mut target, bad_baseline).is_err());
            assert_eq!(target.iq_actual, actual_before);
            assert_eq!(
                target.read_f32_opt(target.offsets.foc0_target_iq, 0.0),
                target_before
            );
        }
    }
}
