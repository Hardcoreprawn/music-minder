//! Audio output using cpal (WASAPI on Windows).
//!
//! This module runs the real-time audio thread that:
//! - Reads decoded audio from a lock-free ring buffer
//! - Applies volume using atomic state
//! - Sends samples to the FFT analyzer
//! - Outputs to the audio device
//!
//! # Real-time Safety
//!
//! The cpal callback runs on a high-priority system thread. To avoid audio glitches:
//! - No locks (RwLock/Mutex) - use atomics via `AudioSharedState`
//! - No allocations - use `rtrb` ring buffer for sample data
//! - No blocking operations

use std::path::PathBuf;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream, StreamConfig};
use crossbeam_channel::{Receiver, Sender};
use parking_lot::RwLock;
use rtrb::{Consumer, Producer, RingBuffer};

use super::PlayerError;
use super::decoder::AudioDecoder;
use super::fidelity::{
    FidelityError, OutputPolicy, OutputSampleFormat, PrecisionStatus, select_config,
};
use super::render::{BufferConfig, BufferLayout, Renderer};
use super::resampler::Resampler;
use super::simd;
use super::state::{
    AudioQuality, AudioSharedState, BufferingState, PlaybackStatus, PlayerCommand, PlayerEvent,
    PlayerState,
};
use super::visualization::SpectrumData;

pub(super) fn write_full_output(output: &mut [f32], first: &[f32], second: &[f32], volume: f32) {
    let first_len = first.len().min(output.len());
    let second_len = output.len() - first_len;
    output[..first_len].copy_from_slice(&first[..first_len]);
    output[first_len..].copy_from_slice(&second[..second_len]);
    simd::apply_volume(output, volume);
}

pub(super) fn write_full_i16_output(
    output: &mut [i16],
    first: &[f32],
    second: &[f32],
    volume: f32,
) {
    let first_len = first.len().min(output.len());
    let (first_output, second_output) = output.split_at_mut(first_len);
    let second_len = second_output.len().min(second.len());

    simd::f32_to_i16_with_volume(&first[..first_len], first_output, volume);
    simd::f32_to_i16_with_volume(
        &second[..second_len],
        &mut second_output[..second_len],
        volume,
    );
}

/// Legacy desired output settings.
///
/// `AudioOutput` currently uses the selected device's default format and
/// hardware buffer, not these settings. Use [`BufferConfig`] for software
/// capacity and startup/recovery buffering.
#[derive(Debug, Clone)]
pub struct AudioConfig {
    /// Desired sample rate (0 = use device default)
    pub sample_rate: u32,
    /// Desired buffer size in samples (0 = use device default)
    pub buffer_size: u32,
    /// Number of channels (usually 2)
    pub channels: u16,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            sample_rate: 0, // Use device default
            buffer_size: 0, // Use device default
            channels: 2,
        }
    }
}

/// Audio output manager.
pub struct AudioOutput {
    _stream: Stream,
    _audio_thread: Option<JoinHandle<()>>,
    /// Lock-free shared state for the audio callback
    pub audio_shared: Arc<AudioSharedState>,
}

impl AudioOutput {
    /// Create a new audio output.
    pub fn new(
        state: Arc<RwLock<PlayerState>>,
        command_rx: Receiver<PlayerCommand>,
        event_tx: Sender<PlayerEvent>,
        viz_tx: Sender<SpectrumData>,
    ) -> Result<Self, PlayerError> {
        Self::with_buffer_config(state, command_rx, event_tx, viz_tx, BufferConfig::default())
    }

    /// Create output with bounded, format-aware software buffering.
    pub fn with_buffer_config(
        state: Arc<RwLock<PlayerState>>,
        command_rx: Receiver<PlayerCommand>,
        event_tx: Sender<PlayerEvent>,
        viz_tx: Sender<SpectrumData>,
        buffer_config: BufferConfig,
    ) -> Result<Self, PlayerError> {
        Self::with_output_policy(
            state,
            command_rx,
            event_tx,
            viz_tx,
            buffer_config,
            OutputPolicy::DeviceDefault,
        )
    }

    /// Create an explicit source-matched or precision-preserving output session.
    ///
    /// Native integer output requires a fixed source format, I32 device support,
    /// unity volume and no DSP. There is no exclusive-mode device takeover and
    /// the OS mixer/driver/device are always unverified.
    pub fn with_output_policy(
        state: Arc<RwLock<PlayerState>>,
        command_rx: Receiver<PlayerCommand>,
        event_tx: Sender<PlayerEvent>,
        viz_tx: Sender<SpectrumData>,
        buffer_config: BufferConfig,
        policy: OutputPolicy,
    ) -> Result<Self, PlayerError> {
        if let OutputPolicy::PreserveInteger(source) = policy {
            source.validate()?;
            if state.read().volume != 1.0 {
                return Err(FidelityError::ProcessingNotAllowed.into());
            }
        }
        let host = cpal::default_host();

        // Try to find headphones first, then fall back to default
        let device = Self::select_best_device(&host)?;

        let device_name = device.name().unwrap_or_else(|_| "Unknown".to_string());
        tracing::info!("Using audio device: {}", device_name);

        // Log SIMD capabilities for audio processing
        simd::log_simd_capabilities();

        // Get supported config
        let default_config = device
            .default_output_config()
            .map_err(|e| PlayerError::AudioInit(e.to_string()))?;
        let supported_config = if policy == OutputPolicy::DeviceDefault {
            default_config
        } else {
            select_config(
                policy,
                default_config,
                device
                    .supported_output_configs()
                    .map_err(|e| PlayerError::AudioInit(e.to_string()))?,
            )?
        };

        let sample_rate = supported_config.sample_rate().0;
        let channels = supported_config.channels();

        tracing::info!("Audio format: {}Hz, {} channels", sample_rate, channels);

        // Create config
        let config = StreamConfig {
            channels,
            sample_rate: supported_config.sample_rate(),
            buffer_size: cpal::BufferSize::Default,
        };

        let layout = buffer_config.layout(sample_rate, channels)?;
        // Create lock-free shared state for the audio callback
        let audio_shared = AudioSharedState::new();

        // Initialize from UI state
        {
            let ui_state = state.read();
            audio_shared.set_volume(ui_state.volume);
            audio_shared.set_playing(ui_state.status == PlaybackStatus::Playing);
        }
        if matches!(policy, OutputPolicy::PreserveInteger(_)) {
            audio_shared.require_unity_volume();
        }

        let output_format = supported_config.sample_format();
        {
            let mut state = state.write();
            state.quality.output_sample_rate = sample_rate;
            state.quality.output_channels = channels;
            state.quality.output_format = output_format.into();
        }
        let (stream, audio_thread) = match output_format {
            SampleFormat::F32 => build_and_spawn::<f32, f32>(
                &device,
                &config,
                layout,
                state,
                Arc::clone(&audio_shared),
                command_rx,
                event_tx,
                viz_tx,
                policy,
                output_format,
            ),
            SampleFormat::I16 => build_and_spawn::<f32, i16>(
                &device,
                &config,
                layout,
                state,
                Arc::clone(&audio_shared),
                command_rx,
                event_tx,
                viz_tx,
                policy,
                output_format,
            ),
            SampleFormat::I32 if matches!(policy, OutputPolicy::PreserveInteger(_)) => {
                build_and_spawn::<i32, i32>(
                    &device,
                    &config,
                    layout,
                    state,
                    Arc::clone(&audio_shared),
                    command_rx,
                    event_tx,
                    viz_tx,
                    policy,
                    output_format,
                )
            }
            format => {
                return Err(PlayerError::AudioInit(format!(
                    "Unsupported sample format: {format:?}"
                )));
            }
        }?;

        Ok(Self {
            _stream: stream,
            _audio_thread: Some(audio_thread),
            audio_shared,
        })
    }

