//! Audio playback and media controls handlers.
//!
//! # Control Flow
//!
//! All player commands flow through `handle_player()` which delegates to
//! internal helper functions. This ensures consistent behavior regardless
//! of entry point (UI button, keyboard shortcut, or OS media keys).
//!
//! # Event-Driven State Synchronization
//!
//! The audio thread runs asynchronously. Instead of polling `player.state()`,
//! we use an event-driven model:
//!
//! 1. UI sends commands (Play, Pause, etc.) to the audio thread
//! 2. Audio thread processes commands and emits `PlayerEvent`s
//! 3. UI receives events via `PlayerTick` and updates state
//!
//! This ensures the UI always reflects the *actual* state from the audio thread,
//! with no race conditions or stale data.
//!
//! # Debugging
//!
//! To trace the command → event flow, enable these log targets:
//!
//! ```powershell
//! # PowerShell
//! $env:RUST_LOG="player::events=debug,ui::commands=debug,ui::events=debug"
//! .\target\release\music-minder.exe
//!
//! # Or for all debug output:
//! $env:RUST_LOG="debug"; .\target\release\music-minder.exe
//! ```
//!
//! Log targets used in this module:
//! - `ui::commands` — Logs when `do_play()`, `do_pause()`, etc. are called
//! - `ui::events` — Logs when `PlayerEvent`s are received and processed
//!
//! See also: `player::events` in `src/player/audio.rs` for emission side.
//!
//! See `docs/ARCHITECTURE.md` for the full control flow diagram.

use iced::Task;
use std::path::PathBuf;

use crate::player::{self, Player, PlayerEvent};

use super::super::messages::Message;
use super::super::state::LoadedState;
use super::resolve_cover_art_task;

// ============================================================================
// Main message handler
// ============================================================================

/// Handle player-related messages.
///
/// All player commands (UI, keyboard, OS media keys) flow through here.
/// MediaControlCommand is converted to the equivalent action and uses
/// the same code path as direct UI messages.
pub fn handle_player(s: &mut LoadedState, msg: Message) -> Task<Message> {
    let requires_planning = s.output.requires_planning();
    let status = if requires_planning
        && matches!(
            msg,
            Message::PlayerToggle
                | Message::MediaControlCommand(player::MediaControlCommand::Toggle)
        ) {
        s.player
            .as_ref()
            .map(|player| player.state().status)
            .unwrap_or(s.player_state.status)
    } else {
        s.player_state.status
    };
    let msg = normalize_player_message(msg, status, requires_planning);
    if matches!(msg, Message::PlayerVolumeChanged(_)) {
        s.cloud.supersede_preparation();
    }
    if !matches!(
        msg,
        Message::PlayerTick
            | Message::PlayerVisualizationTick
            | Message::PlayerEvent(_)
            | Message::MediaControlPoll
    ) {
        s.output.supersede();
    }
    if s.output.requires_planning() {
        if let Message::PlayerPlayTrack(index) = msg {
            let Some(track) = s.tracks.get(index) else {
                return Task::none();
            };
            let mut queue = player::PlayQueue::new();
            queue.add(player::QueueItem::from_path(PathBuf::from(&track.path)));
            queue.skip_forward();
            return super::super::output::prepare(s, queue);
        }
        if matches!(msg, Message::PlayerShuffleRandom) {
            use rand::seq::SliceRandom;
            let mut indices: Vec<_> = (0..s.tracks.len()).collect();
            indices.shuffle(&mut rand::rng());
            let mut queue = player::PlayQueue::new();
            for index in indices.into_iter().take(25) {
                queue.add(player::QueueItem::from_path(PathBuf::from(
                    &s.tracks[index].path,
                )));
            }
            queue.skip_forward();
            return super::super::output::prepare(s, queue);
        }
        if let Some(player) = &s.player {
            let resume = matches!(msg, Message::PlayerPlay)
                && player.state().status == player::PlaybackStatus::Paused;
            let restart_previous = matches!(msg, Message::PlayerPrevious)
                && player.state().position > std::time::Duration::from_secs(3);
            if !resume
                && !restart_previous
                && let Some(queue) = super::super::output::navigation(player.queue(), &msg)
            {
                return if matches!(msg, Message::PlayerPlay) {
                    super::super::output::prepare(s, queue)
                } else {
                    super::super::output::prepare_navigation(s, queue)
                };
            }
        }
        if s.player.is_none() {
            if let Message::PlayerVolumeChanged(volume) = msg {
                if volume.is_finite() {
                    s.player_state.volume = volume.clamp(0.0, 1.0);
                }
            } else if !matches!(msg, Message::PlayerTick | Message::PlayerVisualizationTick) {
                s.status_message = "Choose a track first; preserve-integer output is opened only after source planning.".into();
            }
            return Task::none();
        }
    }
    if matches!(
        msg,
        Message::PlayerStop
            | Message::PlayerNext
            | Message::PlayerPrevious
            | Message::QueueJumpTo(_)
            | Message::QueueClear
            | Message::PlayerSelectDevice(_)
            | Message::MediaControlCommand(
                player::MediaControlCommand::Stop
                    | player::MediaControlCommand::Next
                    | player::MediaControlCommand::Previous
            )
    ) {
        s.cloud.supersede_preparation();
    }
    if matches!(
        msg,
        Message::PlayerPlayTrack(_) | Message::PlayerShuffleRandom
    ) {
        s.cloud.cancel_playback();
        s.cloud.current = None;
    }
    // Log entry to diagnose if handler is being reached
    let is_tick = matches!(msg, Message::PlayerTick);
    if !is_tick {
        tracing::debug!(target: "ui::handler", message = ?msg, "handle_player entered");
    }

    // Ensure player is initialized
    s.ensure_player();

    // Take the player out temporarily to avoid borrow conflicts
    let Some(mut player) = s.player.take() else {
        tracing::error!(target: "ui::handler", "Player is None! Cannot handle message");
        s.status_message = "Audio output not available".to_string();
        return Task::none();
    };

    let result = handle_player_inner(&mut player, s, msg);

    // Put the player back
    s.player = Some(player);

    result
}

