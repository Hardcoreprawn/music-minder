//! Track list table with virtualization, headers, and row rendering.

use iced::widget::{Space, button, column, container, row, scrollable, text, tooltip};
use iced::{Element, Length};

use crate::db::TrackWithMetadata;
#[allow(unused_imports)]
use crate::health::QualityFlags;
use crate::player::format_duration_secs;
use crate::ui::icons::{self, icon_sized};
use crate::ui::messages::Message;
use crate::ui::state::{LoadedState, SortColumn, virtualization as virt};
use crate::ui::theme::{self, color, radius, spacing, typography};
use crate::ui::views::helpers::{
    LIBRARY_SCROLL_ID, calc_visible_range, format_from_path, is_lossless,
};

/// Renders virtualized track list with play buttons
pub fn track_list(state: &LoadedState) -> Element<'_, Message> {
    // Check for empty library state first
    if state.tracks.is_empty()
        && (state.cloud.tracks.is_empty() || state.cloud.local_only)
        && !state.tracks_loading
    {
        return empty_library_state();
    }

    // Check for loading state
    if state.tracks_loading {
        return loading_state(state.animation_tick);
    }

    // Use filtered indices if filtering is active, otherwise show all tracks
    let total_count = state.library_entries.len();

    // Check for empty search/filter results
    if total_count == 0 {
        return empty_search_state(&state.search_query);
    }

    let (start, end, top, bottom) = calc_visible_range(
        state.scroll_offset,
        state.viewport_height,
        total_count,
        virt::TRACK_ROW_HEIGHT,
    );

    // Enrichment selection (for batch operations)
    let enrichment_selected = state.enrichment.selected_track;
    // Keyboard navigation selection (visual_idx is index into display list)
    let keyboard_selection = state.library_selection;

    // Build track rows based on whether we're filtering or not
    let items: Vec<Element<Message>> = state.library_entries[start..end]
        .iter()
        .enumerate()
        .map(|(i, entry)| {
            let visual_idx = start + i;
            if let crate::ui::cloud::LibraryEntry::Cloud(index) = entry {
                let track = &state.cloud.tracks[*index];
                let identity =
                    soundstore::catalog::SourceIdentity::OneDrive(track.identity.clone());
                let title = track
                    .title
                    .as_deref()
                    .filter(|title| !title.trim().is_empty())
                    .unwrap_or("OneDrive track");
                let location = track
                    .display_path
                    .as_ref()
                    .map(|path| path.0.as_str())
                    .unwrap_or("Remote location unavailable");
                let bg = if keyboard_selection == Some(visual_idx) {
                    color::PRIMARY
                } else if visual_idx.is_multiple_of(2) {
                    color::BASE
                } else {
                    color::SURFACE
                };
                return container(
                    row![
                        container(
                            row![
                                button("▶")
                                    .padding([spacing::XS, spacing::SM])
                                    .style(theme::button_ghost)
                                    .on_press(Message::Cloud(
                                        crate::ui::cloud::CloudMessage::Play(
                                            identity.clone(),
                                            false
                                        )
                                    )),
                                button("+")
                                    .padding([spacing::XS, spacing::SM])
                                    .style(theme::button_ghost)
                                    .on_press(Message::Cloud(
                                        crate::ui::cloud::CloudMessage::Play(identity, true)
                                    )),
                            ]
                            .align_y(iced::Alignment::Center),
                        )
                        .width(Length::Fixed(70.0)),
                        container(
                            text("—")
                                .size(typography::SIZE_TINY)
                                .color(color::TEXT_MUTED)
                        )
                        .width(Length::Fixed(20.0))
                        .center_x(Length::Fixed(20.0)),
                        container(tooltip(
                            button(
                                row![
                                    text(title)
                                        .size(typography::SIZE_SMALL)
                                        .color(color::TEXT_PRIMARY),
                                    Space::new().width(spacing::SM),
                                    text("OneDrive • read-only")
                                        .size(typography::SIZE_TINY)
                                        .color(color::TEXT_MUTED),
                                ]
                                .align_y(iced::Alignment::Center),
                            )
                            .on_press(Message::LibrarySelectIndex(visual_idx))
                            .width(Length::Fill)
                            .style(theme::button_ghost),
                            text(location).size(typography::SIZE_TINY),
                            tooltip::Position::Top,
                        ))
                        .width(Length::FillPortion(3)),
                        container(
                            text("—")
                                .size(typography::SIZE_SMALL)
                                .color(color::TEXT_MUTED)
                        )
                        .width(Length::FillPortion(2)),
                        container(
                            text("—")
                                .size(typography::SIZE_TINY)
                                .color(color::TEXT_MUTED)
                        )
                        .width(Length::FillPortion(2)),
                        container(
                            text("—")
                                .size(typography::SIZE_TINY)
                                .color(color::TEXT_MUTED)
                        )
                        .width(Length::Fixed(50.0)),
                        container(
                            text("—")
                                .size(typography::SIZE_TINY)
                                .color(color::TEXT_MUTED)
                        )
                        .width(Length::Fixed(60.0)),
                        container(
                            text("—")
                                .size(typography::SIZE_TINY)
                                .color(color::TEXT_MUTED)
                        )
                        .width(Length::Fixed(60.0)),
                    ]
                    .spacing(spacing::SM)
                    .align_y(iced::Alignment::Center),
                )
                .height(virt::TRACK_ROW_HEIGHT)
                .width(Length::Fill)
                .style(move |_| container::Style {
                    background: Some(bg.into()),
                    ..Default::default()
                })
                .into();
            }
            let crate::ui::cloud::LibraryEntry::Local(idx) = *entry else {
                unreachable!()
            };
            let t = &state.tracks[idx];
            let is_enrichment_selected = enrichment_selected == Some(idx);
            let is_keyboard_selected = keyboard_selection == Some(visual_idx);
            track_row(
                t,
                idx,
                is_enrichment_selected,
                is_keyboard_selected,
                visual_idx,
            )
        })
        .collect();

    scrollable(
        column![
            Space::new().height(Length::Fixed(top)),
            column(items).width(Length::Fill),
            Space::new().height(Length::Fixed(bottom)),
        ]
        .width(Length::Fill),
    )
    .id(LIBRARY_SCROLL_ID)
    .height(Length::Fill)
    .width(Length::Fill)
    .on_scroll(Message::ScrollChanged)
    .style(theme::scrollbar_style)
    .into()
}

