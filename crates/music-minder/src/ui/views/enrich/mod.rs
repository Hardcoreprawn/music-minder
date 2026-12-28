//! Enrich pane - batch metadata identification and tagging.
//!
//! This pane provides:
//! - Status indicators for fpcalc, API key, rate limits
//! - Track selection with checkboxes
//! - Options for fill-only vs overwrite
//! - Progress display during identification
//! - Results list with confidence scores
//! - Batch write actions

mod results;
mod selection;
mod status;

use iced::widget::{Space, button, checkbox, column, container, row, text};
use iced::{Element, Length};

use crate::ui::icons::{self, icon_sized};
use crate::ui::messages::Message;
use crate::ui::state::LoadedState;
use crate::ui::theme::{self, color, spacing, typography};

use results::results_section;
use selection::selection_section;
use status::status_section;

/// Main enrich pane view
pub fn enrich_pane(s: &LoadedState) -> Element<'_, Message> {
    let enrich = &s.enrichment_pane;

    // Header
    let header = text("Enrich Library")
        .size(typography::SIZE_TITLE)
        .color(color::TEXT_PRIMARY);

    // Status section (fpcalc, API key, rate limit)
    let status = status_section(enrich);

    // Track selection section
    let selection = selection_section(s);

    // Options section
    let options = options_section(enrich);

    // Action button
    let can_identify = enrich.fpcalc_available
        && !enrich.api_key.is_empty()
        && !enrich.selected_tracks.is_empty()
        && !enrich.is_identifying;

    let identify_btn = if enrich.is_identifying {
        button(
            row![
                icon_sized(icons::SPINNER, typography::SIZE_BODY).color(color::TEXT_INVERSE),
                text("Identifying...").color(color::TEXT_INVERSE),
            ]
            .spacing(spacing::SM)
            .align_y(iced::Alignment::Center),
        )
        .padding([spacing::SM, spacing::LG])
        .style(theme::button_primary)
    } else {
        let btn = button(
            row![
                icon_sized(icons::WAND, typography::SIZE_BODY).color(color::TEXT_INVERSE),
                text("Identify Selected").color(color::TEXT_INVERSE),
            ]
            .spacing(spacing::SM)
            .align_y(iced::Alignment::Center),
        )
        .padding([spacing::SM, spacing::LG])
        .style(theme::button_primary);

        if can_identify {
            btn.on_press(Message::EnrichBatchIdentify)
        } else {
            btn
        }
    };

    // Progress section (visible during identification)
    let progress = if enrich.is_identifying || !enrich.results.is_empty() {
        progress_section(enrich, s.animation_tick)
    } else {
        Space::new().width(0).height(0).into()
    };

    // Results section
    let results = if !enrich.results.is_empty() {
        results_section(enrich)
    } else {
        Space::new().width(0).height(0).into()
    };

    // Batch actions (visible when we have confirmed results or retriable failures)
    let batch_actions = if enrich.has_confirmed_results() || enrich.has_retriable_failures() {
        batch_actions_section(enrich)
    } else {
        Space::new().width(0).height(0).into()
    };

    column![
        header,
        Space::new().height(spacing::LG),
        status,
        Space::new().height(spacing::LG),
        selection,
        Space::new().height(spacing::MD),
        options,
        Space::new().height(spacing::MD),
        identify_btn,
        Space::new().height(spacing::LG),
        progress,
        results,
        batch_actions,
    ]
    .spacing(0)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

/// Options section - fill-only, cover art toggles
fn options_section(enrich: &crate::ui::state::EnrichmentPaneState) -> Element<'_, Message> {
    let fill_only_checkbox = checkbox(enrich.fill_only)
        .label("Fill missing only (safe)")
        .text_size(typography::SIZE_BODY)
        .on_toggle(Message::EnrichFillOnlyToggled);

    let cover_art_checkbox = checkbox(enrich.fetch_cover_art)
        .label("Fetch cover art")
        .text_size(typography::SIZE_BODY)
        .on_toggle(Message::EnrichFetchCoverArtToggled);

    container(
        column![
            text("OPTIONS")
                .size(typography::SIZE_TINY)
                .color(color::TEXT_MUTED),
            Space::new().height(spacing::SM),
            fill_only_checkbox,
            cover_art_checkbox,
        ]
        .spacing(spacing::XS),
    )
    .padding(spacing::MD)
    .style(|_| container::Style {
        background: Some(iced::Background::Color(color::SURFACE)),
        border: iced::Border {
            color: color::BORDER_SUBTLE,
            width: 1.0,
            radius: 6.0.into(),
        },
        ..Default::default()
    })
    .width(Length::Fill)
    .into()
}

