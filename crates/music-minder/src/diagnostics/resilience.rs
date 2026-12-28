//! Evidence-based audio diagnostics. Capture atomics in process; analyze off the audio thread.

use serde::{Deserialize, Serialize};
use symphonium::player::{AudioSharedState, BufferingState};

/// Availability of a diagnostic source, independent of whether playback is healthy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityStatus {
    Available,
    Unavailable,
    Error,
    ManualOnly,
}

/// Readiness inferred only from the supplied playback observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResilienceReadiness {
    Unknown,
    NoIssueObserved,
    AttentionRequired,
}

/// Serializable render state; idle and drained are not starvation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RenderState {
    Idle,
    Buffering,
    Rendering,
    Drained,
}

/// A best-effort atomic snapshot from this process's player, with no paths or credentials.
///
/// Counters cover the period since the last stats reset, not a fixed time window.
/// Independent atomic loads are not a transaction; compare snapshots from the same
/// stream generation on a worker to investigate timing. Never reset stats here.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveAudioSnapshot {
    pub playing: bool,
    pub buffering_state: RenderState,
    pub callback_count: u64,
    pub underrun_episodes: u32,
    pub missing_samples: u64,
    pub low_water_callbacks: u64,
    pub deadline_misses: u64,
    pub device_lost: bool,
    pub peak_callback_us: u32,
    pub buffer_fill_percent: u32,
}

impl LiveAudioSnapshot {
    /// Read only existing atomics; no probes, locks, I/O or counter resets.
    /// Call outside the audio callback using `Player::audio_shared()`.
    pub fn from_shared_state(shared: &AudioSharedState) -> Self {
        Self {
            playing: shared.is_playing(),
            buffering_state: match shared.buffering_state() {
                BufferingState::Idle => RenderState::Idle,
                BufferingState::Buffering => RenderState::Buffering,
                BufferingState::Rendering => RenderState::Rendering,
                BufferingState::Drained => RenderState::Drained,
            },
            callback_count: shared.callback_count(),
            underrun_episodes: shared.underruns(),
            missing_samples: shared.missing_samples(),
            low_water_callbacks: shared.low_water_callbacks(),
            deadline_misses: shared.deadline_misses(),
            device_lost: shared.device_lost(),
            peak_callback_us: shared.peak_callback_us(),
            buffer_fill_percent: shared.buffer_fill(),
        }
    }
}

/// Safe error codes for a future snapshot transport. Raw errors must not enter reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotError {
    CollectionFailed,
}

/// Possible explanations, not confirmed root causes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LikelyCause {
    ProducerStarvation,
    ProducerHeadroomLow,
    CallbackTiming,
    StreamDeviceError,
}

/// Attribution requires separate correlated evidence, not just counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverAttribution {
    Unconfirmed,
}

/// Structured capability and evidence report. Missing measurements serialize as null.
#[derive(Debug, Clone, Serialize)]
pub struct ResilienceReport {
    pub schema_version: u32,
    pub platform: &'static str,
    pub readiness: ResilienceReadiness,
    pub live_audio: CapabilityStatus,
    pub snapshot_error: Option<SnapshotError>,
    pub observations: Option<LiveAudioSnapshot>,
    pub network_timing: CapabilityStatus,
    pub dpc_isr: CapabilityStatus,
    pub dpc_isr_peak_us: Option<u64>,
    pub end_to_end_latency_us: Option<u64>,
    pub driver_attribution: DriverAttribution,
    pub likely_causes: Vec<LikelyCause>,
    pub limitations: Vec<&'static str>,
    pub next_steps: Vec<&'static str>,
    pub windows_trace_instructions: Option<Vec<&'static str>>,
}

impl ResilienceReport {
    /// Report CLI capabilities without pretending to inspect another GUI process.
    pub fn offline(deep_windows: bool) -> Self {
        Self::from_snapshot(Ok(None), deep_windows)
    }