/// Renders the table header row with sortable columns
pub fn track_table_header(state: &LoadedState) -> Element<'_, Message> {
    container(
        row![
            // Spacer for play/queue buttons
            Space::new().width(Length::Fixed(70.0)),
            // Quality column (non-sortable for now) with tooltip
            tooltip(
                container(
                    text("Q")
                        .size(typography::SIZE_TINY)
                        .color(color::TEXT_MUTED)
                )
                .width(Length::Fixed(20.0))
                .center_x(Length::Fixed(20.0)),
                column![
                    text("Quality Score").size(typography::SIZE_SMALL),
                    text("Metadata completeness (0-100%)").size(typography::SIZE_TINY),
                    Space::new().height(spacing::XS),
                    text("★ 90%+ Excellent")
                        .size(typography::SIZE_TINY)
                        .color(color::SUCCESS),
                    text("● 70%+ Good")
                        .size(typography::SIZE_TINY)
                        .color(color::TEXT_SECONDARY),
                    text("◐ 50%+ Fair - some issues")
                        .size(typography::SIZE_TINY)
                        .color(color::WARNING),
                    text("○ <50% Needs attention")
                        .size(typography::SIZE_TINY)
                        .color(color::ERROR),
                    Space::new().height(spacing::XS),
                    text("Deductions:")
                        .size(typography::SIZE_TINY)
                        .color(color::TEXT_MUTED),
                    text("-10 No MusicBrainz ID")
                        .size(typography::SIZE_TINY)
                        .color(color::TEXT_MUTED),
                    text("-10 Never fingerprinted")
                        .size(typography::SIZE_TINY)
                        .color(color::TEXT_MUTED),
                    text("-5 Missing year/track#")
                        .size(typography::SIZE_TINY)
                        .color(color::TEXT_MUTED),
                ]
                .spacing(2),
                tooltip::Position::Bottom,
            )
            .gap(spacing::XS)
            .style(|_| container::Style {
                background: Some(iced::Background::Color(color::SURFACE_ELEVATED)),
                border: iced::Border {
                    color: color::BORDER_SUBTLE,
                    width: 1.0,
                    radius: radius::SM.into(),
                },
                ..Default::default()
            }),
            // Title column
            sortable_header("Title", SortColumn::Title, state, 3),
            // Artist column
            sortable_header("Artist", SortColumn::Artist, state, 2),
            // Album column
            sortable_header("Album", SortColumn::Album, state, 2),
            // Year column
            container(sortable_header_btn("Year", SortColumn::Year, state))
                .width(Length::Fixed(50.0)),
            // Duration column
            container(sortable_header_btn("Time", SortColumn::Duration, state))
                .width(Length::Fixed(60.0)),
            // Format column
            container(sortable_header_btn("Format", SortColumn::Format, state))
                .width(Length::Fixed(60.0)),
        ]
        .spacing(spacing::SM),
    )
    .padding([spacing::XS, 0.0])
    .style(|_| container::Style {
        background: Some(iced::Background::Color(color::SURFACE)),
        border: iced::Border {
            color: color::BORDER_SUBTLE,
            width: 1.0,
            radius: 0.0.into(),
        },
        ..Default::default()
    })
    .into()
}

