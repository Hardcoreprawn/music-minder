//! # Symphonium
//!
//! Audio playback and decoding pipeline for Music Minder.
//!
//! This crate provides a modular, lock-free audio architecture supporting:
//! - Format decoding (MP3, FLAC, OGG/Vorbis, WAV/PCM, AAC, ALAC/M4A, AIFF)
//!   via Symphonia
//! - Sample rate conversion via Rubato
//! - Real-time audio output via CPAL (WASAPI on Windows, CoreAudio on macOS, ALSA on Linux)
//! - Visualization (FFT, spectrum analysis) for real-time audio visualization
//! - Media controls integration (SMTC on Windows, MPRIS on Linux)
//!
//! # Architecture
//!
//! The audio pipeline is event-driven and fully async:
//!
//! ```text
//! UI (Iced)
//!   ↓ (PlayerCommand)
//! [crossbeam channel]
//!   ↓
//! Audio Thread (real-time)
//!   ├→ Decoder (Symphonia)
//!   ├→ Resampler (Rubato)
//!   ├→ CPAL Output (ring buffer)
//!   └→ FFT Analyzer
//!   ↑ (PlayerEvent + Visualization)
//! [crossbeam channel]
//!   ↓
//! UI (poll_events)
//! ```
//!
//! # Real-time Safety
//!
//! The CPAL callback runs on a high-priority audio thread. To avoid glitches:
//! - No locks (RwLock/Mutex) in the hot path
//! - Lock-free ring buffers for sample data (rtrb)
//! - Atomic operations for state updates (AudioSharedState)
//! - No allocations or blocking operations
//!
//! # Fidelity output
//!
//! Existing constructors retain the f32 processing path and device defaults.
//! [`Player::with_output_policy`] can opt into source-rate negotiation or a
//! fixed [`OutputPolicy::PreserveInteger`] session. The latter requires known
//! integer 16/24/32-bit PCM, matching rate/channels, unity gain, disabled DSP,
//! and a CPAL-supported I32 configuration. Samples travel directly from the
//! integer decoder through an I32 ring to the callback; no f32 conversion,
//! resampling or channel mapping touches the playback samples. FFT analysis
//! uses a separate float copy. Unsupported requests fail without fallback.
//!
//! [`AudioQuality`] reports actual source/output formats and processing, not
//! inferred hardware quality. Shared WASAPI/OS mixing, drivers and hardware
//! remain unverified; `is_bit_perfect` is always false. Exclusive/raw WASAPI
//! support and hardware loopback verification require a separately approved
//! device-takeover policy and are not implemented here. Native sessions have a
//! fixed source format; changing it requires creating a new explicit session.

pub mod player;

// Re-export key types for easy access
pub use player::{
    AudioConfig, AudioDecoder, AudioOutput, AudioPerformanceStats, AudioQuality, AudioSharedState,
    BufferConfig, BufferingState, FidelityError, MediaControlCommand, MediaControlsHandle,
    MediaControlsMetadata, MediaPlaybackState, NativeSource, OutputPolicy, OutputSampleFormat,
    PlayQueue, PlaybackStatus, Player, PlayerCommand, PlayerEvent, PlayerState, PrecisionStatus,
    QueueItem, RepeatMode, Resampler, SourceSampleFormat, SpectrumData, TrackInfo,
    VisualizationMode, Visualizer, format_duration, format_duration_secs, list_audio_devices,
};

// Re-export submodules that are used elsewhere
/// Seekable media input used by [`AudioDecoder::open_source`].
pub use player::MediaSource;
pub use player::simd;