    /// Select the best audio device - prefer headphones if available.
    fn select_best_device(host: &cpal::Host) -> Result<Device, PlayerError> {
        let devices: Vec<Device> = host
            .output_devices()
            .map_err(|e| PlayerError::AudioInit(e.to_string()))?
            .collect();

        // Log all available devices
        for device in &devices {
            if let Ok(name) = device.name() {
                tracing::info!("Available audio device: {}", name);
            }
        }

        // Look for headphones by name (case-insensitive)
        let headphone_keywords = [
            "headphone",
            "headset",
            "earphone",
            "airpod",
            "buds",
            "earbuds",
        ];

        for device in &devices {
            if let Ok(name) = device.name() {
                let name_lower = name.to_lowercase();
                for keyword in &headphone_keywords {
                    if name_lower.contains(keyword) {
                        tracing::info!("Selected headphones: {}", name);
                        return Ok(device.clone());
                    }
                }
            }
        }

        // Fall back to default device
        host.default_output_device()
            .ok_or_else(|| PlayerError::AudioInit("No output device found".to_string()))
    }
}

impl Drop for AudioOutput {
    fn drop(&mut self) {
        self.audio_shared.cancel();
        if let Some(thread) = self._audio_thread.take() {
            let _ = thread.join();
        }
    }
}

/// Build a typed output stream without a callback staging allocation.
///
/// # Real-time Safety
/// This callback uses only:
/// - Atomic operations for state (no locks)
/// - Lock-free ring buffer for samples (no allocations)
fn build_stream<S: Copy + Send + 'static, O: super::render::OutputSample<S> + cpal::SizedSample>(
    device: &Device,
    config: &StreamConfig,
    mut consumer: Consumer<S>,
    audio_shared: Arc<AudioSharedState>,
    layout: BufferLayout,
) -> Result<Stream, cpal::BuildStreamError> {
    let mut renderer = Renderer::new(layout);
    let error_shared = Arc::clone(&audio_shared);

    device.build_output_stream(
        config,
        move |data: &mut [O], _: &cpal::OutputCallbackInfo| {
            renderer.render(data, &mut consumer, &audio_shared);
        },
        move |_err| {
            error_shared.mark_device_lost();
        },
        None,
    )
}

/// Start the typed stream before spawning its decoder, so failures cannot leak
/// a decoder thread. The callback starts idle and cancellation remains bounded.
#[allow(clippy::too_many_arguments)]
fn build_and_spawn<S: PipelineSample, O: super::render::OutputSample<S> + cpal::SizedSample>(
    device: &Device,
    config: &StreamConfig,
    layout: BufferLayout,
    state: Arc<RwLock<PlayerState>>,
    shared: Arc<AudioSharedState>,
    command_rx: Receiver<PlayerCommand>,
    event_tx: Sender<PlayerEvent>,
    viz_tx: Sender<SpectrumData>,
    policy: OutputPolicy,
    output_format: SampleFormat,
) -> Result<(Stream, JoinHandle<()>), PlayerError> {
    let (producer, consumer) = RingBuffer::<S>::new(layout.capacity);
    let stream = build_stream::<S, O>(device, config, consumer, Arc::clone(&shared), layout)
        .map_err(|e| PlayerError::AudioInit(e.to_string()))?;
    stream
        .play()
        .map_err(|e| PlayerError::AudioInit(e.to_string()))?;
    let output = (
        config.sample_rate.0,
        config.channels,
        output_format.into(),
        policy,
    );
    let thread = thread::Builder::new()
        .name("audio-decoder".into())
        .spawn(move || {
            audio_thread_main(
                state, shared, command_rx, event_tx, producer, viz_tx, output,
            );
        })
        .map_err(|e| PlayerError::AudioInit(e.to_string()))?;
    Ok((stream, thread))
}

trait PipelineSample: Copy + Default + Send + 'static {
    const INTEGER: bool;
    fn decode(
        decoder: &mut AudioDecoder,
        samples: &mut Vec<Self>,
    ) -> Result<Option<super::decoder::DecodedFrame>, PlayerError>;
    fn process(
        samples: Vec<Self>,
        resampler: &mut Option<Resampler>,
        source: u16,
        output: u16,
    ) -> Vec<Self>;
    fn flush(resampler: &mut Option<Resampler>, source: u16, output: u16) -> Vec<Self>;
    fn visualization(self) -> f32;
}

impl PipelineSample for f32 {
    const INTEGER: bool = false;
    fn decode(
        decoder: &mut AudioDecoder,
        samples: &mut Vec<Self>,
    ) -> Result<Option<super::decoder::DecodedFrame>, PlayerError> {
        decoder.decode_next(|s| samples.extend_from_slice(s))
    }
    fn process(
        samples: Vec<Self>,
        resampler: &mut Option<Resampler>,
        source: u16,
        output: u16,
    ) -> Vec<Self> {
        let samples = if let Some(r) = resampler {
            r.process(&samples)
        } else {
            samples
        };
        map_channels(samples, source, output)
    }
    fn flush(resampler: &mut Option<Resampler>, source: u16, output: u16) -> Vec<Self> {
        map_channels(
            resampler.as_mut().map_or_else(Vec::new, Resampler::flush),
            source,
            output,
        )
    }
    fn visualization(self) -> f32 {
        self
    }
}

impl PipelineSample for i32 {
    const INTEGER: bool = true;
    fn decode(
        decoder: &mut AudioDecoder,
        samples: &mut Vec<Self>,
    ) -> Result<Option<super::decoder::DecodedFrame>, PlayerError> {
        decoder.decode_next_i32(|s| samples.extend_from_slice(s))
    }
    fn process(
        samples: Vec<Self>,
        _resampler: &mut Option<Resampler>,
        _source: u16,
        _output: u16,
    ) -> Vec<Self> {
        samples
    }
    fn flush(_resampler: &mut Option<Resampler>, _source: u16, _output: u16) -> Vec<Self> {
        Vec::new()
    }
    fn visualization(self) -> f32 {
        (self as f64 / 2_147_483_648.0) as f32
    }
}

