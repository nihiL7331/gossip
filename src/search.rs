use std::{
    collections::{HashMap, VecDeque},
    ops::Range,
    time::Duration,
};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::Rect,
    text::Span,
    widgets::{ListState, Paragraph},
};
use serde::Deserialize;
use tokio::time::Instant;
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    appearance::Chrome,
    helper::{ConversationKind, Network},
    history::HistoryPage,
};

const MAX_QUERY_BYTES: usize = 256;
pub const SEARCH_DEBOUNCE: Duration = Duration::from_millis(150);
const SEARCH_CACHE_TTL: Duration = Duration::from_secs(60);
const SEARCH_CACHE_MAX_ENTRIES: usize = 64;

/// Single-line, grapheme-aware search query input.
#[derive(Default)]
pub struct SearchInput {
    text: String,
    cursor: usize,
}

impl SearchInput {
    #[cfg(test)]
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn trimmed(&self) -> &str {
        self.text.trim()
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn edit(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if self.text.is_empty() {
                    return false;
                }
                self.text.clear();
                self.cursor = 0;
                true
            }
            KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if self.cursor == 0 {
                    return false;
                }
                let start = self.previous_word();
                self.remove(start, self.cursor);
                true
            }
            KeyCode::Left if key.modifiers.is_empty() => {
                self.cursor = self.previous();
                false
            }
            KeyCode::Right if key.modifiers.is_empty() => {
                self.cursor = self.next();
                false
            }
            KeyCode::Home => {
                self.cursor = 0;
                false
            }
            KeyCode::End => {
                self.cursor = self.text.len();
                false
            }
            KeyCode::Backspace if self.cursor > 0 => {
                self.remove(self.previous(), self.cursor);
                true
            }
            KeyCode::Delete if self.cursor < self.text.len() => {
                self.remove(self.cursor, self.next());
                true
            }
            KeyCode::Char(ch)
                if !key.modifiers.intersects(
                    KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                ) && !ch.is_control() =>
            {
                self.insert(ch.encode_utf8(&mut [0; 4]))
            }
            _ => false,
        }
    }

    pub fn paste(&mut self, text: &str) -> bool {
        let single_line: String = text
            .chars()
            .filter_map(|ch| match ch {
                '\r' => None,
                '\n' | '\t' => Some(' '),
                ch if ch.is_control() => None,
                ch => Some(ch),
            })
            .take(MAX_QUERY_BYTES + 1)
            .collect();
        self.insert(&single_line)
    }

    pub fn draw(&self, frame: &mut Frame<'_>, area: Rect, placeholder: &str, chrome: Chrome) {
        if area.is_empty() {
            return;
        }
        if self.text.is_empty() {
            frame.render_widget(
                Paragraph::new(Span::styled(placeholder, chrome.muted)),
                area,
            );
            frame.set_cursor_position((area.x, area.y));
            return;
        }
        let mut start = self.cursor;
        let mut cursor_column = 0;
        for (index, grapheme) in self.text[..self.cursor].grapheme_indices(true).rev() {
            let width = Span::raw(grapheme).width();
            if cursor_column + width >= usize::from(area.width) {
                break;
            }
            start = index;
            cursor_column += width;
        }
        frame.render_widget(Paragraph::new(&self.text[start..]), area);
        frame.set_cursor_position((area.x + cursor_column as u16, area.y));
    }

    fn insert(&mut self, value: &str) -> bool {
        if value.is_empty() || self.text.len() >= MAX_QUERY_BYTES {
            return false;
        }
        let room = MAX_QUERY_BYTES - self.text.len();
        let take = value
            .char_indices()
            .take_while(|&(index, ch)| index + ch.len_utf8() <= room)
            .last()
            .map_or(0, |(index, ch)| index + ch.len_utf8());
        if take == 0 {
            return false;
        }
        self.text.insert_str(self.cursor, &value[..take]);
        self.set_cursor(self.cursor + take);
        true
    }

    fn remove(&mut self, start: usize, end: usize) {
        self.text.replace_range(start..end, "");
        self.set_cursor(start);
    }

    fn previous(&self) -> usize {
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(index, _)| index)
    }

    fn next(&self) -> usize {
        self.text[self.cursor..]
            .graphemes(true)
            .next()
            .map_or(self.cursor, |grapheme| self.cursor + grapheme.len())
    }

    fn previous_word(&self) -> usize {
        let mut start = self.cursor;
        let mut saw_non_space = false;
        for (index, grapheme) in self.text[..self.cursor].grapheme_indices(true).rev() {
            let is_space = grapheme.chars().all(char::is_whitespace);
            if saw_non_space && is_space {
                break;
            }
            if !is_space {
                saw_non_space = true;
            }
            start = index;
        }
        start
    }

    fn set_cursor(&mut self, position: usize) {
        self.cursor = self
            .text
            .grapheme_indices(true)
            .find(|(index, _)| *index >= position)
            .map_or(self.text.len(), |(index, _)| index);
    }
}

