//! Player state and command types.

use super::{OutputSampleFormat, PrecisionStatus};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

/// Render-side state, independent of the user's play/pause intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum BufferingState {
    /// Paused or stopped; queued samples are retained.
    Idle,
    /// Startup, seek/track flush, or recovery from starvation.
    Buffering,
    /// Consuming queued audio.
    Rendering,
    /// The producer reached EOF and all queued audio was rendered.
    Drained,
}

/// Lock-free shared state for the audio callback.
///
/// This struct uses atomics to avoid priority inversion in the real-time audio thread.
/// The cpal callback runs on a high-priority system thread and must never block on locks.
#[derive(Debug)]
pub struct AudioSharedState {
    /// Volume as f32 bits (use `f32::to_bits()` / `f32::from_bits()`)
    volume_bits: AtomicU32,
    /// Whether playback is active
    is_playing: AtomicBool,
    /// Whether the buffer is being flushed (drain old samples, output silence)
    is_flushing: AtomicBool,
    /// Current position in nanoseconds
    position_nanos: AtomicU64,
    /// Buffer underrun count
    underruns: AtomicU32,
    /// Callback invocation count (for latency calculation)
    callback_count: AtomicU64,
    /// Total samples processed
    samples_processed: AtomicU64,
    /// Peak callback duration in microseconds
    peak_callback_us: AtomicU32,
    /// Ring buffer fill level (0-100)
    buffer_fill_percent: AtomicU32,
    flush_requested: AtomicU64,
    flush_acknowledged: AtomicU64,
    producer_finished: AtomicBool,
    buffering_state: AtomicU32,
    missing_samples: AtomicU64,
    low_water_callbacks: AtomicU64,
    deadline_misses: AtomicU64,
    device_lost: AtomicBool,
    cancelled: AtomicBool,
    unity_required: AtomicBool,
}

impl Default for AudioSharedState {
    fn default() -> Self {
        Self {
            volume_bits: AtomicU32::new(1.0_f32.to_bits()),
            is_playing: AtomicBool::new(false),
            is_flushing: AtomicBool::new(false),
            position_nanos: AtomicU64::new(0),
            underruns: AtomicU32::new(0),
            callback_count: AtomicU64::new(0),
            samples_processed: AtomicU64::new(0),
            peak_callback_us: AtomicU32::new(0),
            buffer_fill_percent: AtomicU32::new(0),
            flush_requested: AtomicU64::new(0),
            flush_acknowledged: AtomicU64::new(0),
            producer_finished: AtomicBool::new(false),
            buffering_state: AtomicU32::new(BufferingState::Idle as u32),
            missing_samples: AtomicU64::new(0),
            low_water_callbacks: AtomicU64::new(0),
            deadline_misses: AtomicU64::new(0),
            device_lost: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            unity_required: AtomicBool::new(false),
        }
    }
}