/// Creates a sortable header button that fills available space
fn sortable_header<'a>(
    label: &'static str,
    col: SortColumn,
    state: &LoadedState,
    portion: u16,
) -> Element<'a, Message> {
    let is_sorted = state.sort_column == col;
    let arrow = if is_sorted {
        if state.sort_ascending {
            icons::ARROW_UP
        } else {
            icons::ARROW_DOWN
        }
    } else {
        ' '
    };
    let text_color = if is_sorted {
        color::TEXT_PRIMARY
    } else {
        color::TEXT_MUTED
    };

    button(
        row![
            text(label).size(typography::SIZE_SMALL).color(text_color),
            if is_sorted {
                container(icon_sized(arrow, typography::SIZE_TINY).color(text_color))
                    .padding([0.0, spacing::XS])
            } else {
                container(Space::new().width(0))
            },
        ]
        .align_y(iced::Alignment::Center),
    )
    .padding([spacing::XS, spacing::SM])
    .style(header_btn_style)
    .on_press(Message::SortByColumn(col))
    .width(Length::FillPortion(portion))
    .into()
}

/// Creates a sortable header button for fixed-width columns
fn sortable_header_btn<'a>(
    label: &'static str,
    col: SortColumn,
    state: &LoadedState,
) -> Element<'a, Message> {
    let is_sorted = state.sort_column == col;
    let text_color = if is_sorted {
        color::TEXT_PRIMARY
    } else {
        color::TEXT_MUTED
    };

    button(text(label).size(typography::SIZE_SMALL).color(text_color))
        .padding([spacing::XS, spacing::SM])
        .style(header_btn_style)
        .on_press(Message::SortByColumn(col))
        .into()
}

/// Style for header buttons
fn header_btn_style(_theme: &iced::Theme, status: button::Status) -> button::Style {
    let bg = match status {
        button::Status::Hovered => Some(iced::Background::Color(color::SURFACE_HOVER)),
        _ => None,
    };
    button::Style {
        background: bg,
        text_color: color::TEXT_SECONDARY,
        border: iced::Border::default(),
        ..Default::default()
    }
}

