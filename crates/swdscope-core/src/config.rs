use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::memory::MemoryRegion;

/// Oscilloscope trigger mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerMode {
    #[default]
    Auto,
    Normal,
    Single,
}

/// Oscilloscope trigger condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerCondition {
    #[default]
    Rising,
    Falling,
    Either,
    WindowEnter,
    WindowExit,
}

/// Configuration for the software digital trigger engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TriggerConfig {
    pub enabled: bool,
    pub mode: TriggerMode,
    pub condition: TriggerCondition,
    /// Canonical path of the trigger source variable.
    pub source_path: Option<String>,
    /// Primary trigger threshold level.
    pub level: f64,
    /// Secondary level or half-band for window triggers.
    #[serde(default = "default_window_band")]
    pub window_band: f64,
    /// Hysteresis band to reject noise jitter around threshold.
    #[serde(default = "default_hysteresis")]
    pub hysteresis: f64,
    /// Fraction of capture window before trigger (`0.05 ..= 0.90`, default `0.20`).
    #[serde(default = "default_pre_trigger_ratio")]
    pub pre_trigger_ratio: f64,
    /// Total capture window length in seconds.
    #[serde(default = "default_window_seconds")]
    pub window_seconds: f64,
    /// Auto-roll timeout in milliseconds when no trigger occurs.
    #[serde(default = "default_auto_timeout_ms")]
    pub auto_timeout_ms: u64,
}

fn default_window_band() -> f64 {
    0.5
}
fn default_hysteresis() -> f64 {
    0.05
}
fn default_pre_trigger_ratio() -> f64 {
    0.20
}
fn default_window_seconds() -> f64 {
    0.25
}
fn default_auto_timeout_ms() -> u64 {
    150
}

impl Default for TriggerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: TriggerMode::Auto,
            condition: TriggerCondition::Rising,
            source_path: None,
            level: 4.5,
            window_band: default_window_band(),
            hysteresis: default_hysteresis(),
            pre_trigger_ratio: default_pre_trigger_ratio(),
            window_seconds: default_window_seconds(),
            auto_timeout_ms: default_auto_timeout_ms(),
        }
    }
}

/// Transport source selection stored in `swdscope.yaml`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TransportKindConfig {
    #[default]
    MockFocMotor,
    ProbeRs {
        #[serde(default)]
        probe_selector: Option<String>,
        #[serde(default = "default_chip")]
        chip: String,
        #[serde(default = "default_swd_speed_khz")]
        speed_khz: u32,
        #[serde(default)]
        enable_rtt: bool,
    },
    Serial {
        port: String,
        #[serde(default = "default_baudrate")]
        baudrate: u32,
        #[serde(default)]
        protocol_yaml: Option<PathBuf>,
    },
}

fn default_chip() -> String {
    "STM32G474RETx".to_string()
}
fn default_swd_speed_khz() -> u32 {
    4000
}
fn default_baudrate() -> u32 {
    2_000_000
}

/// Per-channel display & live-tuning metadata persisted in `swdscope.yaml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelConfig {
    pub canonical_path: String,
    #[serde(default)]
    pub alias: Option<String>,
    #[serde(default = "default_true")]
    pub visible: bool,
    #[serde(default = "default_color")]
    pub color: [u8; 3],
    #[serde(default)]
    pub unit: Option<String>,
    #[serde(default)]
    pub tune_min: Option<f64>,
    #[serde(default)]
    pub tune_max: Option<f64>,
    #[serde(default)]
    pub tune_step: Option<f64>,
}

fn default_true() -> bool {
    true
}
fn default_color() -> [u8; 3] {
    [56, 189, 248]
}

/// Root engineering project configuration (`swdscope.yaml`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectConfig {
    #[serde(default = "default_project_name")]
    pub name: String,
    #[serde(default)]
    pub transport: TransportKindConfig,
    #[serde(default)]
    pub elf_path: Option<PathBuf>,
    #[serde(default = "default_true")]
    pub elf_auto_reload: bool,
    #[serde(default = "default_poll_rate_hz")]
    pub poll_rate_hz: u32,
    #[serde(default = "default_max_coalesce_gap")]
    pub max_coalesce_gap_bytes: u64,
    #[serde(default = "default_max_coalesce_chunk")]
    pub max_coalesce_chunk_bytes: usize,
    #[serde(default)]
    pub channels: Vec<ChannelConfig>,
    #[serde(default)]
    pub trigger: TriggerConfig,
    #[serde(default)]
    pub memory_regions: Vec<MemoryRegion>,
    /// Optional serialized UI tile layout (JSON/YAML string).
    #[serde(default)]
    pub ui_layout: Option<String>,
}