/// Progress section with determinate bar and fun messages
fn progress_section(
    enrich: &crate::ui::state::EnrichmentPaneState,
    tick: u32,
) -> Element<'_, Message> {
    use super::loading::LoadingContext;

    let total = enrich.selected_tracks.len();
    let completed = enrich.results.len();
    let progress_pct = if total > 0 {
        (completed as f32 / total as f32).min(1.0)
    } else {
        0.0
    };

    // Use fun message if still identifying, otherwise show completion
    let progress_text = if enrich.is_identifying {
        let fun_msg = LoadingContext::Identifying.message_for_tick(tick);
        format!("{fun_msg} ({completed}/{total})")
    } else {
        format!("Complete: {completed}/{total}")
    };

    // Simple progress bar using containers
    let bar_width = 300.0;
    let filled_width = bar_width * progress_pct;

    let progress_bar = container(
        container(
            Space::new()
                .width(Length::Fixed(filled_width))
                .height(Length::Fixed(8.0)),
        )
        .style(|_| container::Style {
            background: Some(iced::Background::Color(color::PRIMARY)),
            border: iced::Border {
                radius: 4.0.into(),
                ..Default::default()
            },
            ..Default::default()
        }),
    )
    .width(Length::Fixed(bar_width))
    .height(Length::Fixed(8.0))
    .style(|_| container::Style {
        background: Some(iced::Background::Color(color::SURFACE_ELEVATED)),
        border: iced::Border {
            radius: 4.0.into(),
            ..Default::default()
        },
        ..Default::default()
    });

    row![
        text(progress_text)
            .size(typography::SIZE_SMALL)
            .color(color::TEXT_MUTED),
        Space::new().width(spacing::MD),
        progress_bar,
    ]
    .align_y(iced::Alignment::Center)
    .padding([spacing::SM, 0.0])
    .into()
}

/// Batch actions - Write All Confirmed, Retry Failed, Export Report
fn batch_actions_section(enrich: &crate::ui::state::EnrichmentPaneState) -> Element<'_, Message> {
    let mut action_buttons: Vec<Element<Message>> = vec![];

    // Write All Confirmed button (only if we have confirmed results)
    if enrich.has_confirmed_results() {
        let write_all_btn = button(
            row![
                icon_sized(icons::FLOPPY, typography::SIZE_BODY).color(color::TEXT_INVERSE),
                text("Write All Confirmed").color(color::TEXT_INVERSE),
            ]
            .spacing(spacing::SM)
            .align_y(iced::Alignment::Center),
        )
        .padding([spacing::SM, spacing::LG])
        .style(theme::button_primary)
        .on_press(Message::EnrichWriteAllConfirmed);
        action_buttons.push(write_all_btn.into());
    }

    // Retry Failed button (only if we have retriable failures)
    if enrich.has_retriable_failures() {
        let retry_count = enrich.retriable_failure_count();
        let retry_btn = button(
            row![
                icon_sized(icons::ARROW_ROTATE, typography::SIZE_BODY).color(color::TEXT_INVERSE),
                text(format!("Retry Failed ({retry_count})")).color(color::TEXT_INVERSE),
            ]
            .spacing(spacing::SM)
            .align_y(iced::Alignment::Center),
        )
        .padding([spacing::SM, spacing::LG])
        .style(theme::button_primary)
        .on_press(Message::EnrichRetryFailed);

        if !action_buttons.is_empty() {
            action_buttons.push(Space::new().width(spacing::MD).into());
        }
        action_buttons.push(retry_btn.into());
    }

    // Export Report button (always available if we have results)
    if !enrich.results.is_empty() {
        let export_btn = button(
            row![
                icon_sized(icons::FILE_EXPORT, typography::SIZE_BODY).color(color::TEXT_SECONDARY),
                text("Export Report").color(color::TEXT_SECONDARY),
            ]
            .spacing(spacing::SM)
            .align_y(iced::Alignment::Center),
        )
        .padding([spacing::SM, spacing::LG])
        .style(theme::button_secondary)
        .on_press(Message::EnrichExportReport);

        if !action_buttons.is_empty() {
            action_buttons.push(Space::new().width(spacing::MD).into());
        }
        action_buttons.push(export_btn.into());
    }

    container(row(action_buttons).align_y(iced::Alignment::Center))
        .padding([spacing::LG, 0.0])
        .into()
}
