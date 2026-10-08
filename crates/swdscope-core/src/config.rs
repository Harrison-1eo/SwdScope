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
    pub fn load_from_path(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)?;
        let cfg: Self = serde_yaml::from_str(&text)?;
        Ok(cfg)
    }

    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        let text = serde_yaml::to_string(self)?;
        std::fs::write(path, text)?;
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
}
