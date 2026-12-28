//! Layout composition and main pane structure.

use crate::ui::icons::{self, icon_sized};
use crate::ui::messages::Message;
use crate::ui::state::{ActivePane, LoadedState};
use crate::ui::theme::{self, color, layout, spacing, typography};
use iced::widget::{Space, button, column, container, mouse_area, row, scrollable, text, tooltip};
use iced::{Element, Length, mouse::Interaction};

use super::diagnostics_view::diagnostics_pane;
use super::enrich::enrich_pane;
use super::library::library_pane;
use super::player::player_controls;
use super::settings::settings_pane;
use super::toast::toast_overlay;
use super::track_detail::track_detail_modal;

/// Main loaded state view - integrated layout with sidebar
pub fn loaded_view(s: &LoadedState) -> Element<'_, Message> {
    let sidebar = sidebar_view(s);
    let main_content = match s.active_pane {
        ActivePane::Library => library_pane(s),
        ActivePane::NowPlaying => now_playing_pane(s),
        ActivePane::PlaybackHealth => scrollable(super::playback_health::playback_health_view(s))
            .height(Length::Fill)
            .style(theme::scrollbar_style)
            .into(),
        ActivePane::Enrich => enrich_pane(s),
        ActivePane::Settings => settings_pane(s),
        ActivePane::Diagnostics => diagnostics_pane(s),
    };

    // Player controls always visible at bottom
    let player_bar = player_controls(s);

    // Main content area with BASE background
    let content_area = container(main_content)
        .width(Length::Fill)
        .height(Length::Fill)
        .padding(spacing::XL)
        .style(|_| container::Style {
            background: Some(iced::Background::Color(color::BASE)),
            ..Default::default()
        });

    let activity = container(
        row![
            text("Last action:")
                .size(typography::SIZE_SMALL)
                .color(color::TEXT_SECONDARY),
            text(&s.status_message)
                .size(typography::SIZE_SMALL)
                .color(color::TEXT_PRIMARY)
                .width(Length::Fill),
        ]
        .spacing(spacing::SM),
    )
    .padding([spacing::XS, spacing::LG])
    .width(Length::Fill)
    .style(|_| theme::container_style(color::SURFACE));

    let base_layout: Element<'_, Message> = column![
        row![sidebar, content_area].height(Length::Fill),
        activity,
        player_bar,
    ]
    .spacing(0)
    .into();

    // Build stack of overlays
    let mut layers: Vec<Element<'_, Message>> = vec![base_layout];

    // Track detail modal (if open)
    if let Some(modal) = track_detail_modal(s) {
        layers.push(modal);
    }

    // Toast notifications (always on top)
    if let Some(toasts) = toast_overlay(&s.toasts) {
        layers.push(toasts);
    }

    if layers.len() == 1 {
        layers.pop().unwrap()
    } else {
        iced::widget::stack(layers).into()
    }
}

/// Watcher status indicator - shows if background scanning is active
fn watcher_status_indicator(s: &LoadedState, collapsed: bool) -> Element<'_, Message> {
    if collapsed {
        // Collapsed: just show a dot indicator
        let (icon, color) = if s.watcher_state.active {
            if s.watcher_state.pending_changes > 0 {
                (icons::SYNC, color::SUCCESS)
            } else {
                (icons::EYE, color::SUCCESS)
            }
        } else {
            (icons::EYE_SLASH, color::TEXT_MUTED)
        };
        container(icon_sized(icon, typography::SIZE_SMALL).color(color))
            .center_x(Length::Fill)
            .into()
    } else {
        // Expanded: full status text
        let status_text: Element<Message> = if s.watcher_state.active {
            if s.watcher_state.pending_changes > 0 {
                // Animated spinner while syncing - fixed width container prevents jank
                let spinner_char = icons::spinner_frame(s.animation_tick);
                row![
                    container(
                        text(spinner_char)
                            .size(typography::SIZE_TINY)
                            .color(color::SUCCESS)
                    )
                    .width(Length::Fixed(12.0))
                    .center_x(Length::Fixed(12.0)),
                    text(format!(
                        "{} local changes pending",
                        s.watcher_state.pending_changes
                    ))
                    .size(typography::SIZE_TINY)
                    .color(color::SUCCESS),
                ]
                .spacing(spacing::XS)
                .into()
            } else {
                row![
                    text("●").size(8).color(color::SUCCESS),
                    text(" Watching local folders")
                        .size(typography::SIZE_TINY)
                        .color(color::TEXT_MUTED),
                ]
                .spacing(spacing::XS)
                .into()
            }
        } else {
            text("Local watching off")
                .size(typography::SIZE_TINY)
                .color(color::TEXT_MUTED)
                .into()
        };

        // Refresh button - disabled while scanning
        let refresh_btn = button(icon_sized(icons::ARROW_ROTATE, typography::SIZE_TINY))
            .padding([spacing::XS, spacing::SM])
            .style(theme::button_ghost);

        let refresh_btn = if s.is_scanning {
            refresh_btn
        } else {
            refresh_btn.on_press(Message::RescanLibrary)
        };

        row![status_text, Space::new().width(Length::Fill), refresh_btn]
            .spacing(spacing::SM)
            .align_y(iced::Alignment::Center)
            .into()
    }
}

