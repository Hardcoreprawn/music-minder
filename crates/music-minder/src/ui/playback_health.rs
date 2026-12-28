//! UI-side snapshots and honest descriptions of software playback telemetry.

use crate::diagnostics::{
    LikelyCause, LiveAudioSnapshot, RenderState, ResilienceReadiness, ResilienceReport,
    SnapshotError,
};
use crate::player::player::{OutputSampleFormat, PrecisionStatus};
use crate::player::{AudioQuality, AudioSharedState, PlayerState};
use crate::ui::messages::Message;

/// A bounded atomic snapshot, sampled on the UI thread rather than the callback.
#[derive(Debug, Clone)]
pub(crate) struct PlaybackTelemetry {
    pub observations: LiveAudioSnapshot,
    pub flushing: bool,
}

impl PlaybackTelemetry {
    /// Read independent atomic observations; this is not a coherent transaction.
    pub fn sample(shared: &AudioSharedState) -> Self {
        Self {
            observations: LiveAudioSnapshot::from_shared_state(shared),
            flushing: shared.is_flushing(),
        }
    }

    /// Describe current render activity without claiming overall audio health.
    pub fn status(&self) -> &'static str {
        let snapshot = &self.observations;
        if snapshot.device_lost {
            "Stream failed — check the output device and restart the app"
        } else if snapshot.callback_count == 0 {
            "Waiting for callback observations"
        } else if self.flushing {
            "Flushing queued audio for a track change or seek"
        } else {
            match snapshot.buffering_state {
                RenderState::Idle => "Idle — paused or stopped",
                RenderState::Buffering if snapshot.underrun_episodes > 0 => {
                    "Buffering — waiting for queued audio; starvation recorded"
                }
                RenderState::Buffering => "Buffering — waiting for startup audio",
                RenderState::Rendering => "Rendering queued audio",
                RenderState::Drained => "Drained — source audio reached the end",
            }
        }
    }

    /// Convert the player's software queue estimate only when it is available.
    pub fn queue_delay(&self, quality: &AudioQuality) -> String {
        if self.observations.callback_count == 0
            || quality.output_sample_rate == 0
            || quality.buffer_size == 0
            || !quality.latency_ms.is_finite()
            || quality.latency_ms < 0.0
        {
            "Software queue delay: unavailable".into()
        } else {
            format!(
                "Software queue delay: ~{:.0} ms (estimated, not audible latency)",
                quality.latency_ms
            )
        }
    }
}

/// Reuse the diagnostics classifier off the UI thread, with at most one pending task.
pub(crate) fn classify_snapshot_task(snapshot: LiveAudioSnapshot) -> iced::Task<Message> {
    iced::Task::perform(
        async move {
            tokio::task::spawn_blocking(move || {
                ResilienceReport::from_snapshot(Ok(Some(snapshot)), false)
            })
            .await
            .unwrap_or_else(|_| {
                ResilienceReport::from_snapshot(Err(SnapshotError::CollectionFailed), false)
            })
        },
        Message::PlaybackHealthClassified,
    )
}

/// Present shared evidence classification without turning it into a health guarantee.
pub(crate) fn evidence_summary(report: &ResilienceReport) -> String {
    let readiness = match report.readiness {
        ResilienceReadiness::Unknown => "Insufficient observations",
        ResilienceReadiness::NoIssueObserved => "No software issue observed in this sample",
        ResilienceReadiness::AttentionRequired => "Software symptoms need attention",
    };
    let causes: Vec<_> = report
        .likely_causes
        .iter()
        .map(|cause| match cause {
            LikelyCause::ProducerStarvation => "producer starvation; cause unmeasured",
            LikelyCause::ProducerHeadroomLow => "low producer headroom; not confirmed starvation",
            LikelyCause::CallbackTiming => "callback duration exceeded its output budget",
            LikelyCause::StreamDeviceError => "stream/device error flag",
        })
        .collect();
    if causes.is_empty() {
        format!("Evidence: {readiness} (not an output-fidelity guarantee)")
    } else {
        format!(
            "Evidence: {readiness}\nPossible explanations: {}",
            causes.join(" • ")
        )
    }
}