/// Finds non-overlapping case-insensitive occurrences of `needle` in `haystack`,
/// returning valid UTF-8 byte ranges into `haystack`.
pub fn find_match_ranges(haystack: &str, needle: &str) -> Vec<Range<usize>> {
    let needle_trimmed = needle.trim();
    if needle_trimmed.is_empty() || haystack.is_empty() {
        return Vec::new();
    }
    let needle_lower = needle_trimmed.to_lowercase();
    if needle_lower.is_empty() {
        return Vec::new();
    }
    let mut haystack_lower = String::with_capacity(haystack.len());
    let mut byte_map: Vec<(usize, usize)> = Vec::with_capacity(haystack.len());
    for (orig_start, ch) in haystack.char_indices() {
        let orig_end = orig_start + ch.len_utf8();
        for lower in ch.to_lowercase() {
            let mut buf = [0_u8; 4];
            let encoded = lower.encode_utf8(&mut buf);
            haystack_lower.push_str(encoded);
            for _ in 0..encoded.len() {
                byte_map.push((orig_start, orig_end));
            }
        }
    }
    let mut ranges: Vec<Range<usize>> = Vec::new();
    let mut pos = 0;
    while let Some(found) = haystack_lower[pos..].find(&needle_lower) {
        let match_start = pos + found;
        let match_end = match_start + needle_lower.len();
        let orig_start = byte_map[match_start].0;
        let orig_end = byte_map[match_end - 1].1;
        if let Some(last) = ranges.last_mut()
            && orig_start < last.end
        {
            last.end = last.end.max(orig_end);
        } else {
            ranges.push(orig_start..orig_end);
        }
        pos = match_end;
    }
    ranges
}

pub fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    !find_match_ranges(haystack, needle).is_empty()
}

#[derive(Clone, Debug, Deserialize)]
pub struct RemoteSearchHit {
    pub chat_id: Option<i64>,
    pub user_id: Option<i64>,
    #[serde(default)]
    pub title: String,
    pub username: Option<String>,
    pub kind: ConversationKind,
}

#[derive(Deserialize)]
pub struct SearchReply {
    #[serde(default)]
    pub results: Option<Vec<RemoteSearchHit>>,
}

