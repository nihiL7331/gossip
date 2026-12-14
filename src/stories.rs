use std::{
    collections::{HashMap, HashSet},
    io,
};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Constraint, Layout},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, List, ListItem, ListState, Paragraph},
};
use serde::Deserialize;
use serde_json::json;

use crate::{
    appearance::Chrome,
    helper::{Helper, Media, Reply, clean},
    photos::Photos,
    shared_media::SharedMedia,
};

#[derive(Deserialize)]
struct TrayReply {
    stories: Vec<StoryTrayItem>,
}

#[derive(Deserialize)]
struct ReelReply {
    reel: StoryReel,
}

#[derive(Clone, Deserialize)]
pub struct StoryTrayItem {
    pub reel_id: String,
    pub username: String,
    pub name: String,
    #[serde(default)]
    pub latest: i64,
    #[serde(default)]
    pub seen: i64,
    #[serde(default)]
    pub unseen: bool,
    #[serde(default)]
    pub count: usize,
}

#[derive(Deserialize)]
pub struct StoryItem {
    pub media_id: String,
    #[serde(default)]
    pub taken_at: i64,
    #[serde(default)]
    pub url: String,
    pub media: Media,
    #[serde(default)]
    pub caption: String,
    #[serde(default)]
    pub can_reply: bool,
    #[serde(default)]
    pub liked: bool,
    #[serde(default)]
    pub seen: bool,
}

#[derive(Deserialize)]
pub struct StoryReel {
    pub reel_id: String,
    pub owner_id: String,
    pub username: String,
    pub name: String,
    pub items: Vec<StoryItem>,
}

struct ActiveReel {
    reel_id: String,
    username: String,
    name: String,
    reel: Option<StoryReel>,
    slide: usize,
    reply: Option<String>,
}

impl ActiveReel {
    fn current(&self) -> Option<&StoryItem> {
        self.reel.as_ref()?.items.get(self.slide)
    }

    fn current_mut(&mut self) -> Option<&mut StoryItem> {
        self.reel.as_mut()?.items.get_mut(self.slide)
    }
}

enum Pending {
    Tray,
    Reel {
        reel_id: String,
    },
    Seen {
        reel_id: String,
        media_id: String,
        taken_at: i64,
    },
    Like {
        media_id: String,
        liked: bool,
    },
    Reply,
}

#[derive(Default)]
pub struct Stories {
    open: bool,
    tray: Vec<StoryTrayItem>,
    selected: ListState,
    active: Option<ActiveReel>,
    seen_sent: HashSet<String>,
    pending: HashMap<u64, Pending>,
    status: String,
}

impl Stories {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub async fn open(&mut self, helper: &mut Helper) -> io::Result<()> {
        self.open = true;
        self.active = None;
        self.refresh_tray(helper).await
    }

    pub fn close(&mut self) {
        self.open = false;
        self.active = None;
        self.status.clear();
    }

    async fn refresh_tray(&mut self, helper: &mut Helper) -> io::Result<()> {
        let id = helper
            .request("load_stories", json!({"network": "instagram"}))
            .await?;
        self.pending.insert(id, Pending::Tray);
        self.status = "Loading stories…".into();
        Ok(())
    }

    async fn open_selected(&mut self, helper: &mut Helper) -> io::Result<()> {
        let Some(index) = self.selected.selected() else {
            return Ok(());
        };
        let Some(item) = self.tray.get(index).cloned() else {
            return Ok(());
        };
        self.active = Some(ActiveReel {
            reel_id: item.reel_id.clone(),
            username: item.username.clone(),
            name: item.name.clone(),
            reel: None,
            slide: 0,
            reply: None,
        });
        let id = helper
            .request(
                "load_story_reel",
                json!({
                    "network": "instagram",
                    "reel_id": item.reel_id,
                    "username": item.username,
                }),
            )
            .await?;
        self.pending.insert(
            id,
            Pending::Reel {
                reel_id: item.reel_id,
            },
        );
        self.status = format!("Loading @{}…", item.username);
        Ok(())
    }

    async fn mark_current_seen(&mut self, helper: &mut Helper) -> io::Result<()> {
        let Some(active) = &self.active else {
            return Ok(());
        };
        let Some(reel) = &active.reel else {
            return Ok(());
        };
        let Some(item) = reel.items.get(active.slide) else {
            return Ok(());
        };
        if item.seen || !self.seen_sent.insert(item.media_id.clone()) {
            return Ok(());
        }
        let id = helper
            .request(
                "mark_story_seen",
                json!({
                    "network": "instagram",
                    "reel_id": reel.reel_id,
                    "owner_id": reel.owner_id,
                    "media_id": item.media_id,
                    "username": reel.username,
                    "taken_at": item.taken_at,
                }),
            )
            .await?;
        self.pending.insert(
            id,
            Pending::Seen {
                reel_id: reel.reel_id.clone(),
                media_id: item.media_id.clone(),
                taken_at: item.taken_at,
            },
        );
        Ok(())
    }

