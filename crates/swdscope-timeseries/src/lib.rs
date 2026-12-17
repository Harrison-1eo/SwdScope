pub mod fft;
pub mod lttb;
pub mod ring_buffer;
pub mod stats;
pub mod trigger;

pub use fft::{FftSpectrum, WindowFunction, compute_fft_spectrum};
pub use lttb::{lttb_downsample_buffer, lttb_downsample_slices};
pub use ring_buffer::{
    ChannelBuffer, DEFAULT_CHANNEL_CAPACITY, DYNAMIC_CHANNEL_CAPACITY, MAX_CHANNEL_CAPACITY,
    TimeSeriesStore,
};
pub use stats::{WaveformStats, compute_waveform_stats, compute_waveform_stats_with_step};
pub use trigger::{TriggerEngine, TriggerSnapshot, TriggerState};