impl AudioSharedState {
    /// Create a new audio shared state wrapped in Arc.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Get the current volume (0.0 - 1.0).
    #[inline]
    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Relaxed))
    }

    /// Set the volume (0.0 - 1.0).
    #[inline]
    pub fn set_volume(&self, volume: f32) {
        if self.requires_unity_volume() && volume != 1.0 {
            return;
        }
        let volume = if volume.is_finite() { volume } else { 0.0 };
        self.volume_bits
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    /// Whether this output session refuses software gain changes.
    pub fn requires_unity_volume(&self) -> bool {
        self.unity_required.load(Ordering::Acquire)
    }

    pub(crate) fn require_unity_volume(&self) {
        self.volume_bits.store(1.0_f32.to_bits(), Ordering::Relaxed);
        self.unity_required.store(true, Ordering::Release);
    }

    /// Check if playback is active.
    #[inline]
    pub fn is_playing(&self) -> bool {
        self.is_playing.load(Ordering::Relaxed)
    }

    /// Set the playing state.
    #[inline]
    pub fn set_playing(&self, playing: bool) {
        self.is_playing.store(playing, Ordering::Relaxed);
    }

    /// Check if buffer is being flushed.
    #[inline]
    pub fn is_flushing(&self) -> bool {
        self.is_flushing.load(Ordering::Acquire)
    }

    /// Start flushing - audio callback will drain buffer and output silence.
    #[inline]
    pub fn start_flush(&self) {
        self.flush_requested.fetch_add(1, Ordering::AcqRel);
        self.is_flushing.store(true, Ordering::Release);
    }

    /// Stop flushing - audio callback resumes normal operation.
    #[inline]
    pub fn stop_flush(&self) {
        if self.flush_complete() {
            self.is_flushing.store(false, Ordering::Release);
        }
    }

    /// Whether the callback has discarded the requested generation.
    /// Producers must not enqueue new audio until this returns true.
    pub fn flush_complete(&self) -> bool {
        self.flush_acknowledged.load(Ordering::Acquire)
            == self.flush_requested.load(Ordering::Acquire)
    }

    pub(crate) fn flush_generation(&self) -> u64 {
        self.flush_requested.load(Ordering::Acquire)
    }

    pub(crate) fn acknowledge_flush(&self, generation: u64) {
        self.flush_acknowledged.store(generation, Ordering::Release);
    }

    /// Whether all source audio (including the resampler tail) has been queued.
    pub fn producer_finished(&self) -> bool {
        self.producer_finished.load(Ordering::Acquire)
    }

    pub(crate) fn set_producer_finished(&self, finished: bool) {
        self.producer_finished.store(finished, Ordering::Release);
    }

    /// Current render-side buffering state. Sample from a non-audio thread.
    pub fn buffering_state(&self) -> BufferingState {
        match self.buffering_state.load(Ordering::Relaxed) {
            1 => BufferingState::Buffering,
            2 => BufferingState::Rendering,
            3 => BufferingState::Drained,
            _ => BufferingState::Idle,
        }
    }

    pub(crate) fn set_buffering_state(&self, state: BufferingState) {
        self.buffering_state.store(state as u32, Ordering::Release);
    }

    /// Silent output samples caused by starvation, including recovery wait.
    /// Intentional pause/flush silence and EOF padding are excluded.
    pub fn missing_samples(&self) -> u64 {
        self.missing_samples.load(Ordering::Relaxed)
    }

    pub(crate) fn record_missing_samples(&self, samples: usize) {
        self.missing_samples
            .fetch_add(samples as u64, Ordering::Relaxed);
    }

    /// Active callbacks whose queued audio was below the recovery watermark.
    pub fn low_water_callbacks(&self) -> u64 {
        self.low_water_callbacks.load(Ordering::Relaxed)
    }

    pub(crate) fn record_low_water(&self) {
        self.low_water_callbacks.fetch_add(1, Ordering::Relaxed);
    }

    /// Callbacks taking longer than their output duration (not driver/DPC proof).
    pub fn deadline_misses(&self) -> u64 {
        self.deadline_misses.load(Ordering::Relaxed)
    }

    pub(crate) fn record_deadline_miss(&self) {
        self.deadline_misses.fetch_add(1, Ordering::Relaxed);
    }

    /// Stream errors stop playback; no automatic device replacement is attempted.
    pub fn device_lost(&self) -> bool {
        self.device_lost.load(Ordering::Acquire)
    }

    pub(crate) fn mark_device_lost(&self) {
        self.device_lost.store(true, Ordering::Release);
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn advance_position(&self, nanos: u64) {
        self.position_nanos.fetch_add(nanos, Ordering::Relaxed);
    }
    /// Get the current position as Duration.
    #[inline]
    pub fn position(&self) -> Duration {
        Duration::from_nanos(self.position_nanos.load(Ordering::Relaxed))
    }

    /// Set the current position.
    #[inline]
    pub fn set_position(&self, position: Duration) {
        self.position_nanos
            .store(position.as_nanos() as u64, Ordering::Relaxed);
    }

    /// Get the number of starvation episodes (not the number of missing samples).
    #[inline]
    pub fn underruns(&self) -> u32 {
        self.underruns.load(Ordering::Relaxed)
    }

    /// Increment the underrun count (returns new value).
    #[inline]
    pub fn increment_underruns(&self) -> u32 {
        self.underruns.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Record a callback completion with timing.
    #[inline]
    pub fn record_callback(&self, samples: u32, duration_us: u32) {
        self.callback_count.fetch_add(1, Ordering::Relaxed);
        self.samples_processed
            .fetch_add(samples as u64, Ordering::Relaxed);

        self.peak_callback_us
            .fetch_max(duration_us, Ordering::Relaxed);
    }

    /// Set the buffer fill percentage (0-100).
    #[inline]
    pub fn set_buffer_fill(&self, percent: u32) {
        self.buffer_fill_percent
            .store(percent.min(100), Ordering::Relaxed);
    }

    /// Get the buffer fill percentage.
    #[inline]
    pub fn buffer_fill(&self) -> u32 {
        self.buffer_fill_percent.load(Ordering::Relaxed)
    }

    /// Get the callback count.
    #[inline]
    pub fn callback_count(&self) -> u64 {
        self.callback_count.load(Ordering::Relaxed)
    }

    /// Get total samples processed.
    #[inline]
    pub fn samples_processed(&self) -> u64 {
        self.samples_processed.load(Ordering::Relaxed)
    }

    /// Get peak callback duration in microseconds.
    #[inline]
    pub fn peak_callback_us(&self) -> u32 {
        self.peak_callback_us.load(Ordering::Relaxed)
    }

    /// Reset performance counters.
    pub fn reset_stats(&self) {
        self.underruns.store(0, Ordering::Relaxed);
        self.callback_count.store(0, Ordering::Relaxed);
        self.samples_processed.store(0, Ordering::Relaxed);
        self.peak_callback_us.store(0, Ordering::Relaxed);
        self.missing_samples.store(0, Ordering::Relaxed);
        self.low_water_callbacks.store(0, Ordering::Relaxed);
        self.deadline_misses.store(0, Ordering::Relaxed);
    }
}

/// Current playback status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaybackStatus {
    #[default]
    Stopped,
    Loading,
    Playing,
    Paused,
}

/// Audio format quality information.
#[derive(Debug, Clone, Default)]
pub struct AudioQuality {
    /// Source numeric representation (codec and bit depth are separate fields).
    pub source_format: super::SourceSampleFormat,
    /// Actual CPAL callback sample representation, not source codec depth.
    pub output_format: OutputSampleFormat,
    /// Source channel count.
    pub source_channels: u16,
    /// Actual CPAL output channel count.
    pub output_channels: u16,
    /// Whether software sample-rate conversion is active.
    pub resampling: bool,
    /// Whether channel mapping changes source samples.
    pub channel_mapping: bool,
    /// Current software gain changes samples.
    pub volume_processing: bool,
    /// Software-only precision; the OS mixer/driver/device remain unverified.
    pub precision: PrecisionStatus,
    /// Source format (e.g., "FLAC", "MP3 320kbps")
    pub format: String,
    /// Whether the source is lossless
    pub is_lossless: bool,
    /// Source PCM storage bit depth (0 means unknown, never an inferred default).
    pub bit_depth: u16,
    /// Source sample rate
    pub source_sample_rate: u32,
    /// Output sample rate (may differ if resampling)
    pub output_sample_rate: u32,
    /// Whether bit-perfect playback is verified (currently always false).
    pub is_bit_perfect: bool,
    /// Estimated software queue latency in milliseconds (not end-to-end).
    pub latency_ms: f32,
    /// Ring buffer size in samples
    pub buffer_size: usize,
    /// Current buffer fill level (0.0-1.0)
    pub buffer_fill: f32,
}

impl AudioQuality {
    /// Recompute precision from current gain and established source/output facts.
    /// No result verifies OS mixer, driver or hardware behavior.
    pub fn current_precision(&self) -> PrecisionStatus {
        if self.volume_processing || self.resampling || self.channel_mapping {
            PrecisionStatus::Processed
        } else if self.output_format == OutputSampleFormat::I32
            && self.precision == PrecisionStatus::ExactInteger
        {
            PrecisionStatus::ExactInteger
        } else if self.output_format == OutputSampleFormat::Unknown {
            PrecisionStatus::Unknown
        } else if self.bit_depth == 0
            || (self.source_format == super::SourceSampleFormat::Integer && self.bit_depth > 24)
            || (self.source_format == super::SourceSampleFormat::Float && self.bit_depth > 32)
            || (self.output_format == OutputSampleFormat::I16
                && (self.bit_depth > 16
                    || self.source_format != super::SourceSampleFormat::Integer))
        {
            PrecisionStatus::PrecisionLimited
        } else {
            PrecisionStatus::Float32
        }
    }
    /// Get a human-readable quality description.
    pub fn quality_label(&self) -> &'static str {
        if self.is_lossless && self.bit_depth >= 24 && self.source_sample_rate >= 96000 {
            "Hi-Res Lossless"
        } else if self.is_lossless && self.bit_depth >= 24 {
            "Lossless 24-bit"
        } else if self.is_lossless {
            "Lossless"
        } else {
            "Lossy"
        }
    }

    /// Get the quality tier emoji.
    pub fn quality_emoji(&self) -> &'static str {
        if self.is_lossless && self.bit_depth >= 24 {
            "🎵" // Hi-res
        } else if self.is_lossless {
            "💿" // CD quality
        } else {
            "🎧" // Lossy
        }
    }
}