    pub fn paste(&mut self, text: &str) {
        if let Some(active) = &mut self.active
            && let Some(reply) = &mut active.reply
        {
            reply.push_str(&clean(text, 500, false));
        }
    }

    pub async fn key(
        &mut self,
        key: KeyEvent,
        in_terminal: bool,
        helper: &mut Helper,
        shared_media: &mut SharedMedia,
    ) -> io::Result<()> {
        if key.kind == KeyEventKind::Release {
            return Ok(());
        }
        let pressed = key.kind == KeyEventKind::Press;
        if let Some(active) = &mut self.active {
            if let Some(reply) = &mut active.reply {
                match key.code {
                    KeyCode::Esc => {
                        active.reply = None;
                        self.status.clear();
                    }
                    KeyCode::Backspace => {
                        reply.pop();
                    }
                    KeyCode::Enter if pressed => {
                        let text = reply.trim().to_owned();
                        if text.is_empty() {
                            return Ok(());
                        }
                        if let Some(reel) = &active.reel
                            && let Some(item) = reel.items.get(active.slide)
                        {
                            let id = helper
                                .request(
                                    "reply_story",
                                    json!({
                                        "network": "instagram",
                                        "reel_id": reel.reel_id,
                                        "owner_id": reel.owner_id,
                                        "media_id": item.media_id,
                                        "username": reel.username,
                                        "text": text,
                                    }),
                                )
                                .await?;
                            self.pending.insert(id, Pending::Reply);
                            active.reply = None;
                            self.status = "Sending reply…".into();
                        }
                    }
                    KeyCode::Char(ch)
                        if !key.modifiers.contains(KeyModifiers::CONTROL)
                            && !key.modifiers.contains(KeyModifiers::ALT)
                            && reply.len() < 1000 =>
                    {
                        reply.push(ch);
                    }
                    _ => {}
                }
                return Ok(());
            }

            match key.code {
                KeyCode::Esc => {
                    self.active = None;
                    self.status.clear();
                }
                KeyCode::Left | KeyCode::Right => {
                    if let Some(reel) = &active.reel {
                        let next = if key.code == KeyCode::Left {
                            active.slide.saturating_sub(1)
                        } else {
                            (active.slide + 1).min(reel.items.len().saturating_sub(1))
                        };
                        if next != active.slide {
                            active.slide = next;
                            self.status.clear();
                            self.mark_current_seen(helper).await?;
                        }
                    }
                }
                KeyCode::Char('l' | 'h') if pressed && key.modifiers.is_empty() => {
                    if let Some(reel) = &active.reel
                        && let Some(item) = reel.items.get(active.slide)
                    {
                        let liked = !item.liked;
                        let id = helper
                            .request(
                                "like_story",
                                json!({
                                    "network": "instagram",
                                    "media_id": item.media_id,
                                    "username": reel.username,
                                    "liked": liked,
                                }),
                            )
                            .await?;
                        self.pending.insert(
                            id,
                            Pending::Like {
                                media_id: item.media_id.clone(),
                                liked,
                            },
                        );
                        self.status = if liked {
                            "Sending heart…".into()
                        } else {
                            "Removing heart…".into()
                        };
                    }
                }
                KeyCode::Char('r') if pressed && key.modifiers.is_empty() => {
                    if active.current().is_some_and(|item| item.can_reply) {
                        active.reply = Some(String::new());
                        self.status.clear();
                    } else if active.current().is_some() {
                        self.status = "Replies are disabled for this story".into();
                    }
                }
                KeyCode::Char('o') if pressed && key.modifiers.is_empty() => {
                    if let Some(item) = active.current()
                        && !item.url.is_empty()
                    {
                        shared_media.open_url(&item.url).await;
                    }
                }
                KeyCode::Enter | KeyCode::Char('w') if pressed => {
                    if let Some(item) = active.current()
                        && item.media.kind == "video"
                    {
                        let terminal = in_terminal && key.code == KeyCode::Enter;
                        shared_media
                            .play_media(&item.media, terminal, helper)
                            .await?;
                    }
                }
                _ => {}
            }
            return Ok(());
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.close(),
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::Enter | KeyCode::Right if pressed => self.open_selected(helper).await?,
            KeyCode::Char('r') if pressed && key.modifiers.is_empty() => {
                self.refresh_tray(helper).await?;
            }
            _ => {}
        }
        Ok(())
    }

