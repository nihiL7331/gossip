use std::{error::Error, time::Duration};

use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use futures_util::StreamExt;
use matrix_sdk::{Client, ruma::OwnedRoomId};
use ratatui::{
    DefaultTerminal, Frame,
    layout::{Constraint, Layout},
    style::{Modifier, Style},
    text::Line,
    widgets::{Block, List, ListState, Paragraph},
};
use tokio::sync::mpsc;

use crate::matrix::{self, Message, SyncUpdate};

const HISTORY_LIMIT: usize = 60;

struct Room {
    id: OwnedRoomId,
    name: String,
    messages: Vec<Message>,
}

struct Chat {
    rooms: Vec<Room>,
    selected: ListState,
    lines_from_end: usize,
    status: String,
}

pub fn start(homeserver: String, username: String) -> Result<(), Box<dyn Error>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let client = runtime.block_on(async {
        let client = Client::builder().homeserver_url(homeserver).build().await?;
        let url = client.homeserver();
        if url.scheme() != "https"
            && !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
        {
            return Err::<_, Box<dyn Error>>("Use an HTTPS homeserver URL".into());
        }
        let password = rpassword::prompt_password("Matrix password: ")?;
        client
            .matrix_auth()
            .login_username(&username, &password)
            .initial_device_display_name("Gossip")
            .send()
            .await?;
        Ok(client)
    })?;
    let result = ratatui::run(|terminal| runtime.block_on(run(terminal, client.clone())));
    runtime.block_on(async {
        let _ = tokio::time::timeout(Duration::from_secs(2), client.matrix_auth().logout()).await;
    });
    result
}

async fn run(terminal: &mut DefaultTerminal, client: Client) -> Result<(), Box<dyn Error>> {
    let (sender, mut updates) = mpsc::channel(1);
    let worker = tokio::spawn(matrix::sync(client, sender));
    let result = event_loop(terminal, &mut updates).await;
    worker.abort();
    result
}

async fn event_loop(
    terminal: &mut DefaultTerminal,
    updates: &mut mpsc::Receiver<Result<SyncUpdate, String>>,
) -> Result<(), Box<dyn Error>> {
    let mut keys = EventStream::new();
    let mut chat = Chat {
        rooms: Vec::new(),
        selected: ListState::default(),
        lines_from_end: 0,
        status: "Syncing…".into(),
    };
    terminal.draw(|frame| chat.draw(frame))?;

    loop {
        tokio::select! {
            event = keys.next() => match event.transpose()? {
                Some(Event::Key(key)) if key.kind == KeyEventKind::Press => match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => return Ok(()),
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return Ok(()),
                    KeyCode::Up | KeyCode::Char('k') => chat.select_room(-1),
                    KeyCode::Down | KeyCode::Char('j') => chat.select_room(1),
                    KeyCode::PageUp => chat.lines_from_end = chat.lines_from_end.saturating_add(12),
                    KeyCode::PageDown => chat.lines_from_end = chat.lines_from_end.saturating_sub(12),
                    KeyCode::End => chat.lines_from_end = 0,
                    _ => continue,
                },
                Some(Event::Resize(..)) => {}
                Some(_) => continue,
                None => return Ok(()),
            },
            update = updates.recv() => match update {
                Some(Ok(update)) => {
                    if update.joined.is_empty() && update.left.is_empty() && chat.status.is_empty() {
                        continue;
                    }
                    chat.status.clear();
                    chat.apply(update);
                }
                Some(Err(error)) => chat.status = format!("Sync failed. Retrying… {error}"),
                None => return Err("Matrix sync stopped".into()),
            },
        }
        terminal.draw(|frame| chat.draw(frame))?;
    }
}

impl Chat {
    fn select_room(&mut self, step: isize) {
        if let Some(selected) = self.selected.selected() {
            let next = selected
                .saturating_add_signed(step)
                .min(self.rooms.len().saturating_sub(1));
            self.selected.select(Some(next));
            self.lines_from_end = 0;
        }
    }

    fn apply(&mut self, update: SyncUpdate) {
        let selected = self
            .selected
            .selected()
            .map(|index| self.rooms[index].id.clone());
        self.rooms.retain(|room| !update.left.contains(&room.id));
        for change in update.joined {
            let index = match self.rooms.iter().position(|room| room.id == change.id) {
                Some(index) => index,
                None => {
                    self.rooms.push(Room {
                        id: change.id,
                        name: String::new(),
                        messages: Vec::new(),
                    });
                    self.rooms.len() - 1
                }
            };
            let room = &mut self.rooms[index];
            room.name = change.name;
            if change.reset {
                room.messages.clear();
                if selected.as_ref() == Some(&room.id) {
                    self.lines_from_end = 0;
                }
            }
            for message in change.messages {
                if !room
                    .messages
                    .iter()
                    .any(|existing| existing.id == message.id)
                {
                    room.messages.push(message);
                }
            }
            room.messages
                .retain(|message| !change.redacted.contains(&message.id));
            let overflow = room.messages.len().saturating_sub(HISTORY_LIMIT);
            room.messages.drain(..overflow);
        }
        self.rooms
            .sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        let index = selected
            .and_then(|id| self.rooms.iter().position(|room| room.id == id))
            .or_else(|| {
                self.lines_from_end = 0;
                (!self.rooms.is_empty()).then_some(0)
            });
        self.selected.select(index);
    }

    fn draw(&mut self, frame: &mut Frame<'_>) {
        let [content, footer] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(frame.area());
        let [rooms, timeline] =
            Layout::horizontal([Constraint::Percentage(30), Constraint::Percentage(70)])
                .areas(content);
        let list = List::new(self.rooms.iter().map(|room| room.name.as_str()))
            .block(Block::bordered().title(" Rooms "))
            .highlight_symbol("› ")
            .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
        frame.render_stateful_widget(list, rooms, &mut self.selected);

        let room = self
            .selected
            .selected()
            .and_then(|index| self.rooms.get(index));
        let title = room.map_or(" Messages ", |room| room.name.as_str());
        let block = Block::bordered().title(title);
        let inner = block.inner(timeline);
        frame.render_widget(block, timeline);
        if inner.width > 0 && inner.height > 0 {
            let lines = match room {
                Some(room) if !room.messages.is_empty() => {
                    let mut lines = Vec::new();
                    for message in &room.messages {
                        let text = format!("{}  {}", message.sender, message.body);
                        lines.extend(
                            textwrap::wrap(&text, usize::from(inner.width))
                                .into_iter()
                                .map(|line| Line::from(line.into_owned())),
                        );
                    }
                    let height = usize::from(inner.height);
                    self.lines_from_end =
                        self.lines_from_end.min(lines.len().saturating_sub(height));
                    let end = lines.len().saturating_sub(self.lines_from_end);
                    lines.drain(end.saturating_sub(height)..end).collect()
                }
                Some(_) => vec![Line::from("No recent messages")],
                None if self.status.is_empty() => vec![Line::from("No joined rooms")],
                None => Vec::new(),
            };
            frame.render_widget(Paragraph::new(lines), inner);
        }
        let footer_text = if self.status.is_empty() {
            "↑/↓ Rooms   PgUp/PgDn Scroll   End Latest   q Quit"
        } else {
            &self.status
        };
        frame.render_widget(Paragraph::new(footer_text), footer);
    }
}
