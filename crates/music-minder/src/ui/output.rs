//! GUI consumer of shared output planning; no device or source access in tests.

use std::sync::Arc;

use iced::Task;
use symphonium::{OutputPolicy, PlayQueue};

use crate::playback::{OutputPreference, PlaybackPlan, PlaybackPreferences};

use super::{messages::Message, state::LoadedState};

#[derive(Debug, Clone)]
/// Output controls and generation-scoped worker completions.
pub enum OutputMessage {
    Select(OutputPreference),
    Reload,
    Prepared(u64, Result<PlaybackPlan, String>),
    Saved(OutputPreference, Result<(), String>),
}

/// Preference is independent of the successfully opened session.
pub struct OutputState {
    /// Persisted preference for deliberate reload/new source selection.
    pub requested: OutputPreference,
    /// Negotiated session policy, not hardware fidelity evidence.
    pub active: Option<OutputPolicy>,
    epoch: u64,
    pending: Option<PlayQueue>,
    factory: Option<Arc<dyn symphonium::player::SourceFactory>>,
}

impl Drop for OutputState {
    fn drop(&mut self) {
        self.supersede();
    }
}

impl OutputState {
    /// Initialize without source or device access.
    pub fn new(requested: OutputPreference) -> Self {
        Self {
            requested,
            active: None,
            epoch: 0,
            pending: None,
            factory: None,
        }
    }

    /// Invalidate pending work and interrupt its pinned remote reader.
    pub fn supersede(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.pending = None;
        if let Some(factory) = self.factory.take() {
            factory.cancel();
        }
    }

    /// Preserve the original fast default path unless a strict policy is involved.
    pub fn requires_planning(&self) -> bool {
        self.requested == OutputPreference::PreserveInteger
            || matches!(self.active, Some(OutputPolicy::PreserveInteger(_)))
    }

    /// Avoid automatic queue mutation while a navigation snapshot is pending.
    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    fn accepts(&self, epoch: u64) -> bool {
        self.epoch == epoch && self.pending.is_some()
    }

    fn navigation_preference(&self) -> OutputPreference {
        match self.active {
            Some(OutputPolicy::PreserveInteger(_)) => OutputPreference::PreserveInteger,
            Some(_) => OutputPreference::DeviceDefault,
            None => self.requested,
        }
    }

    /// Show requested versus active state without a hardware claim.
    pub fn description(&self) -> String {
        let active = match self.active {
            None => "Not opened".into(),
            Some(OutputPolicy::PreserveInteger(source)) => format!(
                "Preserve integer: {} Hz, {} channels, {}-bit source → I32",
                source.sample_rate, source.channels, source.bit_depth
            ),
            Some(_) => "Device default".into(),
        };
        format!("Requested: {}. Active session: {active}.", self.requested)
    }
}

/// Actual GUI gain and enabled transformation requirements.
pub fn playback_preferences(s: &LoadedState) -> PlaybackPreferences {
    PlaybackPreferences {
        output: s.output.requested,
        volume: s.player_state.volume,
        // The GUI has no enabled DSP or explicit resampling/mapping controls.
        dsp: false,
        resampling: false,
        channel_mapping: false,
    }
}

/// Preserve all queue items, shuffle order, repeat and cursor on session changes.
pub fn install(s: &mut LoadedState, plan: PlaybackPlan) -> Result<(), String> {
    if s.player.is_some() && s.output.active == Some(plan.output_policy()) {
        return Ok(());
    }
    let mut replacement = plan.open_player(Default::default()).map_err(|error| {
        format!("{error:#}. In Settings → Audio choose Device default, then Reload current source. No fallback attempted.")
    })?;
    if let Some(old) = &s.player {
        *replacement.queue_mut() = old.queue().clone();
        old.stop().map_err(|error| error.to_string())?;
    }
    s.player = Some(replacement);
    s.output.active = Some(plan.output_policy());
    s.player_state = s.player.as_ref().unwrap().state();
    s.playback_telemetry = None;
    s.playback_report = None;
    Ok(())
}

/// Only deliberate starts/reloads change the requested session; pause/seek do not.
pub fn prepare(s: &mut LoadedState, mut queue: PlayQueue) -> Task<Message> {
    let preferences = playback_preferences(s);
    prepare_with_preferences(s, &mut queue, preferences)
}