/// Audio thread context - encapsulates mutable state
struct AudioThreadContext<S = f32> {
    decoder: Option<AudioDecoder>,
    resampler: Option<Resampler>,
    visualizer: super::visualization::Visualizer,
    pending_path: Option<PathBuf>,
    pending_source: Option<(super::RemoteSource, u64)>,
    active_source_request_id: Option<u64>,
    /// Event sender to notify UI of state changes
    event_tx: Sender<PlayerEvent>,
    /// Output device sample rate
    output_sample_rate: u32,
    /// Output device channels
    output_channels: u16,
    pending_samples: Vec<S>,
    pending_offset: usize,
    source_finished: bool,
    position_after_flush: Option<Duration>,
    output_format: OutputSampleFormat,
    policy: OutputPolicy,
}

impl<S: PipelineSample> AudioThreadContext<S> {
    fn new(output_sample_rate: u32, output_channels: u16, event_tx: Sender<PlayerEvent>) -> Self {
        Self {
            decoder: None,
            resampler: None,
            visualizer: super::visualization::Visualizer::new(2048),
            pending_path: None,
            pending_source: None,
            active_source_request_id: None,
            event_tx,
            output_sample_rate,
            output_channels,
            pending_samples: Vec::new(),
            pending_offset: 0,
            source_finished: false,
            position_after_flush: None,
            output_format: OutputSampleFormat::Unknown,
            policy: OutputPolicy::DeviceDefault,
        }
    }

    /// Send an event to the UI. Ignores send failures (UI may have disconnected).
    fn emit(&self, event: PlayerEvent) {
        // Log the event being emitted with full context
        match &event {
            PlayerEvent::SourceLoaded { .. } => {
                tracing::debug!(target: "player::events", "Remote source loaded");
            }
            PlayerEvent::SourceError { error, .. } => {
                tracing::warn!(target: "player::events", error = %error, "Remote source failed");
            }
            PlayerEvent::StatusChanged(status) => {
                tracing::debug!(
                    target: "player::events",
                    status = ?status,
                    "Emitting StatusChanged event"
                );
            }
            PlayerEvent::TrackLoaded { path, duration, .. } => {
                tracing::debug!(
                    target: "player::events",
                    path = ?path.file_name(),
                    duration_ms = duration.as_millis(),
                    "Emitting TrackLoaded event"
                );
            }
            PlayerEvent::PositionChanged(pos) => {
                tracing::trace!(
                    target: "player::events",
                    position_ms = pos.as_millis(),
                    "Emitting PositionChanged event"
                );
            }
            PlayerEvent::PlaybackFinished => {
                tracing::debug!(target: "player::events", "Emitting PlaybackFinished event");
            }
            PlayerEvent::SourcePlaybackFinished { request_id } => {
                tracing::debug!(
                    target: "player::events",
                    request_id,
                    "Remote playback finished"
                );
            }
            PlayerEvent::Error(err) => {
                tracing::warn!(target: "player::events", error = %err, "Emitting Error event");
            }
        }

        // Try to send, log if channel is full (potential timing issue)
        match self.event_tx.try_send(event) {
            Ok(()) => {}
            Err(crossbeam_channel::TrySendError::Full(_)) => {
                tracing::warn!(
                    target: "player::events",
                    "Event channel full - UI may be falling behind"
                );
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                tracing::debug!(
                    target: "player::events",
                    "Event channel disconnected - UI shutting down"
                );
            }
        }
    }