/// Inner handler with player borrowed separately from state.
fn handle_player_inner(player: &mut Player, s: &mut LoadedState, msg: Message) -> Task<Message> {
    match msg {
        // OS media control commands - dispatch to same handlers as UI
        Message::MediaControlCommand(cmd) => match cmd {
            player::MediaControlCommand::Play => do_play(player, s),
            player::MediaControlCommand::Pause => do_pause(player, s),
            player::MediaControlCommand::Toggle => do_toggle(player, s),
            player::MediaControlCommand::Stop => do_stop(player, s),
            player::MediaControlCommand::Next => do_next(player, s),
            player::MediaControlCommand::Previous => do_previous(player, s),
            player::MediaControlCommand::Seek(duration) => do_seek_absolute(player, s, duration),
            player::MediaControlCommand::SeekRelative(dir) => do_seek_relative(player, s, dir),
        },

        // UI messages - use same helpers
        Message::PlayerPlay => {
            // Simplified Play logic:
            // 1. If we have a track loaded (Paused), resume it.
            // 2. If we are Stopped but have a current track in queue, play it.
            // 3. If no current track but queue has items, start from top.
            // 4. Otherwise, warn.

            let status = s.player_state.status;
            let queue_has_current = player.queue().current().is_some();
            let queue_has_items = !player.queue().is_empty();

            tracing::debug!(target: "ui::commands", "PlayerPlay: status={:?}, queue_has_current={}, queue_has_items={}", status, queue_has_current, queue_has_items);

            if status == crate::player::PlaybackStatus::Paused {
                do_play(player, s);
            } else if queue_has_current {
                // Stopped but have a current track - reload and play
                if let Err(e) = player.play_current() {
                    s.status_message = format!("Play error: {e}");
                } else {
                    on_track_changed(player, s);
                }
            } else if queue_has_items {
                // Start from the top of the queue
                if let Err(e) = player.skip_forward() {
                    s.status_message = format!("Play error: {e}");
                } else {
                    on_track_changed(player, s);
                }
            } else {
                s.status_message = "Queue is empty. Add tracks or use Shuffle.".to_string();
            }
        }

        Message::PlayerPause => do_pause(player, s),
        Message::PlayerToggle => do_toggle(player, s),
        Message::PlayerStop => do_stop(player, s),
        Message::PlayerNext => do_next(player, s),
        Message::PlayerPrevious => do_previous(player, s),

        // Seek preview - just update UI display, no audio seek yet
        Message::PlayerSeekPreview(pos) => {
            tracing::trace!(
                target: "ui::seek",
                preview_pos = pos,
                current_pos_ms = s.player_state.position.as_millis(),
                duration_ms = s.player_state.duration.as_millis(),
                "Seek preview started/updated"
            );
            s.seek_preview = Some(pos);
        }

        // Seek release - perform actual seek using stored preview position, then clear preview
        Message::PlayerSeekRelease => {
            if let Some(pos) = s.seek_preview.take() {
                tracing::debug!(
                    target: "ui::seek",
                    seek_to = pos,
                    duration_ms = s.player_state.duration.as_millis(),
                    "Seek release - performing actual seek"
                );
                do_seek(player, s, pos);
            } else {
                tracing::warn!(target: "ui::seek", "Seek release called but no preview position set");
            }
        }

        Message::PlayerVolumeChanged(vol) => {
            tracing::debug!(
                target: "ui::volume",
                old_volume = s.player_state.volume,
                new_volume = vol,
                "Volume changed"
            );
            if let Err(error) = player.try_set_volume(vol) {
                s.status_message = format!(
                    "Volume unchanged: {error}. Native output requires 100%; select Device default and reload before changing gain."
                );
            } else {
                s.player_state.volume = player.volume();
            }
        }

        Message::PlayerPlayTrack(idx) => {
            return play_track_at_index(player, s, idx);
        }

        Message::PlayerQueueTrack(idx) => {
            if let Some(track) = s.tracks.get(idx) {
                let path = PathBuf::from(&track.path);
                player.queue_file(path);
                s.status_message = format!("Queued: {}", track.title);
            }
        }

        Message::PlayerShuffleRandom => {
            shuffle_random_tracks(player, s);
        }

        Message::PlayerTick => {
            // Increment animation tick for spinners and other subtle animations
            s.animation_tick = s.animation_tick.wrapping_add(1);

            // Check if diagnostics animation is complete and we have pending results
            if s.diagnostics_pending.is_some() {
                let elapsed = s.animation_tick.wrapping_sub(s.diagnostics_started_tick);
                // 7 phases × 90 ticks each = 630 ticks minimum
                if elapsed >= 630 {
                    // Commit pending results to final state
                    s.diagnostics = s.diagnostics_pending.take();
                    s.diagnostics_loading = false;
                }
            }

            // === PHASE 1: Poll events from audio thread ===
            let events = player.poll_events();
            let event_count = events.len();

            // Log tick with full context for debugging timing issues
            tracing::debug!(
                target: "ui::tick",
                tick_events = event_count,
                ui_status = ?s.player_state.status,
                ui_pos_ms = s.player_state.position.as_millis(),
                ui_dur_ms = s.player_state.duration.as_millis(),
                seek_preview = ?s.seek_preview,
                "PlayerTick start"
            );

            let mut tasks: Vec<Task<Message>> = Vec::new();
            for event in events {
                tasks.push(handle_player_event(event, player, s));
            }

            // === PHASE 2: Sync state from player (source of truth) ===
            // This happens AFTER events so we have the latest state
            let real_state = player.state();

            // Log any desyncs we detect and fix
            if s.player_state.status != real_state.status {
                tracing::warn!(
                    target: "ui::sync",
                    ui_status = ?s.player_state.status,
                    real_status = ?real_state.status,
                    "Fixed status desync"
                );
            }
            if s.player_state.duration != real_state.duration {
                tracing::warn!(
                    target: "ui::sync",
                    ui_dur_ms = s.player_state.duration.as_millis(),
                    real_dur_ms = real_state.duration.as_millis(),
                    "Fixed duration desync"
                );
            }
            // Log position drift if significant (>100ms) and not seeking
            if s.seek_preview.is_none() {
                let pos_diff = s.player_state.position.abs_diff(real_state.position);
                if pos_diff > std::time::Duration::from_millis(100) {
                    tracing::debug!(
                        target: "ui::sync",
                        ui_pos_ms = s.player_state.position.as_millis(),
                        real_pos_ms = real_state.position.as_millis(),
                        diff_ms = pos_diff.as_millis(),
                        "Position drift detected"
                    );
                }
            }

            s.player_state = real_state;
            if s.playback_telemetry.is_none() || s.animation_tick.is_multiple_of(15) {
                s.playback_telemetry = player
                    .audio_shared()
                    .map(|shared| super::super::playback_health::PlaybackTelemetry::sample(shared));
            }
            if s.active_pane == super::super::state::ActivePane::PlaybackHealth
                && !s.playback_classification_pending
                && (s.playback_report.is_none() || s.animation_tick.is_multiple_of(60))
                && let Some(telemetry) = &s.playback_telemetry
            {
                s.playback_classification_pending = true;
                tasks.push(super::super::playback_health::classify_snapshot_task(
                    telemetry.observations.clone(),
                ));
            }
            if !s.output.is_pending() {
                auto_queue_if_needed(player, s);
            }

            // === PHASE 3: Update visualization if playing ===
            if s.player_state.status == crate::player::PlaybackStatus::Playing
                && let Some(viz) = player.visualization()
            {
                s.visualization = viz;
            }

            // === PHASE 4: Poll media controls ===
            // IMPORTANT: Process commands directly here, NOT via handle_player()
            // to avoid re-entrancy issues (player is already borrowed)
            let commands: Vec<_> = s
                .media_controls
                .as_ref()
                .map(|mc| {
                    let mut cmds = Vec::new();
                    while let Some(cmd) = mc.try_recv_command() {
                        cmds.push(cmd);
                    }
                    cmds
                })
                .unwrap_or_default();

            // Process commands directly using the already-borrowed player
            for cmd in commands {
                tracing::debug!(target: "ui::media_control", command = ?cmd, "Processing media control");
                if s.output.requires_planning() {
                    tasks.push(Task::done(Message::MediaControlCommand(cmd)));
                    continue;
                }
                match cmd {
                    player::MediaControlCommand::Play => {
                        do_play(player, s);
                    }
                    player::MediaControlCommand::Pause => {
                        do_pause(player, s);
                    }
                    player::MediaControlCommand::Toggle => {
                        do_toggle(player, s);
                    }
                    player::MediaControlCommand::Stop => {
                        do_stop(player, s);
                    }
                    player::MediaControlCommand::Next => {
                        do_next(player, s);
                    }
                    player::MediaControlCommand::Previous => {
                        do_previous(player, s);
                    }
                    player::MediaControlCommand::Seek(duration) => {
                        do_seek_absolute(player, s, duration);
                    }
                    player::MediaControlCommand::SeekRelative(dir) => {
                        do_seek_relative(player, s, dir);
                    }
                }
            }

            // === PHASE 5: Clean up expired toasts (every ~1s = 60 ticks) ===
            if s.animation_tick.is_multiple_of(60) {
                s.toasts.remove_expired();
            }

            // Return any tasks from event processing (e.g., cover art resolution)
            if !tasks.is_empty() {
                return Task::batch(tasks);
            }
        }

        Message::PlayerEvent(event) => {
            return handle_player_event(event, player, s);
        }

        Message::PlayerVisualizationTick => {
            // Now handled in PlayerTick, but kept for backwards compatibility
            if let Some(viz) = player.visualization() {
                s.visualization = viz;
            }
        }

        Message::PlayerVisualizationModeChanged(mode) => {
            s.visualization_mode = mode;
        }

        Message::MediaControlPoll => {
            // Now handled in PlayerTick, but kept as explicit fallback handler
            // (actual polling happens in PlayerTick to consolidate all event polling)
        }

        Message::PlayerSelectDevice(device_name) => {
            s.current_audio_device = device_name.clone();
            s.status_message = format!("Audio device: {device_name} (restart to apply)");
        }

        // Queue management messages
        Message::QueueJumpTo(idx) => {
            tracing::debug!(target: "ui::queue", index = idx, "Jumping to queue index");
            if player.queue_mut().jump_to(idx).is_some() {
                if let Err(e) = player.load_and_play_current() {
                    s.status_message = format!("Play error: {e}");
                } else {
                    on_track_changed(player, s);
                }
            }
        }

        Message::QueueRemove(idx) => {
            tracing::debug!(target: "ui::queue", index = idx, "Removing from queue");
            if let Some(removed) = player.queue_mut().remove(idx) {
                let name = removed.display_title();
                s.status_message = format!("Removed: {name}");
            }
        }

        Message::QueueClear => {
            tracing::debug!(target: "ui::queue", "Clearing queue");
            player.queue_mut().clear();
            if let Err(e) = player.stop() {
                s.status_message = format!("Stop error: {e}");
            } else {
                s.status_message = "Queue cleared".to_string();
            }
        }

        Message::QueueToggleShuffle => {
            let current = player.queue().shuffle();
            player.queue_mut().set_shuffle(!current);
            let mode = if !current { "ON" } else { "OFF" };
            s.status_message = format!("Shuffle: {mode}");
            tracing::debug!(target: "ui::queue", shuffle = !current, "Toggled shuffle");
        }

        Message::QueueCycleRepeat => {
            player.queue_mut().cycle_repeat();
            let mode = player.queue().repeat();
            let mode_str = match mode {
                crate::player::RepeatMode::Off => "Off",
                crate::player::RepeatMode::All => "All",
                crate::player::RepeatMode::One => "One",
            };
            s.status_message = format!("Repeat: {mode_str}");
            tracing::debug!(target: "ui::queue", mode = ?mode, "Cycled repeat mode");
        }

        _ => {}
    }
    Task::none()
}

