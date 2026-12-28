//! Integrated audio player with low-latency playback and visualization.
//!
//! # Architecture
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────────────┐
//! │                      Player (Main Thread)                       │
//! │  Controls state, receives UI commands, updates visualization    │
//! └────────────────────────────┬────────────────────────────────────┘
//!                              │ crossbeam channels
//!                              ▼
//! ┌─────────────────────────────────────────────────────────────────┐
//! │                    Audio Thread (Real-time)                     │
//! │     Decodes audio, fills output buffer, sends FFT data          │
//! └────────────────────────────┬────────────────────────────────────┘
//!                              │ cpal callback
//!                              ▼
//! ┌─────────────────────────────────────────────────────────────────┐
//! │                        WASAPI Output                            │
//! │              Low-latency audio to hardware                      │
//! └─────────────────────────────────────────────────────────────────┘
//! ```
//!
//! # Event-Driven State Synchronization
//!
//! The player uses events to communicate state changes back to the UI:
//!
//! 1. UI sends `PlayerCommand` (Play, Pause, etc.) via channel
//! 2. Audio thread processes command and updates actual state
//! 3. Audio thread emits `PlayerEvent` back to UI
//! 4. UI receives event via `poll_events()` and updates UI state
//!
//! This avoids race conditions from polling stale state after commands.
//!
//! # Debugging
//!
//! To see the full event flow, run with these log targets enabled:
//!
//! ```powershell
//! $env:RUST_LOG="player::events=debug,ui::commands=debug,ui::events=debug"
//! .\target\release\music-minder.exe
//! ```
//!
//! Log targets:
//! - `player::events` — Events emitted by audio thread (command processed)
//! - `ui::commands` — Commands sent by UI (button clicks)
//! - `ui::events` — Events received by UI (state updates)
//!
//! Example output:
//! ```text
//! DEBUG ui::commands: do_play() called
//! DEBUG player::events: Emit: StatusChanged(Playing)
//! DEBUG ui::events: Received StatusChanged: Stopped -> Playing
//! ```

mod audio;
mod decoder;
mod fidelity;
pub mod media_controls;
mod queue;
mod render;
mod resampler;
pub mod simd;
mod state;
mod visualization;

pub use audio::{AudioConfig, AudioOutput};
pub use decoder::{AudioDecoder, MediaSource};
pub use fidelity::{
    FidelityError, NativeSource, OutputPolicy, OutputSampleFormat, PrecisionStatus,
    SourceSampleFormat,
};
pub use media_controls::{
    MediaControlCommand, MediaControlsHandle, MediaControlsMetadata, MediaPlaybackState,
};
pub use queue::{PlayQueue, QueueItem, RemoteSource, RepeatMode, SourceFactory};
pub use render::BufferConfig;
pub use resampler::Resampler;
pub use state::{
    AudioQuality, AudioSharedState, BufferingState, PlaybackStatus, PlayerCommand, PlayerEvent,
    PlayerState, TrackInfo, format_duration, format_duration_secs,
};
pub use visualization::{SpectrumData, VisualizationMode, Visualizer};

use crossbeam_channel::{Receiver, Sender, bounded};
use parking_lot::RwLock;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

/// The integrated audio player.
///
/// This is the main entry point for audio playback. It manages:
/// - Audio decoding (symphonia)
/// - Audio output (cpal/WASAPI)
/// - Play queue
/// - Visualization data
///
/// # Event-Driven Architecture
///
/// The player uses an event-driven model for state synchronization:
/// 1. UI sends commands via methods like `play()`, `pause()`, etc.
/// 2. Audio thread processes commands and emits `PlayerEvent`s
/// 3. UI calls `poll_events()` to receive confirmed state changes
///
/// This avoids race conditions from reading state immediately after commands.
pub struct Player {
    /// Current player state (shared with audio thread)
    state: Arc<RwLock<PlayerState>>,
    /// Lock-free shared state for the audio callback
    audio_shared: Option<Arc<AudioSharedState>>,
    /// Command sender to audio thread
    command_tx: Sender<PlayerCommand>,
    /// Event receiver from audio thread
    event_rx: Receiver<PlayerEvent>,
    /// Visualization data receiver from audio thread
    viz_rx: Receiver<SpectrumData>,
    /// The play queue
    queue: PlayQueue,
    /// Audio output handle
    _audio: Option<AudioOutput>,
    software_buffer_capacity_ms: u32,
    active_source: Option<RemoteSource>,
    load_request_id: Arc<AtomicU64>,
}