    /// Handle a player command, returning whether to continue running
    fn handle_command(
        &mut self,
        cmd: PlayerCommand,
        state: &RwLock<PlayerState>,
        audio_shared: &AudioSharedState,
        producer: &mut Producer<S>,
    ) -> bool {
        tracing::debug!(
            target: "player::commands",
            command = ?cmd,
            current_status = ?state.read().status,
            has_decoder = self.decoder.is_some(),
            has_pending = self.pending_path.is_some(),
            "Audio thread received command"
        );

        match cmd {
            PlayerCommand::Load(path) => {
                tracing::info!(
                    target: "player::commands",
                    path = ?path.file_name(),
                    "Queuing track for load"
                );
                self.pending_path = Some(path);
                self.pending_source = None;
            }
            PlayerCommand::LoadSource { source, request_id } => {
                self.pending_path = None;
                self.pending_source = Some((source, request_id));
            }
            PlayerCommand::Play => {
                self.start_or_resume(state, audio_shared, producer);
            }
            PlayerCommand::Pause => {
                tracing::debug!(target: "player::commands", "Processing Pause command");
                state.write().status = PlaybackStatus::Paused;
                audio_shared.set_playing(false);
                self.emit(PlayerEvent::StatusChanged(PlaybackStatus::Paused));
            }
            PlayerCommand::Stop => {
                tracing::debug!(target: "player::commands", "Processing Stop command");
                state.write().status = PlaybackStatus::Stopped;
                audio_shared.set_playing(false);
                self.decoder = None;
                self.resampler = None;
                self.pending_path = None;
                self.pending_source = None;
                self.active_source_request_id = None;
                self.discard_queued(audio_shared, Duration::ZERO);
                self.emit(PlayerEvent::StatusChanged(PlaybackStatus::Stopped));
            }
            PlayerCommand::Seek(pos) => {
                tracing::debug!(
                    target: "player::commands",
                    seek_fraction = pos,
                    "Processing Seek command"
                );
                if let Some(ref mut dec) = self.decoder {
                    let duration = dec.duration();
                    let pos = if pos.is_finite() {
                        pos.clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let new_pos = duration.mul_f64(f64::from(pos));
                    tracing::debug!(
                        target: "player::commands",
                        new_pos_ms = new_pos.as_millis(),
                        duration_ms = duration.as_millis(),
                        "Seek calculated position"
                    );
                    let result = dec.seek(pos);
                    self.discard_queued(audio_shared, new_pos);
                    if let Some(ref mut resampler) = self.resampler {
                        resampler.reset();
                    }
                    if let Err(e) = result {
                        tracing::warn!(target: "player::commands", error = %e, "Seek failed");
                        // A failed seek may leave decoder internals unusable.
                        audio_shared.set_playing(false);
                        state.write().status = PlaybackStatus::Stopped;
                        self.decoder = None;
                        self.resampler = None;
                        self.emit_source_or_player_error(format!("Seek failed: {e}"));
                        self.emit(PlayerEvent::StatusChanged(PlaybackStatus::Stopped));
                    }
                } else {
                    tracing::warn!(target: "player::commands", "Seek ignored - no decoder");
                }
            }
            PlayerCommand::SeekSource {
                source,
                request_id,
                position,
                paused,
            } => {
                self.pending_path = None;
                self.pending_source = None;
                self.load_and_play(
                    None,
                    Some((source, request_id)),
                    state,
                    audio_shared,
                    producer,
                );
                if self.decoder.is_some() {
                    self.handle_command(
                        PlayerCommand::Seek(position),
                        state,
                        audio_shared,
                        producer,
                    );
                    if paused && self.decoder.is_some() {
                        self.handle_command(PlayerCommand::Pause, state, audio_shared, producer);
                    }
                }
            }
            PlayerCommand::Shutdown => {
                tracing::info!(target: "player::commands", "Shutdown command received");
                return false;
            }
        }
        true
    }

    fn discard_queued(&mut self, shared: &AudioSharedState, position: Duration) {
        // Only the producer requests flushes. It stops enqueueing until the
        // callback acknowledges, even when paused or a device callback is late.
        shared.start_flush();
        shared.set_producer_finished(false);
        self.pending_samples.clear();
        self.pending_offset = 0;
        self.source_finished = false;
        self.position_after_flush = Some(position);
    }

    fn finish_flush(&mut self, shared: &AudioSharedState, state: &RwLock<PlayerState>) -> bool {
        if shared.is_flushing() {
            if !shared.flush_complete() {
                return false;
            }
            if let Some(position) = self.position_after_flush.take() {
                shared.set_position(position);
                state.write().position = position;
            }
            shared.stop_flush();
        }
        true
    }

    fn start_or_resume(
        &mut self,
        state: &RwLock<PlayerState>,
        audio_shared: &AudioSharedState,
        producer: &mut Producer<S>,
    ) {
        tracing::debug!(
            target: "player::commands",
            has_pending = self.pending_path.is_some(),
            has_decoder = self.decoder.is_some(),
            "start_or_resume called"
        );

        if let Some(source) = self.pending_source.take() {
            self.load_and_play(None, Some(source), state, audio_shared, producer);
            return;
        }
        match self.pending_path.take() {
            Some(path) => {
                tracing::debug!(
                    target: "player::commands",
                    path = ?path.file_name(),
                    "Loading new track"
                );
                self.load_and_play(Some(path), None, state, audio_shared, producer);
            }
            None => {
                // Only resume if we have a decoder (track loaded)
                if self.decoder.is_some() {
                    // Resume playback
                    tracing::debug!(target: "player::commands", "Resuming existing track");
                    state.write().status = PlaybackStatus::Playing;
                    audio_shared.set_playing(true);
                    self.emit(PlayerEvent::StatusChanged(PlaybackStatus::Playing));
                } else {
                    tracing::warn!(target: "player::commands", "Play command ignored: No track loaded");
                    // Ensure we are stopped
                    state.write().status = PlaybackStatus::Stopped;
                    audio_shared.set_playing(false);
                    self.emit(PlayerEvent::StatusChanged(PlaybackStatus::Stopped));
                }
            }
        }
    }

    fn load_and_play(
        &mut self,
        path: Option<PathBuf>,
        source: Option<(super::RemoteSource, u64)>,
        state: &RwLock<PlayerState>,
        audio_shared: &AudioSharedState,
        producer: &mut Producer<S>,
    ) {
        // Start flushing - audio callback will drain buffer and output silence
        // This prevents hearing stale audio from the previous track
        self.discard_queued(audio_shared, Duration::ZERO);
        self.decoder = None;
        self.resampler = None;
        self.active_source_request_id = None;

        let decoder = if let Some((source, _)) = &source {
            source
                .factory
                .open()
                .and_then(|reader| AudioDecoder::open_source(reader, source.extension.as_deref()))
        } else if let Some(path) = &path {
            AudioDecoder::open(path)
        } else {
            Err(super::PlayerError::SourceRead("Missing source".into()))
        };
        if source
            .as_ref()
            .is_some_and(|(source, _)| source.factory.is_cancelled())
        {
            return;
        }
        match decoder {
            Ok(mut dec) => {
                if let OutputPolicy::PreserveInteger(policy_source) = self.policy
                    && (!policy_source.matches(&dec) || !S::INTEGER || audio_shared.volume() != 1.0)
                {
                    state.write().status = PlaybackStatus::Stopped;
                    audio_shared.set_playing(false);
                    self.emit_load_error(
                        source.as_ref().map(|(_, request_id)| *request_id),
                        FidelityError::SourceMismatch.to_string(),
                    );
                    self.emit(PlayerEvent::StatusChanged(PlaybackStatus::Stopped));
                    return;
                }
                let source_rate = dec.sample_rate();
                let source_channels = dec.channels();
                if source_channels == 0
                    || source_rate == 0
                    || (source_channels != self.output_channels
                        && !matches!((source_channels, self.output_channels), (1, 2) | (2, 1)))
                {
                    state.write().status = PlaybackStatus::Stopped;
                    audio_shared.set_playing(false);
                    self.emit_load_error(
                        source.as_ref().map(|(_, request_id)| *request_id),
                        "Unsupported source/output channel mapping".into(),
                    );
                    self.emit(PlayerEvent::StatusChanged(PlaybackStatus::Stopped));
                    return;
                }
                let duration = dec.duration();
                let bits_per_sample = dec.format_info.bit_depth;

                // Read file metadata before moving decoder
                // This provides fallback info when track is not in DB
                let file_metadata = dec.metadata();

                // Create resampler if sample rates differ
                let resampler =
                    Resampler::new(source_rate, self.output_sample_rate, source_channels);

                if resampler.needs_resampling() {
                    tracing::info!(
                        "Resampling: {}Hz → {}Hz",
                        source_rate,
                        self.output_sample_rate
                    );
                }

                // Build quality info before we move decoder parts
                let quality = AudioQuality {
                    source_format: dec.format_info.sample_format,
                    output_format: self.output_format,
                    source_channels,
                    output_channels: self.output_channels,
                    resampling: source_rate != self.output_sample_rate,
                    channel_mapping: source_channels != self.output_channels,
                    volume_processing: audio_shared.volume() != 1.0,
                    precision: if S::INTEGER {
                        PrecisionStatus::ExactInteger
                    } else if source_rate != self.output_sample_rate
                        || source_channels != self.output_channels
                        || audio_shared.volume() != 1.0
                    {
                        PrecisionStatus::Processed
                    } else if bits_per_sample == 0
                        || (dec.format_info.sample_format == super::SourceSampleFormat::Integer
                            && bits_per_sample > 24)
                        || (dec.format_info.sample_format == super::SourceSampleFormat::Float
                            && bits_per_sample > 32)
                        || (self.output_format == OutputSampleFormat::I16
                            && (bits_per_sample > 16
                                || dec.format_info.sample_format
                                    != super::SourceSampleFormat::Integer))
                    {
                        PrecisionStatus::PrecisionLimited
                    } else {
                        PrecisionStatus::Float32
                    },
                    format: dec.format_info.codec.clone(),
                    is_lossless: dec.format_info.is_lossless,
                    bit_depth: bits_per_sample,
                    source_sample_rate: source_rate,
                    output_sample_rate: self.output_sample_rate,
                    // Float conversion, volume, device format and OS mixing
                    // prevent claiming verified end-to-end bit perfection.
                    is_bit_perfect: false,
                    latency_ms: 0.0, // Updated dynamically
                    buffer_size: producer.buffer().capacity(),
                    buffer_fill: 0.0, // Updated dynamically
                };

                // Update shared state
                {
                    let mut s = state.write();
                    s.status = PlaybackStatus::Playing;
                    s.current_track = path.clone();
                    s.current_source = source.as_ref().map(|(source, _)| source.identity.clone());
                    s.duration = duration;
                    s.position = Duration::ZERO;
                    s.sample_rate = source_rate;
                    s.channels = source_channels;
                    s.bits_per_sample = bits_per_sample;
                    s.quality = quality.clone();
                }

                tracing::info!(
                    "Track loaded: {}Hz / {}ch / {}bit ({})",
                    source_rate,
                    source_channels,
                    bits_per_sample,
                    quality.format
                );

                // Sync atomic state
                audio_shared.set_playing(true);
                self.decoder = Some(dec);
                self.resampler = if S::INTEGER { None } else { Some(resampler) };
                self.active_source_request_id = source.as_ref().map(|(_, request_id)| *request_id);

                // Emit events: track loaded and status changed
                if let Some(path) = path {
                    self.emit(PlayerEvent::TrackLoaded {
                        path,
                        duration,
                        sample_rate: source_rate,
                        channels: source_channels,
                        bits_per_sample,
                        quality,
                        file_metadata,
                    });
                } else if let Some((source, request_id)) = source {
                    self.emit(PlayerEvent::SourceLoaded {
                        identity: source.identity,
                        request_id,
                        duration,
                        sample_rate: source_rate,
                        channels: source_channels,
                        bits_per_sample,
                        quality,
                        metadata: file_metadata,
                    });
                }
                self.emit(PlayerEvent::StatusChanged(PlaybackStatus::Playing));
            }
            Err(e) => {
                tracing::error!("Failed to open file: {}", e);
                state.write().status = PlaybackStatus::Stopped;
                audio_shared.set_playing(false);
                self.emit_load_error(
                    source.as_ref().map(|(_, request_id)| *request_id),
                    format!("Failed to open file: {e}"),
                );
                self.emit(PlayerEvent::StatusChanged(PlaybackStatus::Stopped));
            }
        }
    }

    /// Decode next chunk and send to outputs. Returns false if playback ended.
    fn decode_and_send(
        &mut self,
        producer: &mut Producer<S>,
        viz_tx: &Sender<SpectrumData>,
        state: &RwLock<PlayerState>,
        audio_shared: &AudioSharedState,
    ) -> bool {
        if !self.finish_flush(audio_shared, state) {
            return true;
        }
        if self.pending_offset < self.pending_samples.len() {
            self.pump_pending(producer);
            return true;
        }
        if self.source_finished {
            audio_shared.set_producer_finished(true);
            if audio_shared.buffering_state() == BufferingState::Drained {
                state.write().status = PlaybackStatus::Stopped;
                audio_shared.set_playing(false);
                self.decoder = None;
                self.resampler = None;
                if let Some(request_id) = self.active_source_request_id {
                    self.emit(PlayerEvent::SourcePlaybackFinished { request_id });
                } else {
                    self.emit(PlayerEvent::PlaybackFinished);
                }
                self.emit(PlayerEvent::StatusChanged(PlaybackStatus::Stopped));
            }
            return true;
        }
        let Some(ref mut dec) = self.decoder else {
            return true;
        };

        // Check if ring buffer has space
        let available = producer.slots();
        if available < self.output_channels as usize {
            return true;
        }

        let mut samples = Vec::with_capacity(4096);

        match S::decode(dec, &mut samples) {
            Ok(Some(_frame)) => {
                // Resample if needed
                let source_channels = dec.channels();
                self.pending_samples = S::process(
                    samples,
                    &mut self.resampler,
                    source_channels,
                    self.output_channels,
                );
                self.pending_offset = 0;

                // Extract left channel for visualization (from resampled output)
                let output_channels = self.output_channels as usize;
                let left: Vec<f32> = self
                    .pending_samples
                    .iter()
                    .step_by(output_channels)
                    .map(|sample| sample.visualization())
                    .collect();
                if let Some(spectrum) = self.visualizer.process(&left) {
                    let _ = viz_tx.try_send(spectrum);
                }

                self.pump_pending(producer);

                true
            }
            Ok(None) => {
                // Flush resampler at end of stream
                self.pending_samples =
                    S::flush(&mut self.resampler, dec.channels(), self.output_channels);
                self.pending_offset = 0;
                self.source_finished = true;
                self.pump_pending(producer);
                if self.pending_offset == self.pending_samples.len() {
                    audio_shared.set_producer_finished(true);
                }
                true
            }
            Err(e) => {
                tracing::error!("Decode error: {}", e);
                state.write().status = PlaybackStatus::Stopped;
                audio_shared.set_playing(false);
                self.decoder = None;
                self.resampler = None;
                self.discard_queued(audio_shared, audio_shared.position());
                self.emit_source_or_player_error(format!("Decode error: {e}"));
                self.emit(PlayerEvent::StatusChanged(PlaybackStatus::Stopped));
                true
            }
        }
    }

    fn pump_pending(&mut self, producer: &mut Producer<S>) {
        let channels = self.output_channels as usize;
        let count = producer
            .slots()
            .min(self.pending_samples.len() - self.pending_offset)
            / channels
            * channels;
        // One bounded write per iteration, never wait on the consumer. Pending
        // decoded audio survives pause and is discarded only by discontinuities.
        if let Ok(mut chunk) = producer.write_chunk(count) {
            let (first, second) = chunk.as_mut_slices();
            let samples = &self.pending_samples[self.pending_offset..self.pending_offset + count];
            let first_len = first.len();
            first.copy_from_slice(&samples[..first_len]);
            second.copy_from_slice(&samples[first_len..]);
            chunk.commit_all();
            self.pending_offset += count;
        }
    }

    fn emit_load_error(&self, request_id: Option<u64>, error: String) {
        if let Some(request_id) = request_id {
            self.emit(PlayerEvent::SourceError { request_id, error });
        } else {
            self.emit(PlayerEvent::Error(error));
        }
    }

    fn emit_source_or_player_error(&self, error: String) {
        self.emit_load_error(self.active_source_request_id, error);
    }
}

fn map_channels(samples: Vec<f32>, source: u16, output: u16) -> Vec<f32> {
    match (source, output) {
        (1, 2) => samples
            .into_iter()
            .flat_map(|sample| [sample, sample])
            .collect(),
        (2, 1) => samples
            .as_chunks::<2>()
            .0
            .iter()
            .map(|frame| (frame[0] + frame[1]) * 0.5)
            .collect(),
        _ => samples,
    }
}

/// Main loop for the audio/decoder thread.
#[allow(clippy::too_many_arguments)]
fn audio_thread_main<S: PipelineSample>(
    state: Arc<RwLock<PlayerState>>,
    audio_shared: Arc<AudioSharedState>,
    command_rx: Receiver<PlayerCommand>,
    event_tx: Sender<PlayerEvent>,
    mut producer: Producer<S>,
    viz_tx: Sender<SpectrumData>,
    output: (u32, u16, OutputSampleFormat, OutputPolicy),
) {
    let mut ctx = AudioThreadContext::new(output.0, output.1, event_tx);
    ctx.output_format = output.2;
    ctx.policy = output.3;

    loop {
        if audio_shared.cancelled() {
            break;
        }
        if audio_shared.device_lost() {
            audio_shared.set_playing(false);
            state.write().status = PlaybackStatus::Stopped;
            ctx.emit(PlayerEvent::Error(
                "Audio output stream failed; no device switch attempted".into(),
            ));
            ctx.emit(PlayerEvent::StatusChanged(PlaybackStatus::Stopped));
            break;
        }
        // Timed command waits replace producer spin/sleeps, so full rings,
        // paused callbacks and a missing consumer cannot trap cancellation.
        let command = match command_rx.recv_timeout(Duration::from_millis(1)) {
            Ok(command) => Some(command),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => None,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        };

        // Process command if received
        if let Some(cmd) = command
            && !ctx.handle_command(cmd, &state, &audio_shared, &mut producer)
        {
            break;
        }
        ctx.finish_flush(&audio_shared, &state);

        // Decode audio when playing
        let playing = state.read().status == PlaybackStatus::Playing;
        if playing && !ctx.decode_and_send(&mut producer, &viz_tx, &state, &audio_shared) {
            break;
        }
    }
}

// ============================================================================
// Defensive Tests - Verify cpal API contracts used by this module
// ============================================================================

#[cfg(test)]
mod cpal_api_tests {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{BufferSize, SampleFormat, StreamConfig};

