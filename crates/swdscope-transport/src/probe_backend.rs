use probe_rs::probe::DebugProbeSelector;
use probe_rs::probe::list::Lister;
use probe_rs::{CoreInterface, MemoryInterface, Permissions, Session};
use serde::{Deserialize, Serialize};
use swdscope_core::{
    ControlCmd, Endianness, Result, SwdScopeError, TerminalLine, TraceEvent, WriteCommand,
    is_peripheral_address,
};

use crate::coalescer::PlannedReadChunk;

const MAX_RTT_LINE_BUF_BYTES: usize = 64 * 1024;
const RTT_CH0_POLL_INTERVAL_S: f64 = 0.005;

/// Summary of an attached physical debug probe (ST-Link, J-Link, CMSIS-DAP, ESP USB-JTAG).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeInfoSummary {
    pub identifier: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub serial_number: Option<String>,
    pub selector: String,
}

/// Formats a canonical `probe-rs` selector string (`VID:PID` or `VID:PID:SERIAL`).
pub fn format_probe_selector(vid: u16, pid: u16, serial: Option<&str>) -> String {
    match serial {
        Some(sn) if !sn.is_empty() => format!("{vid:04x}:{pid:04x}:{sn}"),
        _ => format!("{vid:04x}:{pid:04x}"),
    }
}

/// Checks whether a probe matches a user selector (`VID:PID`, `VID:PID:SERIAL`, exact serial, or identifier substring).
pub fn probe_matches_selector(
    vid: u16,
    pid: u16,
    serial: Option<&str>,
    identifier: &str,
    selector_str: &str,
) -> bool {
    let sel = selector_str.trim();
    if sel.is_empty() {
        return true;
    }
    let canonical = format_probe_selector(vid, pid, serial);
    if canonical.eq_ignore_ascii_case(sel) {
        return true;
    }
    if let Ok(parsed) = sel.parse::<DebugProbeSelector>() {
        let vid_pid_ok = parsed.vendor_id == vid && parsed.product_id == pid;
        let serial_ok = match (&parsed.serial_number, serial) {
            (Some(want), Some(actual)) => want == actual,
            (Some(_), None) => false,
            (None, _) => true,
        };
        if vid_pid_ok && serial_ok {
            return true;
        }
    }
    let vid_pid = format!("{vid:04x}:{pid:04x}");
    vid_pid.eq_ignore_ascii_case(sel)
        || identifier.contains(sel)
        || serial.is_some_and(|s| s.contains(sel))
}

/// Enumerates connected hardware debug probes via `probe-rs`.
pub fn list_available_probes() -> Vec<ProbeInfoSummary> {
    let lister = Lister::new();
    lister
        .list_all()
        .into_iter()
        .map(|p| {
            let selector =
                format_probe_selector(p.vendor_id, p.product_id, p.serial_number.as_deref());
            ProbeInfoSummary {
                identifier: p.identifier,
                vendor_id: p.vendor_id,
                product_id: p.product_id,
                serial_number: p.serial_number,
                selector,
            }
        })
        .collect()
}

/// Unified hardware/mock memory transport trait executed inside the dedicated I/O worker thread.
pub trait TargetTransport: Send {
    fn probe_name(&self) -> String;
    fn target_name(&self) -> String;
    fn swd_speed_khz(&self) -> u32;
    fn tick(&mut self, _dt_s: f64) {}
    fn read_memory_chunk(&mut self, chunk: &PlannedReadChunk, buf: &mut [u8]) -> Result<()>;
    fn write_variable(&mut self, cmd: &WriteCommand) -> Result<()>;
    fn poll_auxiliary(
        &mut self,
        _now_s: f64,
        _logs: &mut Vec<TerminalLine>,
        _traces: &mut Vec<TraceEvent>,
        _sdk_bytes: &mut Vec<u8>,
    ) {
    }
    fn handle_special_cmd(&mut self, _cmd: &ControlCmd) {}
}

/// Real `probe-rs` non-halting SWD/JTAG + optional RTT backend.
pub struct ProbeRsBackend {
    session: Session,
    probe_name: String,
    target_name: String,
    swd_speed_khz: u32,
    rtt: Option<probe_rs::rtt::Rtt>,
    rtt_init_notice: Option<String>,
    rtt_line_buf: Vec<u8>,
    rtt_buf: [u8; 2048],
    last_rtt_ch0_poll_s: f64,
    read_words_scratch: Vec<u32>,
    /// CPU/bus byte order of the attached target. Raw memory byte reconstruction for
    /// 16/32-bit probe-rs word reads/writes must use this, not a variable's declared type
    /// endianness (which may intentionally differ or be mixed in a coalesced chunk).
    target_endian: Endianness,
}

