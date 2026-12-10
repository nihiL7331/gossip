use std::{collections::HashMap, env, error::Error, fs::OpenOptions, future, path::PathBuf};

use crossterm::{
    event::{
        DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyCode, KeyEventKind,
        KeyModifiers,
    },
    execute,
};
use futures_util::StreamExt;
use ratatui::{
    DefaultTerminal, Frame,
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, List, ListState, Paragraph},
};
use serde::Deserialize;
use serde_json::json;
use tokio::time::Instant;

use crate::{
    composer::{Composer, ReplyTarget, Send},
    helper::{
        self, AccountState, Conversation, ConversationKind, Helper, Message, MessageReply,
        MessageState, Network, clean,
    },
    history::{History, LinePosition, Page},
    photos::{self, Photos},
    reels::Reels,
};

const BROWSE_CONTROLS: &str =
    "↑/↓ Chats   Enter Write   r Reply   PgUp/PgDn Scroll   v Reels   End Latest   q Quit";
const OUTGOING_BACKGROUND: Color = Color::Rgb(26, 91, 83);
const INCOMING_BACKGROUND: Color = Color::Rgb(49, 56, 69);

#[derive(Deserialize)]
struct SendReceipt {
    message_id: i64,
}

struct HistoryRequest {
    id: u64,
    room: i64,
    page: Page,
}

enum TimelineRow {
    Text(Line<'static>),
    Photo {
        id: i32,
        offset: u16,
        outgoing: bool,
    },
}

struct ReplyPicker {
    messages: Vec<i64>,
    selected: ListState,
}

#[derive(Default)]
struct Chat {
    rooms: Vec<Conversation>,
    selected: ListState,
    timeline: Option<i64>,
    history: History,
    users: HashMap<i64, String>,
    history_request: Option<HistoryRequest>,
    status: String,
    composers: HashMap<i64, Composer>,
    reply_picker: Option<ReplyPicker>,
    editing: bool,
}

pub fn start(mode: Option<&str>) -> Result<(), Box<dyn Error>> {
    let fake = mode == Some("--fake");
    let network = match mode {
        Some("messenger") => Some(Network::Messenger),
        Some("instagram") => Some(Network::Instagram),
        Some("--fake") | None => None,
        Some(_) => return Err(crate::USAGE.into()),
    };
    let demo = fake.then(tempfile::tempdir).transpose()?;
    let data = match &demo {
        Some(dir) => dir.path().to_owned(),
        None => {
            let root = env::var_os("XDG_DATA_HOME")
                .filter(|root| !root.is_empty())
                .map(PathBuf::from)
                .filter(|root| root.is_absolute())
                .or_else(|| {
                    env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
                })
                .ok_or("Set XDG_DATA_HOME or HOME to a data directory")?;
            std::fs::create_dir_all(root.join("gossip"))?;
            root.join("gossip/helper")
        }
    };
    let _session_lock = if fake {
        None
    } else {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(data.with_file_name("session.lock"))?;
        lock.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => std::io::Error::other("Gossip is already running"),
            std::fs::TryLockError::Error(error) => error,
        })?;
        Some(lock)
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut helper = runtime.block_on(Helper::start(&data, fake))?;

    let mut login = Vec::new();
    if let Some(network) = network {
        let prompt = format!("{} browser cookies (hidden): ", network.name());
        login.push((network, rpassword::prompt_password(prompt)?));
    } else if fake {
        login.extend([
            (Network::Messenger, "c_user=1; xs=2; datr=3".into()),
            (
                Network::Instagram,
                "sessionid=1; ds_user_id=2; csrftoken=3".into(),
            ),
        ]);
    }

    let result = ratatui::run(|terminal| {
        let reels = Reels::new(data.clone());
        let photos = Photos::new(data);
        execute!(std::io::stdout(), EnableBracketedPaste)?;
        let result = runtime.block_on(run(terminal, &mut helper, login, photos, reels));
        let restore = execute!(std::io::stdout(), DisableBracketedPaste);
        result.and(restore.map_err(Into::into))
    });
    runtime.block_on(helper.shutdown());
    result
}