/// Queue advancement retains the active mode until explicit reload/selection.
pub fn prepare_navigation(s: &mut LoadedState, mut queue: PlayQueue) -> Task<Message> {
    let mut preferences = playback_preferences(s);
    preferences.output = s.output.navigation_preference();
    prepare_with_preferences(s, &mut queue, preferences)
}

fn prepare_with_preferences(
    s: &mut LoadedState,
    queue: &mut PlayQueue,
    preferences: PlaybackPreferences,
) -> Task<Message> {
    if queue.current().is_none() {
        queue.skip_forward();
    }
    let Some(item) = queue.current().cloned() else {
        s.status_message = "Queue is empty".into();
        return Task::none();
    };
    if let Err(error) = preferences.validate() {
        s.status_message = format!(
            "{error:#}. Set volume to 100% yourself before reloading, or select Device default."
        );
        return Task::none();
    }
    s.output.supersede();
    s.cloud.supersede_preparation();
    let epoch = s.output.epoch;
    s.output.factory = item.source.as_ref().map(|source| source.factory.clone());
    s.output.pending = Some(queue.clone());
    s.status_message = "Planning requested output before source reload…".into();
    Task::perform(
        async move {
            tokio::task::spawn_blocking(move || {
                if let Some(source) = item.source {
                    crate::playback::plan_remote(preferences, &source)
                } else if let Some(path) = item.path {
                    crate::playback::plan_local(preferences, &path)
                } else {
                    anyhow::bail!("Queue item has no source");
                }
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result.map_err(|error| format!("{error:#}")))
        },
        move |result| Message::Output(OutputMessage::Prepared(epoch, result)),
    )
}

/// Elm update for output preference and worker results.
pub fn handle(s: &mut LoadedState, message: Message) -> Task<Message> {
    let Message::Output(message) = message else {
        return Task::none();
    };
    match message {
        OutputMessage::Select(requested) => {
            s.output.supersede();
            s.cloud.supersede_preparation();
            s.output.requested = requested;
            s.status_message = "Output preference saved for the next deliberate source load. Current playback and volume are unchanged.".into();
            return save_preference(requested);
        }
        OutputMessage::Reload => {
            let Some(player) = &s.player else {
                s.status_message = "Choose a track to open the requested output".into();
                return Task::none();
            };
            return prepare(s, player.queue().clone());
        }
        OutputMessage::Prepared(epoch, result) if s.output.accepts(epoch) => {
            let queue = s.output.pending.take().unwrap();
            s.output.factory = None;
            match result {
                Ok(plan) => {
                    if let Err(error) = install(s, plan) {
                        s.status_message = error;
                    } else {
                        let player = s.player.as_mut().unwrap();
                        *player.queue_mut() = queue;
                        if let Err(error) = player.load_and_play_current() {
                            s.status_message = format!("Playback failed: {error}");
                        } else {
                            s.status_message = s.output.description();
                        }
                    }
                }
                Err(error) => {
                    s.status_message = format!(
                        "{error}. Select Device default in Settings → Audio for incompatible sources; no fallback attempted."
                    );
                }
            }
        }
        OutputMessage::Saved(requested, _) if requested != s.output.requested => {
            return save_preference(s.output.requested);
        }
        OutputMessage::Saved(_, Err(error)) => {
            s.status_message = format!("Output setting not saved: {error}")
        }

        _ => {}
    }
    Task::none()
}

fn save_preference(requested: OutputPreference) -> Task<Message> {
    Task::perform(
        async move {
            let mut config = crate::config::load();
            config.audio.output = requested;
            crate::config::save_async(config)
                .await
                .map_err(|error| error.to_string())
        },
        move |result| Message::Output(OutputMessage::Saved(requested, result)),
    )
}

/// Pure queue navigation keeps preparation separate from active player mutation.
pub fn navigation(queue: &PlayQueue, message: &Message) -> Option<PlayQueue> {
    let mut candidate = queue.clone();
    match message {
        Message::PlayerNext => {
            candidate.skip_forward()?;
        }
        Message::PlayerPrevious => {
            candidate.previous()?;
        }
        Message::QueueJumpTo(index) => {
            candidate.jump_to(*index)?;
        }
        Message::PlayerPlay | Message::Output(OutputMessage::Reload) => {}
        _ => return None,
    }
    Some(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gui_output_default_and_selection_do_not_claim_active_native() {
        let mut state = OutputState::new(OutputPreference::DeviceDefault);
        assert!(!state.requires_planning());
        state.active = Some(OutputPolicy::DeviceDefault);
        state.requested = OutputPreference::PreserveInteger;
        assert!(state.requires_planning());
        assert!(
            state
                .description()
                .contains("Active session: Device default")
        );
        assert_eq!(
            state.navigation_preference(),
            OutputPreference::DeviceDefault
        );
        state.active = Some(OutputPolicy::PreserveInteger(symphonium::NativeSource {
            sample_rate: 44_100,
            channels: 2,
            bit_depth: 24,
        }));
        state.requested = OutputPreference::DeviceDefault;
        assert_eq!(
            state.navigation_preference(),
            OutputPreference::PreserveInteger
        );
    }

    #[test]
    fn gui_output_stale_planning_cannot_commit_after_control_or_selection() {
        let mut state = OutputState::new(OutputPreference::PreserveInteger);
        state.pending = Some(PlayQueue::new());
        let epoch = state.epoch;
        assert!(state.accepts(epoch));
        state.supersede();
        state.pending = Some(PlayQueue::new());
        assert!(!state.accepts(epoch));
    }

    #[test]
    fn gui_output_superseding_remote_plan_cancels_the_pinned_factory() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Factory(AtomicUsize);
        impl symphonium::player::SourceFactory for Factory {
            fn open(
                &self,
            ) -> Result<Box<dyn symphonium::player::MediaSource>, symphonium::player::PlayerError>
            {
                panic!("no source/device work in state test");
            }
            fn cancel(&self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let factory = Arc::new(Factory(AtomicUsize::new(0)));
        let mut state = OutputState::new(OutputPreference::PreserveInteger);
        state.factory = Some(factory.clone());
        state.pending = Some(PlayQueue::new());
        state.supersede();
        assert_eq!(factory.0.load(Ordering::Relaxed), 1);
        assert!(!state.is_pending());
        state.supersede();
        assert_eq!(factory.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn gui_output_queue_navigation_preserves_items_repeat_and_active_cursor() {
        let mut queue = PlayQueue::new();
        queue.add(symphonium::QueueItem::from_path("first.wav".into()));
        queue.add(symphonium::QueueItem::from_path("second.wav".into()));
        queue.jump_to(0);
        queue.cycle_repeat();
        let candidate = navigation(&queue, &Message::PlayerNext).unwrap();
        assert_eq!(candidate.len(), queue.len());
        assert_eq!(candidate.repeat(), queue.repeat());
        assert_eq!(
            queue.current().unwrap().path.as_ref().unwrap().to_str(),
            Some("first.wav")
        );
        assert_eq!(
            candidate.current().unwrap().path.as_ref().unwrap().to_str(),
            Some("second.wav")
        );
    }

    #[test]
    fn gui_output_queue_boundaries_do_not_reload_the_current_item() {
        let mut queue = PlayQueue::new();
        queue.add(symphonium::QueueItem::from_path("first.wav".into()));
        queue.add(symphonium::QueueItem::from_path("last.wav".into()));
        queue.jump_to(0);
        assert!(navigation(&queue, &Message::PlayerPrevious).is_none());
        queue.jump_to(1);
        assert!(navigation(&queue, &Message::PlayerNext).is_none());
        assert_eq!(
            queue.current().unwrap().path.as_ref().unwrap().to_str(),
            Some("last.wav")
        );
        queue.cycle_repeat();
        let wrapped = navigation(&queue, &Message::PlayerNext).unwrap();
        assert_eq!(
            wrapped.current().unwrap().path.as_ref().unwrap().to_str(),
            Some("first.wav")
        );
    }

    #[test]
    fn gui_output_rejects_native_gain_and_transforms_before_probe() {
        for preferences in [
            PlaybackPreferences {
                output: OutputPreference::PreserveInteger,
                volume: 0.8,
                ..Default::default()
            },
            PlaybackPreferences {
                dsp: true,
                ..Default::default()
            },
            PlaybackPreferences {
                resampling: true,
                ..Default::default()
            },
            PlaybackPreferences {
                channel_mapping: true,
                ..Default::default()
            },
        ] {
            assert!(crate::playback::plan(preferences, || panic!("must not probe")).is_err());
        }
        assert!(
            crate::playback::plan(Default::default(), || panic!("default must not probe")).is_ok()
        );
    }
}