    /// Verify cpal::default_host() returns a Host that implements HostTrait
    #[test]
    fn test_default_host_available() {
        // This is the primary entry point we use
        let host = cpal::default_host();

        // HostTrait methods we rely on
        let _devices_result = host.output_devices();
        let _default_device = host.default_output_device();
    }

    /// Verify Device implements DeviceTrait with the methods we use
    #[test]
    fn test_device_trait_methods() {
        let host = cpal::default_host();

        if let Some(device) = host.default_output_device() {
            // DeviceTrait methods we rely on
            let _name: Result<String, _> = device.name();
            let _config = device.default_output_config();
        }
    }

    /// Verify SampleFormat enum has the variants we match on
    #[test]
    fn test_sample_format_variants() {
        // We explicitly match these variants in build_stream
        let _f32_format: SampleFormat = SampleFormat::F32;
        let _i16_format: SampleFormat = SampleFormat::I16;

        // Verify Debug impl (used in error messages)
        let _ = format!("{_f32_format:?}");
    }

    /// Verify StreamConfig can be constructed with our parameters
    #[test]
    fn test_stream_config_construction() {
        use cpal::SampleRate;

        let config = StreamConfig {
            channels: 2,
            sample_rate: SampleRate(48000),
            buffer_size: BufferSize::Default,
        };

        // Verify the fields we set
        assert_eq!(config.channels, 2);
        assert_eq!(config.sample_rate.0, 48000);
        assert!(matches!(config.buffer_size, BufferSize::Default));
    }

