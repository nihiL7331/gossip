use std::{
    collections::{BTreeMap, HashSet},
    ops::{
        Bound::{Excluded, Included, Unbounded},
        RangeBounds,
    },
};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::helper::{Message, MessageState};

const PAGE_SIZE: usize = 24;
const WINDOW_SIZE: usize = 4 * PAGE_SIZE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Latest,
    Before(i64),
    After(i64),
}

impl Page {
    pub fn params(self, chat: i64) -> Value {
        match self {
            Self::Latest => json!({"chat_id": chat, "limit": PAGE_SIZE}),
            Self::Before(id) => json!({"chat_id": chat, "before": id, "limit": PAGE_SIZE}),
            Self::After(id) => json!({"chat_id": chat, "after": id, "limit": PAGE_SIZE}),
        }
    }

    pub fn loading_text(self) -> &'static str {
        match self {
            Self::Latest => "Loading messages…",
            Self::Before(_) => "Loading older messages…",
            Self::After(_) => "Loading newer messages…",
        }
    }
}

#[derive(Deserialize)]
pub struct HistoryPage {
    pub messages: Vec<Message>,
    pub has_more: bool,
    #[serde(default)]
    pub backup_more: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct LinePosition {
    pub message: i64,
    pub row: usize,
}

#[derive(Default)]
struct Viewport {
    anchor: Option<LinePosition>,
    first_visible: Option<LinePosition>,
    last_visible: Option<LinePosition>,
    scroll: isize,
    at_top: bool,
    at_bottom: bool,
    step: isize,
}

pub struct History {
    pub messages: BTreeMap<i64, Message>,
    pub queued: Option<Page>,
    pub error: Option<String>,
    pub at_start: bool,
    has_older: bool,
    has_newer: bool,
    newest_seen: i64,
    viewport: Viewport,
    deleted: HashSet<i64>,
}

impl Default for History {
    fn default() -> Self {
        Self {
            messages: BTreeMap::new(),
            queued: Some(Page::Latest),
            error: None,
            at_start: false,
            has_older: false,
            has_newer: false,
            newest_seen: 0,
            viewport: Viewport::default(),
            deleted: HashSet::new(),
        }
    }
}

impl History {
    pub fn delivery_markers(&self, read_outbox: i64) -> (Option<i64>, Option<i64>) {
        let sent = if self.has_newer {
            None
        } else {
            self.last_outgoing((Excluded(read_outbox), Unbounded))
        };
        (sent, self.last_read_outgoing(read_outbox))
    }

    pub fn last_read_outgoing(&self, position: i64) -> Option<i64> {
        // A receipt past the loaded window may belong to a newer outgoing message.
        if !self.has_newer
            || self
                .messages
                .last_key_value()
                .is_some_and(|(&id, _)| id >= position)
        {
            self.last_outgoing((Unbounded, Included(position)))
        } else {
            None
        }
    }

    fn last_outgoing(&self, range: impl RangeBounds<i64>) -> Option<i64> {
        self.messages.range(range).rev().find_map(|(&id, message)| {
            (id > 0
                && message.outgoing
                && message.state == MessageState::Sent
                && message.service.is_none())
            .then_some(id)
        })
    }

    pub fn scroll(&mut self, older: bool, loading: bool) {
        self.scroll_lines(older, self.viewport.step, loading);
    }

    pub fn scroll_lines(&mut self, older: bool, step: isize, loading: bool) {
        let at_edge = if older {
            self.viewport.at_top
        } else {
            self.viewport.at_bottom
        };
        if !at_edge {
            self.at_start = false;
            self.viewport.scroll = if older { -step } else { step };
            return;
        }
        if self.request_more(older, loading) || loading || self.queued.is_some() {
            return;
        }
        if older && self.error.is_none() {
            self.at_start = true;
        } else if !older && !self.has_newer {
            self.at_start = false;
            self.viewport.anchor = None;
        }
    }

    pub fn request_more(&mut self, older: bool, loading: bool) -> bool {
        if loading || self.queued.is_some() {
            return false;
        }
        self.queued = if older && self.has_older {
            self.messages
                .first_key_value()
                .map_or(Some(Page::Latest), |(&id, _)| Some(Page::Before(id)))
        } else if !older && self.has_newer {
            self.messages
                .last_key_value()
                .map(|(&id, _)| Page::After(id))
        } else {
            None
        };
        if self.queued.is_some() {
            self.error = None;
            self.at_start = false;
            self.viewport.anchor = self.viewport.first_visible;
        }
        self.queued.is_some()
    }

    #[cfg(test)]
    pub fn has_older(&self) -> bool {
        self.has_older
    }

    #[cfg(test)]
    pub fn has_newer(&self) -> bool {
        self.has_newer
    }