/// Shared player state.
#[derive(Debug, Clone)]
pub struct PlayerState {
    /// Current playback status
    pub status: PlaybackStatus,
    /// Current track path (if any)
    pub current_track: Option<PathBuf>,
    /// Opaque remote identity, mutually exclusive with the local path.
    pub current_source: Option<String>,
    /// Current position in the track
    pub position: Duration,
    /// Total duration of the track
    pub duration: Duration,
    /// Volume level (0.0 - 1.0)
    pub volume: f32,
    /// Sample rate of current track
    pub sample_rate: u32,
    /// Number of channels
    pub channels: u16,
    /// Current bit depth
    pub bits_per_sample: u16,
    /// Buffer underrun count (for diagnostics)
    pub underruns: u32,
    /// Audio quality information
    pub quality: AudioQuality,
}

impl Default for PlayerState {
    fn default() -> Self {
        Self {
            status: PlaybackStatus::Stopped,
            current_track: None,
            current_source: None,
            position: Duration::ZERO,
            duration: Duration::ZERO,
            volume: 1.0,
            sample_rate: 44100,
            channels: 2,
            bits_per_sample: 16,
            underruns: 0,
            quality: AudioQuality::default(),
        }
    }
}

impl PlayerState {
    /// Get position as a fraction (0.0 - 1.0).
    pub fn position_fraction(&self) -> f32 {
        if self.duration.is_zero() {
            0.0
        } else {
            self.position.as_secs_f32() / self.duration.as_secs_f32()
        }
    }

