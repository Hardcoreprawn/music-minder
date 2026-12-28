//! Results section for the enrich pane.

use iced::widget::{Space, button, column, container, row, scrollable, text};
use iced::{Element, Length};

use crate::ui::icons::{self, icon_sized};
use crate::ui::messages::Message;
use crate::ui::state::{EnrichmentPaneState, EnrichmentResult, ResultStatus};
use crate::ui::theme::{self, color, spacing, typography};

/// Results section showing identification outcomes
pub fn results_section(enrich: &EnrichmentPaneState) -> Element<'_, Message> {
    let header = row![
        text("RESULTS")
            .size(typography::SIZE_TINY)
            .color(color::TEXT_MUTED),
        Space::new().width(Length::Fill),
    ]
    .align_y(iced::Alignment::Center);

    let results_list: Vec<Element<Message>> = enrich
        .results
        .iter()
        .enumerate()
        .map(|(i, result)| result_row(i, result))
        .collect();

    container(
        column![
            header,
            Space::new().height(spacing::SM),
            scrollable(column(results_list).spacing(spacing::XS)).height(Length::FillPortion(1)),
        ]
        .spacing(0),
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
    .height(Length::FillPortion(1))
    .into()
}

/// Single result row
fn result_row(index: usize, result: &EnrichmentResult) -> Element<'_, Message> {
    let (status_icon, status_color) = match result.status {
        ResultStatus::Success => (icons::CIRCLE_CHECK, color::SUCCESS),
        ResultStatus::Warning => (icons::CIRCLE_EXCLAIM, color::WARNING),
        ResultStatus::Error => (icons::CIRCLE_XMARK, color::ERROR),
        ResultStatus::Pending => (icons::SPINNER, color::TEXT_MUTED),
    };

    // Confidence bar - simplified to just show percentage
    let confidence_widget: Element<Message> = if let Some(conf) = result.confidence {
        let conf_color = if conf >= 0.9 {
            color::SUCCESS
        } else if conf >= 0.7 {
            color::WARNING
        } else {
            color::ERROR
        };

        text(format!("{:.0}%", conf * 100.0))
            .size(typography::SIZE_SMALL)
            .color(conf_color)
            .into()
    } else {
        Space::new().width(0).height(0).into()
    };

    // Main content
    let title_text = result.title.as_deref().unwrap_or("Unknown");

    // Error details (for failed results)
    let error_details: Option<Element<Message>> = if result.status == ResultStatus::Error {
        result.error.as_ref().map(|err_msg| {
            let mut error_items: Vec<Element<Message>> = vec![
                text(err_msg)
                    .size(typography::SIZE_TINY)
                    .color(color::ERROR)
                    .into(),
            ];

            // Show error category if available
            if let Some(ref category) = result.error_category {
                let category_text = format!("Category: {}", category.label());
                let category_color = match category {
                    crate::enrichment::ErrorCategory::Recoverable => color::SUCCESS,
                    crate::enrichment::ErrorCategory::Fixable => color::WARNING,
                    crate::enrichment::ErrorCategory::Permanent => color::TEXT_MUTED,
                };
                error_items.push(Space::new().height(spacing::XS).into());
                error_items.push(
                    text(category_text)
                        .size(typography::SIZE_TINY)
                        .color(category_color)
                        .into(),
                );
            }

            // Show guidance if available
            if let Some(ref guidance) = result.error_guidance {
                error_items.push(Space::new().height(spacing::XS).into());
                error_items.push(
                    text(guidance)
                        .size(typography::SIZE_TINY)
                        .color(color::TEXT_SECONDARY)
                        .into(),
                );
            }

            container(column(error_items).spacing(0))
                .padding(spacing::SM)
                .style(|_| container::Style {
                    background: Some(iced::Background::Color(color::SURFACE)),
                    border: iced::Border {
                        color: color::ERROR,
                        width: 1.0,
                        radius: 4.0.into(),
                    },
                    ..Default::default()
                })
                .width(Length::Fill)
                .into()
        })
    } else {
        None
    };

    let changes_text: Element<Message> = if !result.changes.is_empty() {
        let changes_str = result.changes.join(", ");
        text(changes_str)
            .size(typography::SIZE_TINY)
            .color(color::TEXT_MUTED)
            .into()
    } else {
        Space::new().width(0).height(0).into()
    };

    // Review button - toggles alternatives visibility
    let review_label = if result.show_alternatives && !result.alternatives.is_empty() {
        "Collapse ▲"
    } else if !result.alternatives.is_empty() {
        "Review ▼"
    } else {
        "Review"
    };

    let review_btn = button(
        text(review_label)
            .size(typography::SIZE_TINY)
            .color(color::TEXT_SECONDARY),
    )
    .padding([spacing::XS, spacing::SM])
    .style(theme::button_ghost)
    .on_press(Message::EnrichToggleAlternatives(index));

    let write_btn = if result.status == ResultStatus::Success {
        button(
            text("Write")
                .size(typography::SIZE_TINY)
                .color(color::PRIMARY),
        )
        .padding([spacing::XS, spacing::SM])
        .style(theme::button_ghost)
        .on_press(Message::EnrichWriteResult(index))
    } else {
        button(
            text("Write")
                .size(typography::SIZE_TINY)
                .color(color::TEXT_MUTED),
        )
        .padding([spacing::XS, spacing::SM])
        .style(theme::button_ghost)
    };

    // Alternatives section (shown when expanded)
    let mut content_items: Vec<Element<Message>> = vec![
        row![
            icon_sized(status_icon, typography::SIZE_SMALL).color(status_color),
            Space::new().width(spacing::SM),
            text(title_text)
                .size(typography::SIZE_SMALL)
                .color(color::TEXT_PRIMARY),
            Space::new().width(Length::Fill),
            confidence_widget,
            Space::new().width(spacing::MD),
            review_btn,
            write_btn,
        ]
        .align_y(iced::Alignment::Center)
        .into(),
        changes_text,
    ];

    // Add error details if available
    if let Some(error_widget) = error_details {
        content_items.push(error_widget);
    }

    // Add alternatives list if expanded and available
    if result.show_alternatives && !result.alternatives.is_empty() {
        content_items.push(
            container(
                column![
                    text("Also found on:")
                        .size(typography::SIZE_TINY)
                        .color(color::TEXT_MUTED),
                    Space::new().height(spacing::XS),
                    column(
                        result
                            .alternatives
                            .iter()
                            .enumerate()
                            .map(|(alt_idx, alt)| alternative_row(index, alt_idx, alt))
                            .collect::<Vec<_>>()
                    )
                    .spacing(spacing::XS)
                ]
                .spacing(spacing::XS),
            )
            .padding(spacing::SM)
            .style(|_| container::Style {
                background: Some(iced::Background::Color(color::SURFACE)),
                border: iced::Border {
                    color: color::BORDER_SUBTLE,
                    width: 1.0,
                    radius: 4.0.into(),
                },
                ..Default::default()
            })
            .width(Length::Fill)
            .into(),
        );
    }

    container(column(content_items).spacing(spacing::SM))
        .padding(spacing::SM)
        .style(|_| container::Style {
            background: Some(iced::Background::Color(color::SURFACE_ELEVATED)),
            border: iced::Border {
                color: color::BORDER_SUBTLE,
                width: 1.0,
                radius: 4.0.into(),
            },
            ..Default::default()
        })
        .into()
}