#[derive(Deserialize)]
pub struct OpenDmReply {
    pub chat_id: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct MessageSearchHit {
    pub chat_id: i64,
    #[serde(default)]
    pub chat_title: String,
    pub message_id: Option<i64>,
    pub net_message_id: Option<String>,
    pub sender_id: Option<i64>,
    #[serde(default)]
    pub date: i64,
    #[serde(default)]
    pub timestamp_ms: i64,
    #[serde(default)]
    pub snippet: String,
}

#[derive(Deserialize)]
pub struct MessageSearchReply {
    #[serde(default)]
    pub results: Option<Vec<MessageSearchHit>>,
}

#[derive(Deserialize)]
pub struct JumpMessageReply {
    #[serde(flatten)]
    pub page: HistoryPage,
    #[serde(default)]
    pub has_newer: bool,
    pub target_id: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteChannel {
    pub network: Network,
    pub chat_id: Option<i64>,
    pub user_id: Option<i64>,
    pub title: String,
    pub username: Option<String>,
    pub kind: ConversationKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChannelMatch {
    Room(i64),
    Remote(RemoteChannel),
}

pub struct ChannelSearch {
    pub input: SearchInput,
    pub selected: ListState,
    pub remote: Vec<RemoteChannel>,
    pub remote_query: String,
    pub debounce: Option<Instant>,
    pub pending_requests: Vec<(u64, Network, String)>,
    pub opening_dm: Option<(u64, RemoteChannel)>,
    pub error: Option<String>,
}

impl ChannelSearch {
    pub fn new() -> Self {
        let mut selected = ListState::default();
        selected.select(Some(0));
        Self {
            input: SearchInput::default(),
            selected,
            remote: Vec::new(),
            remote_query: String::new(),
            debounce: None,
            pending_requests: Vec::new(),
            opening_dm: None,
            error: None,
        }
    }

    pub fn on_query_changed(&mut self) {
        self.error = None;
        self.opening_dm = None;
        self.pending_requests.clear();
        let trimmed = self.input.trimmed();
        if trimmed != self.remote_query {
            self.remote.clear();
            self.remote_query.clear();
        }
        self.debounce = if trimmed.is_empty() {
            None
        } else {
            Some(Instant::now() + SEARCH_DEBOUNCE)
        };
    }

    pub fn select_step(&mut self, step: isize, len: usize) {
        select_step(&mut self.selected, step, len);
    }

    pub fn clamp_selection(&mut self, len: usize, reset: bool) {
        clamp_selection(&mut self.selected, len, reset);
    }

    pub fn is_searching(&self) -> bool {
        self.debounce.is_some() || !self.pending_requests.is_empty() || self.opening_dm.is_some()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MessageSearchScope {
    #[default]
    CurrentChat,
    AllChats,
}

impl MessageSearchScope {
    pub fn toggle(self) -> Self {
        match self {
            Self::CurrentChat => Self::AllChats,
            Self::AllChats => Self::CurrentChat,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::CurrentChat => "This chat",
            Self::AllChats => "All chats",
        }
    }
}

pub struct MessageSearch {
    pub input: SearchInput,
    pub scope: MessageSearchScope,
    pub results: Vec<MessageSearchHit>,
    pub result_query: String,
    pub selected: ListState,
    pub debounce: Option<Instant>,
    pub pending_requests: Vec<(u64, Option<Network>, String, MessageSearchScope)>,
    pub jumping: Option<(u64, MessageSearchHit)>,
    pub error: Option<String>,
}

impl MessageSearch {
    pub fn new() -> Self {
        Self {
            input: SearchInput::default(),
            scope: MessageSearchScope::CurrentChat,
            results: Vec::new(),
            result_query: String::new(),
            selected: ListState::default(),
            debounce: None,
            pending_requests: Vec::new(),
            jumping: None,
            error: None,
        }
    }

    pub fn on_query_changed(&mut self) {
        self.error = None;
        self.jumping = None;
        self.pending_requests.clear();
        let trimmed = self.input.trimmed();
        if trimmed != self.result_query {
            self.results.clear();
            self.result_query.clear();
            self.selected.select(None);
        }
        self.debounce = if trimmed.is_empty() {
            None
        } else {
            Some(Instant::now() + SEARCH_DEBOUNCE)
        };
    }

    pub fn select_step(&mut self, step: isize) {
        select_step(&mut self.selected, step, self.results.len());
    }

    pub fn clamp_selection(&mut self, reset: bool) {
        clamp_selection(&mut self.selected, self.results.len(), reset);
    }

    pub fn selected_hit(&self) -> Option<&MessageSearchHit> {
        self.selected
            .selected()
            .and_then(|idx| self.results.get(idx))
    }

    pub fn is_searching(&self) -> bool {
        self.debounce.is_some() || !self.pending_requests.is_empty() || self.jumping.is_some()
    }

    pub fn status_label(&self) -> String {
        if self.jumping.is_some() {
            return " Jumping… ".into();
        }
        if self.input.trimmed().is_empty() {
            return format!(" {} ", self.scope.label());
        }
        if self.is_searching() && self.results.is_empty() {
            return " Searching… ".into();
        }
        if self.results.is_empty() {
            return " No results ".into();
        }
        let pos = self.selected.selected().map_or(1, |idx| idx + 1);
        format!(" {} · {pos}/{} ", self.scope.label(), self.results.len())
    }
}

fn select_step(selected: &mut ListState, step: isize, len: usize) {
    if len == 0 {
        selected.select(None);
        return;
    }
    let current = selected.selected().unwrap_or(0).min(len - 1);
    let next = current.saturating_add_signed(step).min(len - 1);
    selected.select(Some(next));
}

fn clamp_selection(selected: &mut ListState, len: usize, reset: bool) {
    if len == 0 {
        selected.select(None);
    } else if reset {
        selected.select(Some(0));
    } else {
        let current = selected.selected().unwrap_or(0).min(len - 1);
        selected.select(Some(current));
    }
}

type MessageCacheKey = (Option<i64>, Option<Network>, String);

struct CacheBucket<K, V> {
    entries: HashMap<K, (V, Instant)>,
    order: VecDeque<K>,
}

impl<K, V> Default for CacheBucket<K, V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }
}

impl<K: Clone + Eq + std::hash::Hash, V: Clone> CacheBucket<K, V> {
    fn get(&mut self, key: &K, now: Instant) -> Option<V> {
        let (value, stored_at) = self.entries.get(key)?;
        if now.duration_since(*stored_at) > SEARCH_CACHE_TTL {
            self.entries.remove(key);
            return None;
        }
        Some(value.clone())
    }

    fn insert(&mut self, key: K, value: V, now: Instant) {
        if !self.entries.contains_key(&key) {
            if self.entries.len() >= SEARCH_CACHE_MAX_ENTRIES {
                while let Some(oldest) = self.order.pop_front() {
                    if self.entries.remove(&oldest).is_some() {
                        break;
                    }
                }
            }
            self.order.push_back(key.clone());
        }
        self.entries.insert(key, (value, now));
    }
}

/// Short-lived bounded cache for helper `search` and `search_messages` API replies.
#[derive(Default)]
pub struct SearchCache {
    channels: CacheBucket<(Network, String), Vec<RemoteChannel>>,
    messages: CacheBucket<MessageCacheKey, Vec<MessageSearchHit>>,
}

impl SearchCache {
    pub fn get_channels(&mut self, network: Network, query: &str) -> Option<Vec<RemoteChannel>> {
        self.channels
            .get(&(network, query.to_lowercase()), Instant::now())
    }

    pub fn put_channels(&mut self, network: Network, query: &str, hits: Vec<RemoteChannel>) {
        self.channels
            .insert((network, query.to_lowercase()), hits, Instant::now());
    }

    pub fn get_messages(
        &mut self,
        chat_id: Option<i64>,
        network: Option<Network>,
        query: &str,
    ) -> Option<Vec<MessageSearchHit>> {
        self.messages
            .get(&(chat_id, network, query.to_lowercase()), Instant::now())
    }

    pub fn put_messages(
        &mut self,
        chat_id: Option<i64>,
        network: Option<Network>,
        query: &str,
        hits: Vec<MessageSearchHit>,
    ) {
        self.messages.insert(
            (chat_id, network, query.to_lowercase()),
            hits,
            Instant::now(),
        );
    }

    pub fn invalidate_room(&mut self, chat_id: i64) {
        self.messages
            .entries
            .retain(|(room, _, _), _| *room != Some(chat_id) && room.is_some());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn find_match_ranges_handles_unicode_and_expanding_lowercase() {
        let text = "İSTANBUL coffee café COFFEE";
        let ranges = find_match_ranges(text, "coffee");
        assert_eq!(ranges.len(), 2);
        assert_eq!(&text[ranges[0].clone()], "coffee");
        assert_eq!(&text[ranges[1].clone()], "COFFEE");

        let istanbul = find_match_ranges(text, "istanbul");
        assert!(istanbul.is_empty());
        let dotted = find_match_ranges(text, "i\u{307}stan");
        assert_eq!(dotted.len(), 1);
        assert_eq!(&text[dotted[0].clone()], "İSTAN");
    }

    #[test]
    fn find_match_ranges_is_non_overlapping_and_trimmed() {
        let text = "aaaa";
        let ranges = find_match_ranges(text, "  aa ");
        assert_eq!(ranges, vec![0..2, 2..4]);
    }

    #[test]
    fn search_input_supports_editing_word_delete_and_paste() {
        let mut input = SearchInput::default();
        assert!(input.paste("hello\nworld\r\tfoo"));
        assert_eq!(input.text(), "hello world foo");

        assert!(input.edit(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL)));
        assert_eq!(input.text(), "hello world ");

        assert!(!input.edit(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)));
        assert!(input.edit(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE)));
        assert_eq!(input.text(), "ello world ");

        assert!(input.edit(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)));
        assert!(input.is_empty());
    }