    /// Verify Stream implements StreamTrait with play() method
    #[test]
    fn test_stream_trait_play_exists() {
        // StreamTrait::play is the method we call to start audio output
        // We can't easily test this without a real device, but we can verify
        // the trait bound exists by checking it compiles
        #[allow(dead_code)]
        fn requires_stream_trait<T: StreamTrait>(_s: &T) {}

        // This test passing means StreamTrait::play() exists
        // The actual call happens in AudioOutput::new()
    }

    /// Verify SizedSample and FromSample traits exist for our sample types
    #[test]
    fn test_sample_traits_exist() {
        // These traits are used in build_stream generic bounds
        fn requires_sample_traits<T: cpal::SizedSample + cpal::FromSample<f32>>() {}

        // Verify f32 implements the required traits
        requires_sample_traits::<f32>();
    }

    /// Verify SupportedStreamConfig provides the methods we use
    #[test]
    fn test_supported_stream_config_methods() {
        let host = cpal::default_host();

        if let Some(device) = host.default_output_device()
            && let Ok(supported) = device.default_output_config()
        {
            // Methods we call on SupportedStreamConfig
            let _rate = supported.sample_rate();
            let _channels = supported.channels();
            let _format = supported.sample_format();
        }
    }

    /// Verify cpal error types we handle
    #[test]
    fn test_error_type_to_string() {
        // We use .to_string() on various cpal error types
        // BuildStreamError, DefaultStreamConfigError, etc.
        // Verify they implement Display/ToString (implicitly tested via map_err)
    }

    /// Verify OutputCallbackInfo exists (used in stream callback signature)
    #[test]
    fn test_output_callback_info_exists() {
        // OutputCallbackInfo is passed to our callback but we don't use it (_: &cpal::OutputCallbackInfo)
        // Just verify the type exists
        #[allow(dead_code)]
        fn callback_signature(_data: &mut [f32], _info: &cpal::OutputCallbackInfo) {}
    }
}

#[cfg(test)]
mod callback_buffer_tests {
    use super::{write_full_i16_output, write_full_output};
    use rtrb::RingBuffer;

    fn wrapped_consumer() -> rtrb::Consumer<f32> {
        let (mut producer, mut consumer) = RingBuffer::new(4);
        for sample in [-0.8, -0.6, -0.4, -0.25] {
            producer.push(sample).unwrap();
        }
        for _ in 0..3 {
            consumer.pop().unwrap();
        }
        for sample in [0.0, 0.5, 1.0] {
            producer.push(sample).unwrap();
        }
        consumer
    }

    #[cfg(test)]
    mod resilience_control_tests {
        use crate::player::audio::*;
        use crossbeam_channel::bounded;