/// Single alternative match row (shown within result when expanded)
fn alternative_row(
    result_idx: usize,
    alt_idx: usize,
    alt: &crate::ui::state::AlternativeMatch,
) -> Element<'static, Message> {
    let alt_color = if alt.confidence >= 0.9 {
        color::SUCCESS
    } else if alt.confidence >= 0.7 {
        color::WARNING
    } else {
        color::ERROR
    };

    let year_text = alt.year.map(|y| format!(" ({y})")).unwrap_or_default();

    let select_btn = button(
        text("Select")
            .size(typography::SIZE_TINY)
            .color(color::PRIMARY),
    )
    .padding([spacing::XS, spacing::SM])
    .style(theme::button_ghost)
    .on_press(Message::EnrichSelectAlternative(result_idx, alt_idx));

    row![
        text("○")
            .size(typography::SIZE_SMALL)
            .color(color::TEXT_MUTED),
        Space::new().width(spacing::SM),
        text(format!("{}{}", alt.album, year_text))
            .size(typography::SIZE_SMALL)
            .color(color::TEXT_PRIMARY),
        Space::new().width(Length::Fill),
        text(format!("{:.0}%", alt.confidence * 100.0))
            .size(typography::SIZE_SMALL)
            .color(alt_color),
        Space::new().width(spacing::MD),
        select_btn,
    ]
    .align_y(iced::Alignment::Center)
    .into()
}