struct RequestedSourceFactory {
    factory: Arc<dyn SourceFactory>,
    generation: Arc<AtomicU64>,
    request_id: u64,
}

impl SourceFactory for RequestedSourceFactory {
    fn open(&self) -> Result<Box<dyn MediaSource>, PlayerError> {
        if self.is_cancelled() {
            return Err(PlayerError::SourceRead("Source request superseded".into()));
        }
        let reader = self.factory.open()?;
        if self.is_cancelled() {
            self.factory.cancel();
            return Err(PlayerError::SourceRead("Source request superseded".into()));
        }
        Ok(reader)
    }

    fn cancel(&self) {
        self.factory.cancel();
    }

    fn is_cancelled(&self) -> bool {
        self.generation.load(Ordering::Acquire) != self.request_id
    }
}

impl Player {
    /// Create a new player instance.
    ///
    /// Returns `None` if audio output cannot be initialized.
    pub fn new() -> Option<Self> {
        Self::with_buffer_config(BufferConfig::default())
    }

    /// Create a player with validated software startup/recovery buffering.
    pub fn with_buffer_config(buffer_config: BufferConfig) -> Option<Self> {
        Self::with_output_policy(buffer_config, OutputPolicy::DeviceDefault).ok()
    }

    /// Opt in to explicit source-matched output or a fixed native integer session.
    /// Unsupported precision requirements return an explanatory error, with no
    /// fallback. This does not bypass the OS mixer or guarantee hardware fidelity.
    pub fn with_output_policy(
        buffer_config: BufferConfig,
        policy: OutputPolicy,
    ) -> Result<Self, PlayerError> {
        let state = Arc::new(RwLock::new(PlayerState::default()));
        let (command_tx, command_rx) = bounded(32);
        let (event_tx, event_rx) = bounded(64); // Events from audio thread
        let (viz_tx, viz_rx) = bounded(4); // Small buffer, drop old frames

        // Try to initialize audio output
        let audio = AudioOutput::with_output_policy(
            Arc::clone(&state),
            command_rx,
            event_tx,
            viz_tx,
            buffer_config,
            policy,
        )?;
        let audio_shared = Some(Arc::clone(&audio.audio_shared));

        Ok(Self {
            state,
            audio_shared,
            command_tx,
            event_rx,
            viz_rx,
            queue: PlayQueue::new(),
            _audio: Some(audio),
            software_buffer_capacity_ms: buffer_config.capacity_ms,
            active_source: None,
            load_request_id: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Lock-free render diagnostics, including buffering and stream-error state.
    pub fn audio_shared(&self) -> Option<&Arc<AudioSharedState>> {
        self.audio_shared.as_ref()
    }

    /// Poll for events from the audio thread.
    ///
    /// Returns all pending events. This is the primary way for the UI to
    /// receive state change notifications. Call this in response to a
    /// subscription tick.
    pub fn poll_events(&self) -> Vec<PlayerEvent> {
        let mut events = Vec::new();
        while let Ok(event) = self.event_rx.try_recv() {
            events.push(event);
        }
        events
    }

    /// Load and play the current queue item.
    ///
    /// This is the SINGLE place that sends Load+Play commands to the audio thread.
    /// All playback initiation (play_file, skip_forward, previous) should use this.
    pub fn load_and_play_current(&mut self) -> Result<(), PlayerError> {
        if let Some(source) = self.active_source.take() {
            source.factory.cancel();
        }
        if let Some(item) = self.queue.current() {
            let request_id = self
                .load_request_id
                .fetch_add(1, Ordering::AcqRel)
                .wrapping_add(1);
            self.active_source = item.source.clone();
            let command = if let Some(source) = &item.source {
                PlayerCommand::LoadSource {
                    source: self.requested_source(source, request_id),
                    request_id,
                }
            } else if let Some(path) = &item.path {
                PlayerCommand::Load(path.clone())
            } else {
                return Err(PlayerError::SourceRead("Queue item has no source".into()));
            };
            self.command_tx
                .send(command)
                .map_err(|_| PlayerError::ChannelClosed)?;
            self.command_tx
                .send(PlayerCommand::Play)
                .map_err(|_| PlayerError::ChannelClosed)?;
        }
        Ok(())
    }

    /// Play a file immediately (clears queue and starts playback).
    pub fn play_file(&mut self, path: PathBuf) -> Result<(), PlayerError> {
        self.queue.clear();
        self.queue.add(QueueItem::from_path(path));
        self.queue.jump_to(0);
        self.load_and_play_current()
    }

    /// Add a file to the queue.
    pub fn queue_file(&mut self, path: PathBuf) {
        self.queue.add(QueueItem::from_path(path));
    }

    /// Play a seekable remote source through the existing decoder worker.
    pub fn play_source(
        &mut self,
        source: RemoteSource,
        info: TrackInfo,
    ) -> Result<(), PlayerError> {
        self.queue.clear();
        self.queue.add(QueueItem::from_source(source, info));
        self.queue.jump_to(0);
        self.load_and_play_current()
    }

    /// Queue a remote source without opening it or doing I/O.
    pub fn queue_source(&mut self, source: RemoteSource, info: TrackInfo) {
        self.queue.add(QueueItem::from_source(source, info));
    }

    /// Play the current track in the queue (loading it if necessary).
    ///
    /// If paused, resumes playback.
    /// If playing, does nothing.
    /// If stopped, reloads the current queue item and plays.
    pub fn play_current(&mut self) -> Result<(), PlayerError> {
        let status = self.state.read().status;
        if status == PlaybackStatus::Paused {
            self.play()
        } else if status == PlaybackStatus::Playing {
            Ok(()) // Already playing, do nothing
        } else {
            self.load_and_play_current()
        }
    }

    /// Play / resume playback.
    pub fn play(&self) -> Result<(), PlayerError> {
        tracing::debug!(target: "player::commands", "Player::play() - sending Play command");
        self.command_tx
            .send(PlayerCommand::Play)
            .map_err(|_| PlayerError::ChannelClosed)
    }

    /// Pause playback.
    pub fn pause(&self) -> Result<(), PlayerError> {
        tracing::debug!(target: "player::commands", "Player::pause() - sending Pause command");
        self.command_tx
            .send(PlayerCommand::Pause)
            .map_err(|_| PlayerError::ChannelClosed)
    }

    /// Toggle play/pause.
    pub fn toggle(&self) -> Result<(), PlayerError> {
        let status = self.state.read().status;
        tracing::debug!(
            target: "player::toggle",
            status = ?status,
            "Player::toggle() - deciding action based on current state"
        );
        match status {
            PlaybackStatus::Playing => {
                tracing::debug!(target: "player::toggle", "Sending Pause command");
                self.pause()
            }
            PlaybackStatus::Paused | PlaybackStatus::Stopped => {
                tracing::debug!(target: "player::toggle", "Sending Play command");
                self.play()
            }
            PlaybackStatus::Loading => {
                tracing::debug!(target: "player::toggle", "Ignoring toggle - currently Loading");
                Ok(())
            }
        }
    }

    /// Stop playback.
    pub fn stop(&self) -> Result<(), PlayerError> {
        self.load_request_id.fetch_add(1, Ordering::AcqRel);
        if let Some(source) = &self.active_source {
            source.factory.cancel();
        }
        self.command_tx
            .send(PlayerCommand::Stop)
            .map_err(|_| PlayerError::ChannelClosed)
    }

    /// Seek to a position (0.0 - 1.0).
    pub fn seek(&self, position: f32) -> Result<(), PlayerError> {
        let command = if let Some(source) = &self.active_source {
            if self.state.read().status == PlaybackStatus::Stopped {
                return Ok(());
            }
            source.factory.cancel();
            let request_id = self
                .load_request_id
                .fetch_add(1, Ordering::AcqRel)
                .wrapping_add(1);
            PlayerCommand::SeekSource {
                source: self.requested_source(source, request_id),
                request_id,
                position: position.clamp(0.0, 1.0),
                paused: self.state.read().status == PlaybackStatus::Paused,
            }
        } else {
            PlayerCommand::Seek(position.clamp(0.0, 1.0))
        };
        self.command_tx
            .send(command)
            .map_err(|_| PlayerError::ChannelClosed)
    }

    /// Set volume (0.0 - 1.0).
    pub fn set_volume(&self, volume: f32) {
        if let Err(error) = self.try_set_volume(volume) {
            tracing::warn!(%error, "Volume change refused");
        }
    }

    /// Change gain, or refuse processing in a precision-preserving session.
    pub fn try_set_volume(&self, volume: f32) -> Result<(), PlayerError> {
        if self
            .audio_shared
            .as_ref()
            .is_some_and(|shared| shared.requires_unity_volume())
            && volume != 1.0
        {
            return Err(FidelityError::ProcessingNotAllowed.into());
        }
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
        // Update UI state
        self.state.write().volume = clamped;
        // Update atomic state for real-time audio callback (lock-free)
        if let Some(ref audio_shared) = self.audio_shared {
            audio_shared.set_volume(clamped);
        }
        Ok(())
    }

    /// Get current volume.
    pub fn volume(&self) -> f32 {
        self.state.read().volume
    }

    /// Skip to next track in queue.
    pub fn skip_forward(&mut self) -> Result<(), PlayerError> {
        if self.queue.skip_forward().is_some() {
            self.load_and_play_current()?;
        }
        Ok(())
    }

    /// Skip to previous track (or restart if > 3 seconds in).
    pub fn previous(&mut self) -> Result<(), PlayerError> {
        let position = self.state.read().position;
        if position > Duration::from_secs(3) {
            // Restart current track
            self.seek(0.0)
        } else if self.queue.previous().is_some() {
            self.load_and_play_current()
        } else {
            // At start of queue, just restart current track
            self.seek(0.0)
        }
    }

    /// Get current playback state snapshot.
    ///
    /// This syncs the position and underrun count from the atomic audio state.
    pub fn state(&self) -> PlayerState {
        let mut state = self.state.read().clone();
        // Sync position and underruns from atomic state (updated by audio callback)
        if let Some(ref audio_shared) = self.audio_shared {
            state.position = audio_shared.position();
            state.underruns = audio_shared.underruns();
            state.quality.volume_processing = audio_shared.volume() != 1.0;
            state.quality.precision = state.quality.current_precision();

            // Update quality metrics from real-time stats
            state.quality.buffer_fill = audio_shared.buffer_fill() as f32 / 100.0;

            // Software queue estimate only. Device/OS latency is not measured.
            state.quality.latency_ms =
                state.quality.buffer_fill * self.software_buffer_capacity_ms as f32;
        }
        state
    }

    /// Get audio performance statistics.
    pub fn performance_stats(&self) -> Option<AudioPerformanceStats> {
        self.audio_shared
            .as_ref()
            .map(|shared| AudioPerformanceStats {
                callback_count: shared.callback_count(),
                samples_processed: shared.samples_processed(),
                peak_callback_us: shared.peak_callback_us(),
                underruns: shared.underruns(),
                buffer_fill_percent: shared.buffer_fill(),
                simd_level: simd::current_simd_level().name(),
            })
    }

    /// Reset performance statistics.
    pub fn reset_stats(&self) {
        if let Some(ref audio_shared) = self.audio_shared {
            audio_shared.reset_stats();
        }
    }

    /// Get the latest visualization data (non-blocking).
    pub fn visualization(&self) -> Option<SpectrumData> {
        // Drain to get latest, return last
        let mut latest = None;
        while let Ok(data) = self.viz_rx.try_recv() {
            latest = Some(data);
        }
        latest
    }

    /// Get a reference to the play queue.
    pub fn queue(&self) -> &PlayQueue {
        &self.queue
    }

    /// Identifier of the most recently requested queue load.
    ///
    /// Asynchronous source events can be checked against this value to ignore
    /// completions from a superseded load, including a reload of the same item.
    pub fn current_load_id(&self) -> u64 {
        self.load_request_id.load(Ordering::Acquire)
    }

    fn requested_source(&self, source: &RemoteSource, request_id: u64) -> RemoteSource {
        RemoteSource {
            factory: Arc::new(RequestedSourceFactory {
                factory: source.factory.clone(),
                generation: self.load_request_id.clone(),
                request_id,
            }),
            ..source.clone()
        }
    }

    /// Get a mutable reference to the play queue.
    pub fn queue_mut(&mut self) -> &mut PlayQueue {
        &mut self.queue
    }
}

impl Default for Player {
    fn default() -> Self {
        Self::new().expect("Failed to initialize audio output")
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        if let Some(source) = &self.active_source {
            source.factory.cancel();
        }
    }
}

/// List available audio output devices.
pub fn list_audio_devices() -> Vec<String> {
    use cpal::traits::{DeviceTrait, HostTrait};
    let host = cpal::default_host();
    host.output_devices()
        .map(|devices| devices.filter_map(|d| d.name().ok()).collect())
        .unwrap_or_default()
}

/// Get the current/default audio device name.
pub fn current_audio_device() -> String {
    use cpal::traits::{DeviceTrait, HostTrait};
    let host = cpal::default_host();
    host.default_output_device()
        .and_then(|d| d.name().ok())
        .unwrap_or_else(|| "Unknown".to_string())
}

/// Player errors.
#[derive(Debug, Clone, thiserror::Error)]
pub enum PlayerError {
    /// Application source factory failed before a decoder could be opened.
    #[error("Audio source could not be opened: {0}")]
    SourceRead(String),
    /// Seekable source failed or was cancelled, rather than reaching EOF.
    #[error("Audio source read failed: {0}")]
    Source(#[from] Arc<std::io::Error>),

    #[error(transparent)]
    Fidelity(#[from] FidelityError),

    #[error("Audio output initialization failed: {0}")]
    AudioInit(String),

    #[error("Failed to decode audio: {0}")]
    Decode(String),

    #[error("Audio channel closed")]
    ChannelClosed,

    #[error("Unsupported audio format: {0}")]
    UnsupportedFormat(String),

    #[error("File not found: {0}")]
    FileNotFound(String),
}

/// Audio performance statistics for monitoring.
#[derive(Debug, Clone, Default)]
pub struct AudioPerformanceStats {
    /// Number of audio callbacks processed
    pub callback_count: u64,
    /// Total samples processed
    pub samples_processed: u64,
    /// Peak callback duration in microseconds
    pub peak_callback_us: u32,
    /// Number of buffer underruns
    pub underruns: u32,
    /// Current buffer fill percentage (0-100)
    pub buffer_fill_percent: u32,
    /// SIMD acceleration level in use
    pub simd_level: &'static str,
}

impl AudioPerformanceStats {
    /// Check if audio is performing well (no underruns, fast callbacks).
    pub fn is_healthy(&self) -> bool {
        self.underruns == 0 && self.peak_callback_us < 5000 // < 5ms
    }

    /// Get a health rating.
    pub fn health_rating(&self) -> &'static str {
        if self.underruns == 0 && self.peak_callback_us < 1000 {
            "Excellent"
        } else if self.underruns == 0 && self.peak_callback_us < 5000 {
            "Good"
        } else if self.underruns < 5 {
            "Fair"
        } else {
            "Poor"
        }
    }

    /// Get callback timing as a human-readable string.
    pub fn callback_timing(&self) -> String {
        if self.peak_callback_us < 1000 {
            format!("{}µs peak", self.peak_callback_us)
        } else {
            format!("{:.1}ms peak", self.peak_callback_us as f32 / 1000.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_seek_stop_and_replacement_cancel_source_and_reject_stale_start() {
        struct Factory(AtomicU64);
        impl SourceFactory for Factory {
            fn open(&self) -> Result<Box<dyn MediaSource>, PlayerError> {
                Ok(Box::new(std::io::Cursor::new(Vec::<u8>::new())))
            }
            fn cancel(&self) {
                self.0.fetch_add(1, Ordering::AcqRel);
            }
        }
        let factory = Arc::new(Factory(AtomicU64::new(0)));
        let (command_tx, commands) = bounded(32);
        let (_, event_rx) = bounded(64);
        let (_, viz_rx) = bounded(4);
        let mut player = Player {
            state: Arc::new(RwLock::new(PlayerState::default())),
            audio_shared: None,
            command_tx,
            event_rx,
            viz_rx,
            queue: PlayQueue::new(),
            _audio: None,
            software_buffer_capacity_ms: 0,
            active_source: None,
            load_request_id: Arc::new(AtomicU64::new(0)),
        };
        player
            .play_source(
                RemoteSource {
                    identity: "remote".into(),
                    extension: Some("wav".into()),
                    factory: factory.clone(),
                },
                TrackInfo::default(),
            )
            .unwrap();
        let PlayerCommand::LoadSource { source: old, .. } = commands.recv().unwrap() else {
            panic!("Expected remote load");
        };
        assert!(matches!(commands.recv().unwrap(), PlayerCommand::Play));
        player.state.write().status = PlaybackStatus::Paused;
        player.seek(0.5).unwrap();
        assert_eq!(factory.0.load(Ordering::Acquire), 1);
        assert!(old.factory.open().is_err());
        let PlayerCommand::SeekSource {
            source,
            position,
            paused,
            ..
        } = commands.recv().unwrap()
        else {
            panic!("Expected reopenable remote seek");
        };
        assert_eq!(position, 0.5);
        assert!(paused);
        assert!(source.factory.open().is_ok());
        player.stop().unwrap();
        assert_eq!(factory.0.load(Ordering::Acquire), 2);
        assert!(source.factory.open().is_err());
        assert!(matches!(commands.recv().unwrap(), PlayerCommand::Stop));
        player.state.write().status = PlaybackStatus::Stopped;
        let stopped_generation = player.current_load_id();
        player.seek(0.75).unwrap();
        assert_eq!(player.current_load_id(), stopped_generation);
        assert_eq!(factory.0.load(Ordering::Acquire), 2);
        assert!(commands.try_recv().is_err());
        player.play_file(PathBuf::from("local.wav")).unwrap();
        assert_eq!(factory.0.load(Ordering::Acquire), 3);
        assert!(matches!(commands.recv().unwrap(), PlayerCommand::Load(_)));
        assert!(matches!(commands.recv().unwrap(), PlayerCommand::Play));
        player.seek(0.25).unwrap();
        assert!(matches!(
            commands.recv().unwrap(),
            PlayerCommand::Seek(0.25)
        ));
    }

    #[test]
    fn test_player_state_default() {
        let state = PlayerState::default();
        assert_eq!(state.status, PlaybackStatus::Stopped);
        assert_eq!(state.volume, 1.0);
        assert_eq!(state.position, Duration::ZERO);
    }

    #[test]
    fn test_queue_operations() {
        let mut queue = PlayQueue::new();
        assert!(queue.is_empty());

        queue.add(QueueItem::from_path(PathBuf::from("test.mp3")));
        assert_eq!(queue.len(), 1);

        queue.clear();
        assert!(queue.is_empty());
    }
}
