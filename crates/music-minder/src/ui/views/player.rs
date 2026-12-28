//! Player controls and related UI components.

use iced::widget::{
    Space, button, column, container, image, pick_list, row, slider, text, tooltip,
};
use iced::{Border, Element, Length};

use crate::player::{PlaybackStatus, format_duration_secs};
use crate::ui::icons::{self, icon_sized};
use crate::ui::messages::Message;
use crate::ui::state::LoadedState;
use crate::ui::theme::{self, color, layout, spacing, typography};

/// Maximum volume level (because this one goes to 11)
const MAX_VOLUME: f32 = 11.0;

/// Player controls bar (always visible at bottom)
pub fn player_controls(s: &LoadedState) -> Element<'_, Message> {
    let state = &s.player_state;

    // =========================================================================
    // LEFT SECTION: Cover Art + Track Info
    // =========================================================================

    // Mini cover art (48x48) with rounded corners and proper clipping
    let cover_size = layout::COVER_ART_SMALL;
    let cover_widget: Element<Message> = if let Some(ref cover) = s.cover_art.current {
        container(
            image(cover.handle.clone())
                .width(Length::Fixed(cover_size))
                .height(Length::Fixed(cover_size))
                .content_fit(iced::ContentFit::Cover),
        )
        .width(Length::Fixed(cover_size))
        .height(Length::Fixed(cover_size))
        .clip(true)
        .style(|_| container::Style {
            border: Border {
                radius: 4.0.into(),
                ..Default::default()
            },
            ..Default::default()
        })
        .into()
    } else {
        // Placeholder with music icon
        container(icon_sized(icons::MUSIC, typography::SIZE_HEADING).color(color::TEXT_MUTED))
            .width(Length::Fixed(cover_size))
            .height(Length::Fixed(cover_size))
            .center_x(Length::Fixed(cover_size))
            .center_y(Length::Fixed(cover_size))
            .style(|_| container::Style {
                background: Some(iced::Background::Color(color::SURFACE_ELEVATED)),
                border: Border {
                    color: color::BORDER_SUBTLE,
                    width: 1.0,
                    radius: 4.0.into(),
                },
                ..Default::default()
            })
            .into()
    };

    // Track info - stacked: Title on top, "Artist • Album" below
    // Uses fallback chain: DB → file tags → filename
    let (title, artist_album) =
        if let Some((track_title, artist, album)) = s.current_track_display() {
            let artist_album_str = if !album.is_empty() {
                format!("{artist} • {album}")
            } else if !artist.is_empty() {
                artist
            } else {
                String::new()
            };
            (track_title, artist_album_str)
        } else {
            ("No track playing".to_string(), String::new())
        };

    let track_info_col = column![
        text(title)
            .size(typography::SIZE_BODY)
            .color(
                if state.current_track.is_some() || state.current_source.is_some() {
                    color::TEXT_PRIMARY
                } else {
                    color::TEXT_MUTED
                }
            )
            .width(Length::Fill),
        text(artist_album)
            .size(typography::SIZE_SMALL)
            .color(color::TEXT_SECONDARY)
            .width(Length::Fill),
        text(match state.status {
            PlaybackStatus::Playing => "Playing",
            PlaybackStatus::Paused => "Paused",
            PlaybackStatus::Stopped => "Stopped",
            PlaybackStatus::Loading => "Loading audio...",
        })
        .size(typography::SIZE_SMALL)
        .color(color::TEXT_SECONDARY),
        text(s.output.description())
            .size(typography::SIZE_SMALL)
            .color(color::TEXT_SECONDARY)
            .width(Length::Fill),
    ]
    .spacing(2)
    .width(Length::Fill);

    let left_section = row![
        Space::new().width(spacing::SM), // Padding before cover art
        cover_widget,
        Space::new().width(spacing::MD),
        track_info_col,
    ]
    .align_y(iced::Alignment::Center)
    .width(Length::Fixed(360.0));

    // =========================================================================
    // CENTER SECTION: Transport Controls + Seek Bar
    // =========================================================================

    // Transport buttons (prev, play/pause, next)
    let prev_btn = button(icon_sized(icons::SKIP_BACK, typography::SIZE_BODY))
        .padding([spacing::SM, spacing::MD])
        .style(theme::button_ghost)
        .on_press(Message::PlayerPrevious);

    let play_btn = match state.status {
        PlaybackStatus::Playing => button(icon_sized(icons::PAUSE, typography::SIZE_HEADING))
            .padding([spacing::SM, spacing::LG])
            .style(theme::button_primary)
            .on_press(Message::PlayerPause),
        PlaybackStatus::Loading => button(icon_sized(icons::PLAY, typography::SIZE_HEADING))
            .padding([spacing::SM, spacing::LG])
            .style(theme::button_primary),
        _ => button(icon_sized(icons::PLAY, typography::SIZE_HEADING))
            .padding([spacing::SM, spacing::LG])
            .style(theme::button_primary)
            .on_press(Message::PlayerPlay),
    };

    let next_btn = button(icon_sized(icons::SKIP_FORWARD, typography::SIZE_BODY))
        .padding([spacing::SM, spacing::MD])
        .style(theme::button_ghost)
        .on_press(Message::PlayerNext);

    let transport_controls = row![
        tooltip(prev_btn, "Previous track (Left)", tooltip::Position::Top),
        tooltip(
            play_btn,
            match state.status {
                PlaybackStatus::Playing => "Pause (Space)",
                PlaybackStatus::Loading => "Loading audio — please wait",
                _ => "Play (Space)",
            },
            tooltip::Position::Top,
        ),
        tooltip(next_btn, "Next track (Right)", tooltip::Position::Top),
    ]
    .spacing(spacing::XS)
    .align_y(iced::Alignment::Center);

    // Time display - show preview position when seeking
    let display_pos = s.seek_preview.unwrap_or_else(|| state.position_fraction());
    let display_time = if s.seek_preview.is_some() {
        let preview_secs = display_pos * state.duration.as_secs_f32();
        format_duration_secs(preview_secs)
    } else {
        state.position_str()
    };

    let time_current = text(display_time)
        .size(typography::SIZE_TINY)
        .color(color::TEXT_SECONDARY);

    let time_total = text(state.duration_str())
        .size(typography::SIZE_TINY)
        .color(color::TEXT_SECONDARY);

    // Seek slider - fills available space
    let seek_slider = slider(0.0..=1.0, display_pos, Message::PlayerSeekPreview)
        .on_release(Message::PlayerSeekRelease)
        .step(0.001_f32)
        .width(Length::Fill)
        .style(theme::slider_style);

    let seek_row = row![
        time_current,
        Space::new().width(spacing::SM),
        seek_slider,
        Space::new().width(spacing::SM),
        time_total,
    ]
    .align_y(iced::Alignment::Center);

    let center_section = column![transport_controls, seek_row,]
        .spacing(spacing::XS)
        .align_x(iced::Alignment::Center)
        .width(Length::Fixed(260.0));

    // =========================================================================
    // RIGHT SECTION: Shuffle/Repeat + Volume + Device
    // =========================================================================

    // Shuffle button
    let shuffle_btn = button(icon_sized(icons::SHUFFLE, typography::SIZE_SMALL))
        .padding([spacing::XS, spacing::SM])
        .style(theme::button_ghost)
        .on_press(Message::PlayerShuffleRandom);

    let repeat_mode = s
        .player
        .as_ref()
        .map(|player| player.queue().repeat())
        .unwrap_or(crate::player::RepeatMode::Off);
    let repeat_btn = button(icon_sized(
        if repeat_mode == crate::player::RepeatMode::One {
            icons::REPEAT_ONE
        } else {
            icons::REPEAT
        },
        typography::SIZE_SMALL,
    ))
    .padding([spacing::XS, spacing::SM])
    .style(if repeat_mode == crate::player::RepeatMode::Off {
        theme::button_ghost
    } else {
        theme::button_active
    })
    .on_press_maybe(s.player.as_ref().map(|_| Message::QueueCycleRepeat));

    // Volume section
    let volume_display = state.volume * MAX_VOLUME;
    let volume_icon_char = if volume_display < 0.1 {
        icons::VOLUME_MUTE
    } else if volume_display < 5.0 {
        icons::VOLUME_LOW
    } else {
        icons::VOLUME_HIGH
    };

    // Fixed-width container for volume icon to prevent layout shift
    let volume_icon_container = container(
        icon_sized(volume_icon_char, typography::SIZE_SMALL).color(color::TEXT_SECONDARY),
    )
    .width(Length::Fixed(20.0))
    .align_x(iced::alignment::Horizontal::Left);

    let volume_slider = slider(0.0..=MAX_VOLUME, volume_display, |v| {
        Message::PlayerVolumeChanged(v / MAX_VOLUME)
    })
    .step(0.5_f32)
    .width(Length::Fixed(80.0))
    .style(theme::slider_style);

    // Audio device - icon with dropdown picker (fixed width to prevent layout shift)
    // Choose icon based on device name (headphone vs speaker)
    let device_name_lower = s.current_audio_device.to_lowercase();
    let device_icon = if device_name_lower.contains("headphone")
        || device_name_lower.contains("earphone")
        || device_name_lower.contains("headset")
        || device_name_lower.contains("airpod")
        || device_name_lower.contains("buds")
    {
        icons::HEADPHONES
    } else {
        icons::SPEAKER
    };

    // Pick list with fixed width - use full device names, truncation is visual only
    let device_picker = pick_list(
        s.audio_devices.clone(),
        Some(s.current_audio_device.clone()),
        Message::PlayerSelectDevice,
    )
    .text_size(typography::SIZE_SMALL)
    .width(Length::Fixed(150.0))
    .style(theme::pick_list_icon_only);

    // Icon + dropdown in a compact fixed-width container
    let device_section = container(
        row![
            icon_sized(device_icon, typography::SIZE_BODY).color(color::TEXT_SECONDARY),
            device_picker,
        ]
        .spacing(spacing::XS)
        .align_y(iced::Alignment::Center),
    )
    .padding([spacing::XS, spacing::SM])
    .width(Length::Fixed(190.0)) // Fixed width to prevent layout shift
    .style(|_| container::Style {
        background: Some(iced::Background::Color(color::SURFACE_ELEVATED)),
        border: Border {
            color: color::BORDER_SUBTLE,
            width: 1.0,
            radius: 6.0.into(),
        },
        ..Default::default()
    });

    let right_section = row![
        tooltip(
            shuffle_btn,
            "Play a random selection",
            tooltip::Position::Top
        ),
        tooltip(
            repeat_btn,
            match repeat_mode {
                crate::player::RepeatMode::Off => "Repeat: off — click to repeat all",
                crate::player::RepeatMode::All => "Repeat: all — click to repeat one",
                crate::player::RepeatMode::One => "Repeat: one — click to turn off",
            },
            tooltip::Position::Top,
        ),
        Space::new().width(spacing::SM),
        volume_icon_container,
        volume_slider,
        Space::new().width(spacing::SM),
        device_section,
    ]
    .spacing(spacing::XS)
    .align_y(iced::Alignment::Center)
    .width(Length::Shrink)
    .wrap();

    // =========================================================================
    // ASSEMBLE PLAYER BAR
    // =========================================================================

    container(
        row![left_section, center_section, right_section,]
            .spacing(spacing::LG)
            .align_y(iced::Alignment::Center)
            .padding([spacing::SM, spacing::LG])
            .width(Length::Fill)
            .wrap(),
    )
    .style(|_| container::Style {
        background: Some(iced::Background::Color(color::SURFACE)),
        border: Border {
            color: color::BORDER_SUBTLE,
            width: 1.0,
            radius: 0.0.into(),
        },
        ..Default::default()
    })
    .width(Length::Fill)
    .height(Length::Shrink)
    .into()
}