    fn move_selection(&mut self, delta: isize) {
        if self.tray.is_empty() {
            self.selected.select(None);
            return;
        }
        let current = self.selected.selected().unwrap_or(0);
        let next = current
            .saturating_add_signed(delta)
            .min(self.tray.len().saturating_sub(1));
        self.selected.select(Some(next));
    }

    pub async fn handle_reply(&mut self, reply: &Reply, helper: &mut Helper) -> io::Result<bool> {
        let Some(pending) = self.pending.remove(&reply.id) else {
            return Ok(false);
        };
        if let Some(error) = &reply.error {
            if let Pending::Seen { media_id, .. } = pending {
                self.seen_sent.remove(&media_id);
            } else {
                self.status = clean(&error.message, 180, false);
            }
            return Ok(true);
        }
        match pending {
            Pending::Tray => {
                if let Some(parsed) = reply
                    .result
                    .as_ref()
                    .and_then(|value| TrayReply::deserialize(value).ok())
                {
                    self.tray = parsed.stories;
                    if self.tray.is_empty() {
                        self.selected.select(None);
                        self.status = "No active stories right now".into();
                    } else {
                        let keep = self
                            .selected
                            .selected()
                            .unwrap_or(0)
                            .min(self.tray.len().saturating_sub(1));
                        self.selected.select(Some(keep));
                        self.status.clear();
                    }
                } else {
                    self.status = "Could not read stories tray".into();
                }
            }
            Pending::Reel { reel_id } => {
                if let Some(parsed) = reply
                    .result
                    .as_ref()
                    .and_then(|value| ReelReply::deserialize(value).ok())
                    && !parsed.reel.items.is_empty()
                {
                    if let Some(active) = &mut self.active
                        && active.reel_id == reel_id
                    {
                        let first_unseen = parsed
                            .reel
                            .items
                            .iter()
                            .position(|item| !item.seen)
                            .unwrap_or(0);
                        active.username = parsed.reel.username.clone();
                        active.name = parsed.reel.name.clone();
                        active.slide = first_unseen;
                        active.reel = Some(parsed.reel);
                        self.status.clear();
                    }
                    self.mark_current_seen(helper).await?;
                } else {
                    self.status = "This story is no longer available".into();
                }
            }
            Pending::Seen {
                reel_id,
                media_id,
                taken_at,
            } => {
                if let Some(active) = &mut self.active
                    && let Some(reel) = &mut active.reel
                    && let Some(item) = reel.items.iter_mut().find(|item| item.media_id == media_id)
                {
                    item.seen = true;
                }
                if let Some(entry) = self.tray.iter_mut().find(|entry| entry.reel_id == reel_id) {
                    if taken_at > entry.seen {
                        entry.seen = taken_at;
                    }
                    if entry.seen >= entry.latest {
                        entry.unseen = false;
                    }
                }
            }
            Pending::Like { media_id, liked } => {
                if let Some(active) = &mut self.active
                    && let Some(item) = active.current_mut()
                    && item.media_id == media_id
                {
                    item.liked = liked;
                } else if let Some(active) = &mut self.active
                    && let Some(reel) = &mut active.reel
                    && let Some(item) = reel.items.iter_mut().find(|item| item.media_id == media_id)
                {
                    item.liked = liked;
                }
                self.status = if liked {
                    "Hearted story ♥".into()
                } else {
                    "Removed heart".into()
                };
            }
            Pending::Reply => {
                self.status = "Reply sent".into();
            }
        }
        Ok(true)
    }