    /// Classify actual in-process evidence on a worker, without probing or capturing traces.
    ///
    /// `Ok(None)` means no source is connected, not zero glitches. This API accepts
    /// only numeric/enum observations and safe error codes, never raw paths, URLs or tokens.
    #[tracing::instrument(skip(snapshot))]
    pub fn from_snapshot(
        snapshot: Result<Option<LiveAudioSnapshot>, SnapshotError>,
        deep_windows: bool,
    ) -> Self {
        let (observations, snapshot_error, live_audio) = match snapshot {
            Ok(Some(snapshot)) => (Some(snapshot), None, CapabilityStatus::Available),
            Ok(None) => (None, None, CapabilityStatus::Unavailable),
            Err(error) => (None, Some(error), CapabilityStatus::Error),
        };
        let mut report = Self {
            schema_version: 1,
            platform: std::env::consts::OS,
            readiness: ResilienceReadiness::Unknown,
            live_audio,
            snapshot_error,
            observations,
            network_timing: CapabilityStatus::Unavailable,
            dpc_isr: if cfg!(windows) {
                CapabilityStatus::ManualOnly
            } else {
                CapabilityStatus::Unavailable
            },
            dpc_isr_peak_us: None,
            end_to_end_latency_us: None,
            driver_attribution: DriverAttribution::Unconfirmed,
            likely_causes: Vec::new(),
            limitations: vec![
                "Offline CLI cannot inspect a separate running GUI process; live metrics require explicit in-process integration.",
                "No network timing is collected. Starvation cannot distinguish decode, disk, network or producer scheduling delays.",
                "Callback execution duration is not scheduling wake-up latency; buffer fill is not end-to-end audio latency.",
                "Counters and peak duration are since stats reset, not time-correlated events. No DPC/ISR or driver attribution is measured.",
            ],
            next_steps: vec![
                "Compare same-stream snapshots around a reproduced glitch; do not compare across stats resets or stream replacement.",
                "Compare local-file playback with network playback and inspect producer/decode timing on a worker.",
            ],
            windows_trace_instructions: deep_windows.then(windows_trace_instructions),
        };

        if let Some(snapshot) = &report.observations {
            if snapshot.device_lost {
                report.likely_causes.push(LikelyCause::StreamDeviceError);
                report.next_steps.push(
                    "A stream/device error flag was observed; inspect local stream error context before manually selecting/reopening a device.",
                );
            }
            if snapshot.underrun_episodes > 0 || snapshot.missing_samples > 0 {
                report.likely_causes.push(LikelyCause::ProducerStarvation);
            } else if snapshot.low_water_callbacks > 0 {
                report.likely_causes.push(LikelyCause::ProducerHeadroomLow);
            }
            if snapshot.deadline_misses > 0 {
                report.likely_causes.push(LikelyCause::CallbackTiming);
                report.next_steps.push(
                    "Callback duration exceeded its output budget; correlate CPU scheduling and DPC/ISR activity before attributing a driver.",
                );
            }
            report.readiness = if !report.likely_causes.is_empty() {
                ResilienceReadiness::AttentionRequired
            } else if snapshot.playing
                && snapshot.callback_count > 0
                && snapshot.buffering_state == RenderState::Rendering
            {
                ResilienceReadiness::NoIssueObserved
            } else {
                ResilienceReadiness::Unknown
            };
        } else {
            report.next_steps.push(
                "Connect LiveAudioSnapshot::from_shared_state to the actual player's AudioSharedState; no live snapshot transport is provided by this CLI.",
            );
        }
        tracing::debug!(?report.readiness, ?report.live_audio, "Audio evidence classified");
        report
    }

    /// Human-readable output using the same evidence as JSON.
    pub fn print(&self) {
        println!(
            "Audio resilience: {:?} (live audio: {:?})",
            self.readiness, self.live_audio
        );
        if let Some(snapshot) = &self.observations {
            println!(
                "Observed since stats reset: {} underrun episodes, {} missing samples, {} low-water callbacks, {} deadline misses; device lost: {}",
                snapshot.underrun_episodes,
                snapshot.missing_samples,
                snapshot.low_water_callbacks,
                snapshot.deadline_misses,
                snapshot.device_lost
            );
        }
        println!(
            "Likely causes: {:?}; driver attribution: unconfirmed",
            self.likely_causes
        );
        for limitation in &self.limitations {
            println!("Limitation: {limitation}");
        }
        for step in &self.next_steps {
            println!("Next: {step}");
        }
        if let Some(instructions) = &self.windows_trace_instructions {
            for instruction in instructions {
                println!("Windows tracing: {instruction}");
            }
        }
    }
}