// ============================================================================
// Event handler - processes confirmed state changes from audio thread
// ============================================================================

/// Handle a player event from the audio thread.
///
/// This is the ONLY place that updates player state in response to audio thread changes.
/// Events arrive in order, so rapid button mashing resolves deterministically.
///
/// Returns a Task if the event requires async follow-up (e.g., cover art resolution).
fn handle_player_event(event: PlayerEvent, _player: &Player, s: &mut LoadedState) -> Task<Message> {
    match event {
        PlayerEvent::SourceLoaded {
            identity,
            request_id,
            duration,
            sample_rate,
            channels,
            bits_per_sample,
            quality,
            mut metadata,
        } => {
            let current = _player.queue().current();
            let current_identity = current
                .and_then(|item| item.source.as_ref().map(|source| source.identity.as_str()));
            if !is_current_source_event(
                &identity,
                request_id,
                current_identity,
                _player.current_load_id(),
            ) {
                return Task::none();
            }
            s.cloud.current = s
                .cloud
                .tracks
                .iter()
                .find(|track| crate::cloud::source::engine_identity(&track.identity) == identity)
                .cloned();
            if metadata.title.is_none() {
                metadata.title = current
                    .and_then(|item| item.info.as_ref())
                    .and_then(|info| info.title.clone());
            }
            s.player_state.current_track = None;
            s.player_state.current_source = Some(identity);
            s.player_state.duration = duration;
            s.player_state.position = std::time::Duration::ZERO;
            s.player_state.sample_rate = sample_rate;
            s.player_state.channels = channels;
            s.player_state.bits_per_sample = bits_per_sample;
            s.player_state.quality = quality;
            s.file_metadata = Some(metadata);
            s.cover_art = Default::default();
            sync_metadata(s);
            Task::none()
        }
        PlayerEvent::StatusChanged(status) => {
            tracing::debug!(target: "ui::events", "Received StatusChanged: {:?} -> {:?}", s.player_state.status, status);
            s.player_state.status = status;
            update_smtc_playback_state(s);
            Task::none()
        }

        PlayerEvent::TrackLoaded {
            path,
            duration,
            sample_rate,
            channels,
            bits_per_sample,
            quality,
            file_metadata,
        } => {
            if _player
                .queue()
                .current()
                .and_then(|item| item.path.as_ref())
                .is_none_or(|current| current != &path)
            {
                return Task::none();
            }
            s.cloud.current = None;
            tracing::debug!(target: "ui::events", "Received TrackLoaded: {:?}", path.file_name());
            s.player_state.current_track = Some(path.clone());
            s.player_state.current_source = None;
            s.player_state.duration = duration;
            s.player_state.position = std::time::Duration::ZERO;
            s.player_state.sample_rate = sample_rate;
            s.player_state.channels = channels;
            s.player_state.bits_per_sample = bits_per_sample;
            s.player_state.quality = quality;

            // Store file metadata for fallback when track not in DB
            s.file_metadata = Some(file_metadata);

            // Sync metadata to OS media controls
            sync_metadata(s);

            // Trigger cover art resolution for the new track
            if s.cover_art.begin(path.clone()) {
                resolve_cover_art_task(path, None)
            } else {
                Task::none()
            }
        }

        PlayerEvent::PositionChanged(position) => {
            s.player_state.position = position;
            Task::none()
        }

        PlayerEvent::PlaybackFinished => {
            tracing::debug!(target: "ui::events", "Received PlaybackFinished");
            advance_remote_queue_if_finished(_player)
        }
        PlayerEvent::SourcePlaybackFinished { request_id } => {
            if request_id != _player.current_load_id() {
                return Task::none();
            }
            tracing::debug!(target: "ui::events", "Received SourcePlaybackFinished");
            advance_remote_queue_if_finished(_player)
        }

        PlayerEvent::Error(err) => {
            tracing::warn!(target: "ui::events", "Received Error: {}", err);
            s.status_message = format!("Player error: {err}");
            Task::none()
        }
        PlayerEvent::SourceError { request_id, error } => {
            if request_id != _player.current_load_id() {
                return Task::none();
            }
            tracing::warn!(target: "ui::events", "Received cloud source error: {}", error);
            s.status_message = format!("Cloud playback failed: {error}");
            Task::none()
        }
    }
}

