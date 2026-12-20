pub mod fft;
pub mod lttb;
pub mod ring_buffer;
pub mod stats;
pub mod trigger;

pub use fft::{
    FFT_MAX_ABSOLUTE_JITTER_S, FFT_MAX_PAUSE_EXCESS_FRACTION, FFT_MAX_SPACING_RATIO,
    FFT_PAUSE_SPACING_MULTIPLIER, FFT_UNIFORM_SPACING_WARN_RATIO, FftSamplingQuality, FftSpectrum,
    WindowFunction, check_fft_sampling, compute_fft_spectrum,
};
pub use lttb::{lttb_downsample_buffer, lttb_downsample_slices};
pub use ring_buffer::{
    ChannelBuffer, DEFAULT_CHANNEL_CAPACITY, DYNAMIC_CHANNEL_CAPACITY, MAX_CHANNEL_CAPACITY,
    TimeSeriesStore, csv_escape_field, csv_unescape_field, normalize_csv_header_name,
};
pub use stats::{WaveformStats, compute_waveform_stats, compute_waveform_stats_with_step};
pub use trigger::{TriggerEngine, TriggerSnapshot, TriggerState};