async fn run(
    terminal: &mut DefaultTerminal,
    helper: &mut Helper,
    login: Vec<(Network, String)>,
    mut photos: Photos,
    mut reels: Reels,
) -> Result<(), Box<dyn Error>> {
    let mut keys = EventStream::new();
    let mut chat = Chat {
        status: "Connecting…".into(),
        ..Chat::default()
    };
    let mut login_requests = Vec::new();
    let mut accounts = [AccountState::Connecting; 2];
    let mut room_requests = [None; 2];
    for (network, cookies) in login {
        let id = helper
            .request(
                "login_cookies",
                json!({
                    "network": network.name(), "cookies": cookies,
                }),
            )
            .await?;
        login_requests.push(id);
    }
    terminal.draw(|frame| chat.draw(frame, &mut photos, &mut reels))?;

    loop {
        let photo_deadline = photos.deadline();
        let reel_deadline = reels.deadline();
        tokio::select! {
            () = photos.decoded() => {},
            () = reels.finished() => {},
            () = wait_for_deadline(photo_deadline) => photos.fail_download(),
            () = wait_for_deadline(reel_deadline) => reels.timeout(helper).await?,
            event = keys.next() => match event.transpose()? {
                Some(Event::Key(key)) if key.kind != KeyEventKind::Release => {
                    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                        return Ok(());
                    }
                    if reels.is_open() {
                        if key.code == KeyCode::Char('q') {
                            return Ok(());
                        }
                        if key.kind == KeyEventKind::Press || key.code != KeyCode::Enter {
                            reels.key(key.code, helper).await?;
                        }
                    } else if chat.reply_picker.is_some() {
                        if key.code == KeyCode::Char('q') {
                            return Ok(());
                        }
                        if key.kind == KeyEventKind::Press || key.code != KeyCode::Enter {
                            chat.reply_key(key.code);
                        }
                    } else if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
                        chat.history.scroll(key.code == KeyCode::PageUp, chat.history_request.is_some());
                    } else if key.code == KeyCode::End
                        && (!chat.editing || key.modifiers.contains(KeyModifiers::CONTROL))
                    {
                        chat.jump_to_latest();
                    } else if let Some(room) = chat.timeline.filter(|_| chat.editing) {
                        let composer = chat.composers.entry(room).or_default();
                        match key.code {
                            KeyCode::Esc => chat.editing = false,
                            KeyCode::Enter if key.kind == KeyEventKind::Press => {
                                if let Some(text) = composer.message() {
                                    let id = helper.request("send_text", json!({
                                        "chat_id": room, "text": text,
                                        "reply_to": composer.reply_to.as_ref().map(|reply| reply.message_id),
                                    })).await?;
                                    composer.sending = Some(Send::Request(id));
                                    composer.error = None;
                                }
                            }
                            _ => composer.edit(key),
                        }
                    } else {
                        match key.code {
                            KeyCode::Char('q') => return Ok(()),
                            KeyCode::Char('v') if key.kind == KeyEventKind::Press && chat.timeline.is_some() => {
                                reels.open(chat.history.messages.values().rev());
                            }
                            KeyCode::Char('r') if key.kind == KeyEventKind::Press && chat.timeline.is_some() => {
                                chat.open_reply_picker();
                            }
                            KeyCode::Up | KeyCode::Char('k') => chat.select_room(-1),
                            KeyCode::Down | KeyCode::Char('j') => chat.select_room(1),
                            KeyCode::Enter | KeyCode::Right | KeyCode::Char('i')
                                if key.kind == KeyEventKind::Press && chat.timeline.is_some() => {
                                chat.editing = true;
                            }
                            _ => continue,
                        }
                    }
                }
                Some(Event::Paste(text)) if chat.editing => {
                    if let Some(room) = chat.timeline {
                        chat.composers.entry(room).or_default().paste(&text);
                    }
                }
                Some(Event::Resize(..)) => {}
                Some(_) => continue,
                None => return Ok(()),
            },
            frame = helper.receive() => match frame? {
                helper::Frame::Event(helper::Event::File { file }) => {
                    if !reels.handle_file(&file, helper).await? && !photos.handle_file(file) {
                        continue;
                    }
                }
                helper::Frame::Event(helper::Event::Account { network, state, error }) => {
                    let index = match network {
                        Network::Messenger => 0,
                        Network::Instagram => 1,
                        Network::Other => continue,
                    };
                    let was_ready = matches!(accounts[index], AccountState::Ready);
                    accounts[index] = state;
                    match state {
                        AccountState::Ready if !was_ready => {
                            room_requests[index] = Some(helper.request("load_chats", json!({
                                "network": network.name(), "limit": 50,
                            })).await?);
                            chat.status.clear();
                        }
                        AccountState::Error => {
                            chat.status = clean(error.as_deref().unwrap_or("Connection failed"), 255, false);
                        }
                        AccountState::LoggedOut if login_requests.is_empty() &&
                            accounts.iter().all(|state| matches!(state, AccountState::LoggedOut)) => {
                            chat.status = "Sign in with gossip chat messenger or gossip chat instagram".into();
                        }
                        _ => {}
                    }
                }
                helper::Frame::Event(event) => {
                    if !chat.update(event) {
                        continue;
                    }
                }
                helper::Frame::Reply(reply) => {
                    let login = login_requests.contains(&reply.id);
                    login_requests.retain(|id| *id != reply.id);
                    let rooms = room_requests.contains(&Some(reply.id));
                    if rooms {
                        for request in &mut room_requests {
                            if *request == Some(reply.id) {
                                *request = None;
                            }
                        }
                    }
                    if chat.history_request.as_ref().is_some_and(|request| request.id == reply.id) {
                        let request = chat.history_request.take().expect("matched history request");
                        chat.finish_history(request, reply);
                    } else if login || rooms {
                        if let Some(error) = reply.error {
                            chat.status = clean(&error.message, 255, false);
                        }
                    } else if !photos.handle_reply(&reply)
                        && !reels.handle_reply(&reply, helper).await?
                        && !chat.send_reply(reply)
                    {
                        continue;
                    }
                }
            },
        }

        let selected = chat.selected_room();
        if selected != chat.timeline {
            if reels.is_open() {
                reels.close(helper).await?;
            }
            chat.set_timeline(selected);
        }
        if let Some(room) = selected
            && chat.history_request.is_none()
            && let Some(page) = chat.history.queued.take()
        {
            let id = helper.request("history", page.params(room)).await?;
            chat.history.start_request();
            chat.history_request = Some(HistoryRequest { id, room, page });
        }
        terminal.draw(|frame| chat.draw(frame, &mut photos, &mut reels))?;
        photos.request_visible(helper).await?;
    }
}