impl ProbeRsBackend {
    /// Connects to a real debug probe in **non-halting** mode (does NOT stop the running MCU CPU).
    pub fn connect(
        probe_selector: Option<&str>,
        chip: &str,
        speed_khz: u32,
        enable_rtt: bool,
    ) -> Result<Self> {
        Self::connect_with_rtt_addr(probe_selector, chip, speed_khz, enable_rtt, None)
    }

    /// Connects with an optional exact `_SEGGER_RTT` control block address (parsed from ELF)
    /// to avoid slow full-RAM RTT scanning.
    pub fn connect_with_rtt_addr(
        probe_selector: Option<&str>,
        chip: &str,
        speed_khz: u32,
        enable_rtt: bool,
        rtt_cb_addr: Option<u64>,
    ) -> Result<Self> {
        let lister = Lister::new();
        let probes = lister.list_all();
        if probes.is_empty() {
            return Err(SwdScopeError::Transport(
                "No SWD/JTAG debug probe detected. Connect ST-Link / J-Link / CMSIS-DAP or switch to Mock FOC Motor mode.".into(),
            ));
        }

        let selected = if let Some(sel) = probe_selector {
            let sel_trimmed = sel.trim();
            probes
                .into_iter()
                .find(|p| {
                    probe_matches_selector(
                        p.vendor_id,
                        p.product_id,
                        p.serial_number.as_deref(),
                        &p.identifier,
                        sel_trimmed,
                    )
                })
                .ok_or_else(|| {
                    SwdScopeError::Transport(format!("No probe matched selector '{sel_trimmed}'"))
                })?
        } else {
            probes.into_iter().next().unwrap()
        };

        let probe_name = selected.identifier.clone();
        let mut probe = selected.open().map_err(|e| {
            let extra = if cfg!(target_os = "linux") {
                " (Linux hint: install 69-probe-rs.rules udev permissions — see README)"
            } else {
                ""
            };
            SwdScopeError::Transport(format!("Failed to open probe: {e}{extra}"))
        })?;

        let actual_speed = probe.set_speed(speed_khz).unwrap_or(speed_khz);
        let mut session = probe
            .attach(chip, Permissions::default())
            .map_err(|e| SwdScopeError::Transport(format!("Failed to attach to '{chip}': {e}")))?;
        let target_endian = match session.core(0) {
            Ok(mut core) => match core.endianness() {
                Ok(probe_rs::Endian::Big) => Endianness::Big,
                _ => Endianness::Little,
            },
            Err(_) => Endianness::Little,
        };

        let (rtt, rtt_init_notice) = if enable_rtt {
            match session.core(0) {
                Ok(mut core) => {
                    let attach_res = if let Some(addr) = rtt_cb_addr {
                        probe_rs::rtt::Rtt::attach_region(
                            &mut core,
                            &probe_rs::rtt::ScanRegion::Exact(addr),
                        )
                    } else {
                        probe_rs::rtt::Rtt::attach(&mut core)
                    };
                    match attach_res {
                        Ok(r) => (
                            Some(r),
                            Some("RTT attached successfully (Up-Ch0 logs / Up-Ch1 capture)".into()),
                        ),
                        Err(e) => (
                            None,
                            Some(format!("RTT attach skipped (no control block found): {e}")),
                        ),
                    }
                }
                Err(e) => (None, Some(format!("RTT attach failed: {e}"))),
            }
        } else {
            (None, None)
        };

        Ok(Self {
            session,
            probe_name,
            target_name: chip.to_string(),
            swd_speed_khz: actual_speed,
            rtt,
            rtt_init_notice,
            rtt_line_buf: Vec::new(),
            rtt_buf: [0u8; 2048],
            last_rtt_ch0_poll_s: -1.0,
            read_words_scratch: Vec::with_capacity(256),
            target_endian,
        })
    }
}

impl TargetTransport for ProbeRsBackend {
    fn probe_name(&self) -> String {
        self.probe_name.clone()
    }

    fn target_name(&self) -> String {
        self.target_name.clone()
    }

    fn swd_speed_khz(&self) -> u32 {
        self.swd_speed_khz
    }