fn windows_trace_instructions() -> Vec<&'static str> {
    let mut instructions = vec![
        "Instructions only: Music Minder does not start tracing, elevate privileges, change drivers or upload evidence.",
        "On Windows, check `wpr -profiles` and use WPR/WPA from the Windows Performance Toolkit. Installation, elevation and profile availability are not verified by this report.",
        "Kernel scheduling/DPC/ISR capture commonly requires an elevated terminal. Obtain local approval; short captures have CPU/disk overhead and may perturb the glitch.",
        "If no other recording is active and GeneralProfile is listed, manually run `wpr -start GeneralProfile -filemode`, reproduce briefly, then `wpr -stop audio-glitch.etl` in a chosen local directory. Do not interrupt another recording.",
        "In WPA, align the glitch interval with CPU Usage (Precise), thread ready/running waits, and DPC/ISR duration by module/function and CPU. Verify the selected profile includes these events; missing tables/events are unavailable evidence, not zero latency.",
        "A long DPC/ISR or module name alone is not proof: correlate repeated spikes with audio thread scheduling delays and glitch timestamps, compare a control run, and resolve symbols locally where available. Underruns alone never confirm driver blame.",
        "ETL files may contain process names, private paths and system activity. Keep traces local, review/redact before any sharing; this command uploads nothing.",
    ];
    if !cfg!(windows) {
        instructions.insert(0, "Native Windows WPR/ETW capture is unavailable on this platform; these are instructions for a separate Windows reproduction.");
    }
    instructions
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendering_snapshot() -> LiveAudioSnapshot {
        let mut snapshot = LiveAudioSnapshot::from_shared_state(&AudioSharedState::default());
        snapshot.playing = true;
        snapshot.buffering_state = RenderState::Rendering;
        snapshot.callback_count = 10;
        snapshot
    }

    #[test]
    fn absent_or_idle_metrics_are_unknown_not_healthy() {
        let offline = ResilienceReport::offline(false);
        assert_eq!(offline.readiness, ResilienceReadiness::Unknown);
        assert_eq!(offline.live_audio, CapabilityStatus::Unavailable);
        assert!(offline.observations.is_none());
        let idle = LiveAudioSnapshot::from_shared_state(&AudioSharedState::default());
        let report = ResilienceReport::from_snapshot(Ok(Some(idle)), false);
        assert_eq!(report.readiness, ResilienceReadiness::Unknown);
        let mut startup = rendering_snapshot();
        startup.buffering_state = RenderState::Buffering;
        let report = ResilienceReport::from_snapshot(Ok(Some(startup)), false);
        assert_eq!(report.readiness, ResilienceReadiness::Unknown);
        assert!(report.likely_causes.is_empty());
    }

    #[test]
    fn observed_rendering_is_not_a_guarantee() {
        let report = ResilienceReport::from_snapshot(Ok(Some(rendering_snapshot())), false);
        assert_eq!(report.readiness, ResilienceReadiness::NoIssueObserved);
        assert_eq!(report.driver_attribution, DriverAttribution::Unconfirmed);
        assert!(report.end_to_end_latency_us.is_none());
        assert_eq!(report.network_timing, CapabilityStatus::Unavailable);
    }

    #[test]
    fn starvation_and_callback_timing_remain_distinct_unconfirmed_causes() {
        let mut snapshot = rendering_snapshot();
        snapshot.missing_samples = 128;
        snapshot.deadline_misses = 2;
        snapshot.device_lost = true;
        let report = ResilienceReport::from_snapshot(Ok(Some(snapshot)), false);
        assert_eq!(report.readiness, ResilienceReadiness::AttentionRequired);
        assert_eq!(
            report.likely_causes,
            vec![
                LikelyCause::StreamDeviceError,
                LikelyCause::ProducerStarvation,
                LikelyCause::CallbackTiming
            ]
        );
        assert_eq!(report.driver_attribution, DriverAttribution::Unconfirmed);
    }

    #[test]
    fn low_water_is_headroom_not_confirmed_starvation() {
        let mut snapshot = rendering_snapshot();
        snapshot.low_water_callbacks = 3;
        snapshot.peak_callback_us = 50_000;
        let report = ResilienceReport::from_snapshot(Ok(Some(snapshot)), false);
        assert_eq!(report.likely_causes, vec![LikelyCause::ProducerHeadroomLow]);
    }

    #[test]
    fn unknown_and_error_json_use_null_and_safe_codes() {
        let value = serde_json::to_value(ResilienceReport::offline(false)).unwrap();
        assert_eq!(value["readiness"], "unknown");
        assert_eq!(value["live_audio"], "unavailable");
        assert!(value["observations"].is_null());
        assert!(value["dpc_isr_peak_us"].is_null());
        let report = ResilienceReport::from_snapshot(Err(SnapshotError::CollectionFailed), false);
        let value = serde_json::to_value(report).unwrap();
        assert_eq!(value["live_audio"], "error");
        assert_eq!(value["snapshot_error"], "collection_failed");
        assert_eq!(value["readiness"], "unknown");
        assert!(value["observations"].is_null());
    }

    #[test]
    fn actual_atomic_snapshot_preserves_counters_and_json_types() {
        let shared = AudioSharedState::default();
        shared.set_playing(true);
        shared.set_buffer_fill(42);
        shared.increment_underruns();
        shared.record_callback(512, 80);
        let snapshot = LiveAudioSnapshot::from_shared_state(&shared);
        let report = ResilienceReport::from_snapshot(Ok(Some(snapshot)), false);
        let value = serde_json::to_value(report).unwrap();
        assert_eq!(value["observations"]["underrun_episodes"], 1);
        assert_eq!(value["observations"]["callback_count"], 1);
        assert_eq!(value["observations"]["peak_callback_us"], 80);
        assert_eq!(value["observations"]["buffer_fill_percent"], 42);
        assert_eq!(value["observations"]["playing"], true);
        assert_eq!(shared.underruns(), 1);
        assert_eq!(shared.callback_count(), 1);
    }

    #[test]
    fn deep_guidance_is_opt_in_and_not_native_capture() {
        assert!(
            ResilienceReport::offline(false)
                .windows_trace_instructions
                .is_none()
        );
        let report = ResilienceReport::offline(true);
        assert!(report.windows_trace_instructions.is_some());
        assert!(report.dpc_isr_peak_us.is_none());
        #[cfg(not(windows))]
        {
            assert_eq!(report.dpc_isr, CapabilityStatus::Unavailable);
            assert!(report.windows_trace_instructions.unwrap()[0].contains("unavailable"));
        }
        #[cfg(windows)]
        assert_eq!(report.dpc_isr, CapabilityStatus::ManualOnly);
    }
}