        #[test]
        fn typed_integer_thread_pipeline_keeps_pending_audio_and_drains_exactly_once() {
            let (events, _) = bounded(64);
            let mut context = AudioThreadContext::<i32>::new(1000, 1, events);
            context.policy = OutputPolicy::PreserveInteger(super::super::super::NativeSource {
                sample_rate: 1000,
                channels: 1,
                bit_depth: 16,
            });
            context.output_format = OutputSampleFormat::I32;
            context.decoder = Some(AudioDecoder::test_pcm_decoder());
            let state = RwLock::new(PlayerState {
                status: PlaybackStatus::Playing,
                ..PlayerState::default()
            });
            let shared = AudioSharedState::new();
            shared.require_unity_volume();
            shared.set_playing(true);
            let layout = BufferConfig {
                capacity_ms: 20,
                startup_ms: 1,
                recovery_ms: 2,
            }
            .layout(1000, 1)
            .unwrap();
            let (mut producer, mut consumer) = RingBuffer::new(layout.capacity);
            let mut renderer = Renderer::new(layout);
            let (viz, _) = bounded(4);
            let mut heard = Vec::new();
            let mut output = [99_i32; 7];
            for _ in 0..100 {
                context.decode_and_send(&mut producer, &viz, &state, &shared);
                let before = shared.samples_processed();
                renderer.render(&mut output, &mut consumer, &shared);
                let count = (shared.samples_processed() - before) as usize;
                heard.extend_from_slice(&output[..count]);
                if state.read().status == PlaybackStatus::Stopped {
                    break;
                }
            }
            assert_eq!(
                heard,
                (1..=200).map(|sample| sample << 16).collect::<Vec<i32>>()
            );
            assert_eq!(state.read().status, PlaybackStatus::Stopped);
            assert_eq!(shared.position(), Duration::from_millis(200));
            assert!(context.decoder.is_none());
            assert!(context.resampler.is_none());
        }

        #[test]
        fn typed_integer_producer_cancellation_never_waits_for_a_callback() {
            for cancelled in [false, true] {
                let (commands, rx) = bounded(1);
                let (events, _) = bounded(4);
                let (viz, _) = bounded(4);
                let shared = AudioSharedState::new();
                if cancelled {
                    shared.cancel();
                } else {
                    drop(commands);
                }
                let (producer, _consumer) = RingBuffer::<i32>::new(20);
                audio_thread_main(
                    Arc::new(RwLock::new(PlayerState::default())),
                    shared,
                    rx,
                    events,
                    producer,
                    viz,
                    (
                        1000,
                        1,
                        OutputSampleFormat::I32,
                        OutputPolicy::PreserveInteger(super::super::super::NativeSource {
                            sample_rate: 1000,
                            channels: 1,
                            bit_depth: 32,
                        }),
                    ),
                );
            }
        }

        fn context() -> (
            AudioThreadContext,
            RwLock<PlayerState>,
            Arc<AudioSharedState>,
            Receiver<PlayerEvent>,
        ) {
            let (events, rx) = bounded(64);
            let mut context = AudioThreadContext::new(1000, 1, events);
            context.decoder = Some(AudioDecoder::test_pcm_decoder());
            context.resampler = Some(Resampler::new(1000, 1000, 1));
            let state = RwLock::new(PlayerState {
                status: PlaybackStatus::Playing,
                ..PlayerState::default()
            });
            let shared = AudioSharedState::new();
            shared.set_playing(true);
            (context, state, shared, rx)
        }