/// Describe software precision separately from unverified end-to-end fidelity.
pub(crate) fn precision_label(quality: &AudioQuality) -> &'static str {
    match quality.current_precision() {
        PrecisionStatus::Unknown => "Software sample path: unknown",
        PrecisionStatus::ExactInteger => "Software sample path: exact integer (software only)",
        PrecisionStatus::Float32 => "Software sample path: float32",
        PrecisionStatus::PrecisionLimited => "Software sample path: precision limited",
        PrecisionStatus::Processed => "Software sample path: processing changes samples",
    }
}

/// Describe the known signal path without substituting default source metadata.
pub(crate) fn signal_path(state: &PlayerState) -> [String; 4] {
    let quality = &state.quality;
    let rate = |value| {
        if value == 0 {
            "rate unknown".to_string()
        } else {
            format!("{value} Hz")
        }
    };
    let source = if state.current_track.is_none() && state.current_source.is_none() {
        "Source\nNo track loaded".into()
    } else {
        let codec = if quality.format.is_empty() {
            "codec unknown"
        } else {
            &quality.format
        };
        let depth = if quality.bit_depth == 0 {
            "bit depth unknown".into()
        } else {
            format!("{}-bit source", quality.bit_depth)
        };
        format!(
            "Source\n{codec}\n{}\n{depth}",
            rate(quality.source_sample_rate)
        )
    };
    let resampling = if quality.source_sample_rate == 0 || quality.output_sample_rate == 0 {
        "Resampling unknown"
    } else if quality.resampling {
        "Rate conversion enabled"
    } else {
        "Rate conversion bypassed"
    };
    let processing = if quality.output_format == OutputSampleFormat::Unknown {
        "Channel / gain processing unknown".into()
    } else {
        format!(
            "Channel mapping {} / volume gain {}",
            if quality.channel_mapping { "on" } else { "off" },
            if quality.volume_processing {
                "on"
            } else {
                "off"
            }
        )
    };
    let output = match quality.output_format {
        OutputSampleFormat::Unknown => "CPAL format unreported",
        OutputSampleFormat::F32 => "CPAL f32",
        OutputSampleFormat::I16 => "CPAL signed 16-bit",
        OutputSampleFormat::I32 => "CPAL signed 32-bit",
    };
    let output_channels = if quality.output_channels == 0 {
        "channels unknown".into()
    } else {
        format!("{} output channels", quality.output_channels)
    };
    [
        source,
        format!(
            "Decode / processing\n{resampling}\n{processing}\n{}",
            precision_label(quality)
        ),
        "Software queue\nLock-free ring\nStartup / recovery buffering".into(),
        format!(
            "Device output\nIdentity unreported\n{}\n{output} / {output_channels}\n{}",
            rate(quality.output_sample_rate),
            if cfg!(windows) {
                "Shared mode"
            } else {
                "Mode unreported"
            }
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn missing_observations_do_not_claim_healthy_playback_or_zero_latency() {
        let shared = AudioSharedState::default();
        let telemetry = PlaybackTelemetry::sample(&shared);
        assert_eq!(telemetry.status(), "Waiting for callback observations");
        assert_eq!(
            telemetry.queue_delay(&AudioQuality::default()),
            "Software queue delay: unavailable"
        );
        assert!(signal_path(&PlayerState::default())[0].contains("No track loaded"));
    }

    #[test]
    fn telemetry_keeps_starvation_episodes_distinct_from_callback_work() {
        let shared = AudioSharedState::default();
        shared.record_callback(480, 125);
        shared.set_buffer_fill(40);
        shared.increment_underruns();
        let telemetry = PlaybackTelemetry::sample(&shared);
        assert_eq!(telemetry.observations.callback_count, 1);
        assert_eq!(telemetry.observations.peak_callback_us, 125);
        assert_eq!(telemetry.observations.buffer_fill_percent, 40);
        assert_eq!(telemetry.observations.underrun_episodes, 1);
        assert_eq!(telemetry.observations.missing_samples, 0);
        assert_eq!(telemetry.status(), "Idle — paused or stopped");
        let quality = AudioQuality {
            output_sample_rate: 48000,
            buffer_size: 48000,
            latency_ms: 200.0,
            ..Default::default()
        };
        assert_eq!(
            telemetry.queue_delay(&quality),
            "Software queue delay: ~200 ms (estimated, not audible latency)"
        );
        assert!(
            telemetry
                .queue_delay(&AudioQuality {
                    latency_ms: f32::NAN,
                    ..quality
                })
                .contains("unavailable")
        );
    }

    #[test]
    fn buffering_and_failure_labels_do_not_attribute_driver_faults() {
        let mut telemetry = PlaybackTelemetry::sample(&AudioSharedState::default());
        telemetry.observations.callback_count = 1;
        telemetry.observations.buffering_state = RenderState::Buffering;
        assert!(telemetry.status().contains("startup"));
        telemetry.observations.underrun_episodes = 1;
        assert!(telemetry.status().contains("starvation recorded"));
        telemetry.observations.buffering_state = RenderState::Drained;
        assert!(telemetry.status().contains("reached the end"));
        telemetry.observations.device_lost = true;
        assert!(telemetry.status().contains("check the output device"));
    }

    #[test]
    fn shared_classification_keeps_headroom_distinct_from_confirmed_starvation() {
        let mut snapshot = LiveAudioSnapshot::from_shared_state(&AudioSharedState::default());
        snapshot.low_water_callbacks = 1;
        let report = ResilienceReport::from_snapshot(Ok(Some(snapshot.clone())), false);
        assert!(evidence_summary(&report).contains("not confirmed starvation"));
        snapshot.low_water_callbacks = 0;
        snapshot.playing = true;
        snapshot.callback_count = 1;
        snapshot.buffering_state = RenderState::Rendering;
        let report = ResilienceReport::from_snapshot(Ok(Some(snapshot)), false);
        assert!(evidence_summary(&report).contains("not an output-fidelity guarantee"));
        assert!(!evidence_summary(&report).contains("Healthy"));
    }

    #[test]
    fn source_and_conversion_labels_use_known_metadata_only() {
        let mut state = PlayerState {
            current_track: Some(PathBuf::from("track.flac")),
            ..Default::default()
        };
        assert!(signal_path(&state)[0].contains("bit depth unknown"));
        assert!(signal_path(&state)[1].contains("Resampling unknown"));
        state.quality.format = "FLAC".into();
        state.quality.bit_depth = 24;
        state.quality.source_sample_rate = 44100;
        state.quality.output_sample_rate = 48000;
        state.quality.resampling = true;
        let path = signal_path(&state);
        assert!(path[0].contains("FLAC\n44100 Hz\n24-bit source"));
        assert!(path[1].contains("Rate conversion enabled"));
        assert!(path[3].contains("48000 Hz"));
        state.quality.output_sample_rate = 44100;
        state.quality.resampling = false;
        assert!(signal_path(&state)[1].contains("Rate conversion bypassed"));
    }

    #[test]
    fn actual_software_precision_and_output_format_never_claim_hardware_fidelity() {
        use crate::player::player::SourceSampleFormat;
        let mut state = PlayerState {
            current_track: Some(PathBuf::from("integer.wav")),
            quality: AudioQuality {
                source_format: SourceSampleFormat::Integer,
                output_format: OutputSampleFormat::I32,
                output_channels: 2,
                source_sample_rate: 48000,
                output_sample_rate: 48000,
                bit_depth: 32,
                precision: PrecisionStatus::ExactInteger,
                ..Default::default()
            },
            ..Default::default()
        };
        let path = signal_path(&state);
        assert!(path[1].contains("exact integer (software only)"));
        assert!(path[3].contains("CPAL signed 32-bit / 2 output channels"));
        assert!(!path[1].contains("bit-perfect"));
        state.quality.volume_processing = true;
        assert!(signal_path(&state)[1].contains("volume gain on"));
        assert!(precision_label(&state.quality).contains("processing changes samples"));
        state.quality.volume_processing = false;
        state.quality.output_format = OutputSampleFormat::I16;
        assert!(precision_label(&state.quality).contains("precision limited"));
        assert_eq!(
            precision_label(&AudioQuality::default()),
            "Software sample path: unknown"
        );
    }
}