    pub fn last_visible_message(&self) -> Option<i64> {
        self.viewport.last_visible.map(|position| position.message)
    }

    pub fn is_scrolled_up(&self) -> bool {
        self.has_newer || (self.viewport.first_visible.is_some() && !self.viewport.at_bottom)
    }

    pub fn stop_focusing_message(&mut self) {
        if self.viewport.at_bottom && !self.has_newer {
            self.viewport.anchor = None;
        }
    }

    pub fn jump_to_latest(&mut self, paging: bool) {
        if self.has_newer || paging || (self.messages.is_empty() && self.error.is_some()) {
            *self = Self {
                newest_seen: self.newest_seen,
                ..Self::default()
            };
        } else {
            self.viewport = Viewport::default();
            self.at_start = false;
            self.error = None;
        }
    }

    pub fn jump_to_oldest(&mut self) {
        let Some((&first, _)) = self.messages.first_key_value() else {
            return;
        };
        self.viewport.anchor = Some(LinePosition {
            message: first,
            row: 0,
        });
        self.viewport.scroll = 0;
        self.at_start = false;
        self.error = None;
    }

    pub fn start_request(&mut self) {
        self.deleted.clear();
        self.error = None;
        self.at_start = false;
    }

    pub fn reopen_older(&mut self) {
        self.error = None;
        self.at_start = false;
        if self.messages.is_empty() {
            self.queued = Some(Page::Latest);
        } else if !self.has_older {
            self.has_older = true;
            if self.viewport.at_top {
                self.request_more(true, false);
            }
        }
    }

    pub fn accept_page(&mut self, room: i64, page: Page, response: HistoryPage) {
        let previous_count = self.messages.len();
        for message in response.messages {
            let in_range = match page {
                Page::Latest => true,
                Page::Before(id) => message.id < id,
                Page::After(id) => message.id > id,
            };
            if in_range
                && message.chat_id == room
                && message.state == MessageState::Sent
                && !self.deleted.contains(&message.id)
            {
                self.newest_seen = self.newest_seen.max(message.id);
                self.messages.entry(message.id).or_insert(message);
            }
        }
        let progressed = self.messages.len() > previous_count;
        match page {
            Page::Latest => {
                self.has_older =
                    response.backup_more || (response.has_more && !self.messages.is_empty());
            }
            Page::Before(_) => {
                self.has_older = response.backup_more || (response.has_more && progressed);
                self.at_start = !self.has_older && !progressed;
            }
            Page::After(_) => self.has_newer = response.has_more && progressed,
        }
        self.trim(matches!(page, Page::Before(_)));
        self.deleted.clear();
    }

    /// Replaces the loaded history window with a page fetched around a target
    /// search result so older and newer scrolling can continue from that slice.
    pub fn accept_around_page(&mut self, room: i64, response: HistoryPage, has_newer: bool) {
        self.messages.clear();
        for message in response.messages {
            if message.chat_id == room
                && message.state == MessageState::Sent
                && !self.deleted.contains(&message.id)
            {
                self.newest_seen = self.newest_seen.max(message.id);
                self.messages.insert(message.id, message);
            }
        }
        self.has_older = response.backup_more || (response.has_more && !self.messages.is_empty());
        self.has_newer = has_newer && !self.messages.is_empty();
        self.at_start = !self.has_older;
        self.queued = None;
        self.error = None;
        self.viewport = Viewport::default();
        self.deleted.clear();
    }

    pub fn insert_live(&mut self, message: Message) -> bool {
        self.newest_seen = self.newest_seen.max(message.id);
        let first = self.messages.first_key_value().map(|(&id, _)| id);
        let last = self.messages.last_key_value().map(|(&id, _)| id);
        if (self.has_older && first.is_some_and(|id| message.id < id))
            || (self.has_newer && last.is_some_and(|id| message.id > id))
        {
            return false;
        }
        self.messages.insert(message.id, message);
        let reading_oldest = self.viewport.anchor.is_some()
            && self
                .viewport
                .first_visible
                .is_some_and(|position| Some(position.message) == first);
        self.trim(reading_oldest);
        true
    }

    pub fn is_new_incoming(&self, message: &Message) -> bool {
        !message.outgoing
            && !message.history
            && !message.edited
            && message.service.is_none()
            && message.id > self.newest_seen
    }

    pub fn delete(&mut self, ids: Vec<i64>, loading: bool) {
        for id in ids {
            self.messages.remove(&id);
            if loading {
                self.deleted.insert(id);
            }
        }
    }

