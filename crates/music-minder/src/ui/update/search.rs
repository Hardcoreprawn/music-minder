//! Search and filter handlers.
//!
//! Handles search query changes, column sorting, and format filtering.

use iced::Task;

use super::super::messages::Message;
use super::super::state::LoadedState;
use crate::ui::views::helpers::LIBRARY_SCROLL_ID;

/// Handle search and filter messages
pub fn handle_search_filter(s: &mut LoadedState, message: Message) -> Task<Message> {
    let reset_scroll = matches!(
        message,
        Message::SearchQueryChanged(_)
            | Message::SortByColumn(_)
            | Message::FilterByFormat(_)
            | Message::FilterByLossless(_)
            | Message::ClearFilters
    );
    if reset_scroll {
        s.scroll_offset = 0.0;
    }
    match message {
        Message::SearchQueryChanged(query) => {
            s.search_query = query;
            super::super::cloud::rebuild_library(s);
        }
        Message::SortByColumn(col) => {
            if s.sort_column == col {
                s.sort_ascending = !s.sort_ascending;
            } else {
                s.sort_column = col;
                s.sort_ascending = true;
            }
            super::super::cloud::rebuild_library(s);
        }
        Message::FilterByFormat(format) => {
            s.filter_format = format;
            super::super::cloud::rebuild_library(s);
        }
        Message::FilterByLossless(lossless) => {
            s.filter_lossless = lossless;
            super::super::cloud::rebuild_library(s);
        }
        Message::ClearFilters => {
            s.search_query.clear();
            s.filter_format = None;
            s.filter_lossless = None;
            super::super::cloud::rebuild_library(s);
        }
        _ => {}
    }
    if reset_scroll {
        reset_library_scroll()
    } else {
        Task::none()
    }
}

fn reset_library_scroll() -> Task<Message> {
    iced::widget::operation::scroll_to(
        LIBRARY_SCROLL_ID,
        iced::widget::operation::AbsoluteOffset { x: 0.0, y: 0.0 },
    )
}