/// Horizontal divider for sidebar sections
fn sidebar_divider() -> Element<'static, Message> {
    container(Space::new().width(Length::Fill).height(Length::Fixed(1.0)))
        .style(|_| container::Style {
            background: Some(iced::Background::Color(color::BORDER_SUBTLE)),
            ..Default::default()
        })
        .padding([0.0, spacing::XS])
        .into()
}

/// Sidebar with navigation and status
fn sidebar_view(s: &LoadedState) -> Element<'_, Message> {
    let collapsed = s.sidebar_collapsed;
    let sidebar_width = if collapsed {
        layout::SIDEBAR_COLLAPSED
    } else {
        layout::SIDEBAR_WIDTH
    };

    let is_library = s.active_pane == ActivePane::Library;
    let is_playing = s.active_pane == ActivePane::NowPlaying;
    let is_playback_health = s.active_pane == ActivePane::PlaybackHealth;
    let is_enrich = s.active_pane == ActivePane::Enrich;
    let is_settings = s.active_pane == ActivePane::Settings;
    let is_diagnostics = s.active_pane == ActivePane::Diagnostics;

    // Track count for stats section
    let track_count = s.tracks.len();

    // System status indicator - returns (icon_char, color, label, is_loading)
    let system_status: (char, iced::Color, &str, bool) = if let Some(ref diag) = s.diagnostics {
        let (status_icon, status_color, status_label) = match diag.overall_rating {
            crate::diagnostics::AudioReadiness::Excellent => {
                (icons::CIRCLE_CHECK, color::SUCCESS, "Excellent")
            }
            crate::diagnostics::AudioReadiness::Good => {
                (icons::CIRCLE_CHECK, color::SUCCESS, "Good")
            }
            crate::diagnostics::AudioReadiness::Fair => {
                (icons::CIRCLE_EXCLAIM, color::WARNING, "Fair")
            }
            crate::diagnostics::AudioReadiness::Poor => (icons::CIRCLE_XMARK, color::ERROR, "Poor"),
        };
        (status_icon, status_color, status_label, false)
    } else {
        // Use a placeholder char - we'll render the spinner text directly
        (' ', color::TEXT_MUTED, "...", true)
    };

    // Helper to render the system status icon (animated spinner when loading)
    let render_status_icon = |size: f32| -> Element<'_, Message> {
        if system_status.3 {
            // Loading: use animated ASCII spinner in fixed-width container to prevent jitter
            let spinner_char = icons::spinner_frame(s.animation_tick);
            container(text(spinner_char).size(size).color(system_status.1))
                .width(Length::Fixed(size))
                .center_x(Length::Fixed(size))
                .into()
        } else {
            // Loaded: use Font Awesome icon
            icon_sized(system_status.0, size)
                .color(system_status.1)
                .into()
        }
    };

    // Nav button helper - creates consistent styled buttons with proper icon/text alignment
    let nav_button = |icon: char,
                      label: &'static str,
                      is_active: bool,
                      pane: ActivePane|
     -> Element<'_, Message> {
        let (icon_color, text_color) = if is_active {
            (color::TEXT_PRIMARY, color::TEXT_PRIMARY)
        } else {
            (color::TEXT_MUTED, color::TEXT_SECONDARY)
        };

        let style_fn = if is_active {
            theme::button_nav_active
        } else {
            theme::button_nav
        };

        if collapsed {
            // Collapsed: icon only with tooltip
            let btn = button(
                container(icon_sized(icon, typography::SIZE_BODY).color(icon_color))
                    .center_x(Length::Fill)
                    .center_y(Length::Fill),
            )
            .padding(spacing::SM)
            .width(Length::Fill)
            .height(Length::Fixed(40.0))
            .style(style_fn)
            .on_press(Message::SwitchPane(pane));

            tooltip(btn, label, tooltip::Position::Right)
                .gap(spacing::SM)
                .style(|_| container::Style {
                    background: Some(iced::Background::Color(color::SURFACE_ELEVATED)),
                    border: iced::Border {
                        color: color::BORDER,
                        width: 1.0,
                        radius: 4.0.into(),
                    },
                    ..Default::default()
                })
                .into()
        } else {
            // Expanded: icon + label
            button(
                row![
                    container(icon_sized(icon, typography::SIZE_BODY).color(icon_color))
                        .width(Length::Fixed(24.0)),
                    text(label).size(typography::SIZE_BODY).color(text_color),
                ]
                .spacing(spacing::SM)
                .align_y(iced::Alignment::Center),
            )
            .padding([spacing::SM, spacing::MD])
            .width(Length::Fill)
            .style(style_fn)
            .on_press(Message::SwitchPane(pane))
            .into()
        }
    };

    // Toggle collapse button
    let toggle_icon = if collapsed {
        icons::CHEVRON_RIGHT
    } else {
        icons::CHEVRON_LEFT
    };
    let toggle_btn = button(
        container(icon_sized(toggle_icon, typography::SIZE_SMALL).color(color::TEXT_MUTED))
            .center_x(Length::Fill),
    )
    .padding([spacing::XS, spacing::SM])
    .width(Length::Fill)
    .style(theme::button_ghost)
    .on_press(Message::ToggleSidebar);

    // Build sidebar content based on collapsed state
    let sidebar_content: Element<Message> = if collapsed {
        // Collapsed sidebar: icons only
        column![
            // App icon (music note as logo)
            container(icon_sized(icons::MUSIC, typography::SIZE_TITLE).color(color::PRIMARY))
                .padding([spacing::SM, 0.0])
                .center_x(Length::Fill),
            Space::new().height(spacing::SM),
            sidebar_divider(),
            Space::new().height(spacing::SM),
            // Navigation icons
            nav_button(
                icons::MUSIC,
                "Now Playing",
                is_playing,
                ActivePane::NowPlaying
            ),
            nav_button(
                icons::HEADPHONES,
                "Playback Health",
                is_playback_health,
                ActivePane::PlaybackHealth
            ),
            nav_button(icons::LIST, "Library", is_library, ActivePane::Library),
            nav_button(icons::WAND, "Enrich", is_enrich, ActivePane::Enrich),
            nav_button(icons::GEAR, "Settings", is_settings, ActivePane::Settings),
            Space::new().height(Length::Fill),
            // Status section (compact)
            sidebar_divider(),
            Space::new().height(spacing::SM),
            watcher_status_indicator(s, true),
            Space::new().height(spacing::XS),
            // Track count as icon with tooltip
            tooltip(
                container(icon_sized(icons::DISC, typography::SIZE_SMALL).color(color::TEXT_MUTED))
                    .center_x(Length::Fill),
                text(format!("{track_count} tracks")).size(typography::SIZE_SMALL),
                tooltip::Position::Right
            )
            .gap(spacing::SM)
            .style(|_| container::Style {
                background: Some(iced::Background::Color(color::SURFACE_ELEVATED)),
                border: iced::Border {
                    color: color::BORDER,
                    width: 1.0,
                    radius: 4.0.into(),
                },
                ..Default::default()
            }),
            Space::new().height(spacing::SM),
            sidebar_divider(),
            Space::new().height(spacing::SM),
            // System status (icon only with tooltip)
            tooltip(
                button(
                    container(render_status_icon(typography::SIZE_SMALL)).center_x(Length::Fill)
                )
                .padding(spacing::SM)
                .width(Length::Fill)
                .style(if is_diagnostics {
                    theme::button_nav_active
                } else {
                    theme::button_nav
                })
                .on_press(Message::SwitchPane(ActivePane::Diagnostics)),
                text(format!("System: {}", system_status.2)).size(typography::SIZE_SMALL),
                tooltip::Position::Right
            )
            .gap(spacing::SM)
            .style(|_| container::Style {
                background: Some(iced::Background::Color(color::SURFACE_ELEVATED)),
                border: iced::Border {
                    color: color::BORDER,
                    width: 1.0,
                    radius: 4.0.into(),
                },
                ..Default::default()
            }),
            Space::new().height(spacing::SM),
            sidebar_divider(),
            Space::new().height(spacing::SM),
            // Toggle expand button
            toggle_btn,
        ]
        .spacing(spacing::XS)
        .width(Length::Fixed(sidebar_width))
        .into()
    } else {
        // Expanded sidebar: full content
        column![
            // App title / logo area
            container(
                text("Music Minder")
                    .size(typography::SIZE_TITLE)
                    .color(color::TEXT_PRIMARY)
            )
            .padding([spacing::SM, 0.0]),
            Space::new().height(spacing::MD),
            sidebar_divider(),
            Space::new().height(spacing::MD),
            // Navigation buttons
            nav_button(
                icons::MUSIC,
                "Now Playing",
                is_playing,
                ActivePane::NowPlaying
            ),
            nav_button(
                icons::HEADPHONES,
                "Playback Health",
                is_playback_health,
                ActivePane::PlaybackHealth
            ),
            nav_button(icons::LIST, "Library", is_library, ActivePane::Library),
            nav_button(icons::WAND, "Enrich", is_enrich, ActivePane::Enrich),
            nav_button(icons::GEAR, "Settings", is_settings, ActivePane::Settings),
            Space::new().height(Length::Fill),
            // Stats section header
            sidebar_divider(),
            Space::new().height(spacing::MD),
            text("Status")
                .size(typography::SIZE_TINY)
                .color(color::TEXT_MUTED),
            Space::new().height(spacing::SM),
            // Watcher status with icon
            watcher_status_indicator(s, false),
            // Track count
            row![
                icon_sized(icons::DISC, typography::SIZE_SMALL).color(color::TEXT_MUTED),
                Space::new().width(spacing::XS),
                text(format!("{track_count} tracks"))
                    .size(typography::SIZE_SMALL)
                    .color(color::TEXT_MUTED),
            ]
            .align_y(iced::Alignment::Center),
            Space::new().height(spacing::MD),
            sidebar_divider(),
            Space::new().height(spacing::MD),
            // System status section - clickable to go to Diagnostics
            button(
                row![
                    text("System")
                        .size(typography::SIZE_SMALL)
                        .color(color::TEXT_MUTED),
                    Space::new().width(Length::Fill),
                    row![
                        render_status_icon(typography::SIZE_SMALL),
                        Space::new().width(spacing::XS),
                        text(system_status.2)
                            .size(typography::SIZE_SMALL)
                            .color(system_status.1),
                    ]
                    .align_y(iced::Alignment::Center),
                ]
                .align_y(iced::Alignment::Center)
                .width(Length::Fill)
            )
            .padding([spacing::SM, spacing::XS])
            .width(Length::Fill)
            .style(if is_diagnostics {
                theme::button_nav_active
            } else {
                theme::button_nav
            })
            .on_press(Message::SwitchPane(ActivePane::Diagnostics)),
            Space::new().height(spacing::SM),
            sidebar_divider(),
            Space::new().height(spacing::SM),
            // Toggle collapse button
            toggle_btn,
        ]
        .spacing(spacing::XS)
        .width(Length::Fixed(sidebar_width))
        .into()
    };

    container(sidebar_content)
        .style(|_| container::Style {
            background: Some(iced::Background::Color(color::SURFACE)),
            border: iced::Border {
                color: color::BORDER_SUBTLE,
                width: 1.0,
                radius: 0.0.into(),
            },
            ..Default::default()
        })
        .padding(spacing::MD)
        .height(Length::Fill)
        .width(Length::Fixed(sidebar_width))
        .into()
}

