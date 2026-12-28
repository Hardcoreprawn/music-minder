//! Live software playback observations, separate from system diagnostics.

use iced::widget::{column, container, progress_bar, row, text};
use iced::{Element, Length};

use crate::player::BufferConfig;
use crate::ui::messages::Message;
use crate::ui::playback_health::{evidence_summary, signal_path};
use crate::ui::state::LoadedState;
use crate::ui::theme::{self, color, spacing, typography};

/// Render the signal path and bounded UI-thread playback observations.
pub fn playback_health_view(state: &LoadedState) -> Element<'_, Message> {
    let label = |content: String| {
        text(content)
            .size(typography::SIZE_SMALL)
            .color(color::TEXT_SECONDARY)
    };
    let nodes: Vec<Element<Message>> = signal_path(&state.player_state)
        .into_iter()
        .map(|stage| {
            container(label(stage))
                .padding(spacing::SM)
                .width(Length::FillPortion(1))
                .style(|_| theme::card_elevated_style())
                .into()
        })
        .collect();
    let mut content = column![
        text("Playback Health")
            .size(typography::SIZE_HEADING)
            .color(color::TEXT_PRIMARY),
        label("Signal path: source → processing → software queue → device".into()),
        row(nodes).spacing(spacing::XS),
    ]
    .spacing(spacing::SM);

    if let Some(telemetry) = &state.playback_telemetry {
        let observations = &telemetry.observations;
        let warning = observations.device_lost
            || observations.underrun_episodes > 0
            || observations.deadline_misses > 0;
        content = content.push(text(telemetry.status()).size(typography::SIZE_SMALL).color(
            if warning {
                color::WARNING
            } else {
                color::TEXT_PRIMARY
            },
        ));
        if observations.callback_count > 0 {
            content = content
                .push(label(format!(
                    "Measured queue fill: {}% • unused capacity: {}%",
                    observations.buffer_fill_percent,
                    100_u32.saturating_sub(observations.buffer_fill_percent)
                )))
                .push(
                    progress_bar(0.0..=100.0, observations.buffer_fill_percent as f32)
                        .girth(4)
                        .style(theme::progress_bar_style),
                );
        }
        content = content
            .push(label(telemetry.queue_delay(&state.player_state.quality)))
            .push(label(format!(
                "Measured since counter reset: {} callbacks • {}",
                observations.callback_count,
                if observations.callback_count == 0 {
                    "peak work unavailable".into()
                } else {
                    format!("peak callback work {} µs", observations.peak_callback_us)
                }
            )))
            .push(label(format!(
                "Starvation: {} episodes / {} missing output samples\nLow-water callbacks: {} • callback deadline misses: {}",
                observations.underrun_episodes,
                observations.missing_samples,
                observations.low_water_callbacks,
                observations.deadline_misses,
            )));
    } else {
        content = content.push(label("Live callback telemetry unavailable".into()));
    }

    content = content.push(label(state.playback_report.as_ref().map_or_else(
        || "Shared evidence classification: awaiting a sample".into(),
        evidence_summary,
    )));

    let config = BufferConfig::default();
    content = content
        .push(label(format!(
            "Default software policy: {} ms capacity / {} ms startup / {} ms recovery",
            config.capacity_ms, config.startup_ms, config.recovery_ms
        )))
        .push(label(
            "End-to-end fidelity: bit-perfect unverified; lossless describes the source, not the output.\nDecode timing, device/OS delay and end-to-end audible latency are not measured.\nBottleneck attribution unavailable: software symptoms cannot identify a driver/DPC fault.\nIndependent observations update ~4 times/s; shared classification runs on a worker ~once/s.\nCumulative counters are not a current-fault verdict."
                .into(),
        ));

    container(content)
        .padding(spacing::MD)
        .width(Length::Fill)
        .style(|_| theme::card_style())
        .into()
}