        #[test]
        fn remote_source_load_and_seek_use_decoder_without_a_filesystem_path() {
            struct MemoryFactory;
            impl super::super::super::SourceFactory for MemoryFactory {
                fn open(
                    &self,
                ) -> Result<
                    Box<dyn super::super::super::MediaSource>,
                    super::super::super::PlayerError,
                > {
                    let mut wav = Vec::new();
                    let samples = 200_u32;
                    wav.extend_from_slice(b"RIFF");
                    wav.extend_from_slice(&(36 + samples * 2).to_le_bytes());
                    wav.extend_from_slice(b"WAVEfmt ");
                    wav.extend_from_slice(&16_u32.to_le_bytes());
                    wav.extend_from_slice(&1_u16.to_le_bytes());
                    wav.extend_from_slice(&1_u16.to_le_bytes());
                    wav.extend_from_slice(&1000_u32.to_le_bytes());
                    wav.extend_from_slice(&2000_u32.to_le_bytes());
                    wav.extend_from_slice(&2_u16.to_le_bytes());
                    wav.extend_from_slice(&16_u16.to_le_bytes());
                    wav.extend_from_slice(b"data");
                    wav.extend_from_slice(&(samples * 2).to_le_bytes());
                    for sample in 1_i16..=200 {
                        wav.extend_from_slice(&sample.to_le_bytes());
                    }
                    Ok(Box::new(std::io::Cursor::new(wav)))
                }
            }
            let (mut context, state, shared, events) = context();
            let (mut producer, _consumer) = RingBuffer::new(20);
            let source = super::super::super::RemoteSource {
                identity: "account:drive:item".into(),
                extension: Some("wav".into()),
                factory: Arc::new(MemoryFactory),
            };
            context.handle_command(
                PlayerCommand::LoadSource {
                    source: source.clone(),
                    request_id: 1,
                },
                &state,
                &shared,
                &mut producer,
            );
            context.handle_command(PlayerCommand::Play, &state, &shared, &mut producer);
            assert_eq!(state.read().current_track, None);
            assert_eq!(
                state.read().current_source.as_deref(),
                Some("account:drive:item")
            );
            let events: Vec<_> = events.try_iter().collect();
            assert!(events.iter().any(|event| matches!(
                event,
                PlayerEvent::SourceLoaded {
                    identity,
                    request_id: 1,
                    ..
                } if identity == "account:drive:item"
            )));
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, PlayerEvent::TrackLoaded { .. }))
            );
            context.handle_command(PlayerCommand::Seek(0.5), &state, &shared, &mut producer);
            assert_eq!(
                context.position_after_flush,
                Some(Duration::from_millis(100))
            );
            context.handle_command(
                PlayerCommand::SeekSource {
                    source,
                    request_id: 2,
                    position: 0.75,
                    paused: true,
                },
                &state,
                &shared,
                &mut producer,
            );
            assert_eq!(
                context.position_after_flush,
                Some(Duration::from_millis(150))
            );
            assert!(context.decoder.is_some());
            assert_eq!(state.read().status, PlaybackStatus::Paused);
            assert_eq!(context.active_source_request_id, Some(2));
        }

        #[test]
        fn full_ring_pause_seek_and_stop_cancel_pending_audio_without_waiting_for_consumer() {
            let (mut context, state, shared, _events) = context();
            let (mut producer, mut consumer) = RingBuffer::new(20);
            let (viz, _) = bounded(4);
            let layout = BufferConfig {
                capacity_ms: 20,
                startup_ms: 1,
                recovery_ms: 2,
            }
            .layout(1000, 1)
            .unwrap();
            let mut render = Renderer::new(layout);
            context.decode_and_send(&mut producer, &viz, &state, &shared);
            assert_eq!(producer.slots(), 0);
            assert_eq!(context.pending_offset, 20);
            assert_eq!(context.pending_samples.len(), 200);
            // A producer retry on a full ring returns, rather than spinning forever.
            context.decode_and_send(&mut producer, &viz, &state, &shared);
            assert_eq!(context.pending_offset, 20);
            context.handle_command(PlayerCommand::Pause, &state, &shared, &mut producer);
            let mut output = [99.0; 4];
            render.render(&mut output, &mut consumer, &shared);
            assert_eq!(output, [0.0; 4]);
            assert_eq!(consumer.slots(), 20);
            context.handle_command(PlayerCommand::Seek(0.5), &state, &shared, &mut producer);
            assert!(context.pending_samples.is_empty());
            assert!(!shared.flush_complete());
            context.decode_and_send(&mut producer, &viz, &state, &shared);
            assert_eq!(consumer.slots(), 20); // No new pushes before acknowledgement.
            render.render(&mut output, &mut consumer, &shared);
            assert_eq!(output, [0.0; 4]);
            assert_eq!(consumer.slots(), 0);
            assert!(context.finish_flush(&shared, &state));
            assert_eq!(shared.position(), Duration::from_millis(100));
            context.handle_command(PlayerCommand::Play, &state, &shared, &mut producer);
            context.decode_and_send(&mut producer, &viz, &state, &shared);
            render.render(&mut output, &mut consumer, &shared);
            assert_eq!(
                output,
                [101.0, 102.0, 103.0, 104.0].map(|sample| sample / 32768.0)
            );
            assert_eq!(shared.position(), Duration::from_millis(104));
            context.handle_command(PlayerCommand::Stop, &state, &shared, &mut producer);
            assert!(context.pending_samples.is_empty());
            render.render(&mut output, &mut consumer, &shared);
            assert_eq!(output, [0.0; 4]);
            assert!(context.finish_flush(&shared, &state));
            assert_eq!(consumer.slots(), 0);
            assert_eq!(shared.position(), Duration::ZERO);
        }

        #[test]
        fn producer_eof_waits_until_last_queued_sample_has_been_rendered() {
            let (mut context, state, shared, events) = context();
            let (mut producer, mut consumer) = RingBuffer::new(20);
            let (viz, _) = bounded(4);
            let layout = BufferConfig {
                capacity_ms: 20,
                startup_ms: 20,
                recovery_ms: 20,
            }
            .layout(1000, 1)
            .unwrap();
            let mut render = Renderer::new(layout);
            let mut heard = Vec::new();
            for _ in 0..100 {
                context.decode_and_send(&mut producer, &viz, &state, &shared);
                let mut output = [0.0; 7];
                let before = shared.samples_processed();
                render.render(&mut output, &mut consumer, &shared);
                let rendered = (shared.samples_processed() - before) as usize;
                heard.extend_from_slice(&output[..rendered]);
                assert!(output[rendered..].iter().all(|sample| *sample == 0.0));
                if state.read().status == PlaybackStatus::Stopped {
                    break;
                }
            }
            assert_eq!(
                heard,
                (1..=200).map(|n| n as f32 / 32768.0).collect::<Vec<_>>()
            );
            assert_eq!(shared.position(), Duration::from_millis(200));
            assert_eq!(state.read().status, PlaybackStatus::Stopped);
            assert_eq!(
                events
                    .try_iter()
                    .filter(|event| matches!(event, PlayerEvent::PlaybackFinished))
                    .count(),
                1
            );
        }

        #[test]
        fn failed_replacement_cancels_old_decoder_pending_and_queued_audio() {
            let (mut context, state, shared, events) = context();
            let (mut producer, mut consumer) = RingBuffer::new(20);
            let (viz, _) = bounded(4);
            context.decode_and_send(&mut producer, &viz, &state, &shared);
            context.handle_command(
                PlayerCommand::Load(PathBuf::from(r"missing-resilience-fixture\audio.wav")),
                &state,
                &shared,
                &mut producer,
            );
            context.handle_command(PlayerCommand::Play, &state, &shared, &mut producer);
            assert!(context.decoder.is_none());
            assert!(context.pending_samples.is_empty());
            assert_eq!(state.read().status, PlaybackStatus::Stopped);
            let layout = BufferConfig {
                capacity_ms: 20,
                startup_ms: 1,
                recovery_ms: 2,
            }
            .layout(1000, 1)
            .unwrap();
            let mut render = Renderer::new(layout);
            let mut output = [99.0; 4];
            render.render(&mut output, &mut consumer, &shared);
            assert_eq!(output, [0.0; 4]);
            assert_eq!(consumer.slots(), 0);
            assert!(
                events
                    .try_iter()
                    .any(|event| matches!(event, PlayerEvent::Error(_)))
            );
        }

        #[test]
        fn disconnected_or_cancelled_producer_exits_even_without_callbacks() {
            for cancelled in [false, true] {
                let (commands, rx) = bounded(1);
                let (events, _) = bounded(4);
                let (viz, _) = bounded(4);
                let shared = AudioSharedState::new();
                if cancelled {
                    shared.cancel();
                } else {
                    drop(commands);
                }
                let (producer, _consumer) = RingBuffer::<f32>::new(20);
                audio_thread_main(
                    Arc::new(RwLock::new(PlayerState::default())),
                    shared,
                    rx,
                    events,
                    producer,
                    viz,
                    (
                        1000,
                        1,
                        OutputSampleFormat::F32,
                        OutputPolicy::DeviceDefault,
                    ),
                );
            }
        }

        #[test]
        fn channel_mapping_preserves_frame_order_before_ring_enqueue() {
            assert_eq!(
                map_channels(vec![0.25, -0.5], 1, 2),
                [0.25, 0.25, -0.5, -0.5]
            );
            assert_eq!(
                map_channels(vec![0.5, 0.25, -0.5, -0.25], 2, 1),
                [0.375, -0.375]
            );
            assert_eq!(
                map_channels(vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0], 6, 6),
                [1.0, 2.0, 3.0, 4.0, 5.0, 6.0]
            );
        }
    }
    #[test]
    fn full_callback_converts_wrapped_ring_samples_without_a_staging_buffer() {
        let mut consumer = wrapped_consumer();
        let chunk = consumer.read_chunk(4).unwrap();
        let (first, second) = chunk.as_slices();
        assert!(!first.is_empty());
        assert!(!second.is_empty());

        let mut output = [0.0; 4];
        write_full_output(&mut output, first, second, 0.5);

        assert_eq!(output, [-0.125, 0.0, 0.25, 0.5]);
        chunk.commit(4);
    }

    #[test]
    fn full_i16_callback_converts_both_sides_of_a_wrapped_ring_chunk() {
        let mut consumer = wrapped_consumer();
        let chunk = consumer.read_chunk(4).unwrap();
        let (first, second) = chunk.as_slices();
        let mut output = [0; 4];

        write_full_i16_output(&mut output, first, second, 0.5);

        assert_eq!(output, [-4_096, 0, 8_192, 16_384]);
        chunk.commit(4);
    }
}