fn default_project_name() -> String {
    "SwdScope Project".to_string()
}
fn default_poll_rate_hz() -> u32 {
    2000
}
fn default_max_coalesce_gap() -> u64 {
    64
}
fn default_max_coalesce_chunk() -> usize {
    1024
}

impl Default for ProjectConfig {
    fn default() -> Self {
        Self {
            name: default_project_name(),
            transport: TransportKindConfig::default(),
            elf_path: None,
            elf_auto_reload: true,
            poll_rate_hz: default_poll_rate_hz(),
            max_coalesce_gap_bytes: default_max_coalesce_gap(),
            max_coalesce_chunk_bytes: default_max_coalesce_chunk(),
            channels: Vec::new(),
            trigger: TriggerConfig::default(),
            memory_regions: Vec::new(),
            ui_layout: None,
        }
    }
}

impl ProjectConfig {
    /// Validates user-supplied project configuration before it is allowed to reach worker
    /// allocations, polling loops, or target write paths.
    pub fn validate(&self) -> Result<()> {
        let bad = |msg: String| Err(crate::SwdScopeError::Protocol(msg));
        if self.name.len() > 256 {
            return bad("project name must be at most 256 bytes".into());
        }
        if !(50..=20_000).contains(&self.poll_rate_hz) {
            return bad(format!(
                "poll_rate_hz {} is outside 50..=20000",
                self.poll_rate_hz
            ));
        }
        if self.max_coalesce_gap_bytes > 4096 {
            return bad("max_coalesce_gap_bytes must be <= 4096".into());
        }
        if !(8..=65_536).contains(&self.max_coalesce_chunk_bytes) {
            return bad("max_coalesce_chunk_bytes must be within 8..=65536".into());
        }
        if self.channels.len() > 128 {
            return bad("project declares more than 128 channels".into());
        }
        for ch in &self.channels {
            if ch.canonical_path.trim().is_empty() || ch.canonical_path.len() > 512 {
                return bad("each channel needs a non-empty canonical_path (<= 512 bytes)".into());
            }
            if let (Some(min), Some(max)) = (ch.tune_min, ch.tune_max) {
                if !min.is_finite() || !max.is_finite() || min > max {
                    return bad(format!(
                        "channel '{}' has invalid tune range {min}..={max}",
                        ch.canonical_path
                    ));
                }
            } else if ch.tune_min.is_some_and(|v| !v.is_finite())
                || ch.tune_max.is_some_and(|v| !v.is_finite())
            {
                return bad(format!(
                    "channel '{}' has a non-finite tune bound",
                    ch.canonical_path
                ));
            }
            if ch.tune_step.is_some_and(|v| !v.is_finite() || v <= 0.0) {
                return bad(format!(
                    "channel '{}' tune_step must be finite and > 0",
                    ch.canonical_path
                ));
            }
        }
        let t = &self.trigger;
        if !t.level.is_finite()
            || !t.hysteresis.is_finite()
            || !t.window_band.is_finite()
            || t.hysteresis < 0.0
            || t.window_band < 0.0
        {
            return bad(
                "trigger level/hysteresis/window_band must be finite and non-negative".into(),
            );
        }
        if !t.pre_trigger_ratio.is_finite() || !(0.05..=0.90).contains(&t.pre_trigger_ratio) {
            return bad("trigger pre_trigger_ratio must be within 0.05..=0.90".into());
        }
        if !t.window_seconds.is_finite() || !(0.001..=60.0).contains(&t.window_seconds) {
            return bad("trigger window_seconds must be within 0.001..=60".into());
        }
        if !(1..=60_000).contains(&t.auto_timeout_ms) {
            return bad("trigger auto_timeout_ms must be within 1..=60000".into());
        }
        if self.memory_regions.len() > 256 {
            return bad("too many memory_regions entries (max 256)".into());
        }
        for r in &self.memory_regions {
            if r.start >= r.end {
                return bad(format!(
                    "memory region '{}' must satisfy start < end",
                    r.name
                ));
            }
        }
        match &self.transport {
            TransportKindConfig::MockFocMotor => {}
            TransportKindConfig::ProbeRs {
                chip, speed_khz, ..
            } => {
                if chip.trim().is_empty() || chip.len() > 64 {
                    return bad("probe-rs transport requires a chip name (<= 64 bytes)".into());
                }
                if !(100..=24_000).contains(speed_khz) {
                    return bad("SWD speed_khz must be within 100..=24000".into());
                }
            }
            TransportKindConfig::Serial { port, baudrate, .. } => {
                if port.trim().is_empty() {
                    return bad("serial transport requires a non-empty port".into());
                }
                if !(300..=4_000_000).contains(baudrate) {
                    return bad("serial baudrate must be within 300..=4000000".into());
                }
            }
        }
        if self
            .ui_layout
            .as_ref()
            .is_some_and(|s| s.len() > 1024 * 1024)
        {
            return bad("ui_layout is too large (max 1 MiB)".into());
        }
        Ok(())
    }