fn is_current_source_event(
    identity: &str,
    request_id: u64,
    current_identity: Option<&str>,
    current_request_id: u64,
) -> bool {
    request_id == current_request_id && current_identity == Some(identity)
}

fn advance_remote_queue_if_finished(player: &Player) -> Task<Message> {
    let state = player.state();
    if state.status == player::PlaybackStatus::Stopped
        && let Some(current) = player.queue().current()
        && current.path == state.current_track
        && current.source.as_ref().map(|source| &source.identity) == state.current_source.as_ref()
        && player
            .queue()
            .items()
            .iter()
            .any(|item| item.source.is_some())
    {
        Task::done(Message::PlayerNext)
    } else {
        Task::none()
    }
}

// ============================================================================
// Internal helper functions - each action sends a command (no optimistic updates)
// ============================================================================

/// Play or resume playback.
///
/// Simply sends the Play command. State will be updated when we receive
/// the StatusChanged event from the audio thread.
fn do_play(player: &mut Player, s: &mut LoadedState) {
    tracing::debug!(target: "ui::commands", "do_play() called");
    if let Err(e) = player.play() {
        s.status_message = format!("Play error: {e}");
    }
    // No state update here - wait for StatusChanged event
}

/// Pause playback.
fn do_pause(player: &mut Player, s: &mut LoadedState) {
    s.cloud.supersede_preparation();
    tracing::debug!(target: "ui::commands", "do_pause() called");
    if let Err(e) = player.pause() {
        s.status_message = format!("Pause error: {e}");
    }
}