    fn read_memory_chunk(&mut self, chunk: &PlannedReadChunk, buf: &mut [u8]) -> Result<()> {
        let target_endian = self.target_endian;
        let mut core = self
            .session
            .core(0)
            .map_err(|e| SwdScopeError::Transport(format!("core(0) error: {e}")))?;

        // Fast path: 4-byte aligned coalesced SRAM chunk uses 32-bit MEM-AP auto-increment bursts
        // with zero per-tick heap allocation!
        if chunk.aligned_32 && chunk.base_addr.is_multiple_of(4) && chunk.byte_len.is_multiple_of(4)
        {
            let word_count = chunk.byte_len / 4;
            if self.read_words_scratch.len() < word_count {
                self.read_words_scratch.resize(word_count, 0);
            }
            let words = &mut self.read_words_scratch[..word_count];
            core.read_32(chunk.base_addr, words)
                .map_err(|e| SwdScopeError::Transport(format!("SWD read_32 failed: {e}")))?;
            for (i, w) in words.iter().enumerate() {
                let bytes = match target_endian {
                    Endianness::Little => w.to_le_bytes(),
                    Endianness::Big => w.to_be_bytes(),
                };
                buf[i * 4..(i + 1) * 4].copy_from_slice(&bytes);
            }
            return Ok(());
        }

        // Exact-width path for non-coalesced peripheral registers or unaligned reads.
        match chunk.byte_len {
            1 => {
                let v = core.read_word_8(chunk.base_addr).map_err(|e| {
                    SwdScopeError::Transport(format!("SWD read_word_8 failed: {e}"))
                })?;
                buf[0] = v;
            }
            2 if chunk.base_addr.is_multiple_of(2) => {
                let v = core.read_word_16(chunk.base_addr).map_err(|e| {
                    SwdScopeError::Transport(format!("SWD read_word_16 failed: {e}"))
                })?;
                let bytes = match target_endian {
                    Endianness::Little => v.to_le_bytes(),
                    Endianness::Big => v.to_be_bytes(),
                };
                buf[0..2].copy_from_slice(&bytes);
            }
            4 if chunk.base_addr.is_multiple_of(4) => {
                let v = core.read_word_32(chunk.base_addr).map_err(|e| {
                    SwdScopeError::Transport(format!("SWD read_word_32 failed: {e}"))
                })?;
                let bytes = match target_endian {
                    Endianness::Little => v.to_le_bytes(),
                    Endianness::Big => v.to_be_bytes(),
                };
                buf[0..4].copy_from_slice(&bytes);
            }
            n => {
                core.read_8(chunk.base_addr, &mut buf[..n])
                    .map_err(|e| SwdScopeError::Transport(format!("SWD read_8 failed: {e}")))?;
            }
        }
        Ok(())
    }

    fn write_variable(&mut self, cmd: &WriteCommand) -> Result<()> {
        if cmd.var.read_only {
            return Err(SwdScopeError::ReadOnlyVariable(
                cmd.var.canonical_path.clone(),
            ));
        }
        let target_endian = self.target_endian;
        let mut core = self
            .session
            .core(0)
            .map_err(|e| SwdScopeError::Transport(format!("core(0) error: {e}")))?;

        let raw_val = cmd
            .var
            .value_type
            .try_from_f64(cmd.var.unapply_scaling(cmd.value.as_f64()))?;

        let bytes = if cmd.var.value_type.is_bitfield() {
            if is_peripheral_address(cmd.var.address, &[]) {
                return Err(SwdScopeError::Transport(
                    "refusing non-atomic bitfield RMW against a peripheral/PPB register".into(),
                ));
            }
            // Read-Modify-Write using aligned word reads where possible (safe on 32-bit registers too!)
            let sz = cmd.var.value_type.byte_size();
            let mut existing = vec![0u8; sz];
            match sz {
                1 => {
                    existing[0] = core.read_word_8(cmd.var.address).map_err(|e| {
                        SwdScopeError::Transport(format!("SWD RMW read_word_8 failed: {e}"))
                    })?;
                }
                2 if cmd.var.address.is_multiple_of(2) => {
                    let v = core.read_word_16(cmd.var.address).map_err(|e| {
                        SwdScopeError::Transport(format!("SWD RMW read_word_16 failed: {e}"))
                    })?;
                    let bytes = match target_endian {
                        Endianness::Little => v.to_le_bytes(),
                        Endianness::Big => v.to_be_bytes(),
                    };
                    existing.copy_from_slice(&bytes);
                }
                4 if cmd.var.address.is_multiple_of(4) => {
                    let v = core.read_word_32(cmd.var.address).map_err(|e| {
                        SwdScopeError::Transport(format!("SWD RMW read_word_32 failed: {e}"))
                    })?;
                    let bytes = match target_endian {
                        Endianness::Little => v.to_le_bytes(),
                        Endianness::Big => v.to_be_bytes(),
                    };
                    existing.copy_from_slice(&bytes);
                }
                _ => {
                    core.read_8(cmd.var.address, &mut existing).map_err(|e| {
                        SwdScopeError::Transport(format!("SWD RMW read_8 failed: {e}"))
                    })?;
                }
            }
            cmd.var
                .value_type
                .apply_bitfield_rmw(&existing, raw_val, cmd.var.endian)?
        } else {
            cmd.var
                .value_type
                .encode_to_bytes(raw_val, cmd.var.endian)?
        };

        // Use exact aligned bus width when possible so 32-bit PID parameter writes are bus-atomic!
        match bytes.len() {
            1 => core
                .write_word_8(cmd.var.address, bytes[0])
                .map_err(|e| SwdScopeError::Transport(format!("SWD write_word_8 failed: {e}")))?,
            2 if cmd.var.address.is_multiple_of(2) => {
                let v = match target_endian {
                    Endianness::Little => u16::from_le_bytes([bytes[0], bytes[1]]),
                    Endianness::Big => u16::from_be_bytes([bytes[0], bytes[1]]),
                };
                core.write_word_16(cmd.var.address, v).map_err(|e| {
                    SwdScopeError::Transport(format!("SWD write_word_16 failed: {e}"))
                })?;
            }
            4 if cmd.var.address.is_multiple_of(4) => {
                let v = match target_endian {
                    Endianness::Little => {
                        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
                    }
                    Endianness::Big => u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
                };
                core.write_word_32(cmd.var.address, v).map_err(|e| {
                    SwdScopeError::Transport(format!("SWD write_word_32 failed: {e}"))
                })?;
            }
            _ => core
                .write_8(cmd.var.address, &bytes)
                .map_err(|e| SwdScopeError::Transport(format!("SWD write_8 failed: {e}")))?,
        }
        Ok(())
    }