    /// Format position as MM:SS.
    pub fn position_str(&self) -> String {
        format_duration(self.position)
    }

    /// Format duration as MM:SS.
    pub fn duration_str(&self) -> String {
        format_duration(self.duration)
    }

    /// Get a display string for the current format.
    pub fn format_info(&self) -> String {
        let quality_indicator = if self.quality.is_lossless {
            "Lossless"
        } else {
            "Lossy"
        };

        format!(
            "{} • {}Hz / {}ch / {}bit • {}",
            self.quality.format,
            self.sample_rate,
            self.channels,
            self.bits_per_sample,
            quality_indicator
        )
    }

    /// Get a compact debug summary for logging.
    /// Format: "Status@Pos/Dur" e.g. "Playing@1:23/4:56"
    pub fn debug_summary(&self) -> String {
        let status = match self.status {
            PlaybackStatus::Stopped => "Stopped",
            PlaybackStatus::Playing => "Playing",
            PlaybackStatus::Paused => "Paused",
            PlaybackStatus::Loading => "Loading",
        };
        format!("{}@{}/{}", status, self.position_str(), self.duration_str())
    }
}

/// Format a duration as MM:SS or HH:MM:SS.
pub fn format_duration(d: Duration) -> String {
    format_duration_secs(d.as_secs_f32())
}