/// Toggle play/pause.
fn do_toggle(player: &mut Player, s: &mut LoadedState) {
    let ui_status = s.player_state.status;
    let real_status = player.state().status;
    if real_status == player::PlaybackStatus::Playing {
        s.cloud.supersede_preparation();
    }
    tracing::debug!(
        target: "ui::commands",
        ui_status = ?ui_status,
        real_status = ?real_status,
        "do_toggle() called"
    );
    // Log if UI and real state differ (potential desync)
    if ui_status != real_status {
        tracing::warn!(
            target: "ui::commands",
            ui_status = ?ui_status,
            real_status = ?real_status,
            "Toggle called with status desync - using real state"
        );
    }
    if let Err(e) = player.toggle() {
        s.status_message = format!("Toggle error: {e}");
        tracing::error!(target: "ui::commands", error = %e, "Toggle failed");
    }
}

/// Stop playback.
fn do_stop(player: &mut Player, s: &mut LoadedState) {
    s.cloud.supersede_preparation();
    tracing::debug!(target: "ui::commands", "do_stop() called");
    if let Err(e) = player.stop() {
        s.status_message = format!("Stop error: {e}");
    }
}

/// Skip to next track.
fn do_next(player: &mut Player, s: &mut LoadedState) {
    s.cloud.supersede_preparation();
    if let Err(e) = player.skip_forward() {
        s.status_message = format!("Next error: {e}");
    }
    on_track_changed(player, s);
}

