//! Helper functions shared across view components.

use std::path::Path;

use iced::widget::button;

use crate::ui::messages::Message;
use crate::ui::state::virtualization as virt;

/// Stable target for keyboard navigation and filter scroll resets.
pub(crate) const LIBRARY_SCROLL_ID: &str = "library-tracks";

/// Helper to create a conditionally-enabled button
pub fn action_button<'a>(
    label: &'a str,
    msg: Option<Message>,
) -> iced::widget::Button<'a, Message> {
    match msg {
        Some(m) => button(label).padding(10).on_press(m),
        None => button(label).padding(10),
    }
}

/// Calculate visible range for virtualized lists
pub fn calc_visible_range(
    scroll: f32,
    viewport: f32,
    total: usize,
    row_h: f32,
) -> (usize, usize, f32, f32) {
    let vp = if viewport > 0.0 {
        viewport
    } else {
        virt::DEFAULT_VIEWPORT_HEIGHT
    };
    let start = ((scroll / row_h).floor() as usize)
        .saturating_sub(virt::SCROLL_BUFFER)
        .min(total);
    let end = (start + (vp / row_h).ceil() as usize + 2 * virt::SCROLL_BUFFER).min(total);
    (
        start,
        end,
        start as f32 * row_h,
        total.saturating_sub(end) as f32 * row_h,
    )
}

/// Resolve the displayed library order; `Some(&[])` means no matching tracks.
#[cfg(test)]
pub(crate) fn library_display_order<'a>(
    indices: &'a [usize],
    query: &str,
    format: Option<&str>,
    lossless: Option<bool>,
) -> Option<&'a [usize]> {
    if !indices.is_empty() || !query.is_empty() || format.is_some() || lossless.is_some() {
        Some(indices)
    } else {
        None
    }
}

/// Keep the keyboard-selected row visible without moving an already-visible row.
pub(crate) fn selection_scroll_target(index: usize, scroll: f32, viewport: f32) -> Option<f32> {
    let viewport = if viewport > 0.0 {
        viewport
    } else {
        virt::DEFAULT_VIEWPORT_HEIGHT
    };
    let top = index as f32 * virt::TRACK_ROW_HEIGHT;
    let bottom = top + virt::TRACK_ROW_HEIGHT;
    if top < scroll {
        Some(top)
    } else if bottom > scroll + viewport {
        Some((bottom - viewport).max(0.0))
    } else {
        None
    }
}

/// Extract audio format label from file path extension.
pub fn format_from_path(path: &str) -> &'static str {
    if let Some(ext) = Path::new(path).extension() {
        match ext.to_string_lossy().to_lowercase().as_str() {
            "flac" => "FLAC",
            "wav" => "WAV",
            "mp3" => "MP3",
            "m4a" | "aac" => "AAC",
            "ogg" | "oga" => "OGG",
            "opus" => "OPUS",
            "wv" => "WV",
            "ape" => "APE",
            "aiff" | "aif" => "AIFF",
            _ => "?",
        }
    } else {
        "?"
    }
}

/// Check if an audio format is lossless.
pub fn is_lossless(format: &str) -> bool {
    matches!(format, "FLAC" | "WAV" | "AIFF" | "APE" | "WV")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_filter_results_never_fall_back_to_the_whole_library() {
        assert_eq!(library_display_order(&[], "", None, None), None);
        for (query, format, lossless) in [
            ("missing", None, None),
            ("", Some("FLAC"), None),
            ("", None, Some(true)),
        ] {
            assert_eq!(
                library_display_order(&[], query, format, lossless),
                Some(&[][..])
            );
        }
        assert_eq!(
            library_display_order(&[2, 0], "", None, None),
            Some(&[2, 0][..])
        );
    }

    #[test]
    fn stale_scroll_after_a_shorter_result_set_keeps_ranges_valid() {
        let (start, end, _, bottom) = calc_visible_range(3000.0, 400.0, 3, 30.0);
        assert!(start <= end);
        assert!(end <= 3);
        assert_eq!(bottom, 0.0);
    }

    #[test]
    fn keyboard_navigation_scrolls_only_when_the_selected_row_leaves_the_viewport() {
        assert_eq!(selection_scroll_target(0, 0.0, 400.0), None);
        assert_eq!(selection_scroll_target(12, 0.0, 400.0), None);
        assert_eq!(selection_scroll_target(20, 0.0, 400.0), Some(230.0));
        assert_eq!(selection_scroll_target(0, 300.0, 400.0), Some(0.0));
        assert_eq!(selection_scroll_target(20, 230.0, 400.0), None);
        assert_eq!(selection_scroll_target(20, 0.0, 0.0), Some(230.0));
    }
}