    #[test]
    fn search_replies_deserialize_null_empty_and_results() {
        let empty: SearchReply = serde_json::from_value(json!({})).unwrap();
        assert!(empty.results.is_none());

        let msg_reply: MessageSearchReply = serde_json::from_value(json!({
            "results": [{
                "chat_id": 8,
                "chat_title": "Alice Example",
                "message_id": 42,
                "net_message_id": "mid.$abc",
                "sender_id": 2,
                "date": 1700000000,
                "timestamp_ms": 1700000000000i64,
                "snippet": "Coffee tomorrow?"
            }]
        }))
        .unwrap();
        let hits = msg_reply.results.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].net_message_id.as_deref(), Some("mid.$abc"));

        let jump: JumpMessageReply = serde_json::from_value(json!({
            "messages": [],
            "has_more": true,
            "has_newer": true,
            "backup_more": false,
            "target_id": 42
        }))
        .unwrap();
        assert!(jump.has_newer);
        assert_eq!(jump.target_id, Some(42));
    }

    #[test]
    fn search_cache_stores_returns_and_invalidates_by_room() {
        let mut cache = SearchCache::default();
        let hit = MessageSearchHit {
            chat_id: 8,
            chat_title: "Alice".into(),
            message_id: Some(12),
            net_message_id: None,
            sender_id: None,
            date: 100,
            timestamp_ms: 100_000,
            snippet: "coffee".into(),
        };
        cache.put_messages(Some(8), None, "Coffee", vec![hit.clone()]);
        cache.put_messages(Some(9), None, "Coffee", vec![hit]);
        assert_eq!(
            cache.get_messages(Some(8), None, "coffee").unwrap().len(),
            1
        );
        cache.invalidate_room(8);
        assert!(cache.get_messages(Some(8), None, "coffee").is_none());
        assert!(cache.get_messages(Some(9), None, "coffee").is_some());
    }
}