/// Renders a single track row with hover states and format badges
///
/// - `is_enrichment_selected`: Track is selected for enrichment operations
/// - `is_keyboard_selected`: Track is selected via keyboard navigation (visual focus)
/// - `visual_idx`: Index in the displayed list (for keyboard navigation selection)
fn track_row(
    t: &TrackWithMetadata,
    idx: usize,
    is_enrichment_selected: bool,
    is_keyboard_selected: bool,
    visual_idx: usize,
) -> Element<'_, Message> {
    let format_str = format_from_path(&t.path);
    let lossless = is_lossless(format_str);

    // Format badge colors - subtle differentiation
    let (badge_bg, badge_text) = if lossless {
        (color::SURFACE_ELEVATED, color::SUCCESS) // Green text, subtle bg
    } else {
        (color::SURFACE_ELEVATED, color::TEXT_MUTED)
    };

    let year_str = t.year.map(|y| y.to_string()).unwrap_or_default();
    let duration_str = format_duration_secs(t.duration.unwrap_or(0) as f32);

    // Row background based on selection and alternating
    // Priority: keyboard selection > enrichment selection > alternating
    let base_bg = if is_keyboard_selected {
        color::PRIMARY // Bright highlight for keyboard focus
    } else if is_enrichment_selected {
        color::PRIMARY_PRESSED
    } else if visual_idx.is_multiple_of(2) {
        color::BASE
    } else {
        color::SURFACE
    };

    let text_color = if is_keyboard_selected || is_enrichment_selected {
        color::TEXT_PRIMARY
    } else {
        color::TEXT_SECONDARY
    };
    let muted_color = if is_keyboard_selected || is_enrichment_selected {
        color::TEXT_SECONDARY
    } else {
        color::TEXT_MUTED
    };

    // Left border indicator for keyboard selection
    let selection_indicator = if is_keyboard_selected {
        container(Space::new().width(3))
            .height(Length::Fixed(virt::TRACK_ROW_HEIGHT))
            .style(|_| container::Style {
                background: Some(iced::Background::Color(color::PRIMARY)),
                ..Default::default()
            })
    } else {
        container(Space::new().width(3)) // Same width placeholder to keep alignment
    };

    // Quality indicator
    let quality_indicator = quality_badge(t);

    let row_content = row![
        // Selection indicator (left edge highlight)
        selection_indicator,
        // Play button
        button(icon_sized(icons::PLAY, typography::SIZE_TINY).color(color::TEXT_MUTED))
            .padding([spacing::XS, spacing::SM])
            .style(theme::button_ghost)
            .on_press(Message::PlayerPlayTrack(idx)),
        // Queue button
        button(icon_sized(icons::PLUS, typography::SIZE_TINY).color(color::TEXT_MUTED))
            .padding([spacing::XS, spacing::SM])
            .style(theme::button_ghost)
            .on_press(Message::PlayerQueueTrack(idx)),
        // Quality indicator
        quality_indicator,
        // Title
        container(
            text(&t.title)
                .size(typography::SIZE_SMALL)
                .color(text_color)
        )
        .width(Length::FillPortion(3))
        .center_y(Length::Fixed(virt::TRACK_ROW_HEIGHT)),
        // Artist
        container(
            text(&t.artist_name)
                .size(typography::SIZE_SMALL)
                .color(text_color)
        )
        .width(Length::FillPortion(2))
        .center_y(Length::Fixed(virt::TRACK_ROW_HEIGHT)),
        // Album
        container(
            text(&t.album_name)
                .size(typography::SIZE_TINY)
                .color(muted_color)
        )
        .width(Length::FillPortion(2))
        .center_y(Length::Fixed(virt::TRACK_ROW_HEIGHT)),
        // Year
        container(
            text(year_str)
                .size(typography::SIZE_TINY)
                .color(muted_color)
        )
        .width(Length::Fixed(50.0))
        .center_y(Length::Fixed(virt::TRACK_ROW_HEIGHT)),
        // Duration
        container(
            text(duration_str)
                .size(typography::SIZE_TINY)
                .color(muted_color)
        )
        .width(Length::Fixed(60.0))
        .center_y(Length::Fixed(virt::TRACK_ROW_HEIGHT)),
        // Format badge
        container(
            container(
                text(format_str)
                    .size(typography::SIZE_TINY)
                    .color(badge_text)
            )
            .padding([2.0, spacing::XS])
            .style(move |_| container::Style {
                background: Some(iced::Background::Color(badge_bg)),
                border: iced::Border {
                    radius: radius::SM.into(),
                    ..Default::default()
                },
                ..Default::default()
            })
        )
        .width(Length::Fixed(60.0))
        .center_y(Length::Fixed(virt::TRACK_ROW_HEIGHT))
        .center_x(Length::Fixed(60.0)),
        // Context menu button (opens track detail for now, will become dropdown)
        button(icon_sized(icons::ELLIPSIS_V, typography::SIZE_SMALL).color(color::TEXT_MUTED))
            .padding([spacing::XS, spacing::SM])
            .style(theme::button_ghost)
            .on_press(Message::TrackDetailOpen(idx)),
        // Right padding to match left side and avoid scrollbar
        Space::new().width(spacing::SM),
    ]
    .spacing(spacing::SM)
    .align_y(iced::Alignment::Center);

    // Wrap in button for hover effect and selection
    // Click selects the track for keyboard navigation
    button(
        container(row_content)
            .height(Length::Fixed(virt::TRACK_ROW_HEIGHT))
            .width(Length::Fill),
    )
    .style(move |_theme, status| {
        let bg = match status {
            button::Status::Hovered => color::SURFACE_HOVER,
            button::Status::Pressed => color::SURFACE_ELEVATED,
            _ => base_bg,
        };
        button::Style {
            background: Some(iced::Background::Color(bg)),
            text_color,
            border: iced::Border::default(),
            ..Default::default()
        }
    })
    .padding(0)
    .width(Length::Fill)
    .on_press(Message::LibrarySelectIndex(visual_idx))
    .into()
}