    fn poll_auxiliary(
        &mut self,
        now_s: f64,
        logs: &mut Vec<TerminalLine>,
        _traces: &mut Vec<TraceEvent>,
        sdk_bytes: &mut Vec<u8>,
    ) {
        if let Some(notice) = self.rtt_init_notice.take() {
            logs.push(TerminalLine {
                timestamp_s: now_s,
                source: "RTT".into(),
                text: notice,
            });
        }
        let Some(rtt) = self.rtt.as_mut() else {
            return;
        };
        let Ok(mut core) = self.session.core(0) else {
            return;
        };

        // Throttle RTT Up-Channel 0 text log polling (~200 Hz) so it never bottlenecks kHz SWD sampling.
        if now_s - self.last_rtt_ch0_poll_s >= RTT_CH0_POLL_INTERVAL_S {
            self.last_rtt_ch0_poll_s = now_s;
            if let Some(ch0) = rtt.up_channel(0)
                && let Ok(count) = ch0.read(&mut core, &mut self.rtt_buf)
                && count > 0
            {
                self.rtt_line_buf.extend_from_slice(&self.rtt_buf[..count]);
                while let Some(pos) = self.rtt_line_buf.iter().position(|&b| b == b'\n') {
                    let mut line_bytes: Vec<u8> = self.rtt_line_buf.drain(..=pos).collect();
                    if line_bytes.last() == Some(&b'\n') {
                        line_bytes.pop();
                    }
                    if line_bytes.last() == Some(&b'\r') {
                        line_bytes.pop();
                    }
                    let line = String::from_utf8_lossy(&line_bytes).into_owned();
                    if !line.trim().is_empty() {
                        logs.push(TerminalLine {
                            timestamp_s: now_s,
                            source: "RTT Ch0".into(),
                            text: line,
                        });
                    }
                }
                // Guard against unbounded growth if binary noise without `\n` arrives on RTT Ch0
                if self.rtt_line_buf.len() > MAX_RTT_LINE_BUF_BYTES {
                    self.rtt_line_buf.clear();
                    logs.push(TerminalLine {
                        timestamp_s: now_s,
                        source: "RTT Ch0".into(),
                        text: "[WARN] Discarded >64KB non-newline data on RTT Ch0".into(),
                    });
                }
            }
        }

        // RTT Up-Channel 1: Tier 3 high-speed binary stream from `swdscope_target.h`
        if let Some(ch1) = rtt.up_channel(1)
            && let Ok(count) = ch1.read(&mut core, &mut self.rtt_buf)
            && count > 0
        {
            sdk_bytes.extend_from_slice(&self.rtt_buf[..count]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_selector_matches_vid_pid_serial_and_substrings() {
        let sel = format_probe_selector(0x0483, 0x374e, Some("002A001B3231510935323834"));
        assert_eq!(sel, "0483:374e:002A001B3231510935323834");
        assert!(probe_matches_selector(
            0x0483,
            0x374e,
            Some("002A001B3231510935323834"),
            "STLink V3",
            &sel
        ));
        assert!(probe_matches_selector(
            0x0483,
            0x374e,
            Some("002A001B3231510935323834"),
            "STLink V3",
            "0483:374e"
        ));
        assert!(!probe_matches_selector(
            0x0483,
            0x374e,
            Some("DIFFERENT_SN"),
            "STLink V3",
            &sel
        ));
    }
}