    pub fn load_from_path(path: &Path) -> Result<Self> {
        const MAX_CONFIG_BYTES: u64 = 8 * 1024 * 1024;
        let meta = std::fs::metadata(path)?;
        if meta.len() > MAX_CONFIG_BYTES {
            return Err(crate::SwdScopeError::Protocol(format!(
                "project config is too large ({} bytes, max {MAX_CONFIG_BYTES})",
                meta.len()
            )));
        }
        let text = std::fs::read_to_string(path)?;
        let cfg: Self = serde_yaml::from_str(&text)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let text = serde_yaml::to_string(self)?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_name = path.file_name().ok_or_else(|| {
            crate::SwdScopeError::InvalidValue(format!(
                "invalid config path (missing file name): {}",
                path.display()
            ))
        })?;
        let mut tmp_name = std::ffi::OsString::from(".");
        tmp_name.push(file_name);
        tmp_name.push(format!(".{}.tmp", std::process::id()));
        let tmp_path = parent.join(tmp_name);
        let write_result = (|| -> std::io::Result<()> {
            use std::io::Write;
            let mut file = std::fs::File::create(&tmp_path)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(e) = write_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e.into());
        }
        if let Err(e) = std::fs::rename(&tmp_path, path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_config_yaml_roundtrip() {
        let mut cfg = ProjectConfig {
            name: "FOC Motor Bench".into(),
            ..Default::default()
        };
        cfg.channels.push(ChannelConfig {
            canonical_path: "g_motor_ctrl.foc[0].i_q".into(),
            alias: Some("Iq".into()),
            visible: true,
            color: [0, 220, 130],
            unit: Some("A".into()),
            tune_min: None,
            tune_max: None,
            tune_step: None,
        });
        let yaml = serde_yaml::to_string(&cfg).unwrap();
        let parsed: ProjectConfig = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(parsed, cfg);
    }

    #[test]
    fn validate_rejects_unsafe_or_unbounded_project_settings() {
        assert!(ProjectConfig::default().validate().is_ok());
        let cfg = ProjectConfig {
            poll_rate_hz: 0,
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
        let cfg = ProjectConfig {
            max_coalesce_chunk_bytes: usize::MAX,
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
        let mut cfg = ProjectConfig::default();
        cfg.channels.push(ChannelConfig {
            canonical_path: "x".into(),
            alias: None,
            visible: true,
            color: [0, 0, 0],
            unit: None,
            tune_min: Some(2.0),
            tune_max: Some(1.0),
            tune_step: None,
        });
        assert!(cfg.validate().is_err());
        let mut cfg = ProjectConfig::default();
        cfg.trigger.window_seconds = 0.0;
        assert!(cfg.validate().is_err());
        let mut cfg = ProjectConfig::default();
        cfg.trigger.enabled = true;
        cfg.trigger.level = f64::NAN;
        assert!(cfg.validate().is_err());
        let mut cfg = ProjectConfig::default();
        cfg.memory_regions.push(MemoryRegion {
            name: "bad".into(),
            start: 10,
            end: 10,
            kind: crate::memory::MemoryRegionKind::Flash,
            writable: false,
        });
        assert!(cfg.validate().is_err());
        let cfg = ProjectConfig {
            transport: TransportKindConfig::Serial {
                port: String::new(),
                baudrate: 115_200,
                protocol_yaml: None,
            },
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn save_replaces_existing_file_and_leaves_no_temp_file() {
        let dir = std::env::temp_dir().join(format!(
            "swdscope_config_save_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("project.yaml");
        std::fs::write(&path, "old: true\n").unwrap();
        let cfg = ProjectConfig {
            name: "Atomic Save".into(),
            ..Default::default()
        };
        cfg.save_to_path(&path).unwrap();
        let loaded = ProjectConfig::load_from_path(&path).unwrap();
        assert_eq!(loaded.name, "Atomic Save");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temporary save files left: {leftovers:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
