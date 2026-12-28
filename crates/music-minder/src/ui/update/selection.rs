//! Selection and keyboard navigation handling.
//!
//! Handles track selection in library and queue views,
//! enabling keyboard navigation (Up/Down/Enter/Delete).

use iced::Task;

use super::super::messages::Message;
use super::super::state::{ActivePane, DragInfo, FocusedList, LoadedState};
use crate::ui::views::helpers::{LIBRARY_SCROLL_ID, selection_scroll_target};

/// Handle selection-related messages.
pub fn handle_selection(s: &mut LoadedState, message: Message) -> Task<Message> {
    match message {
        Message::LibrarySelectPrevious => {
            s.focused_list = FocusedList::Library;
            let count = visible_library_count(s);
            if count == 0 {
                return Task::none();
            }
            let index = match s.library_selection {
                None => 0,    // Start at first item
                Some(0) => 0, // Stay at top
                Some(i) => i.saturating_sub(1),
            };
            super::super::cloud::select_library(s, Some(index));
            tracing::debug!(target: "ui::selection", "Library selection: {:?}", s.library_selection);
            return scroll_library_selection(s);
        }

        Message::LibrarySelectNext => {
            s.focused_list = FocusedList::Library;
            let count = visible_library_count(s);
            if count == 0 {
                return Task::none();
            }
            let max_idx = count.saturating_sub(1);
            let index = match s.library_selection {
                None => 0, // Start at first item
                Some(i) => (i + 1).min(max_idx),
            };
            super::super::cloud::select_library(s, Some(index));
            tracing::debug!(target: "ui::selection", "Library selection: {:?}", s.library_selection);
            return scroll_library_selection(s);
        }

        Message::LibrarySelectIndex(idx) => {
            s.focused_list = FocusedList::Library;
            let count = visible_library_count(s);
            if idx < count {
                super::super::cloud::select_library(s, Some(idx));
            }
        }

        Message::QueueSelectPrevious => {
            s.focused_list = FocusedList::Queue;
            let count = queue_count(s);
            if count == 0 {
                return Task::none();
            }
            s.queue_selection = Some(match s.queue_selection {
                None => 0,
                Some(0) => 0,
                Some(i) => i.saturating_sub(1),
            });
            tracing::debug!(target: "ui::selection", "Queue selection: {:?}", s.queue_selection);
        }

        Message::QueueSelectNext => {
            s.focused_list = FocusedList::Queue;
            let count = queue_count(s);
            if count == 0 {
                return Task::none();
            }
            let max_idx = count.saturating_sub(1);
            s.queue_selection = Some(match s.queue_selection {
                None => 0,
                Some(i) => (i + 1).min(max_idx),
            });
            tracing::debug!(target: "ui::selection", "Queue selection: {:?}", s.queue_selection);
        }

        Message::QueueSelectIndex(idx) => {
            s.focused_list = FocusedList::Queue;
            let count = queue_count(s);
            if idx < count {
                s.queue_selection = Some(idx);
            }
        }

        Message::PlaySelected => {
            if s.focused_list == FocusedList::Library
                && let Some(index) = s.library_selection
                && let Some(identity) = super::super::cloud::identity_at(s, index)
            {
                return Task::done(Message::Cloud(super::super::cloud::CloudMessage::Play(
                    identity, false,
                )));
            }
            // Play the selected track based on current focus and pane
            match (s.active_pane, s.focused_list) {
                (ActivePane::Library, FocusedList::Library) => {
                    if let Some(sel_idx) = s.library_selection {
                        // Convert selection index to actual track index
                        let track_idx = library_selection_to_track_index(s, sel_idx);
                        if let Some(idx) = track_idx {
                            tracing::info!(target: "ui::selection", "Playing library track at index {}", idx);
                            return Task::done(Message::PlayerPlayTrack(idx));
                        }
                    }
                }
                (ActivePane::NowPlaying, FocusedList::Queue) => {
                    if let Some(idx) = s.queue_selection {
                        tracing::info!(target: "ui::selection", "Jumping to queue track at index {}", idx);
                        return Task::done(Message::QueueJumpTo(idx));
                    }
                }
                // For other combinations, try library first if we have a selection
                _ => {
                    if let Some(sel_idx) = s.library_selection {
                        let track_idx = library_selection_to_track_index(s, sel_idx);
                        if let Some(idx) = track_idx {
                            return Task::done(Message::PlayerPlayTrack(idx));
                        }
                    }
                }
            }
        }

        Message::RemoveSelectedFromQueue => {
            // Only works when queue is focused and we're in Now Playing
            if s.active_pane == ActivePane::NowPlaying
                && s.focused_list == FocusedList::Queue
                && let Some(idx) = s.queue_selection
            {
                let count = queue_count(s);
                if idx < count {
                    tracing::info!(target: "ui::selection", "Removing queue track at index {}", idx);
                    // Adjust selection after removal
                    if count <= 1 {
                        s.queue_selection = None;
                    } else if idx >= count - 1 {
                        s.queue_selection = Some(idx.saturating_sub(1));
                    }
                    // Selection stays at same index (next item moves up)
                    return Task::done(Message::QueueRemove(idx));
                }
            }
        }

        Message::QueueMoveUp => {
            s.output.supersede();
            // Move selected queue item up one position
            if let Some(idx) = s.queue_selection
                && let Some(player) = &mut s.player
                && let Some(new_idx) = player.queue_mut().move_up(idx)
            {
                s.queue_selection = Some(new_idx);
                tracing::info!(target: "ui::selection", "Moved queue item {} -> {}", idx, new_idx);
            }
        }

        Message::QueueMoveDown => {
            s.output.supersede();
            // Move selected queue item down one position
            if let Some(idx) = s.queue_selection
                && let Some(player) = &mut s.player
                && let Some(new_idx) = player.queue_mut().move_down(idx)
            {
                s.queue_selection = Some(new_idx);
                tracing::info!(target: "ui::selection", "Moved queue item {} -> {}", idx, new_idx);
            }
        }

        Message::QueueDragStart { index, y: _ } => {
            // Start dragging a queue item
            let count = queue_count(s);
            if index >= count {
                return Task::none();
            }
            let is_shuffle = s
                .player
                .as_ref()
                .map(|p| p.queue().shuffle())
                .unwrap_or(false);
            s.queue_drag.dragging = Some(DragInfo {
                index,
                origin_y: None, // Will be captured on first move event
                current_y: 0.0,
                is_shuffle_mode: is_shuffle,
            });
            s.queue_drag.drop_target = Some(index);
            s.queue_selection = Some(index);
            s.focused_list = FocusedList::Queue;
            tracing::debug!(target: "ui::selection", "Drag start: index={}", index);
        }

        Message::QueueDragMove { y } => {
            // Update drag position and calculate drop target
            // Get count first to avoid borrow conflict
            let count = queue_count(s);
            if count == 0 {
                return Task::none();
            }

            if let Some(ref mut drag) = s.queue_drag.dragging {
                // Capture origin_y on first move event (on_press doesn't give us coordinates)
                let origin = match drag.origin_y {
                    Some(o) => o,
                    None => {
                        drag.origin_y = Some(y);
                        y
                    }
                };
                drag.current_y = y;

                // Calculate drop target based on cursor position delta
                // Item height is approximately 30px (XS padding * 2 + font size)
                const ITEM_HEIGHT: f32 = 30.0;
                let delta = y - origin;

                // Simple approach: round delta to nearest item slot
                // Positive delta = moving down, negative = moving up
                // Use rounding for smooth, predictable behavior
                let items_moved = (delta / ITEM_HEIGHT).round() as i32;

                // Calculate new target position
                // When moving down: target is where the item will END UP (after items shift up)
                // When moving up: target is where the item will END UP (after items shift down)
                let new_target =
                    (drag.index as i32 + items_moved).clamp(0, count as i32 - 1) as usize;

                if s.queue_drag.drop_target != Some(new_target) {
                    s.queue_drag.drop_target = Some(new_target);
                    tracing::trace!(target: "ui::selection", 
                        "Drag move: y={:.1}, delta={:.1}, items_moved={}, target={}", 
                        y, delta, items_moved, new_target);
                }
            }
        }

        Message::QueueDragEnd => {
            s.output.supersede();
            // Complete the drop - reorder the queue
            if let Some(drag) = s.queue_drag.dragging.take()
                && let Some(target) = s.queue_drag.drop_target.take()
                && drag.index != target
                && let Some(player) = &mut s.player
            {
                // Use shuffle-aware or regular reorder
                if drag.is_shuffle_mode {
                    player.queue_mut().reorder_shuffle(drag.index, target);
                } else {
                    player.queue_mut().reorder(drag.index, target);
                }
                s.queue_selection = Some(target);
                tracing::info!(target: "ui::selection", "Drag complete: {} -> {}", drag.index, target);
            }
            s.queue_drag = Default::default();
        }

        Message::QueueDragCancel => {
            // Cancel the drag, restore original state
            if s.queue_drag.dragging.is_some() {
                tracing::debug!(target: "ui::selection", "Drag cancelled");
            }
            s.queue_drag = Default::default();
        }

        _ => {}
    }

    Task::none()
}

fn scroll_library_selection(s: &mut LoadedState) -> Task<Message> {
    if let Some(index) = s.library_selection
        && let Some(y) = selection_scroll_target(index, s.scroll_offset, s.viewport_height)
    {
        s.scroll_offset = y;
        return iced::widget::operation::scroll_to(
            LIBRARY_SCROLL_ID,
            iced::widget::operation::AbsoluteOffset { x: 0.0, y },
        );
    }
    Task::none()
}

/// Get count of visible library items (filtered or all)
fn visible_library_count(s: &LoadedState) -> usize {
    s.library_entries.len()
}

/// Get count of items in queue
fn queue_count(s: &LoadedState) -> usize {
    s.player.as_ref().map(|p| p.queue().len()).unwrap_or(0)
}

/// Convert a library selection index to the actual track index
/// (handles filtered vs unfiltered state)
fn library_selection_to_track_index(s: &LoadedState, sel_idx: usize) -> Option<usize> {
    match s.library_entries.get(sel_idx)? {
        super::super::cloud::LibraryEntry::Local(index) => Some(*index),
        super::super::cloud::LibraryEntry::Cloud(_) => None,
    }
}
