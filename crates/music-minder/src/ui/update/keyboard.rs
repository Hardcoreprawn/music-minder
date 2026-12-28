//! Keyboard shortcut handling.
//!
//! Maps keyboard events to player and UI actions.
//! Start with in-app shortcuts, global hotkeys are a future feature.

use iced::Task;
use iced::keyboard::{self, key};

use super::super::messages::Message;
use super::super::state::{ActivePane, FocusedList, LoadedState};

pub(crate) const SEARCH_INPUT_ID: &str = "library-search";

fn is_search_shortcut(key: &keyboard::Key, modifiers: keyboard::Modifiers) -> bool {
    modifiers.control()
        && !modifiers.alt()
        && !modifiers.logo()
        && matches!(key.as_ref(), keyboard::Key::Character(c) if c.eq_ignore_ascii_case("f"))
}

/// Respect widget event capture; only focus-search works while editing another input.
pub(crate) fn shortcut_message(event: iced::Event, status: iced::event::Status) -> Option<Message> {
    match event {
        iced::Event::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. })
            if status == iced::event::Status::Ignored || is_search_shortcut(&key, modifiers) =>
        {
            Some(Message::KeyPressed(key, modifiers))
        }
        _ => None,
    }
}

/// Handle keyboard shortcuts.
///
/// Returns a Task if the key triggered an action, or Task::none() if unhandled.
pub fn handle_keyboard(
    s: &mut LoadedState,
    key: keyboard::Key,
    modifiers: keyboard::Modifiers,
) -> Task<Message> {
    if is_search_shortcut(&key, modifiers) {
        s.active_pane = ActivePane::Library;
        s.focused_list = FocusedList::Library;
        return iced::widget::operation::focus(SEARCH_INPUT_ID);
    }

    match key.as_ref() {
        keyboard::Key::Named(key::Named::Tab) => {
            if modifiers.is_empty() {
                return iced::widget::operation::focus_next();
            }
            if modifiers == keyboard::Modifiers::SHIFT {
                return iced::widget::operation::focus_previous();
            }
        }

        // Space: Play/Pause toggle
        keyboard::Key::Named(key::Named::Space) => {
            if modifiers.is_empty() {
                tracing::debug!(target: "ui::keyboard", "Space pressed - toggling playback");
                return Task::done(Message::PlayerToggle);
            }
        }

        // Left Arrow: Previous track (or seek with Shift)
        keyboard::Key::Named(key::Named::ArrowLeft) => {
            if modifiers.shift() {
                // Shift+Left: Seek backward 5 seconds
                if s.player.is_some() {
                    let current_secs = s.player_state.position.as_secs_f32();
                    let duration_secs = s.player_state.duration.as_secs_f32();
                    if duration_secs > 0.0 {
                        let new_pos = (current_secs - 5.0).max(0.0);
                        let fraction = new_pos / duration_secs;
                        s.seek_preview = Some(fraction);
                        tracing::debug!(target: "ui::keyboard", "Shift+Left - seeking to {:.1}s", new_pos);
                        return Task::done(Message::PlayerSeekRelease);
                    }
                }
            } else if modifiers.is_empty() {
                tracing::debug!(target: "ui::keyboard", "Left pressed - previous track");
                return Task::done(Message::PlayerPrevious);
            }
        }

        // Right Arrow: Next track (or seek with Shift)
        keyboard::Key::Named(key::Named::ArrowRight) => {
            if modifiers.shift() {
                // Shift+Right: Seek forward 5 seconds
                if s.player.is_some() {
                    let current_secs = s.player_state.position.as_secs_f32();
                    let duration_secs = s.player_state.duration.as_secs_f32();
                    if duration_secs > 0.0 {
                        let new_pos = (current_secs + 5.0).min(duration_secs);
                        let fraction = new_pos / duration_secs;
                        s.seek_preview = Some(fraction);
                        tracing::debug!(target: "ui::keyboard", "Shift+Right - seeking to {:.1}s", new_pos);
                        return Task::done(Message::PlayerSeekRelease);
                    }
                }
            } else if modifiers.is_empty() {
                tracing::debug!(target: "ui::keyboard", "Right pressed - next track");
                return Task::done(Message::PlayerNext);
            }
        }

        // Up Arrow: Move selection up (or volume up with modifier)
        keyboard::Key::Named(key::Named::ArrowUp) => {
            if modifiers.alt() {
                // Alt+Up: Move queue item up (if queue focused) OR volume up
                if s.active_pane == ActivePane::NowPlaying && s.focused_list == FocusedList::Queue {
                    tracing::debug!(target: "ui::keyboard", "Alt+Up pressed - moving queue item up");
                    return Task::done(Message::QueueMoveUp);
                } else if let Some(player) = &s.player {
                    let current = player.volume();
                    let new_vol = (current + 0.05).min(1.1);
                    tracing::debug!(target: "ui::keyboard", "Alt+Up pressed - volume {:.0}%", new_vol * 100.0);
                    return Task::done(Message::PlayerVolumeChanged(new_vol));
                }
            } else if modifiers.is_empty() {
                // Up: Move selection up in focused list
                return match (s.active_pane, s.focused_list) {
                    (ActivePane::Library, FocusedList::Library) => {
                        tracing::debug!(target: "ui::keyboard", "Up pressed - library selection up");
                        Task::done(Message::LibrarySelectPrevious)
                    }
                    (ActivePane::NowPlaying, FocusedList::Queue) => {
                        tracing::debug!(target: "ui::keyboard", "Up pressed - queue selection up");
                        Task::done(Message::QueueSelectPrevious)
                    }
                    _ => {
                        // Fallback to volume for other panes
                        if let Some(player) = &s.player {
                            let current = player.volume();
                            let new_vol = (current + 0.05).min(1.1);
                            tracing::debug!(target: "ui::keyboard", "Up pressed - volume {:.0}%", new_vol * 100.0);
                            Task::done(Message::PlayerVolumeChanged(new_vol))
                        } else {
                            Task::none()
                        }
                    }
                };
            }
        }

        // Down Arrow: Move selection down (or volume down with modifier)
        keyboard::Key::Named(key::Named::ArrowDown) => {
            if modifiers.alt() {
                // Alt+Down: Move queue item down (if queue focused) OR volume down
                if s.active_pane == ActivePane::NowPlaying && s.focused_list == FocusedList::Queue {
                    tracing::debug!(target: "ui::keyboard", "Alt+Down pressed - moving queue item down");
                    return Task::done(Message::QueueMoveDown);
                } else if let Some(player) = &s.player {
                    let current = player.volume();
                    let new_vol = (current - 0.05).max(0.0);
                    tracing::debug!(target: "ui::keyboard", "Alt+Down pressed - volume {:.0}%", new_vol * 100.0);
                    return Task::done(Message::PlayerVolumeChanged(new_vol));
                }
            } else if modifiers.is_empty() {
                // Down: Move selection down in focused list
                return match (s.active_pane, s.focused_list) {
                    (ActivePane::Library, FocusedList::Library) => {
                        tracing::debug!(target: "ui::keyboard", "Down pressed - library selection down");
                        Task::done(Message::LibrarySelectNext)
                    }
                    (ActivePane::NowPlaying, FocusedList::Queue) => {
                        tracing::debug!(target: "ui::keyboard", "Down pressed - queue selection down");
                        Task::done(Message::QueueSelectNext)
                    }
                    _ => {
                        // Fallback to volume for other panes
                        if let Some(player) = &s.player {
                            let current = player.volume();
                            let new_vol = (current - 0.05).max(0.0);
                            tracing::debug!(target: "ui::keyboard", "Down pressed - volume {:.0}%", new_vol * 100.0);
                            Task::done(Message::PlayerVolumeChanged(new_vol))
                        } else {
                            Task::none()
                        }
                    }
                };
            }
        }

        // Enter: Play selected track
        keyboard::Key::Named(key::Named::Enter) => {
            if modifiers.is_empty() {
                tracing::debug!(target: "ui::keyboard", "Enter pressed - play selected");
                return Task::done(Message::PlaySelected);
            }
        }

        // Delete: Remove selected from queue
        keyboard::Key::Named(key::Named::Delete) => {
            if modifiers.is_empty() {
                tracing::debug!(target: "ui::keyboard", "Delete pressed - remove from queue");
                return Task::done(Message::RemoveSelectedFromQueue);
            }
        }

        // Escape: Cancel drag / Clear search / close panels
        keyboard::Key::Named(key::Named::Escape) => {
            if modifiers.is_empty() {
                // First priority: cancel any active drag
                if s.queue_drag.dragging.is_some() {
                    tracing::debug!(target: "ui::keyboard", "Escape pressed - cancelling drag");
                    return Task::done(Message::QueueDragCancel);
                }
                // Second: clear search if active
                if !s.search_query.is_empty() {
                    tracing::debug!(target: "ui::keyboard", "Escape pressed - clearing search");
                    return Task::done(Message::SearchQueryChanged(String::new()));
                }
            }
            // Future: close other panels
        }

        _ => {}
    }

    Task::none()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_event(key: keyboard::Key, modifiers: keyboard::Modifiers) -> iced::Event {
        iced::Event::Keyboard(keyboard::Event::KeyPressed {
            modified_key: key.clone(),
            key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        })
    }

    #[test]
    fn captured_typing_does_not_trigger_playback_shortcuts() {
        for key in [
            keyboard::Key::Named(key::Named::Space),
            keyboard::Key::Named(key::Named::ArrowLeft),
        ] {
            assert!(
                shortcut_message(
                    key_event(key.clone(), keyboard::Modifiers::empty()),
                    iced::event::Status::Captured
                )
                .is_none()
            );
            assert!(matches!(
                shortcut_message(
                    key_event(key, keyboard::Modifiers::empty()),
                    iced::event::Status::Ignored
                ),
                Some(Message::KeyPressed(_, _))
            ));
        }
    }

    #[test]
    fn focus_search_shortcut_is_available_even_from_another_text_input() {
        assert!(matches!(
            shortcut_message(
                key_event(
                    keyboard::Key::Character("F".into()),
                    keyboard::Modifiers::CTRL
                ),
                iced::event::Status::Captured
            ),
            Some(Message::KeyPressed(_, _))
        ));
        assert!(!is_search_shortcut(
            &keyboard::Key::Character("f".into()),
            keyboard::Modifiers::CTRL | keyboard::Modifiers::ALT
        ));
    }

    #[test]
    fn tab_navigation_respects_widget_capture() {
        for modifiers in [keyboard::Modifiers::empty(), keyboard::Modifiers::SHIFT] {
            let event = key_event(keyboard::Key::Named(key::Named::Tab), modifiers);
            assert!(shortcut_message(event.clone(), iced::event::Status::Captured).is_none());
            assert!(matches!(
                shortcut_message(event, iced::event::Status::Ignored),
                Some(Message::KeyPressed(_, _))
            ));
        }
    }
}