async fn wait_for_deadline(deadline: Option<Instant>) {
    if let Some(deadline) = deadline {
        tokio::time::sleep_until(deadline).await;
    } else {
        future::pending::<()>().await;
    }
}

impl Chat {
    fn selected_room(&self) -> Option<i64> {
        self.selected
            .selected()
            .and_then(|index| self.rooms.get(index))
            .map(|room| room.id)
    }

    fn select_room(&mut self, step: isize) {
        if let Some(selected) = self.selected.selected() {
            let next = selected
                .saturating_add_signed(step)
                .min(self.rooms.len().saturating_sub(1));
            self.selected.select(Some(next));
        }
    }

    fn set_timeline(&mut self, room: Option<i64>) {
        self.timeline = room;
        self.editing = false;
        self.reply_picker = None;
        self.history = History::default();
    }

    fn open_reply_picker(&mut self) {
        let Some(room) = self.timeline else { return };
        if self
            .composers
            .get(&room)
            .is_some_and(|composer| composer.sending.is_some())
        {
            return;
        }
        let messages: Vec<_> = self
            .history
            .messages
            .values()
            .rev()
            .filter(|message| message.id > 0 && message.service.is_none())
            .map(|message| message.id)
            .collect();
        let mut selected = ListState::default();
        selected.select((!messages.is_empty()).then_some(0));
        self.reply_picker = Some(ReplyPicker { messages, selected });
    }

    fn reply_key(&mut self, key: KeyCode) {
        if matches!(key, KeyCode::Esc | KeyCode::Char('r')) {
            self.reply_picker = None;
            return;
        }
        let Some(picker) = &mut self.reply_picker else {
            return;
        };
        let Some(index) = picker.selected.selected() else {
            return;
        };
        match key {
            KeyCode::Up | KeyCode::Char('k') => {
                picker.selected.select(Some(index.saturating_sub(1)))
            }
            KeyCode::Down | KeyCode::Char('j') => picker
                .selected
                .select(Some((index + 1).min(picker.messages.len() - 1))),
            KeyCode::Enter => {
                let id = picker.messages[index];
                let Some(room) = self.current_room() else {
                    return;
                };
                let Some(target) = self.history.messages.get(&id) else {
                    return;
                };
                let reply = ReplyTarget {
                    message_id: id,
                    preview: self.reply_preview(target, room.kind),
                };
                let composer = self.composers.entry(room.id).or_default();
                if composer.sending.is_none() {
                    composer.reply_to = Some(reply);
                    composer.error = None;
                    self.reply_picker = None;
                    self.editing = true;
                }
            }
            _ => {}
        }
    }