/// Skip to previous track (or restart if >3s in).
fn do_previous(player: &mut Player, s: &mut LoadedState) {
    s.cloud.supersede_preparation();
    if let Err(e) = player.previous() {
        s.status_message = format!("Previous error: {e}");
    }
    on_track_changed(player, s);
}

/// Seek to position (0.0 - 1.0).
fn do_seek(player: &mut Player, s: &mut LoadedState, position: f32) {
    s.cloud.supersede_preparation();
    if let Err(e) = player.seek(position) {
        s.status_message = format!("Seek error: {e}");
    }
}

/// Seek to absolute duration.
fn do_seek_absolute(player: &mut Player, s: &mut LoadedState, duration: std::time::Duration) {
    let total = s.player_state.duration;
    if !total.is_zero() {
        let pos = duration.as_secs_f32() / total.as_secs_f32();
        do_seek(player, s, pos);
    }
}

/// Seek relative (forward/backward by 5 seconds).
fn do_seek_relative(player: &mut Player, s: &mut LoadedState, direction: souvlaki::SeekDirection) {
    let current_pos = s.player_state.position.as_secs_f32();
    let total = s.player_state.duration.as_secs_f32().max(1.0);
    let new_pos = match direction {
        souvlaki::SeekDirection::Forward => (current_pos + 5.0) / total,
        souvlaki::SeekDirection::Backward => (current_pos - 5.0).max(0.0) / total,
    };
    do_seek(player, s, new_pos.clamp(0.0, 1.0));
}