    fn trim(&mut self, keep_older: bool) {
        while self.messages.len() > WINDOW_SIZE {
            if keep_older {
                self.messages.pop_last();
                self.has_newer = true;
            } else {
                self.messages.pop_first();
                self.has_older = true;
            }
        }
    }

    pub fn visible<Row>(
        &mut self,
        mut lines: Vec<(LinePosition, Row)>,
        height: usize,
        focused: Option<i64>,
    ) -> Vec<(LinePosition, Row)> {
        let max_start = lines.len().saturating_sub(height);
        let target = if self.viewport.scroll == 0 {
            self.viewport.anchor
        } else {
            self.viewport.first_visible
        };
        let anchor = target.map_or(max_start, |anchor| {
            let index = lines.partition_point(|(position, _)| *position < anchor);
            if index > 0
                && lines[index - 1].0.message == anchor.message
                && lines
                    .get(index)
                    .is_none_or(|(position, _)| position.message != anchor.message)
            {
                index - 1
            } else {
                index
            }
        });
        let mut start = anchor
            .saturating_add_signed(self.viewport.scroll)
            .min(max_start);
        if let Some(focused) = focused {
            let first_row = LinePosition {
                message: focused,
                row: 1,
            };
            let first = lines.partition_point(|(position, _)| *position < first_row);
            let after = lines.partition_point(|(position, _)| position.message <= focused);
            if first < after {
                if after - first <= height {
                    if first < start {
                        start = first.min(max_start);
                    } else if after > start.saturating_add(height) {
                        start = after.saturating_sub(height).min(max_start);
                    }
                } else if after <= start {
                    start = after.saturating_sub(1).min(max_start);
                } else if first >= start.saturating_add(height) {
                    start = (first + 1).saturating_sub(height).min(max_start);
                }
                self.viewport.anchor = lines.get(start).map(|(position, _)| *position);
            }
        }
        let first = lines.get(start).map(|(position, _)| *position);
        if focused.is_none() && self.viewport.scroll > 0 && start == max_start && !self.has_newer {
            self.viewport.anchor = None;
        } else if self.viewport.scroll != 0 {
            self.viewport.anchor = first;
        }
        self.viewport.first_visible = first;
        self.viewport.at_top = start == 0;
        self.viewport.at_bottom = start == max_start;
        self.viewport.scroll = 0;
        self.viewport.step = height.saturating_sub(1).max(1) as isize;
        let end = start.saturating_add(height).min(lines.len());
        self.viewport.last_visible = lines[start..end]
            .iter()
            .rev()
            .find(|(position, _)| position.row != 0)
            .map(|(position, _)| *position);
        lines.drain(start..end).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::text::Line;

    fn page(ids: std::ops::RangeInclusive<i64>, has_more: bool) -> HistoryPage {
        HistoryPage {
            messages: ids
                .map(|id| Message {
                    id,
                    chat_id: 1,
                    sender_id: None,
                    outgoing: false,
                    date: 0,
                    edited: false,
                    history: false,
                    deletable: false,
                    text: id.to_string(),
                    entities: Vec::new(),
                    link_preview: None,
                    media: None,
                    reply_to: None,
                    reactions: Box::default(),
                    service: None,
                    unsupported: None,
                    state: MessageState::Sent,
                })
                .collect(),
            has_more,
            backup_more: false,
        }
    }

    fn first_visible(history: &mut History, height: usize) -> Option<i64> {
        let rows = history
            .messages
            .keys()
            .map(|&id| {
                (
                    LinePosition {
                        message: id,
                        row: 1,
                    },
                    Line::from(id.to_string()),
                )
            })
            .collect();
        history.visible(rows, height, None);
        history
            .viewport
            .first_visible
            .map(|position| position.message)
    }

    #[test]
    fn older_pages_preserve_the_viewport_and_do_not_restore_deleted_messages() {
        let mut history = History {
            queued: None,
            ..History::default()
        };
        history.accept_page(1, Page::Latest, page(5..=8, true));
        assert_eq!(first_visible(&mut history, 3), Some(6));
        history.scroll(true, false);
        assert_eq!(first_visible(&mut history, 3), Some(5));
        history.scroll(true, false);
        assert!(history.queued.take() == Some(Page::Before(5)));
        history.start_request();
        history.delete(vec![3], true);
        history.accept_page(1, Page::Before(5), page(1..=4, false));
        assert!(!history.messages.contains_key(&3));
        assert_eq!(first_visible(&mut history, 3), Some(5));
        history.scroll(true, false);
        assert_eq!(first_visible(&mut history, 3), Some(2));
    }

    #[test]
    fn unlocking_a_backup_reopens_the_start_of_an_already_loaded_timeline() {
        let mut history = History {
            queued: None,
            ..History::default()
        };
        history.accept_page(1, Page::Latest, page(5..=6, false));
        assert_eq!(first_visible(&mut history, 2), Some(5));
        history.scroll(true, false);
        assert!(history.at_start);

        history.reopen_older();
        assert!(!history.at_start);
        assert!(history.queued.take() == Some(Page::Before(5)));
        history.accept_page(1, Page::Before(5), page(1..=4, false));
        assert_eq!(first_visible(&mut history, 2), Some(5));
        assert_eq!(history.messages.len(), 6);
    }

    #[test]
    fn pages_in_both_directions_keep_history_bounded() {
        let mut history = History {
            queued: None,
            ..History::default()
        };
        let newest = WINDOW_SIZE as i64;
        history.accept_page(1, Page::Latest, page(1..=newest, true));
        history.accept_page(1, Page::Before(1), page(-2..=0, false));
        assert_eq!(history.messages.len(), WINDOW_SIZE);
        assert_eq!(
            history.messages.last_key_value().map(|(&id, _)| id),
            Some(newest - 3)
        );
        first_visible(&mut history, 3);
        history.scroll(false, false);
        assert!(history.queued.take() == Some(Page::After(newest - 3)));
        history.accept_page(1, Page::After(newest - 3), page(newest - 2..=newest, false));
        assert_eq!(history.messages.len(), WINDOW_SIZE);
        assert_eq!(
            history.messages.first_key_value().map(|(&id, _)| id),
            Some(1)
        );
        assert!(!history.has_newer);
        assert!(history.has_older);
    }

    #[test]
    fn jumping_to_oldest_anchors_the_top_and_allows_paging_down() {
        let mut history = History {
            queued: None,
            ..History::default()
        };
        history.accept_page(1, Page::Latest, page(1..=12, true));
        assert_eq!(first_visible(&mut history, 3), Some(10));

        history.jump_to_oldest();
        assert_eq!(first_visible(&mut history, 3), Some(1));
        assert!(history.viewport.at_top);

        history.scroll(false, false);
        assert_eq!(first_visible(&mut history, 3), Some(3));

        history.jump_to_latest(false);
        assert_eq!(first_visible(&mut history, 3), Some(10));
    }

    #[test]
    fn incoming_messages_follow_the_latest_only_when_the_view_is_unpinned() {
        let mut history = History {
            queued: None,
            ..History::default()
        };
        history.accept_page(1, Page::Latest, page(1..=12, true));
        assert_eq!(first_visible(&mut history, 3), Some(10));
        history.scroll(true, false);
        assert_eq!(first_visible(&mut history, 3), Some(8));

        assert_eq!(first_visible(&mut history, 8), Some(5));
        history.insert_live(page(13..=13, false).messages.remove(0));
        assert_eq!(first_visible(&mut history, 3), Some(8));

        history.jump_to_latest(false);
        assert_eq!(first_visible(&mut history, 3), Some(11));
        history.insert_live(page(14..=14, false).messages.remove(0));
        assert_eq!(first_visible(&mut history, 3), Some(12));
    }

    #[test]
    fn older_pages_do_not_move_receipt_markers_to_earlier_messages() {
        let mut history = History::default();
        let mut response = page(1..=4, false);
        for message in &mut response.messages {
            message.outgoing = true;
        }
        history.accept_page(1, Page::Latest, response);
        history.has_newer = true;
        assert_eq!(history.delivery_markers(2), (None, Some(2)));
        assert_eq!(history.delivery_markers(5), (None, None));
    }

    #[test]
    fn focus_scrolls_a_selected_message_into_view_in_both_directions() {
        let mut history = History::default();
        let rows = || {
            (1..=12)
                .map(|id| {
                    (
                        LinePosition {
                            message: id,
                            row: 1,
                        },
                        id,
                    )
                })
                .collect()
        };
        history.visible(rows(), 3, None);
        assert_eq!(history.last_visible_message(), Some(12));

        let older = history.visible(rows(), 3, Some(4));
        assert_eq!(older[0].0.message, 4);
        let newer = history.visible(rows(), 3, Some(10));
        assert_eq!(newer.last().map(|(position, _)| position.message), Some(10));
    }

    #[test]
    fn focus_reveals_the_whole_selected_preview_if_it_fits() {
        let mut history = History::default();
        let rows = || {
            (1..=4)
                .flat_map(|message| (1..=4).map(move |row| (LinePosition { message, row }, ())))
                .collect()
        };
        history.visible(rows(), 5, None);

        let older = history.visible(rows(), 5, Some(3));
        assert_eq!(older[0].0, LinePosition { message: 3, row: 1 });
        let newer = history.visible(rows(), 5, Some(4));
        assert_eq!(newer[4].0, LinePosition { message: 4, row: 4 });
    }
}