    fn current_room(&self) -> Option<&Conversation> {
        self.timeline
            .and_then(|id| self.rooms.iter().find(|room| room.id == id))
    }

    fn pending_page(&self) -> Option<Page> {
        self.history_request
            .as_ref()
            .filter(|request| self.timeline == Some(request.room))
            .map(|request| request.page)
    }

    fn jump_to_latest(&mut self) {
        let paging = matches!(self.pending_page(), Some(Page::Before(_) | Page::After(_)));
        self.history.jump_to_latest(paging);
    }

    fn update(&mut self, event: helper::Event) -> bool {
        match event {
            helper::Event::Chat { mut chat } if chat.network != Network::Other => {
                let selected = self.selected_room();
                chat.title = clean(&chat.title, 255, false);
                if let Some(room) = self.rooms.iter_mut().find(|room| room.id == chat.id) {
                    *room = chat;
                } else {
                    self.rooms.push(chat);
                }
                self.reselect(selected);
            }
            helper::Event::ChatRemoved { chat_id } => {
                let selected = self.selected_room();
                self.rooms.retain(|room| room.id != chat_id);
                self.composers.remove(&chat_id);
                self.reselect(selected);
            }
            helper::Event::User { user } => {
                self.users.insert(user.id, clean(&user.name, 255, false));
                return self.history.messages.values().any(|message| {
                    message.sender_id == Some(user.id)
                        || message
                            .reply_to
                            .as_ref()
                            .is_some_and(|reply| reply.sender_id == Some(user.id))
                });
            }
            helper::Event::Message { message }
                if message.state == MessageState::Sent
                    && Some(message.chat_id) == self.timeline =>
            {
                return self.history.insert_live(message);
            }
            helper::Event::MessageSent {
                chat_id,
                old_id,
                message,
            } => {
                if self
                    .composers
                    .get(&chat_id)
                    .and_then(|composer| composer.sending)
                    == Some(Send::Message(old_id))
                {
                    self.composers.remove(&chat_id);
                }
                if Some(chat_id) != self.timeline {
                    return false;
                }
                return self.history.insert_live(message);
            }
            helper::Event::MessageFailed {
                chat_id,
                old_id,
                error,
            } => {
                if let Some(composer) = self.composers.get_mut(&chat_id)
                    && composer.sending == Some(Send::Message(old_id))
                {
                    composer.fail(clean(&error, 255, false));
                    return Some(chat_id) == self.timeline;
                }
                return false;
            }
            helper::Event::MessageDeleted {
                chat_id,
                message_ids,
            } if Some(chat_id) == self.timeline => {
                let loading = self.pending_page().is_some();
                self.history.delete(message_ids, loading);
            }
            helper::Event::Error { message } => {
                self.status = clean(&message, 255, false);
            }
            _ => return false,
        }
        true
    }

    fn reselect(&mut self, selected: Option<i64>) {
        self.selected.select(
            selected
                .and_then(|id| self.rooms.iter().position(|room| room.id == id))
                .or_else(|| (!self.rooms.is_empty()).then_some(0)),
        );
    }

    fn finish_history(&mut self, request: HistoryRequest, reply: helper::Reply) {
        if self.timeline != Some(request.room) || self.history.queued.is_some() {
            return;
        }
        if let Some(error) = reply.error {
            self.history.error = Some(clean(&error.message, 255, false));
        } else if let Some(page) = reply
            .result
            .and_then(|result| serde_json::from_value(result).ok())
        {
            self.history.accept_page(request.room, request.page, page);
        } else {
            self.history.error = Some("The helper returned an invalid history page".into());
        }
    }

    fn send_reply(&mut self, reply: helper::Reply) -> bool {
        let Some(composer) = self
            .composers
            .values_mut()
            .find(|composer| composer.sending == Some(Send::Request(reply.id)))
        else {
            return false;
        };
        if let Some(error) = reply.error {
            composer.fail(clean(&error.message, 255, false));
        } else if let Some(receipt) = reply
            .result
            .and_then(|result| serde_json::from_value::<SendReceipt>(result).ok())
        {
            composer.sending = Some(Send::Message(receipt.message_id));
        } else {
            composer.fail("The helper did not confirm the send request".into());
        }
        true
    }