/// Format seconds (as f32) as MM:SS or HH:MM:SS.
pub fn format_duration_secs(secs: f32) -> String {
    let secs = secs as u64;
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    let secs = secs % 60;

    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins}:{secs:02}")
    }
}

/// Commands sent to the audio thread.
#[derive(Debug, Clone)]
pub enum PlayerCommand {
    /// Load a new file
    Load(PathBuf),
    /// Load a reopenable remote source on the decoder worker.
    LoadSource {
        source: super::RemoteSource,
        request_id: u64,
    },
    /// Start/resume playback
    Play,
    /// Pause playback
    Pause,
    /// Stop playback
    Stop,
    /// Seek to position (0.0 - 1.0)
    Seek(f32),
    /// Reopen interrupted remote input before seeking on the decoder worker.
    SeekSource {
        source: super::RemoteSource,
        request_id: u64,
        position: f32,
        paused: bool,
    },
    /// Shutdown the audio thread
    Shutdown,
}

/// Events sent from the audio thread to notify the UI of state changes.
///
/// This enables an event-driven architecture where:
/// 1. UI sends commands via `PlayerCommand`
/// 2. Audio thread processes commands and emits events
/// 3. UI receives events and updates state (single source of truth)
///
/// This avoids race conditions from polling stale state after sending commands.
#[derive(Debug, Clone)]
pub enum PlayerEvent {
    /// Playback status changed
    StatusChanged(PlaybackStatus),
    /// Remote source loaded; there is deliberately no filesystem path.
    SourceLoaded {
        identity: String,
        request_id: u64,
        duration: Duration,
        sample_rate: u32,
        channels: u16,
        bits_per_sample: u16,
        quality: AudioQuality,
        metadata: TrackInfo,
    },
    /// A remote source load or read failed for the specified request.
    SourceError { request_id: u64, error: String },
    /// A new track was loaded with its metadata
    TrackLoaded {
        path: PathBuf,
        duration: Duration,
        sample_rate: u32,
        channels: u16,
        bits_per_sample: u16,
        quality: AudioQuality,
        /// Metadata read directly from file tags (fallback when not in DB)
        file_metadata: TrackInfo,
    },
    /// Position updated (sent periodically during playback)
    PositionChanged(Duration),
    /// Playback finished (end of track)
    PlaybackFinished,
    /// Remote playback finished for the specified load request.
    SourcePlaybackFinished { request_id: u64 },
    /// An error occurred
    Error(String),
}

/// Track metadata for display.
#[derive(Debug, Clone, Default)]
pub struct TrackInfo {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub track_number: Option<u32>,
    pub year: Option<i32>,
    pub genre: Option<String>,
}

impl TrackInfo {
    /// Get display title (filename if no title tag).
    pub fn display_title(&self, path: &std::path::Path) -> String {
        self.title.clone().unwrap_or_else(|| {
            path.file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "Unknown".to_string())
        })
    }

    /// Get display artist.
    pub fn display_artist(&self) -> &str {
        self.artist.as_deref().unwrap_or("Unknown Artist")
    }

    /// Get display album.
    pub fn display_album(&self) -> &str {
        self.album.as_deref().unwrap_or("Unknown Album")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_duration() {
        assert_eq!(format_duration(Duration::from_secs(0)), "0:00");
        assert_eq!(format_duration(Duration::from_secs(65)), "1:05");
        assert_eq!(format_duration(Duration::from_secs(3661)), "1:01:01");
    }

    #[test]
    fn test_position_fraction() {
        let mut state = PlayerState::default();
        assert_eq!(state.position_fraction(), 0.0);

        state.duration = Duration::from_secs(100);
        state.position = Duration::from_secs(50);
        assert!((state.position_fraction() - 0.5).abs() < 0.01);
    }
}