    pub fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        photos: &mut Photos,
        chrome: Chrome,
        in_terminal: bool,
        shared_status: Option<&str>,
    ) {
        let [content, footer] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(frame.area());
        if let Some(active) = &self.active {
            let mut title = if active.username.is_empty() {
                format!(" {} ", active.name)
            } else {
                format!(" @{} ", active.username)
            };
            if let Some(reel) = &active.reel {
                title.push_str(&format!("· {}/{} ", active.slide + 1, reel.items.len()));
                if let Some(item) = active.current() {
                    if item.seen {
                        title.push_str("· ✓ Viewed ");
                    }
                    if item.liked {
                        title.push_str("· ♥ ");
                    }
                }
            }
            let block = Block::bordered()
                .title(title)
                .border_style(Style::new().fg(chrome.border));
            let inner = block.inner(content);
            frame.render_widget(block, content);

            let reply_height = u16::from(active.reply.is_some());
            let [body, reply_area] =
                Layout::vertical([Constraint::Min(0), Constraint::Length(reply_height)])
                    .areas(inner);

            if let Some(item) = active.current() {
                let caption_lines = if item.caption.is_empty() || body.height < 6 {
                    Vec::new()
                } else {
                    textwrap::wrap(
                        &clean(&item.caption, 600, true),
                        usize::from(body.width.max(1)),
                    )
                    .into_iter()
                    .map(|line| Line::from(line.into_owned()))
                    .collect::<Vec<_>>()
                };
                let caption_height = (caption_lines.len() as u16).min(body.height / 4);
                let [media_area, caption_area] =
                    Layout::vertical([Constraint::Min(0), Constraint::Length(caption_height)])
                        .areas(body);
                let id = Photos::post_file_id(&item.media);
                let is_video = item.media.kind == "video" && item.media.file_id > 0;
                photos.draw_post(frame, media_area, id, is_video);
                if caption_height > 0 {
                    frame.render_widget(Paragraph::new(caption_lines), caption_area);
                }
            }

            if let Some(reply) = &active.reply {
                let prompt = format!("Reply to @{}: {reply}_", active.username);
                frame.render_widget(
                    Paragraph::new(prompt).style(Style::new().fg(chrome.accent)),
                    reply_area,
                );
                frame.render_widget(Paragraph::new("Enter Send reply   Esc Cancel"), footer);
                return;
            }

            let mut controls = String::new();
            if active
                .reel
                .as_ref()
                .is_some_and(|reel| reel.items.len() > 1)
            {
                controls.push_str("←/→ Slides   ");
            }
            if active
                .current()
                .is_some_and(|item| item.media.kind == "video" && item.media.file_id > 0)
            {
                controls.push_str("Enter Play   ");
                if in_terminal {
                    controls.push_str("w Window   ");
                }
            }
            controls.push_str("l Heart   ");
            if active.current().is_some_and(|item| item.can_reply) {
                controls.push_str("r Reply   ");
            }
            controls.push_str("o Browser   Esc Stories");
            let status = shared_status
                .or_else(|| (!self.status.is_empty()).then_some(self.status.as_str()))
                .unwrap_or(&controls);
            frame.render_widget(Paragraph::new(status), footer);
            return;
        }

        let block = Block::bordered()
            .title(" Instagram Stories ")
            .border_style(Style::new().fg(chrome.border));
        let inner = block.inner(content);
        frame.render_widget(block, content);
        if self.tray.is_empty() {
            let text = if self.status.is_empty() {
                "No active stories."
            } else {
                self.status.as_str()
            };
            frame.render_widget(Paragraph::new(text), inner);
        } else {
            let items = self.tray.iter().map(|entry| {
                let marker = if entry.unseen {
                    Span::styled(
                        "● ",
                        Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD),
                    )
                } else {
                    Span::styled("○ ", Style::new().add_modifier(Modifier::DIM))
                };
                let label = if entry.name.is_empty() || entry.name == entry.username {
                    format!("@{}", entry.username)
                } else {
                    format!("{} (@{})", entry.name, entry.username)
                };
                let count = if entry.count > 0 {
                    format!(" · {}", entry.count)
                } else {
                    String::new()
                };
                let style = if entry.unseen {
                    Style::new().add_modifier(Modifier::BOLD)
                } else {
                    Style::new().add_modifier(Modifier::DIM)
                };
                ListItem::new(Line::from(vec![
                    marker,
                    Span::styled(format!("{label}{count}"), style),
                ]))
            });
            let list = List::new(items).highlight_style(chrome.selection());
            frame.render_stateful_widget(list, inner, &mut self.selected);
        }
        let controls = "↑/↓ Select   Enter Watch   r Refresh   Esc Chats";
        let status = if !self.status.is_empty() {
            self.status.as_str()
        } else {
            controls
        };
        frame.render_widget(Paragraph::new(status), footer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_item_and_reel_replies_deserialize_and_track_seen_and_heart_state() {
        let tray: TrayReply = serde_json::from_value(json!({
            "stories": [{
                "reel_id": "200",
                "username": "maya.lens",
                "name": "Maya Lin",
                "latest": 1700000200,
                "seen": 1700000100,
                "unseen": true,
                "count": 2
            }]
        }))
        .unwrap();
        assert_eq!(tray.stories.len(), 1);
        assert!(tray.stories[0].unseen);

        let reel: ReelReply = serde_json::from_value(json!({
            "reel": {
                "reel_id": "200",
                "owner_id": "200",
                "username": "maya.lens",
                "name": "Maya Lin",
                "items": [{
                    "media_id": "34001",
                    "taken_at": 1700000200,
                    "url": "https://www.instagram.com/stories/maya.lens/34001/",
                    "media": {"kind": "photo", "file_id": 5},
                    "can_reply": true,
                    "seen": false
                }]
            }
        }))
        .unwrap();
        assert_eq!(reel.reel.items[0].media_id, "34001");
        assert!(reel.reel.items[0].can_reply);
        assert!(!reel.reel.items[0].seen);
    }
}