/// Render quality indicator badge with tooltip
fn quality_badge(t: &TrackWithMetadata) -> Element<'_, Message> {
    let (icon, icon_color, tooltip_text) = match t.quality_score {
        None => {
            // Never checked
            ('?', color::TEXT_MUTED, "Not yet analyzed".to_string())
        }
        Some(score) if score >= 90 => ('★', color::SUCCESS, format!("Excellent ({score}%)")),
        Some(score) if score >= 70 => ('●', color::TEXT_SECONDARY, format!("Good ({score}%)")),
        Some(score) if score >= 50 => {
            // Build tooltip with specific issues
            let flags = t.quality_flags();
            let issues = flags.descriptions().join(", ");
            let tip = if issues.is_empty() {
                format!("Fair ({score}%)")
            } else {
                format!("Fair ({score}%): {issues}")
            };
            ('◐', color::WARNING, tip)
        }
        Some(score) => {
            // Poor quality - show what's wrong
            let flags = t.quality_flags();
            let issues = flags.descriptions().join(", ");
            let tip = if issues.is_empty() {
                format!("Needs attention ({score}%)")
            } else {
                format!("Needs attention ({score}%): {issues}")
            };
            ('○', color::ERROR, tip)
        }
    };

    tooltip(
        container(
            text(icon.to_string())
                .size(typography::SIZE_TINY)
                .color(icon_color),
        )
        .width(Length::Fixed(20.0))
        .center_x(Length::Fixed(20.0))
        .center_y(Length::Fixed(virt::TRACK_ROW_HEIGHT)),
        text(tooltip_text).size(typography::SIZE_TINY),
        tooltip::Position::Top,
    )
    .gap(spacing::XS)
    .style(|_| container::Style {
        background: Some(iced::Background::Color(color::SURFACE_ELEVATED)),
        border: iced::Border {
            color: color::BORDER_SUBTLE,
            width: 1.0,
            radius: radius::SM.into(),
        },
        ..Default::default()
    })
    .into()
}

/// Empty state when library has no tracks
fn empty_library_state() -> Element<'static, Message> {
    use crate::ui::icons;

    container(
        column![
            icon_sized(icons::MUSIC, 48).color(color::TEXT_MUTED),
            Space::new().height(spacing::MD),
            text("No tracks in library")
                .size(typography::SIZE_HEADING)
                .color(color::TEXT_PRIMARY),
            Space::new().height(spacing::SM),
            text("Scan a folder to add your music collection")
                .size(typography::SIZE_BODY)
                .color(color::TEXT_MUTED),
            Space::new().height(spacing::LG),
            text("Use the path field above and click 'Scan' to get started")
                .size(typography::SIZE_SMALL)
                .color(color::TEXT_MUTED),
        ]
        .align_x(iced::Alignment::Center)
        .spacing(0),
    )
    .padding(spacing::XXL)
    .center_x(Length::Fill)
    .center_y(Length::Fill)
    .into()
}

/// Empty state when search/filter returns no results
fn empty_search_state(query: &str) -> Element<'_, Message> {
    use crate::ui::icons;

    let message = if query.is_empty() {
        "No tracks match the current filters".to_string()
    } else {
        format!("No results for \"{query}\"")
    };

    container(
        column![
            icon_sized(icons::SEARCH, 32).color(color::TEXT_MUTED),
            Space::new().height(spacing::MD),
            text(message)
                .size(typography::SIZE_BODY)
                .color(color::TEXT_MUTED),
            Space::new().height(spacing::SM),
            text("Try a different search term or clear filters")
                .size(typography::SIZE_SMALL)
                .color(color::TEXT_MUTED),
        ]
        .align_x(iced::Alignment::Center)
        .spacing(0),
    )
    .padding(spacing::XL)
    .center_x(Length::Fill)
    .center_y(Length::Fill)
    .into()
}

/// Loading state when tracks are being fetched
fn loading_state(tick: u32) -> Element<'static, Message> {
    use super::super::loading::{LoadingContext, loading_state_large};
    loading_state_large(LoadingContext::Library, tick, None)
}