/// Called after skip operations to sync queue state for metadata.
/// The actual state update comes via TrackLoaded event.
fn on_track_changed(player: &Player, s: &mut LoadedState) {
    if let Some(current) = player.queue().current() {
        s.player_state.current_track = current.path.clone();
        s.player_state.current_source = current
            .source
            .as_ref()
            .map(|source| source.identity.clone());
        if let Some(source) = &current.source {
            s.cloud.current = s
                .cloud
                .tracks
                .iter()
                .find(|track| {
                    crate::cloud::source::engine_identity(&track.identity) == source.identity
                })
                .cloned();
        } else {
            s.cloud.current = None;
        }
    }
    sync_metadata(s);
}

// ============================================================================
// OS Media Controls (SMTC) helpers
// ============================================================================

/// Update SMTC playback state (playing/paused/stopped).
fn update_smtc_playback_state(s: &LoadedState) {
    if let Some(ref mc) = s.media_controls {
        let state = match s.player_state.status {
            player::PlaybackStatus::Playing => player::MediaPlaybackState::Playing,
            player::PlaybackStatus::Paused => player::MediaPlaybackState::Paused,
            player::PlaybackStatus::Stopped | player::PlaybackStatus::Loading => {
                player::MediaPlaybackState::Stopped
            }
        };
        mc.set_playback_state(state);
    }
}

/// Update OS media controls with current track metadata.
/// Uses fallback chain: DB → file tags → filename
fn sync_metadata(s: &LoadedState) {
    if let Some(ref mc) = s.media_controls {
        // Try database first
        if let Some(track_info) = s.current_track_info() {
            send_track_to_smtc(mc, track_info);
        } else if let Some((title, artist, album)) = s.current_track_display() {
            // Fall back to file metadata or filename
            let duration = s.player_state.duration;
            let meta = player::MediaControlsMetadata::with_title(&title)
                .artist(&artist)
                .album(&album)
                .duration(duration);
            tracing::info!("Sending SMTC metadata (from file): {} - {}", artist, title);
            mc.set_metadata(meta);
        } else if let Some(ref path) = s.player_state.current_track {
            tracing::warn!(
                "No track info found for path: {:?}, tracks loaded: {}",
                path,
                s.tracks.len()
            );
        }
    }
}

/// Send track metadata to SMTC.
fn send_track_to_smtc(mc: &player::MediaControlsHandle, track: &crate::db::TrackWithMetadata) {
    let duration = track
        .duration
        .map(|d| std::time::Duration::from_secs(d as u64))
        .unwrap_or_default();
    let meta = player::MediaControlsMetadata::with_title(&track.title)
        .artist(&track.artist_name)
        .album(&track.album_name)
        .duration(duration);
    tracing::info!(
        "Sending SMTC metadata: {} - {}",
        track.artist_name,
        track.title
    );
    mc.set_metadata(meta);
}

// ============================================================================
// Complex operations
// ============================================================================

/// Shuffle and play random tracks (clears current queue).
fn shuffle_random_tracks(player: &mut Player, s: &mut LoadedState) {
    use rand::seq::SliceRandom;
    let mut rng = rand::rng();

    let mut indices: Vec<usize> = (0..s.tracks.len()).collect();
    indices.shuffle(&mut rng);
    let count = 25.min(indices.len());

    player.queue_mut().clear();
    for &idx in indices.iter().take(count) {
        if let Some(track) = s.tracks.get(idx) {
            player.queue_file(PathBuf::from(&track.path));
        }
    }

    if let Err(e) = player.skip_forward() {
        s.status_message = format!("Shuffle error: {e}");
    } else {
        s.status_message = format!("Shuffled {count} random tracks");
        s.auto_queue_enabled = true;
        on_track_changed(player, s);
    }
}