    fn message_lines(
        &self,
        message: &Message,
        width: usize,
        conversation_kind: ConversationKind,
        inline_photo: bool,
    ) -> Vec<Line<'static>> {
        if let Some(service) = &message.service {
            return wrap_lines(&clean(service, 4000, true), width);
        }
        let text = clean(&message.text, 4000, true);
        let attachment = message
            .unsupported
            .as_ref()
            .map(|label| clean(label, 80, false))
            .or_else(|| {
                message
                    .media
                    .as_ref()
                    .filter(|media| !inline_photo || media.kind != "photo")
                    .map(|media| format!("[{}]", clean(&media.kind, 80, false)))
            });
        let body = match attachment {
            Some(label) if text.is_empty() => label,
            Some(label) => format!("{label} {text}"),
            None => text,
        };
        let mut lines = Vec::new();
        if !message.outgoing && conversation_kind != ConversationKind::Direct {
            lines.push(Line::from(Span::styled(
                self.sender_name(message).to_owned(),
                Modifier::BOLD,
            )));
        }

        if let Some(reply) = &message.reply_to {
            let quote = format!("↪ {}", self.reply_quote(reply, conversation_kind));
            if let Some(line) = textwrap::wrap(&quote, width).into_iter().next() {
                let alignment = if message.outgoing {
                    Alignment::Right
                } else {
                    Alignment::Left
                };
                lines.push(Line::styled(line.into_owned(), Modifier::DIM).alignment(alignment));
            }
        }