/// Now Playing pane - cover art, track info, and queue
fn now_playing_pane(s: &LoadedState) -> Element<'_, Message> {
    use iced::widget::image;

    let state = &s.player_state;

    // Current track info - use fallback chain: DB → file tags → filename
    let (track_name, artist_name, album_name) =
        if let Some((title, artist, album)) = s.current_track_display() {
            (title, artist, album)
        } else {
            ("No Track Playing".to_string(), String::new(), String::new())
        };

    // Cover art display (300x300 per design doc)
    let cover_size = layout::COVER_ART_LARGE;
    let cover_widget: Element<Message> = if let Some(ref cover) = s.cover_art.current {
        container(
            image(cover.handle.clone())
                .width(Length::Fixed(cover_size))
                .height(Length::Fixed(cover_size)),
        )
        .style(|_| container::Style {
            border: iced::Border {
                color: color::BORDER_SUBTLE,
                width: 1.0,
                radius: 8.0.into(),
            },
            ..Default::default()
        })
        .into()
    } else if s.cover_art.loading {
        container(icon_sized(icons::SPINNER, typography::SIZE_TITLE).color(color::TEXT_MUTED))
            .width(Length::Fixed(cover_size))
            .height(Length::Fixed(cover_size))
            .center_x(Length::Fixed(cover_size))
            .center_y(Length::Fixed(cover_size))
            .style(|_| container::Style {
                background: Some(iced::Background::Color(color::SURFACE_ELEVATED)),
                border: iced::Border {
                    color: color::BORDER_SUBTLE,
                    width: 1.0,
                    radius: 8.0.into(),
                },
                ..Default::default()
            })
            .into()
    } else {
        // Easter egg placeholder - fun messages when no cover art
        let (icon, message, secondary) = get_easter_egg(s.easter_egg_index, s.easter_egg_clicks);

        let content = column![
            icon_sized(icon, 72).color(color::TEXT_MUTED),
            Space::new().height(spacing::SM),
            text(message)
                .size(typography::SIZE_BODY)
                .color(color::TEXT_MUTED),
            text(secondary)
                .size(typography::SIZE_SMALL)
                .color(color::TEXT_MUTED),
        ]
        .align_x(iced::Alignment::Center)
        .spacing(spacing::XS);

        // Center the content within the button
        let centered_content = container(content)
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill);

        // Make it clickable for interactive easter eggs
        button(centered_content)
            .width(Length::Fixed(cover_size))
            .height(Length::Fixed(cover_size))
            .style(move |_, status| {
                let bg = match status {
                    button::Status::Hovered => color::SURFACE_HOVER,
                    _ => color::SURFACE_ELEVATED,
                };
                button::Style {
                    background: Some(iced::Background::Color(bg)),
                    text_color: color::TEXT_MUTED,
                    border: iced::Border {
                        color: color::BORDER_SUBTLE,
                        width: 1.0,
                        radius: 8.0.into(),
                    },
                    ..Default::default()
                }
            })
            .on_press(Message::PlaceholderClicked)
            .into()
    };

    // Track info section (right of cover art)
    let track_info_section = if state.current_track.is_some() || s.cloud.current.is_some() {
        // Format info line (e.g., "FLAC • 44.1kHz • 16bit")
        let format_info = state.format_info();

        // Cover source indicator
        let cover_source = if let Some(ref cover) = s.cover_art.current {
            match cover.source {
                crate::cover::CoverSource::Embedded => "Embedded",
                crate::cover::CoverSource::Sidecar(_) => "Folder art",
                crate::cover::CoverSource::Cached(_) => "Cached",
                crate::cover::CoverSource::Remote => "Remote",
            }
        } else {
            ""
        };

        column![
            // Track title (hero size)
            text(track_name)
                .size(typography::SIZE_HERO)
                .color(color::TEXT_PRIMARY),
            Space::new().height(spacing::XS),
            // Artist
            text(artist_name)
                .size(typography::SIZE_TITLE)
                .color(color::TEXT_SECONDARY),
            // Album
            text(album_name)
                .size(typography::SIZE_HEADING)
                .color(color::TEXT_MUTED),
            Space::new().height(spacing::LG),
            // Format info with lossless badge
            row![
                text(format_info)
                    .size(typography::SIZE_SMALL)
                    .color(color::TEXT_MUTED),
            ]
            .spacing(spacing::SM),
            // Cover source
            text(cover_source)
                .size(typography::SIZE_TINY)
                .color(color::TEXT_MUTED),
        ]
        .spacing(spacing::XS)
    } else {
        column![
            text("No Track Playing")
                .size(typography::SIZE_HERO)
                .color(color::TEXT_MUTED),
            Space::new().height(spacing::SM),
            text("Select a track from the library")
                .size(typography::SIZE_BODY)
                .color(color::TEXT_MUTED),
        ]
        .spacing(spacing::XS)
    };

    // Cover + Info row
    let track_display = row![
        cover_widget,
        Space::new().width(spacing::XL),
        track_info_section,
    ]
    .align_y(iced::Alignment::Start);

    // Queue display with controls
    let queue_section = {
        let (queue_len, current_idx, shuffle_on, repeat_mode) = s
            .player
            .as_ref()
            .map(|p| {
                (
                    p.queue().items().len(),
                    p.queue().current_index(),
                    p.queue().shuffle(),
                    p.queue().repeat(),
                )
            })
            .unwrap_or((0, None, false, crate::player::RepeatMode::Off));

        // Track position indicator (e.g., "Track 3 of 25")
        let position_text = if let Some(idx) = current_idx {
            text(format!("Track {} of {}", idx + 1, queue_len))
                .size(typography::SIZE_SMALL)
                .color(color::TEXT_SECONDARY)
        } else {
            text(format!("{queue_len} tracks"))
                .size(typography::SIZE_SMALL)
                .color(color::TEXT_MUTED)
        };

        // Shuffle button with active state
        let shuffle_style = if shuffle_on {
            theme::button_active
        } else {
            theme::button_ghost
        };
        let shuffle_btn = button(icon_sized(icons::SHUFFLE, typography::SIZE_SMALL))
            .padding([spacing::XS, spacing::SM])
            .style(shuffle_style)
            .on_press(Message::QueueToggleShuffle);

        // Repeat button with mode indicator
        let repeat_icon = match repeat_mode {
            crate::player::RepeatMode::One => icons::REPEAT_ONE,
            _ => icons::REPEAT,
        };
        let repeat_active = repeat_mode != crate::player::RepeatMode::Off;
        let repeat_style = if repeat_active {
            theme::button_active
        } else {
            theme::button_ghost
        };
        let repeat_btn = button(icon_sized(repeat_icon, typography::SIZE_SMALL))
            .padding([spacing::XS, spacing::SM])
            .style(repeat_style)
            .on_press(Message::QueueCycleRepeat);

        // Clear button
        let clear_btn = button(icon_sized(icons::XMARK, typography::SIZE_SMALL))
            .padding([spacing::XS, spacing::SM])
            .style(theme::button_ghost)
            .on_press(Message::QueueClear);

        let queue_header = row![
            text("Queue")
                .size(typography::SIZE_HEADING)
                .color(color::TEXT_PRIMARY),
            Space::new().width(spacing::MD),
            shuffle_btn,
            repeat_btn,
            Space::new().width(Length::Fill),
            position_text,
            Space::new().width(spacing::SM),
            clear_btn,
        ]
        .align_y(iced::Alignment::Center);

        let queue_selection = s.queue_selection;
        let queue_list = if let Some(ref player) = s.player {
            let items: Vec<Element<Message>> = player
                .queue()
                .items()
                .iter()
                .enumerate()
                .map(|(i, item)| {
                    let is_current = player.queue().current_index() == Some(i);
                    let is_selected = queue_selection == Some(i);

                    // Check if this item is being dragged (for visual feedback)
                    let is_being_dragged = s
                        .queue_drag
                        .dragging
                        .as_ref()
                        .map(|d| d.index == i)
                        .unwrap_or(false);

                    // Check if drop indicator should show ABOVE or BELOW this item
                    // When moving UP (target < origin): show indicator ABOVE target
                    // When moving DOWN (target > origin): show indicator BELOW target
                    let (show_indicator_above, show_indicator_below) =
                        if let Some(ref drag) = s.queue_drag.dragging {
                            let target = s.queue_drag.drop_target;
                            let moving_down = target.map(|t| t > drag.index).unwrap_or(false);
                            let moving_up = target.map(|t| t < drag.index).unwrap_or(false);

                            let above = moving_up && target == Some(i);
                            let below = moving_down && target == Some(i);
                            (above, below)
                        } else {
                            (false, false)
                        };

                    // Priority: keyboard selection > current playing > alternating
                    // Dimmed if being dragged
                    let bg = if is_being_dragged {
                        color::SURFACE_HOVER // Dimmed appearance for dragged item
                    } else if is_selected {
                        color::PRIMARY // Bright for keyboard focus
                    } else if is_current {
                        color::PRIMARY_PRESSED
                    } else if i % 2 == 0 {
                        color::SURFACE
                    } else {
                        color::BASE
                    };
                    let fg = if is_being_dragged {
                        color::TEXT_MUTED // Dimmed text for dragged item
                    } else if is_selected || is_current {
                        color::TEXT_PRIMARY
                    } else {
                        color::TEXT_SECONDARY
                    };

                    let display_text = if let Some(track) = item
                        .path
                        .as_ref()
                        .and_then(|path| s.track_info_by_path(path))
                    {
                        format!("{} - {}", track.artist_name, track.title)
                    } else {
                        item.display_title()
                    };

                    // Index number with current/selection indicator
                    let index_widget: Element<Message> = if is_current {
                        icon_sized(icons::PLAY, typography::SIZE_TINY)
                            .color(color::PRIMARY)
                            .into()
                    } else if is_selected {
                        icon_sized(icons::CHEVRON_RIGHT, typography::SIZE_TINY)
                            .color(color::PRIMARY)
                            .into()
                    } else {
                        text(format!("{}", i + 1))
                            .size(typography::SIZE_TINY)
                            .color(color::TEXT_MUTED)
                            .into()
                    };

                    // Drag handle (grip icon) with mouse area for drag detection
                    let grip_icon = icon_sized(icons::GRIP_VERTICAL, typography::SIZE_TINY)
                        .color(color::TEXT_MUTED);

                    // Wrap grip in MouseArea for drag events
                    let grip_area = mouse_area(grip_icon)
                        .on_press(Message::QueueDragStart { index: i, y: 0.0 })
                        .on_release(Message::QueueDragEnd)
                        .interaction(if is_being_dragged {
                            Interaction::Grabbing
                        } else {
                            Interaction::Grab
                        });

                    let grip_handle: Element<Message> = grip_area.into();

                    // Remove button for this item
                    let remove_btn = button(icon_sized(icons::XMARK, typography::SIZE_TINY))
                        .padding([spacing::XS, spacing::SM])
                        .style(theme::button_ghost)
                        .on_press(Message::QueueRemove(i));

                    // Make the row clickable to jump to that track
                    let track_btn = button(
                        row![
                            container(index_widget).width(Length::Fixed(24.0)),
                            text(display_text).size(typography::SIZE_SMALL).color(fg),
                            Space::new().width(Length::Fill),
                        ]
                        .align_y(iced::Alignment::Center),
                    )
                    .width(Length::Fill)
                    .padding([spacing::XS, spacing::SM])
                    .style(move |_, status| {
                        let row_bg = match status {
                            button::Status::Hovered if !is_selected => color::SURFACE_HOVER,
                            _ => bg,
                        };
                        button::Style {
                            background: Some(iced::Background::Color(row_bg)),
                            text_color: fg,
                            ..Default::default()
                        }
                    })
                    .on_press(Message::QueueJumpTo(i));

                    // Wrap grip handle in a container for consistent sizing
                    let grip_container = container(grip_handle)
                        .width(Length::Fixed(16.0))
                        .padding([spacing::XS, 0.0]);

                    let queue_row = row![
                        grip_container,
                        track_btn,
                        remove_btn,
                        Space::new().width(spacing::SM)
                    ]
                    .align_y(iced::Alignment::Center);

                    // Add drop indicator line at the appropriate position
                    // Shows WHERE the item will land after drop
                    let drop_line = || {
                        container(Space::new().height(2))
                            .width(Length::Fill)
                            .style(|_| container::Style {
                                background: Some(iced::Background::Color(color::PRIMARY)),
                                ..Default::default()
                            })
                    };

                    if show_indicator_above {
                        // Moving UP: indicator above target shows where item lands
                        column![drop_line(), queue_row].spacing(0).into()
                    } else if show_indicator_below {
                        // Moving DOWN: indicator below target shows where item lands
                        column![queue_row, drop_line()].spacing(0).into()
                    } else {
                        queue_row.into()
                    }
                })
                .collect();

            if items.is_empty() {
                column![
                    container(
                        text("Queue is empty — add tracks from the Library")
                            .size(typography::SIZE_SMALL)
                            .color(color::TEXT_MUTED)
                    )
                    .padding(spacing::XL)
                    .center_x(Length::Fill)
                ]
            } else {
                column(items).spacing(1)
            }
        } else {
            column![
                text("Player not initialized")
                    .size(typography::SIZE_SMALL)
                    .color(color::ERROR)
            ]
        };

        // Wrap queue list in MouseArea for drag tracking
        let is_dragging = s.queue_drag.dragging.is_some();
        let queue_scrollable = scrollable(queue_list).height(Length::Fill);

        // When dragging, track mouse moves and handle release anywhere
        let queue_with_drag: Element<Message> = if is_dragging {
            mouse_area(queue_scrollable)
                .on_move(|point| Message::QueueDragMove { y: point.y })
                .on_release(Message::QueueDragEnd)
                .interaction(Interaction::Grabbing)
                .into()
        } else {
            queue_scrollable.into()
        };

        column![
            queue_header,
            Space::new().height(spacing::SM),
            queue_with_drag,
        ]
        .height(Length::Fill)
    };

    // Simple layout: cover+info at top, queue takes remaining space
    column![
        track_display,
        Space::new().height(spacing::XL),
        queue_section,
    ]
    .spacing(0)
    .padding(spacing::LG)
    .height(Length::Fill)
    .into()
}
/// Get easter egg content for the empty album art placeholder
/// Returns (icon, main_message, secondary_message)
fn get_easter_egg(index: usize, clicks: u32) -> (char, &'static str, &'static str) {
    // Check for Christmas season (Dec 20-26)
    let is_christmas = {
        use std::time::{SystemTime, UNIX_EPOCH};
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        // Rough check: December 20-26 any year
        let day_of_year = (now / 86400) % 365;
        (354..=360).contains(&day_of_year) // Approximate Dec 20-26
    };

    // Interactive click-based messages
    if clicks > 0 {
        return match clicks {
            1 => (icons::HAND_POINTER, "Oh, hello!", ""),
            2 => (icons::FACE_SMILE, "Hi again!", ""),
            3 => (icons::FACE_GRIN, "You're persistent!", ""),
            4 => (icons::HEART, "I like you too", ""),
            5 => (icons::STAR, "Keep going...", ""),
            6 => (icons::WAND_SPARKLES, "Almost there!", ""),
            7 => (icons::FIRE, "So close!", ""),
            8 => (icons::ROCKET, "3... 2... 1...", ""),
            9 => (icons::GIFT, "🎁 New easter egg!", "Click once more!"),
            _ => (icons::MUSIC, "???", ""),
        };
    }

    // Christmas special
    if is_christmas {
        return (icons::GIFT, "Happy Holidays!", "🎄 🎁 ❄️");
    }

    // Regular rotation of easter eggs
    match index % 8 {
        0 => (
            icons::COMPACT_DISC,
            "Insert disc here",
            "Side A recommended",
        ),
        1 => (
            icons::RECORD_VINYL,
            "Vinyl not included",
            "Imagination required",
        ),
        2 => (icons::RADIO, "Tuning in...", "Stand by"),
        3 => (icons::HEADPHONES, "Cover band", "couldn't make it"),
        4 => (icons::GUITAR, "Album art", "on tour"),
        5 => (icons::DRUM, "Artwork loading...", "Since 1983"),
        6 => (icons::MICROPHONE, "This space for rent", "Contact manager"),
        7 => (icons::MUSIC, "No cover art", "Click me!"),
        _ => (icons::MUSIC, "No Cover", ""),
    }
}