/// Play a specific track by index and queue more from same artist.
fn play_track_at_index(player: &mut Player, s: &mut LoadedState, idx: usize) -> Task<Message> {
    let Some(track) = s.tracks.get(idx) else {
        return Task::none();
    };

    let path = PathBuf::from(&track.path);
    let artist = track.artist_name.clone();
    let title = track.title.clone();

    // Queue remaining tracks from the same artist
    let mut queued_count = 0;
    for (i, t) in s.tracks.iter().enumerate() {
        if i > idx && t.artist_name == artist && queued_count < 20 {
            player.queue_file(PathBuf::from(&t.path));
            queued_count += 1;
        }
    }

    if let Err(e) = player.play_file(path.clone()) {
        s.status_message = format!("Failed to play: {e}");
        return Task::none();
    }

    s.status_message = format!("Playing: {title} (+{queued_count} queued)");
    s.auto_queue_enabled = true;

    // Use the same track-changed flow as everything else
    on_track_changed(player, s);

    // Trigger cover art resolution
    if s.cover_art.begin(path.clone()) {
        resolve_cover_art_task(path, None)
    } else {
        Task::none()
    }
}

/// Auto-queue more tracks when running low.
fn auto_queue_if_needed(player: &mut Player, s: &mut LoadedState) {
    if !s.auto_queue_enabled || s.tracks.is_empty() {
        return;
    }

    let remaining = player.queue().remaining_count();
    if remaining >= 5 {
        return;
    }

    use rand::seq::SliceRandom;
    let mut rng = rand::rng();

    let mut indices: Vec<usize> = (0..s.tracks.len()).collect();
    indices.shuffle(&mut rng);
    let add_count = 8.min(indices.len());

    for &idx in indices.iter().take(add_count) {
        if let Some(track) = s.tracks.get(idx) {
            player.queue_file(PathBuf::from(&track.path));
        }
    }
    s.status_message = format!("Auto-queued {add_count} more tracks");
}

fn normalize_player_message(
    message: Message,
    status: player::PlaybackStatus,
    requires_planning: bool,
) -> Message {
    match message {
        Message::PlayerToggle
        | Message::MediaControlCommand(player::MediaControlCommand::Toggle)
            if requires_planning && status == player::PlaybackStatus::Stopped =>
        {
            Message::PlayerPlay
        }
        Message::MediaControlCommand(player::MediaControlCommand::Next) => Message::PlayerNext,
        Message::MediaControlCommand(player::MediaControlCommand::Previous) => {
            Message::PlayerPrevious
        }
        Message::MediaControlCommand(player::MediaControlCommand::Play) => Message::PlayerPlay,
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::{Message, is_current_source_event, normalize_player_message, player};

    #[test]
    fn stopped_strict_toggles_plan_play_without_changing_pause_resume_or_loading() {
        for message in [
            Message::PlayerToggle,
            Message::MediaControlCommand(player::MediaControlCommand::Toggle),
        ] {
            assert!(matches!(
                normalize_player_message(message, player::PlaybackStatus::Stopped, true),
                Message::PlayerPlay
            ));
        }
        for status in [
            player::PlaybackStatus::Playing,
            player::PlaybackStatus::Paused,
            player::PlaybackStatus::Loading,
        ] {
            assert!(matches!(
                normalize_player_message(Message::PlayerToggle, status, true),
                Message::PlayerToggle
            ));
        }
        assert!(matches!(
            normalize_player_message(
                Message::PlayerToggle,
                player::PlaybackStatus::Stopped,
                false
            ),
            Message::PlayerToggle
        ));
    }

    #[test]
    fn same_identity_from_superseded_load_does_not_replace_selection() {
        assert!(!is_current_source_event(
            "account:drive:item",
            7,
            Some("account:drive:item"),
            8,
        ));
        assert!(is_current_source_event(
            "account:drive:item",
            8,
            Some("account:drive:item"),
            8,
        ));
    }
}