        if !inline_photo || !body.is_empty() {
            lines.extend(message_bubble(&body, width, message.outgoing));
        }
        lines
    }

    fn sender_name(&self, message: &Message) -> &str {
        if message.outgoing {
            "You"
        } else {
            message
                .sender_id
                .and_then(|id| self.users.get(&id))
                .map_or("Unknown", String::as_str)
        }
    }

    fn reply_preview(&self, message: &Message, kind: ConversationKind) -> String {
        let snippet = message_snippet(message);
        if kind == ConversationKind::Direct && !message.outgoing {
            snippet
        } else {
            format!("{} · {snippet}", self.sender_name(message))
        }
    }

    fn reply_quote(&self, reply: &MessageReply, kind: ConversationKind) -> String {
        let original = reply
            .message_id
            .and_then(|id| self.history.messages.get(&id));
        let mut snippet = clean(reply.text.trim(), 84, false);
        if snippet.is_empty() {
            snippet =
                original.map_or_else(|| "Original message unavailable".into(), message_snippet);
        }
        if kind == ConversationKind::Direct {
            return snippet;
        }
        let sender = original
            .map(|message| self.sender_name(message))
            .or_else(|| {
                reply
                    .sender_id
                    .and_then(|id| self.users.get(&id).map(String::as_str))
            });
        match sender {
            Some(name) => format!("{name} · {snippet}"),
            None => snippet,
        }
    }

    fn draw(&mut self, frame: &mut Frame<'_>, photos: &mut Photos, reels: &mut Reels) {
        photos.begin_frame();
        let [content, footer] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(frame.area());
        let conversation = if self.editing {
            content
        } else {
            let [rooms, conversation] =
                Layout::horizontal([Constraint::Percentage(30), Constraint::Percentage(70)])
                    .areas(content);
            let list = List::new(self.rooms.iter().map(|room| {
                let network = match room.network {
                    Network::Messenger => "FB",
                    Network::Instagram => "IG",
                    Network::Other => "",
                };
                format!("[{network}] {}", room.title)
            }))
            .block(Block::bordered().title(Line::styled(" Chats ", Modifier::BOLD)))
            .highlight_symbol("› ")
            .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
            frame.render_stateful_widget(list, rooms, &mut self.selected);
            conversation
        };
        if reels.is_open() {
            reels.draw(frame, conversation, footer);
            return;
        }

        if self.reply_picker.is_some() {
            self.draw_reply_picker(frame, conversation, footer);
            return;
        }

        let room = self
            .timeline
            .and_then(|id| self.rooms.iter().find(|room| room.id == id));
        let composer = room.and_then(|room| self.composers.get(&room.id));
        let has_reply = composer.is_some_and(|composer| composer.reply_to.is_some());
        let composer_height = if has_reply && conversation.height >= 7 {
            4
        } else if room.is_some() && conversation.height >= 6 {
            3
        } else {
            0
        };
        let [timeline, input] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(composer_height)])
                .areas(conversation);
        let title = room.map_or_else(
            || Line::from(" Messages "),
            |room| Line::styled(room.title.as_str(), Modifier::BOLD),
        );
        let block = Block::bordered().title(title);
        let inner = block.inner(timeline);
        frame.render_widget(block, timeline);
        let loading = self.history.queued.or(self.pending_page());
        if inner.width > 0 && inner.height > 0 {
            let rows = match room {
                Some(room) if !self.history.messages.is_empty() => {
                    let mut lines = Vec::new();
                    let mut previous_side = None;
                    for message in self.history.messages.values() {
                        let side = message.service.is_none().then_some(message.outgoing);
                        if let Some(outgoing) = side
                            && previous_side == side
                            && (outgoing || room.kind == ConversationKind::Direct)
                        {
                            lines.push((
                                LinePosition {
                                    message: message.id,
                                    row: 0,
                                },
                                TimelineRow::Text(Line::default()),
                            ));
                        }
                        let photo = photos.file_id(message);
                        let text = self.message_lines(
                            message,
                            usize::from(inner.width),
                            room.kind,
                            photo.is_some(),
                        );
                        let text_rows = text.len();
                        lines.extend(text.into_iter().enumerate().map(|(index, line)| {
                            (
                                LinePosition {
                                    message: message.id,
                                    row: index + 1,
                                },
                                TimelineRow::Text(line),
                            )
                        }));
                        if let Some(id) = photo {
                            lines.extend((0..photos::ROWS).map(|offset| {
                                (
                                    LinePosition {
                                        message: message.id,
                                        row: text_rows + usize::from(offset) + 1,
                                    },
                                    TimelineRow::Photo {
                                        id,
                                        offset,
                                        outgoing: message.outgoing,
                                    },
                                )
                            }));
                        }
                        previous_side = side;
                    }
                    self.history.visible(lines, usize::from(inner.height))
                }
                Some(_) => {
                    self.history
                        .visible::<TimelineRow>(Vec::new(), usize::from(inner.height));
                    vec![TimelineRow::Text(Line::from(if loading.is_some() {
                        "Loading messages…"
                    } else {
                        "No recent messages"
                    }))]
                }
                None if self.rooms.is_empty() && self.status.is_empty() => {
                    vec![TimelineRow::Text(Line::from("No conversations yet"))]
                }
                None => Vec::new(),
            };
            let mut previews = Vec::new();
            let lines: Vec<_> = rows
                .into_iter()
                .enumerate()
                .map(|(row, item)| match item {
                    TimelineRow::Text(line) => line,
                    TimelineRow::Photo {
                        id,
                        offset,
                        outgoing,
                    } => {
                        if row == 0 || offset == 0 {
                            previews.push((id, row as u16, offset, outgoing));
                        }
                        Line::default()
                    }
                })
                .collect();
            frame.render_widget(Paragraph::new(lines), inner);
            for (id, row, offset, outgoing) in previews {
                photos.draw(frame, inner, id, row, offset, outgoing);
            }
        }
        if composer_height > 0 {
            composer
                .unwrap_or(&Composer::default())
                .draw(frame, input, self.editing);
        }
        let send_error = composer.and_then(|composer| composer.error.as_deref());
        let footer_text = if let Some(error) = send_error {
            error
        } else if !self.status.is_empty() {
            &self.status
        } else if let Some(error) = self.history.error.as_deref() {
            error
        } else if let Some(page) = loading.filter(|page| *page != Page::Latest) {
            page.loading_text()
        } else if self.history.at_start && !self.editing {
            "Start of available history   PgDn Newer   End Latest"
        } else if self.editing && has_reply {
            "Enter Send   Ctrl+R Clear reply   PgUp/PgDn Scroll   Esc Chats"
        } else if self.editing {
            "Enter Send   PgUp/PgDn Scroll   Ctrl+End Latest   Esc Chats"
        } else {
            BROWSE_CONTROLS
        };
        frame.render_widget(Paragraph::new(footer_text), footer);
    }

    fn draw_reply_picker(&mut self, frame: &mut Frame<'_>, area: Rect, footer: Rect) {
        let Some(room) = self.current_room() else {
            return;
        };
        let Some(picker) = &self.reply_picker else {
            return;
        };
        let items: Vec<_> = picker
            .messages
            .iter()
            .map(|id| {
                self.history.messages.get(id).map_or_else(
                    || "Message no longer available".to_owned(),
                    |message| self.reply_preview(message, room.kind),
                )
            })
            .collect();
        let block = Block::bordered().title(" Reply to a message ");
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if items.is_empty() {
            frame.render_widget(Paragraph::new("No messages available to reply to"), inner);
        } else if let Some(picker) = &mut self.reply_picker {
            let list = List::new(items)
                .highlight_symbol("› ")
                .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
            frame.render_stateful_widget(list, inner, &mut picker.selected);
        }
        frame.render_widget(
            Paragraph::new("↑/↓ Select   Enter Reply   Esc Chats"),
            footer,
        );
    }
}

fn message_snippet(message: &Message) -> String {
    let text = clean(message.text.trim(), 84, false);
    if !text.is_empty() {
        return text;
    }
    if let Some(unsupported) = &message.unsupported {
        return clean(unsupported, 84, false);
    }
    if let Some(media) = &message.media {
        return format!("[{}]", clean(&media.kind, 40, false));
    }
    "Message".into()
}

fn wrap_lines(text: &str, width: usize) -> Vec<Line<'static>> {
    textwrap::wrap(text, width)
        .into_iter()
        .map(|line| Line::from(line.into_owned()))
        .collect()
}

fn message_bubble(text: &str, width: usize, outgoing: bool) -> Vec<Line<'static>> {
    let padding = usize::from(width >= 5);
    let text_width = (width * 3 / 4).saturating_sub(2 * padding).max(1);
    let rows: Vec<_> = textwrap::wrap(text, text_width)
        .into_iter()
        .map(|row| Span::raw(row.into_owned()))
        .collect();
    let widest = rows.iter().map(Span::width).max().unwrap_or_default();
    let (alignment, background) = if outgoing {
        (Alignment::Right, OUTGOING_BACKGROUND)
    } else {
        (Alignment::Left, INCOMING_BACKGROUND)
    };
    let style = Style::new().fg(Color::White).bg(background);
    rows.into_iter()
        .map(|row| {
            let left = " ".repeat(padding);
            let right = " ".repeat(widest - row.width() + padding);
            Line::from(vec![
                Span::styled(left, style),
                row.style(style),
                Span::styled(right, style),
            ])
            .alignment(alignment)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use ratatui::{buffer::Buffer, layout::Rect, widgets::Widget};

    use super::*;

    #[test]
    fn outgoing_bubble_has_a_right_aligned_background_across_wrapped_lines() {
        let area = Rect::new(0, 0, 16, 3);
        let mut buffer = Buffer::empty(area);
        let mut lines = wrap_lines("Incoming", usize::from(area.width));
        lines.extend(message_bubble(
            "one two three four",
            usize::from(area.width),
            true,
        ));
        Paragraph::new(lines).render(area, &mut buffer);

        assert_eq!(buffer[(0, 0)].symbol(), "I");
        assert_eq!(buffer[(0, 0)].bg, Color::Reset);
        for column in 0..area.width {
            assert_eq!(buffer[(column, 1)].bg, buffer[(column, 2)].bg);
        }
        assert_eq!(buffer[(0, 1)].bg, Color::Reset);
        assert_eq!(buffer[(area.width - 1, 1)].bg, OUTGOING_BACKGROUND);
    }

    #[test]
    fn incoming_bubble_wraps_on_the_left_and_labels_only_non_direct_chats() {
        let chat = Chat {
            users: HashMap::from([(1, "Alice".to_owned())]),
            ..Chat::default()
        };
        let message = Message {
            id: 1,
            chat_id: 1,
            sender_id: Some(1),
            outgoing: false,
            text: "one two three four".into(),
            entities: Vec::new(),
            link_preview: None,
            media: None,
            reply_to: None,
            service: None,
            unsupported: None,
            state: MessageState::Sent,
        };
        let area = Rect::new(0, 0, 16, 3);
        let mut buffer = Buffer::empty(area);
        let width = usize::from(area.width);
        Paragraph::new(chat.message_lines(&message, width, ConversationKind::Other, false))
            .render(area, &mut buffer);

        assert_eq!(buffer[(0, 0)].symbol(), "A");
        assert_eq!(buffer[(0, 0)].bg, Color::Reset);
        assert_eq!(buffer[(1, 1)].symbol(), "o");
        for column in 0..area.width {
            assert_eq!(buffer[(column, 1)].bg, buffer[(column, 2)].bg);
        }
        assert_eq!(buffer[(0, 1)].bg, INCOMING_BACKGROUND);
        assert_eq!(buffer[(area.width - 1, 1)].bg, Color::Reset);

        buffer.reset();
        Paragraph::new(chat.message_lines(&message, width, ConversationKind::Direct, false))
            .render(area, &mut buffer);
        assert_eq!(buffer[(0, 0)].bg, INCOMING_BACKGROUND);
        assert_eq!(buffer[(1, 0)].symbol(), "o");
        assert_eq!(buffer[(0, 2)].bg, Color::Reset);
    }

    #[test]
    fn failed_send_keeps_the_draft_until_a_confirmed_retry() {
        let mut chat = Chat {
            timeline: Some(1),
            ..Chat::default()
        };
        let composer = chat.composers.entry(1).or_default();
        composer.paste("Keep this draft");
        composer.sending = Some(Send::Request(10));
        assert!(chat.send_reply(helper::Reply {
            id: 10,
            result: None,
            error: Some(helper::ReplyError {
                message: "Session expired".into()
            }),
        }));
        let composer = chat.composers.get_mut(&1).unwrap();
        assert_eq!(composer.message(), Some("Keep this draft"));
        composer.sending = Some(Send::Request(11));
        assert!(chat.send_reply(helper::Reply {
            id: 11,
            result: Some(json!({"message_id": -1})),
            error: None,
        }));
        assert!(chat.update(helper::Event::MessageFailed {
            chat_id: 1,
            old_id: -1,
            error: "Connection lost".into(),
        }));
        let composer = chat.composers.get_mut(&1).unwrap();
        assert_eq!(composer.message(), Some("Keep this draft"));
        composer.sending = Some(Send::Message(-2));
        assert!(chat.update(helper::Event::MessageSent {
            chat_id: 1,
            old_id: -2,
            message: Message {
                id: 42,
                chat_id: 1,
                sender_id: None,
                outgoing: true,
                text: "Keep this draft".into(),
                entities: Vec::new(),
                link_preview: None,
                media: None,
                reply_to: None,
                service: None,
                unsupported: None,
                state: MessageState::Sent,
            },
        }));
        assert!(!chat.composers.contains_key(&1));
        assert_eq!(chat.history.messages[&42].text, "Keep this draft");
    }

    #[test]
    fn reply_selection_stays_on_the_chosen_message_when_a_new_one_arrives() {
        let room = Conversation {
            id: 1,
            network: Network::Instagram,
            title: "Alice".into(),
            kind: ConversationKind::Direct,
        };
        let mut chat = Chat {
            rooms: vec![room],
            timeline: Some(1),
            ..Chat::default()
        };
        for id in [11, 12] {
            let message = serde_json::from_value(json!({
                "id": id, "chat_id": 1, "outgoing": false, "text": format!("Message {id}")
            }))
            .unwrap();
            chat.history.insert_live(message);
        }
        chat.open_reply_picker();
        chat.history.insert_live(
            serde_json::from_value(json!({
                "id": 13, "chat_id": 1, "outgoing": false, "text": "New message"
            }))
            .unwrap(),
        );
        chat.reply_key(KeyCode::Enter);

        assert!(chat.editing);
        let target = chat.composers[&1].reply_to.as_ref().unwrap();
        assert_eq!(target.message_id, 12);
        assert_eq!(target.preview, "Message 12");
    }

    #[test]
    fn a_reply_renders_the_quote_above_the_message() {
        let chat = Chat::default();
        let reply = serde_json::from_value(json!({
            "id": 20, "chat_id": 1, "outgoing": true, "text": "Yes",
            "reply_to": {"message_id": 12, "sender_id": 4, "text": "Can you make it?"}
        }))
        .unwrap();
        let lines = chat.message_lines(&reply, 36, ConversationKind::Direct, false);

        assert_eq!(lines[0].spans[0].content, "↪ Can you make it?");
        assert_eq!(lines[0].alignment, Some(Alignment::Right));
        assert_eq!(lines[1].spans[1].content, "Yes");
    }
}
