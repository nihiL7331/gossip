use std::{
    cmp::Reverse,
    collections::{BTreeSet, HashMap, HashSet},
    env,
    error::Error,
    fs::OpenOptions,
    future, io,
    ops::{
        Bound::{Excluded, Unbounded},
        Range,
    },
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use crossterm::{
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
        MouseEventKind,
    },
    execute,
    terminal::{Clear, ClearType, EnterAlternateScreen, enable_raw_mode},
};
use futures_util::StreamExt;
use ratatui::{
    DefaultTerminal, Frame,
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Layout, Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, HighlightSpacing, List, ListItem, ListState, Paragraph},
};
use serde::Deserialize;
use serde_json::json;
use tokio::time::Instant;
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    appearance::{
        Appearance, Chrome, DEFAULT_REACTIONS, bubble_foreground, rgb_color, valid_reaction,
    },
    clipboard::{Clipboard, Paste},
    composer::{Composer, ReplyTarget, Send},
    helper::{
        self, AccountState, BackupState, Conversation, ConversationKind, Helper, Media, Message,
        MessageReply, MessageState, Network, clean,
    },
    history::{History, LinePosition, Page},
    links,
    photos::{self, ImageFiles, Photos},
    search::{
        ChannelMatch, ChannelSearch, JumpMessageReply, MessageSearch, MessageSearchHit,
        MessageSearchReply, MessageSearchScope, OpenDmReply, RemoteChannel, SearchCache,
        SearchReply, contains_ignore_case, find_match_ranges,
    },
    settings::{REACTION_KEYS, Settings},
    shared_media::{MediaPreview, SharedMedia},
    stories::Stories,
    voice::{PROGRESS_STEPS, VoiceProgress},
};

const BROWSE_CONTROLS: &str = "↑/↓ Chats   / Messages   Ctrl+K Search   Ctrl+F/B Page   G/gg Ends   n/N Unread   Alt+B Sidebar   s Stories   Enter Write   t Settings   q Quit";
const MAX_JUMP_PAGES: u8 = 10;
const HISTORY_CACHE_ROOMS: usize = 16;

#[derive(Deserialize)]
#[serde(untagged)]
enum SendReceipt {
    Text { message_id: i64 },
    File { message_ids: [i64; 1] },
}

impl SendReceipt {
    fn message_id(self) -> i64 {
        match self {
            Self::Text { message_id }
            | Self::File {
                message_ids: [message_id],
            } => message_id,
        }
    }
}

struct HistoryRequest {
    id: u64,
    room: i64,
    page: Page,
}

#[derive(Default)]
struct HistoryCache {
    rooms: Vec<(i64, History)>,
}

impl HistoryCache {
    fn take(&mut self, room: i64) -> Option<History> {
        let index = self.rooms.iter().position(|(id, _)| *id == room)?;
        Some(self.rooms.remove(index).1)
    }

    fn put(&mut self, room: i64, history: History) {
        self.rooms.retain(|(id, _)| *id != room);
        self.rooms.push((room, history));
        if self.rooms.len() > HISTORY_CACHE_ROOMS {
            self.rooms.remove(0);
        }
    }

    fn get_mut(&mut self, room: i64) -> Option<&mut History> {
        self.rooms
            .iter_mut()
            .find_map(|(id, history)| (*id == room).then_some(history))
    }

    fn remove(&mut self, room: i64) {
        self.rooms.retain(|(id, _)| *id != room);
    }

    fn retain(&mut self, mut keep: impl FnMut(i64) -> bool) {
        self.rooms.retain(|(id, _)| keep(*id));
    }
}

#[derive(Default)]
struct HistoryRestore {
    state: Option<BackupState>,
    attempts_left: Option<u32>,
    pin: Option<String>,
    request: Option<u64>,
    feedback: Option<String>,
    refresh_room: Option<i64>,
}

impl HistoryRestore {
    fn can_enter_pin(&self) -> bool {
        matches!(self.state, Some(BackupState::Locked | BackupState::Unknown))
            && self.attempts_left != Some(0)
    }

    async fn key(&mut self, key: KeyEvent, helper: &mut Helper) -> io::Result<()> {
        if key.code == KeyCode::Esc {
            self.pin = None;
            self.feedback = None;
            return Ok(());
        }
        if self.request.is_some() || !self.can_enter_pin() {
            return Ok(());
        }
        let Some(pin) = &mut self.pin else {
            return Ok(());
        };
        match key.code {
            KeyCode::Char(digit)
                if digit.is_ascii_digit() && key.modifiers.is_empty() && pin.len() < 6 =>
            {
                pin.push(digit);
            }
            KeyCode::Backspace => {
                pin.pop();
            }
            KeyCode::Enter if key.kind == KeyEventKind::Press => {
                if pin.len() == 6 {
                    let digits = std::mem::take(pin);
                    self.feedback = None;
                    self.request = Some(
                        helper
                            .request(
                                "restore_history",
                                json!({"network": "messenger", "pin": digits}),
                            )
                            .await?,
                    );
                } else {
                    self.feedback = Some("Enter all six digits of your Messenger PIN".into());
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn finish(&mut self, error: Option<helper::ReplyError>) {
        self.request = None;
        self.feedback = Some(match error {
            Some(error) => {
                match error.code.as_str() {
                    "pin_locked" => self.attempts_left = Some(0),
                    "not_found" => {
                        self.state = Some(BackupState::None);
                        self.pin = None;
                    }
                    _ => {}
                }
                clean(&error.message, 255, false)
            }
            None => {
                self.pin = None;
                "Messenger history restored   PgUp Older messages".into()
            }
        });
    }
}

enum TimelineRow {
    Text(Line<'static>),
    ReplyQuote(Line<'static>, i64),
    Bubble(BubbleRow),
    Receipt(Line<'static>),
    Image {
        id: i32,
        offset: u16,
        outgoing: bool,
        title: &'static str,
    },
    SharedPreview {
        offset: u16,
    },
}

struct BubbleRow {
    line: Line<'static>,
    links: Vec<(Range<u16>, usize)>,
}

impl TimelineRow {
    fn hitbox(&self, area: Rect, row: u16, outgoing: bool) -> Rect {
        let (width, align) = match self {
            Self::Text(line) | Self::ReplyQuote(line, _) | Self::Bubble(BubbleRow { line, .. }) => {
                (
                    line.width().min(usize::from(area.width)) as u16,
                    line.alignment.unwrap_or_default(),
                )
            }
            Self::Receipt(_) => return Rect::default(),
            Self::Image { .. } | Self::SharedPreview { .. } => (
                area.width.min(photos::CARD_COLUMNS),
                if outgoing {
                    Alignment::Right
                } else {
                    Alignment::Left
                },
            ),
        };
        let padding = area.width - width;
        let offset = match align {
            Alignment::Left => 0,
            Alignment::Center => padding / 2,
            Alignment::Right => padding,
        };
        Rect::new(area.x + offset, area.y + row, width, 1)
    }

    fn highlights(&self) -> bool {
        matches!(
            self,
            Self::Bubble(_) | Self::Image { .. } | Self::SharedPreview { .. }
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MessageAction {
    Play,
    Listen,
    PlayWindow,
    OpenPost,
    OpenStory,
    OpenImage,
    OpenInstagram,
    OpenLink(usize),
    JumpToReply,
    Reply,
    React,
    Delete,
    PickReaction(usize),
    CustomReaction,
    ConfirmDelete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct JumpTarget {
    target: i64,
    older: bool,
    remaining_pages: u8,
}

struct MessageFocus {
    id: i64,
    action: Option<MessageAction>,
    moving_older: Option<bool>,
    jumping_to: Option<JumpTarget>,
    feedback: Option<String>,
    selected: BTreeSet<i64>,
    selection_anchor: Option<i64>,
}

impl MessageFocus {
    fn is_selecting(&self) -> bool {
        !self.selected.is_empty()
    }

    fn targets(&self) -> Vec<i64> {
        if self.is_selecting() {
            self.selected.iter().copied().collect()
        } else {
            vec![self.id]
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    Room(i64),
    SearchRoom(usize),
    SearchMessage(usize),
    Message(i64),
    ReplyTarget(i64, i64),
    Link(i64, usize),
    Compose,
    Action(usize),
}

#[derive(Default)]
struct Pointer {
    position: Option<Position>,
    sidebar: Rect,
    message_search: Rect,
    timeline: Rect,
    targets: Vec<(Rect, Hit)>,
}

impl Pointer {
    fn begin_frame(&mut self) {
        self.sidebar = Rect::default();
        self.message_search = Rect::default();
        self.timeline = Rect::default();
        self.targets.clear();
    }

    fn hit(&self) -> Option<Hit> {
        let position = self.position?;
        self.targets
            .iter()
            .rev()
            .find(|(area, _)| area.contains(position))
            .map(|(_, hit)| *hit)
    }
}

enum MouseUpdate {
    Ignore,
    Redraw,
    OpenRoom,
}

#[derive(Default)]
struct Chat {
    appearance: Appearance,
    settings: Option<Settings>,
    stories: Stories,
    demo: bool,
    pointer: Pointer,
    reaction_input: String,
    rooms: Vec<Conversation>,
    selected: ListState,
    timeline: Option<i64>,
    history: History,
    history_cache: HistoryCache,
    history_restore: HistoryRestore,
    users: HashMap<i64, String>,
    usernames: HashMap<i64, String>,
    history_requests: Vec<HistoryRequest>,
    status: String,
    composers: HashMap<i64, Composer>,
    message_focus: Option<MessageFocus>,
    message_requests: Vec<(u64, i64)>,
    kitty_graphics: bool,
    ready_networks: [bool; 2],
    channel_search: Option<ChannelSearch>,
    message_search: Option<MessageSearch>,
    search_cache: SearchCache,
    last_message_hits: Vec<MessageSearchHit>,
    last_message_hit_index: usize,
    last_message_query: String,
    editing: bool,
    sidebar_hidden: bool,
}

pub fn start(auth: Option<crate::auth::AuthMode>, fake: bool) -> Result<(), Box<dyn Error>> {
    let demo = fake.then(tempfile::tempdir).transpose()?;
    let appearance = Appearance::load()?;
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
    if let Some(mode) = auth {
        match runtime.block_on(crate::auth::authenticate(mode)) {
            Ok(entries) => login.extend(entries),
            Err(error) => {
                runtime.block_on(helper.shutdown());
                return Err(error);
            }
        }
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
        let shared_media = SharedMedia::new(data.clone());
        let photos = Photos::new(data);
        execute!(std::io::stdout(), EnableBracketedPaste, EnableMouseCapture)?;
        let result = runtime.block_on(run(
            terminal,
            &mut helper,
            login,
            photos,
            shared_media,
            appearance,
            fake,
        ));
        let restore = execute!(
            std::io::stdout(),
            DisableMouseCapture,
            DisableBracketedPaste
        );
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
    mut shared_media: SharedMedia,
    appearance: Appearance,
    demo: bool,
) -> Result<(), Box<dyn Error>> {
    let mut keys = EventStream::new();
    let mut clipboard = Clipboard::default();
    let mut chat = Chat {
        appearance,
        demo,
        status: "Connecting…".into(),
        kitty_graphics: photos.supports_images(),
        ..Chat::default()
    };
    let mut login_requests = Vec::new();
    let mut read_requests = HashSet::new();
    let mut accounts = [AccountState::Connecting; 2];
    let mut room_requests = [None; 2];
    let mut pending_g = false;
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
    terminal.draw(|frame| chat.draw(frame, &mut photos, &mut shared_media, &clipboard))?;

    loop {
        let mut open_room = false;
        let photo_deadline = photos.deadline();
        let media_deadline = shared_media.deadline();
        let search_deadline = chat.search_deadline();
        tokio::select! {
            (room, pasted) = clipboard.finished() => {
                if chat.timeline == Some(room) && chat.editing && chat.message_focus.is_none()
                    && chat.channel_search.is_none() && chat.message_search.is_none()
                    && let Some(composer) = chat.composers.get_mut(&room)
                    && composer.sending.is_none()
                {
                    match pasted {
                        Ok(Paste::Image(attachment)) => composer.attach(attachment),
                        Ok(Paste::Text(text)) => composer.paste(&text),
                        Err(error) => composer.error = Some(error),
                    }
                }
            },
            () = photos.decoded() => {},
            () = shared_media.player_event() => {},
            () = wait_for_deadline(photo_deadline) => photos.fail_download(),
            () = wait_for_deadline(media_deadline) => shared_media.timeout(helper).await?,
            () = wait_for_deadline(search_deadline) => chat.dispatch_pending_search(helper).await?,
            event = keys.next() => match event.transpose()? {
                Some(Event::Key(key)) if key.kind != KeyEventKind::Release => {
                    let g_pending = std::mem::take(&mut pending_g);
                    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                        return Ok(());
                    }
                    if shared_media.viewer_open() {
                        if key.kind == KeyEventKind::Press || key.code != KeyCode::Enter {
                            shared_media.viewer_key(key.code, chat.terminal_video(), helper).await?;
                        }
                    } else if chat.stories.is_open() {
                        chat.stories.key(key, chat.terminal_video(), helper, &mut shared_media).await?;
                    } else if chat.history_restore.pin.is_some() {
                        chat.history_restore.key(key, helper).await?;
                    } else if chat.settings.is_some() {
                        let room = chat.theme_room();
                        if let Some(settings) = &mut chat.settings
                            && settings.key(key, &mut chat.appearance, room)
                        {
                            chat.settings = None;
                        }
                    } else if key.kind == KeyEventKind::Press
                        && key.code == KeyCode::Char('b')
                        && key.modifiers.contains(KeyModifiers::ALT)
                    {
                        chat.toggle_sidebar();
                    } else if key.kind == KeyEventKind::Press
                        && key.code == KeyCode::Char('k')
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        clipboard.cancel();
                        chat.open_channel_search();
                    } else if chat.channel_search.is_some() {
                        if chat.channel_search_key(key, helper).await? {
                            clipboard.cancel();
                            open_room = true;
                        }
                    } else if chat.message_search.is_some() {
                        chat.message_search_key(key, helper).await?;
                    } else if chat.message_focus.is_some() {
                        chat.message_key(key, helper, &mut shared_media).await?;
                    } else if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
                        || (matches!(key.code, KeyCode::Char('f' | 'b'))
                            && key.modifiers.contains(KeyModifiers::CONTROL))
                    {
                        if chat.history_restore.request.is_none() {
                            chat.history_restore.feedback = None;
                        }
                        let older = matches!(key.code, KeyCode::PageUp)
                            || (key.code == KeyCode::Char('b')
                                && key.modifiers.contains(KeyModifiers::CONTROL));
                        chat.history.scroll(older, chat.pending_page().is_some());
                    } else if key.code == KeyCode::End
                        && (!chat.editing || key.modifiers.contains(KeyModifiers::CONTROL))
                    {
                        chat.jump_to_latest();
                    } else if let Some(room) = chat.timeline.filter(|_| chat.editing) {
                        let network = chat.current_room().map(|room| room.network);
                        let composer = chat.composers.entry(room).or_default();
                        let pressed = key.kind == KeyEventKind::Press;
                        match key.code {
                            KeyCode::Esc | KeyCode::Left
                                if key.code == KeyCode::Esc || (key.modifiers.is_empty() && composer.at_start()) => {
                                clipboard.cancel();
                                chat.editing = false;
                                chat.sidebar_hidden = false;
                            }
                            KeyCode::Up if composer.sending.is_none() => {
                                clipboard.cancel();
                                chat.focus_visible_message();
                            }
                            KeyCode::Char('v') if pressed && key.modifiers.contains(KeyModifiers::CONTROL)
                                && composer.sending.is_none() => {
                                if let Some(network) = network {
                                    clipboard.start(room, network);
                                }
                            }
                            KeyCode::Char('x') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                clipboard.cancel();
                                composer.edit(key);
                            }
                            KeyCode::Enter if pressed && !clipboard.reading(room) => {
                                chat.send_draft(room, helper).await?;
                            }
                            _ => composer.edit(key),
                        }
                    } else {
                        match key.code {
                            KeyCode::Char('q') => return Ok(()),
                            KeyCode::Char('t') if key.kind == KeyEventKind::Press
                                && key.modifiers.is_empty() => chat.settings = Some(Settings::new()),
                            KeyCode::Char('b') if key.kind == KeyEventKind::Press
                                && key.modifiers.is_empty() => chat.toggle_sidebar(),
                            KeyCode::Char('/') if key.kind == KeyEventKind::Press
                                && key.modifiers.is_empty() => {
                                if chat.timeline.is_some() {
                                    chat.open_message_search();
                                } else {
                                    chat.open_channel_search();
                                }
                            }
                            KeyCode::Char('s') if key.kind == KeyEventKind::Press
                                && key.modifiers.is_empty() => chat.stories.open(helper).await?,
                            KeyCode::Char('g') if key.kind == KeyEventKind::Press
                                && key.modifiers.is_empty() && chat.timeline.is_some() => {
                                if g_pending {
                                    chat.history.jump_to_oldest();
                                } else {
                                    pending_g = true;
                                }
                            }
                            KeyCode::Char('G') if key.kind == KeyEventKind::Press
                                && !key.modifiers.intersects(
                                    KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                                ) && chat.timeline.is_some() => {
                                chat.jump_to_latest();
                            }
                            KeyCode::Up | KeyCode::Char('k') => chat.select_room(-1),
                            KeyCode::Down | KeyCode::Char('j') => chat.select_room(1),
                            KeyCode::Char('r') if key.kind == KeyEventKind::Press
                                && chat.in_encrypted_messenger_room() => chat.open_history_restore(),
                            KeyCode::Char('n' | 'N') if key.kind == KeyEventKind::Press => {
                                chat.select_unread(key.code == KeyCode::Char('N'));
                            }
                            KeyCode::Enter | KeyCode::Right | KeyCode::Char('i')
                                if key.kind == KeyEventKind::Press && chat.timeline.is_some() => {
                                chat.editing = true;
                            }
                            _ => continue,
                        }
                    }
                }
                Some(Event::Mouse(mouse)) if shared_media.viewer_open() => {
                    let code = match mouse.kind {
                        MouseEventKind::ScrollUp => KeyCode::PageUp,
                        MouseEventKind::ScrollDown => KeyCode::PageDown,
                        _ => continue,
                    };
                    shared_media.viewer_key(code, chat.terminal_video(), helper).await?;
                }
                Some(Event::Mouse(_)) if chat.stories.is_open() => continue,
                Some(Event::Mouse(mouse)) => {
                    match chat.mouse_event(mouse, helper, &mut shared_media).await? {
                        MouseUpdate::Ignore => continue,
                        MouseUpdate::Redraw => {}
                        MouseUpdate::OpenRoom => {
                            clipboard.cancel();
                            open_room = true;
                        }
                    }
                }
                Some(Event::Paste(text)) if chat.stories.is_open() => {
                    chat.stories.paste(&text);
                }
                Some(Event::Paste(text)) if chat.settings.is_some() => {
                    if let Some(settings) = &mut chat.settings { settings.paste(&text); }
                }
                Some(Event::Paste(text)) if chat.channel_search.is_some() => {
                    chat.paste_channel_search(&text);
                }
                Some(Event::Paste(text)) if chat.message_search.is_some() => {
                    chat.paste_message_search(&text, helper).await?;
                }
                Some(Event::Paste(text)) if chat.message_focus.as_ref().is_some_and(|focus| focus.action == Some(MessageAction::CustomReaction)) => {
                    let emoji = text.trim();
                    if valid_reaction(emoji) {
                        chat.reaction_input = emoji.into();
                    }
                }
                Some(Event::Paste(text)) if chat.editing && chat.message_focus.is_none()
                    && chat.history_restore.pin.is_none() => {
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
                    if !shared_media.handle_file(&file, helper).await? && !photos.handle_file(file) {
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
                    chat.ready_networks[index] = matches!(state, AccountState::Ready);
                    if network == Network::Instagram {
                        shared_media.set_instagram_ready(matches!(state, AccountState::Ready));
                    } else if matches!(state, AccountState::LoggedOut) {
                        chat.history_restore = HistoryRestore::default();
                    }
                    if matches!(state, AccountState::LoggedOut) {
                        chat.clear_history_cache_for_network(network);
                    }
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
                            chat.status = "Sign in with gossip auth messenger or gossip auth instagram".into();
                        }
                        _ => {}
                    }
                }
                helper::Frame::Event(helper::Event::MessageSent { chat_id, old_id, message }) => {
                    // This event acknowledges a send from Gossip. Its final ID sets the read boundary.
                    let message_id = message.id;
                    if chat.finish_sent(chat_id, old_id, message) {
                        chat.send_draft(chat_id, helper).await?;
                    }
                    read_requests.insert(helper.request("mark_read", json!({
                        "chat_id": chat_id, "message_id": message_id,
                    })).await?);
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
                    if let Some(index) = chat
                        .history_requests
                        .iter()
                        .position(|request| request.id == reply.id)
                    {
                        let request = chat.history_requests.remove(index);
                        chat.finish_history(request, reply);
                    } else if chat.history_restore.request == Some(reply.id) {
                        chat.history_restore.finish(reply.error);
                    } else if read_requests.remove(&reply.id) {
                        if let Some(error) = reply.error {
                            chat.status = format!("Couldn’t mark conversation as read · {}", clean(&error.message, 180, false));
                        }
                    } else if login || rooms {
                        if let Some(error) = reply.error {
                            chat.status = clean(&error.message, 255, false);
                        }
                    } else if let Some(open) = chat.handle_search_reply(&reply) {
                        if open {
                            open_room = true;
                        }
                    } else if !chat.finish_message_action(&reply) && !photos.handle_reply(&reply)
                        && !shared_media.handle_reply(&reply, helper).await?
                        && !chat.stories.handle_reply(&reply, helper).await?
                        && !chat.send_reply(reply)
                    {
                        continue;
                    }
                }
            },
        }

        if let Some(playback) = shared_media.take_playback() {
            // mpv owns the terminal until it exits, including input and graphics.
            drop(keys);
            execute!(
                std::io::stdout(),
                DisableMouseCapture,
                DisableBracketedPaste
            )?;
            terminal.show_cursor()?;
            ratatui::try_restore()?;
            let result = playback.run().await;
            enable_raw_mode()?;
            execute!(
                std::io::stdout(),
                EnterAlternateScreen,
                EnableBracketedPaste,
                EnableMouseCapture,
                Clear(ClearType::All),
            )?;
            *terminal = DefaultTerminal::new(CrosstermBackend::new(std::io::stdout()))?;
            photos.reset_protocols();
            keys = EventStream::new();
            shared_media.playback_finished(result);
        }

        if chat.message_focus.is_none() {
            shared_media.stop_voice().await;
        }
        let selected = chat.selected_room();
        if selected != chat.timeline {
            clipboard.cancel();
            shared_media.close(helper).await?;
            chat.set_timeline(selected);
        }
        if open_room {
            chat.editing = chat.timeline.is_some();
        }
        if let Some(room) = selected {
            if chat.history_restore.refresh_room.take() == Some(room) {
                chat.history.reopen_older();
            }
            let can_dispatch = chat.history.queued.is_some()
                && !chat
                    .history_requests
                    .iter()
                    .any(|request| request.room == room);
            if can_dispatch {
                let page = chat.history.queued.take().expect("queued history page");
                let id = helper.request("history", page.params(room)).await?;
                chat.history.start_request();
                chat.history_requests
                    .push(HistoryRequest { id, room, page });
            }
        }
        terminal.draw(|frame| chat.draw(frame, &mut photos, &mut shared_media, &clipboard))?;
        photos.request_visible(helper).await?;
        shared_media.request_visible(helper).await?;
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
    async fn mouse_event(
        &mut self,
        mouse: MouseEvent,
        helper: &mut Helper,
        shared_media: &mut SharedMedia,
    ) -> io::Result<MouseUpdate> {
        if self.history_restore.pin.is_some() {
            return Ok(MouseUpdate::Ignore);
        }
        let position = Position::new(mouse.column, mouse.row);
        let theme_room = self.theme_room();
        if let Some(settings) = &mut self.settings {
            return Ok(if settings.mouse(mouse, &mut self.appearance, theme_room) {
                MouseUpdate::Redraw
            } else {
                MouseUpdate::Ignore
            });
        }
        let previous = self.pointer.hit();
        self.pointer.position = Some(position);
        let hit = self.pointer.hit();
        match mouse.kind {
            MouseEventKind::Moved if previous != hit => return Ok(MouseUpdate::Redraw),
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let older = mouse.kind == MouseEventKind::ScrollUp;
                if self.pointer.sidebar.contains(position) {
                    if self.channel_search.is_some() {
                        let len = self.channel_matches().len();
                        if let Some(search) = &mut self.channel_search {
                            search.select_step(if older { -1 } else { 1 }, len);
                        }
                    } else {
                        self.select_room(if older { -1 } else { 1 });
                    }
                    return Ok(MouseUpdate::Redraw);
                }
                if self.pointer.message_search.contains(position) {
                    if let Some(search) = &mut self.message_search {
                        search.select_step(if older { -1 } else { 1 });
                    }
                    return Ok(MouseUpdate::Redraw);
                }
                if self.pointer.timeline.contains(position) {
                    self.clear_message_focus();
                    self.history
                        .scroll_lines(older, 3, self.pending_page().is_some());
                    return Ok(MouseUpdate::Redraw);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => match hit {
                Some(Hit::SearchRoom(index)) => {
                    if self.activate_channel_match(index, helper).await? {
                        self.clear_message_focus();
                        return Ok(MouseUpdate::OpenRoom);
                    }
                    return Ok(MouseUpdate::Redraw);
                }
                Some(Hit::SearchMessage(index)) => {
                    if let Some(hit) = self
                        .message_search
                        .as_ref()
                        .and_then(|search| search.results.get(index))
                        .cloned()
                    {
                        self.record_saved_search_hits(index);
                        self.jump_to_search_hit(hit, helper).await?;
                    }
                    return Ok(MouseUpdate::Redraw);
                }
                Some(Hit::Room(id)) => {
                    if let Some(index) = self.rooms.iter().position(|room| room.id == id) {
                        self.selected.select(Some(index));
                        self.channel_search = None;
                        self.clear_message_focus();
                        return Ok(MouseUpdate::OpenRoom);
                    }
                }
                Some(Hit::Compose) => {
                    self.channel_search = None;
                    self.message_search = None;
                    self.clear_message_focus();
                    return Ok(MouseUpdate::OpenRoom);
                }
                Some(Hit::Message(id)) if self.history.messages.contains_key(&id) => {
                    self.channel_search = None;
                    self.message_search = None;
                    self.editing = true;
                    self.focus_message(id);
                    self.set_message_action(self.focus_actions().first().copied());
                    return Ok(MouseUpdate::Redraw);
                }
                Some(Hit::Link(id, index)) => {
                    self.open_message_link(id, index, shared_media).await;
                    return Ok(MouseUpdate::Redraw);
                }
                Some(Hit::ReplyTarget(source, target)) => {
                    self.channel_search = None;
                    self.message_search = None;
                    self.editing = true;
                    self.jump_to_message(source, target);
                    return Ok(MouseUpdate::Redraw);
                }
                Some(Hit::Action(index)) => {
                    if let Some(focus) = &self.message_focus {
                        let action = if matches!(focus.action, Some(MessageAction::PickReaction(_)))
                        {
                            Some(MessageAction::PickReaction(index))
                        } else {
                            self.focus_actions().get(index).copied()
                        };
                        if let Some(action) = action {
                            self.set_message_action(Some(action));
                            self.message_key(
                                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                                helper,
                                shared_media,
                            )
                            .await?;
                        }
                    }
                    return Ok(MouseUpdate::Redraw);
                }
                _ => {}
            },
            _ => {}
        }
        Ok(MouseUpdate::Ignore)
    }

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

    fn select_unread(&mut self, backwards: bool) {
        let count = self.rooms.len();
        if count == 0 {
            return;
        }
        let current = self
            .selected
            .selected()
            .unwrap_or(if backwards { 0 } else { count - 1 });
        if let Some(next) = (1..=count)
            .map(|step| {
                if backwards {
                    (current + count - step) % count
                } else {
                    (current + step) % count
                }
            })
            .find(|&index| self.rooms[index].unread > 0)
        {
            self.selected.select(Some(next));
        }
    }

    fn set_timeline(&mut self, room: Option<i64>) {
        if let Some(previous) = self.timeline {
            let history = std::mem::take(&mut self.history);
            self.history_cache.put(previous, history);
        }
        self.timeline = room;
        self.editing = false;
        self.message_focus = None;
        self.message_search = None;
        self.history = room
            .and_then(|room| self.history_cache.take(room))
            .unwrap_or_default();
        if let Some(room) = room
            && self.history.messages.is_empty()
            && self.history.queued.is_none()
            && self.pending_history_page(room).is_none()
        {
            self.history.queued = Some(Page::Latest);
        }
        self.history_restore.feedback = None;
        self.history_restore.pin = None;
    }

    fn focus_visible_message(&mut self) {
        let last = self.history.last_visible_message().unwrap_or(i64::MAX);
        if let Some(message) = self
            .history
            .messages
            .range(..=last)
            .rev()
            .map(|(_, message)| message)
            .find(|message| selectable(message))
        {
            self.focus_message(message.id);
        }
    }

    fn focus_message(&mut self, id: i64) {
        self.message_focus = Some(MessageFocus {
            id,
            action: None,
            moving_older: None,
            jumping_to: None,
            feedback: None,
            selected: BTreeSet::new(),
            selection_anchor: None,
        });
    }

    fn move_focus_to(&mut self, id: i64) {
        let anchor = self
            .message_focus
            .as_ref()
            .and_then(|focus| focus.selection_anchor);
        if let Some(focus) = &mut self.message_focus {
            focus.id = id;
            focus.action = None;
            focus.moving_older = None;
            focus.jumping_to = None;
            focus.feedback = None;
        } else {
            self.focus_message(id);
        }
        if let Some(anchor) = anchor {
            self.select_range(anchor, id);
        }
    }

    fn select_range(&mut self, anchor: i64, target: i64) {
        let low = anchor.min(target);
        let high = anchor.max(target);
        let selected: BTreeSet<i64> = self
            .history
            .messages
            .range(low..=high)
            .filter(|(_, message)| selectable(message))
            .map(|(&id, _)| id)
            .collect();
        if let Some(focus) = &mut self.message_focus {
            focus.selected = selected;
        }
    }

    fn toggle_selection(&mut self, id: i64) {
        if let Some(focus) = &mut self.message_focus {
            if focus.selection_anchor.take().is_some() {
                if focus.selected.len() == 1 && focus.id == id {
                    focus.selected.clear();
                }
                focus.action = None;
                focus.feedback = None;
                return;
            }
            if focus.selected.is_empty() {
                focus.selected.insert(id);
                focus.selection_anchor = Some(id);
            } else if !focus.selected.remove(&id) {
                focus.selected.insert(id);
            }
            focus.action = None;
            focus.feedback = None;
        }
    }

    fn clear_message_focus(&mut self) {
        self.message_focus = None;
        self.history.stop_focusing_message();
    }

    fn focus_targets(&self) -> Vec<i64> {
        self.message_focus
            .as_ref()
            .map(MessageFocus::targets)
            .unwrap_or_default()
    }

    fn adjacent_message(&self, id: i64, older: bool) -> Option<i64> {
        let message = if older {
            self.history
                .messages
                .range(..id)
                .rev()
                .map(|(_, message)| message)
                .find(|message| selectable(message))
        } else {
            self.history
                .messages
                .range((Excluded(id), Unbounded))
                .map(|(_, message)| message)
                .find(|message| selectable(message))
        };
        message.map(|message| message.id)
    }

    fn move_message(&mut self, older: bool) {
        let Some(focus) = &self.message_focus else {
            return;
        };
        if focus.moving_older.is_some() || focus.jumping_to.is_some() {
            return;
        }
        if let Some(id) = self.adjacent_message(focus.id, older) {
            self.move_focus_to(id);
        } else if self
            .history
            .request_more(older, self.pending_page().is_some())
        {
            if let Some(focus) = &mut self.message_focus {
                focus.moving_older = Some(older);
                focus.feedback = None;
            }
        } else if !older {
            self.clear_message_focus();
        }
    }

    async fn message_key(
        &mut self,
        key: KeyEvent,
        helper: &mut Helper,
        shared_media: &mut SharedMedia,
    ) -> io::Result<()> {
        let Some(focus) = &self.message_focus else {
            return Ok(());
        };
        let id = focus.id;
        let action = focus.action;
        let waiting_for_page = focus.moving_older.is_some() || focus.jumping_to.is_some();
        let jumping = focus.jumping_to.is_some();
        let targets = focus.targets();
        let pressed = key.kind == KeyEventKind::Press;
        let can_delete = self.can_delete_targets(&targets);
        let can_react = self.can_react_targets(&targets);
        match (action, key.code) {
            (None, KeyCode::Char(' ' | 'v'))
                if pressed && !waiting_for_page && key.modifiers.is_empty() =>
            {
                self.toggle_selection(id);
            }
            (None | Some(MessageAction::PickReaction(_)), KeyCode::Char(digit @ '1'..='9'))
                if pressed && can_react && !waiting_for_page && key.modifiers.is_empty() =>
            {
                let slot = (digit as usize) - ('1' as usize);
                if let Some(emoji) = self.appearance.reactions.get(slot).cloned() {
                    self.react_many(&targets, Some(&emoji), helper).await?;
                }
            }
            (None, KeyCode::Up | KeyCode::Char('k')) => self.move_message(true),
            (None, KeyCode::Down | KeyCode::Char('j')) => self.move_message(false),
            (None, KeyCode::Char('g'))
                if pressed && !waiting_for_page && key.modifiers.is_empty() =>
            {
                if let Some(target) = self.reply_target(id) {
                    self.jump_to_message(id, target);
                }
            }
            (None, KeyCode::Char('/'))
                if pressed && !waiting_for_page && key.modifiers.is_empty() =>
            {
                self.open_message_search();
            }
            (None, KeyCode::Char(ch @ ('n' | 'N')))
                if pressed
                    && !waiting_for_page
                    && !key.modifiers.intersects(
                        KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                    ) =>
            {
                self.step_saved_search_hit(ch == 'N', helper).await?;
            }
            (None, KeyCode::Enter) if pressed && !waiting_for_page => {
                if let Some(first) = self.focus_actions().first().copied() {
                    self.set_message_action(Some(first));
                }
            }
            (None, KeyCode::Esc) if jumping => {
                if self.history.messages.contains_key(&id) {
                    if let Some(focus) = &mut self.message_focus {
                        focus.jumping_to = None;
                    }
                } else {
                    self.clear_message_focus();
                }
            }
            (None, KeyCode::Esc) => {
                if self
                    .message_focus
                    .as_ref()
                    .is_some_and(MessageFocus::is_selecting)
                {
                    if let Some(focus) = &mut self.message_focus {
                        focus.selected.clear();
                        focus.selection_anchor = None;
                    }
                } else {
                    self.clear_message_focus();
                }
            }
            (None, KeyCode::Left) if key.modifiers.is_empty() => {
                self.clear_message_focus();
                self.editing = false;
                self.sidebar_hidden = false;
            }
            (None, KeyCode::Char('s')) => shared_media.stop_voice().await,
            (None, KeyCode::Char('+' | '=')) => shared_media.change_voice_speed(1).await,
            (None, KeyCode::Char('-')) => shared_media.change_voice_speed(-1).await,
            (Some(MessageAction::ConfirmDelete), KeyCode::Esc) => {
                self.set_message_action(Some(MessageAction::Delete));
            }
            (Some(MessageAction::PickReaction(_)), KeyCode::Esc) => {
                self.set_message_action(Some(MessageAction::React));
            }
            (Some(MessageAction::CustomReaction), KeyCode::Esc) => {
                self.set_message_action(Some(MessageAction::PickReaction(
                    self.appearance.reactions.len(),
                )));
            }
            (Some(MessageAction::CustomReaction), KeyCode::Char(ch))
                if key.modifiers.is_empty()
                    && !ch.is_whitespace()
                    && !ch.is_control()
                    && self.reaction_input.len() + ch.len_utf8() <= 64 =>
            {
                self.reaction_input.push(ch);
            }
            (Some(MessageAction::CustomReaction), KeyCode::Backspace) => {
                self.reaction_input.pop();
            }
            (Some(MessageAction::CustomReaction), KeyCode::Enter)
                if pressed && can_react && valid_reaction(&self.reaction_input) =>
            {
                let emoji = std::mem::take(&mut self.reaction_input);
                self.react_many(&targets, Some(&emoji), helper).await?;
            }
            (Some(_), KeyCode::Esc) => self.set_message_action(None),
            (
                Some(MessageAction::PickReaction(index)),
                KeyCode::Left | KeyCode::Up | KeyCode::Right | KeyCode::Down,
            ) => {
                let last = self.reaction_choice_count_for(&targets).saturating_sub(1);
                let index = index.min(last);
                let next = if matches!(key.code, KeyCode::Left | KeyCode::Up) {
                    index.saturating_sub(1)
                } else {
                    (index + 1).min(last)
                };
                self.set_message_action(Some(MessageAction::PickReaction(next)));
            }
            (
                Some(
                    action @ (MessageAction::Play
                    | MessageAction::Listen
                    | MessageAction::PlayWindow
                    | MessageAction::OpenPost
                    | MessageAction::OpenStory
                    | MessageAction::OpenImage
                    | MessageAction::OpenInstagram
                    | MessageAction::OpenLink(_)
                    | MessageAction::JumpToReply
                    | MessageAction::Reply
                    | MessageAction::React
                    | MessageAction::Delete),
                ),
                KeyCode::Left | KeyCode::Up | KeyCode::Right | KeyCode::Down,
            ) => {
                let actions = self.focus_actions();
                if let Some(current) = actions.iter().position(|choice| *choice == action) {
                    let next = if matches!(key.code, KeyCode::Left | KeyCode::Up) {
                        current.saturating_sub(1)
                    } else {
                        (current + 1).min(actions.len() - 1)
                    };
                    self.set_message_action(Some(actions[next]));
                }
            }
            (
                Some(
                    action @ (MessageAction::Play
                    | MessageAction::PlayWindow
                    | MessageAction::OpenPost
                    | MessageAction::OpenStory
                    | MessageAction::OpenInstagram),
                ),
                KeyCode::Enter,
            ) if pressed => {
                if let Some(preview) = self
                    .history
                    .messages
                    .get(&id)
                    .and_then(MediaPreview::from_message)
                {
                    match action {
                        MessageAction::OpenPost | MessageAction::OpenStory => {
                            shared_media.view_post(preview, helper).await?
                        }
                        MessageAction::OpenInstagram => shared_media.open_browser(preview).await,
                        _ => {
                            let in_terminal =
                                self.terminal_video() && action == MessageAction::Play;
                            shared_media.open(preview, in_terminal, helper).await?;
                        }
                    }
                }
                self.set_message_action(None);
            }
            (Some(MessageAction::OpenImage), KeyCode::Enter) if pressed => {
                if let Some(files) = self
                    .history
                    .messages
                    .get(&id)
                    .and_then(ImageFiles::from_message)
                {
                    shared_media.view_image(files, helper).await?;
                }
                self.set_message_action(None);
            }
            (Some(MessageAction::OpenLink(index)), KeyCode::Enter) if pressed => {
                self.open_message_link(id, index, shared_media).await;
                self.set_message_action(None);
            }
            (Some(MessageAction::Listen), KeyCode::Enter) if pressed => {
                if let Some(media) = self
                    .history
                    .messages
                    .get(&id)
                    .and_then(|message| message.media.as_ref())
                    && let Some(file) = media.audio_file()
                {
                    shared_media
                        .listen(id, file, media.duration, helper)
                        .await?;
                }
                self.set_message_action(None);
            }
            (Some(MessageAction::JumpToReply), KeyCode::Enter) if pressed => {
                if let Some(target) = self.reply_target(id) {
                    self.jump_to_message(id, target);
                }
            }
            (Some(MessageAction::Reply), KeyCode::Enter) if pressed => self.reply_to_message(id),
            (Some(MessageAction::React), KeyCode::Enter) if pressed && can_react => {
                let current = self.common_own_reaction(&targets).and_then(|own| {
                    self.appearance
                        .reactions
                        .iter()
                        .position(|emoji| same_emoji(own, emoji))
                });
                self.set_message_action(Some(MessageAction::PickReaction(current.unwrap_or(0))));
            }
            (Some(MessageAction::PickReaction(index)), KeyCode::Enter) if pressed && can_react => {
                let choice = index.min(self.reaction_choice_count_for(&targets).saturating_sub(1));
                if choice == self.appearance.reactions.len() {
                    self.reaction_input.clear();
                    self.set_message_action(Some(MessageAction::CustomReaction));
                } else {
                    let emoji = self.appearance.reactions.get(choice).cloned();
                    self.react_many(&targets, emoji.as_deref(), helper).await?;
                }
            }
            (Some(MessageAction::Delete), KeyCode::Enter) if pressed && can_delete => {
                self.set_message_action(Some(MessageAction::ConfirmDelete));
            }
            (Some(MessageAction::ConfirmDelete), KeyCode::Char('y')) if pressed && can_delete => {
                if let Some(room) = self.timeline {
                    for target in &targets {
                        let request = helper
                            .request(
                                "delete",
                                json!({
                                    "chat_id": room, "message_id": target,
                                }),
                            )
                            .await?;
                        self.message_requests.push((request, room));
                    }
                    self.clear_message_focus();
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn set_message_action(&mut self, action: Option<MessageAction>) {
        if let Some(focus) = &mut self.message_focus {
            focus.action = action;
            focus.feedback = None;
        }
    }

    fn reply_target(&self, id: i64) -> Option<i64> {
        self.history
            .messages
            .get(&id)?
            .reply_to
            .as_ref()?
            .message_id
            .filter(|&target| target > 0 && target != id)
    }

    fn jump_to_message(&mut self, source: i64, target: i64) {
        if self.history.messages.get(&target).is_some_and(selectable) {
            self.focus_message(target);
            return;
        }
        let first = self.history.messages.first_key_value().map(|(&id, _)| id);
        let last = self.history.messages.last_key_value().map(|(&id, _)| id);
        if first.is_some_and(|first| target >= first) && last.is_some_and(|last| target <= last) {
            self.message_focus = Some(MessageFocus {
                id: source,
                action: None,
                moving_older: None,
                jumping_to: None,
                feedback: Some("Replied message is not available".into()),
                selected: BTreeSet::new(),
                selection_anchor: None,
            });
            return;
        }
        let older = first.is_none_or(|first| target < first);
        let can_page = self.pending_page().is_some() || self.history.request_more(older, false);
        self.message_focus = Some(MessageFocus {
            id: source,
            action: None,
            moving_older: None,
            jumping_to: can_page.then_some(JumpTarget {
                target,
                older,
                remaining_pages: MAX_JUMP_PAGES,
            }),
            feedback: (!can_page).then(|| "Replied message is not available".into()),
            selected: BTreeSet::new(),
            selection_anchor: None,
        });
    }

    fn can_delete(&self, id: i64) -> bool {
        self.can_delete_targets(&[id])
    }

    fn can_delete_targets(&self, ids: &[i64]) -> bool {
        self.message_requests.is_empty()
            && !ids.is_empty()
            && ids.iter().all(|id| {
                self.history
                    .messages
                    .get(id)
                    .is_some_and(|message| message.outgoing && message.deletable)
            })
    }

    fn can_react(&self, id: i64) -> bool {
        self.can_react_targets(&[id])
    }

    fn can_react_targets(&self, ids: &[i64]) -> bool {
        self.message_requests.is_empty()
            && !ids.is_empty()
            && ids.iter().all(|id| self.history.messages.contains_key(id))
    }

    fn focus_actions(&self) -> Vec<MessageAction> {
        let Some(focus) = &self.message_focus else {
            return Vec::new();
        };
        if !focus.is_selecting() {
            return self.message_actions(focus.id);
        }
        let targets = focus.targets();
        let mut actions = Vec::new();
        if self.can_react_targets(&targets) {
            actions.push(MessageAction::React);
        }
        if self.can_delete_targets(&targets) {
            actions.push(MessageAction::Delete);
        }
        actions
    }

    fn message_actions(&self, id: i64) -> Vec<MessageAction> {
        let message = self.history.messages.get(&id);
        let preview = message.and_then(MediaPreview::from_message);
        let mut actions = Vec::new();
        if message
            .and_then(|message| message.media.as_ref())
            .and_then(Media::audio_file)
            .is_some()
        {
            actions.push(MessageAction::Listen);
        }
        if self.kitty_graphics && message.and_then(ImageFiles::from_message).is_some() {
            actions.push(MessageAction::OpenImage);
        }
        if let Some(preview) = preview {
            actions.push(if preview.is_story() {
                MessageAction::OpenStory
            } else if preview.is_post() {
                MessageAction::OpenPost
            } else if preview.can_play() {
                MessageAction::Play
            } else {
                MessageAction::OpenInstagram
            });
        }
        if !preview.is_some_and(|preview| preview.preview_only)
            && let Some(message) = message
        {
            let links = links::in_message(message);
            actions.extend(
                links::unique_targets(&links)
                    .into_iter()
                    .enumerate()
                    .filter_map(|(index, url)| {
                        (!preview.is_some_and(|preview| preview.covers_link(url)))
                            .then_some(MessageAction::OpenLink(index))
                    }),
            );
        }
        if self.reply_target(id).is_some() {
            actions.push(MessageAction::JumpToReply);
        }
        actions.push(MessageAction::Reply);
        if self.can_react(id) {
            actions.push(MessageAction::React);
        }
        if self.can_delete(id) {
            actions.push(MessageAction::Delete);
        }
        if preview.is_some_and(|preview| {
            preview.has_link() && (preview.can_play() || preview.is_viewable())
        }) {
            actions.push(MessageAction::OpenInstagram);
        }
        if preview.is_some_and(|preview| preview.is_viewable() && preview.has_video()) {
            actions.push(MessageAction::Play);
        }
        if self.terminal_video() && preview.is_some_and(MediaPreview::can_play) {
            actions.push(MessageAction::PlayWindow);
        }
        actions
    }

    fn terminal_video(&self) -> bool {
        cfg!(unix) && self.kitty_graphics
    }

    async fn open_message_link(&self, id: i64, index: usize, shared_media: &mut SharedMedia) {
        if let Some(message) = self.history.messages.get(&id) {
            let links = links::in_message(message);
            if let Some(url) = links::unique_targets(&links).get(index) {
                shared_media.open_url(url).await;
            }
        }
    }

    fn own_reaction(&self, id: i64) -> Option<&str> {
        self.history
            .messages
            .get(&id)?
            .reactions
            .iter()
            .find(|reaction| reaction.mine)
            .map(|reaction| reaction.emoji.as_str())
    }

    fn reaction_choice_count_for(&self, ids: &[i64]) -> usize {
        self.appearance.reactions.len() + 1 + usize::from(self.targets_have_own_reaction(ids))
    }

    fn targets_have_own_reaction(&self, ids: &[i64]) -> bool {
        ids.iter().any(|id| self.own_reaction(*id).is_some())
    }

    fn common_own_reaction(&self, ids: &[i64]) -> Option<&str> {
        let mut own = ids.iter().map(|id| self.own_reaction(*id));
        let first = own.next()??;
        own.all(|reaction| reaction.is_some_and(|reaction| same_emoji(reaction, first)))
            .then_some(first)
    }

    async fn react_many(
        &mut self,
        ids: &[i64],
        emoji: Option<&str>,
        helper: &mut Helper,
    ) -> io::Result<()> {
        if let Some(room) = self.timeline {
            let pending: Vec<_> = ids
                .iter()
                .copied()
                .filter(|id| {
                    let own = self.own_reaction(*id);
                    match emoji {
                        Some(emoji) => !own.is_some_and(|own| same_emoji(emoji, own)),
                        None => own.is_some(),
                    }
                })
                .collect();
            if !pending.is_empty()
                && let Some(composer) = self.composers.get_mut(&room)
            {
                composer.error = None;
            }
            for id in pending {
                let request = helper
                    .request(
                        "react",
                        json!({"chat_id": room, "message_id": id, "emoji": emoji}),
                    )
                    .await?;
                self.message_requests.push((request, room));
            }
        }
        self.set_message_action(None);
        Ok(())
    }

    fn reply_to_message(&mut self, id: i64) {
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
            self.clear_message_focus();
        }
    }

    fn finish_message_action(&mut self, reply: &helper::Reply) -> bool {
        let Some(index) = self
            .message_requests
            .iter()
            .position(|(request, _)| *request == reply.id)
        else {
            return false;
        };
        let (_, room) = self.message_requests.remove(index);
        if let Some(error) = &reply.error
            && self.rooms.iter().any(|chat| chat.id == room)
        {
            self.composers.entry(room).or_default().error = Some(clean(&error.message, 255, false));
        }
        true
    }

    fn current_room(&self) -> Option<&Conversation> {
        self.timeline
            .and_then(|id| self.rooms.iter().find(|room| room.id == id))
    }

    fn theme_room(&self) -> Option<i64> {
        // Demo rooms use their own settings even if their helper IDs match a real room.
        self.timeline.map(|id| if self.demo { -id } else { id })
    }

    fn in_encrypted_messenger_room(&self) -> bool {
        self.current_room()
            .is_some_and(|room| room.network == Network::Messenger && room.encrypted)
    }

    fn open_history_restore(&mut self) {
        let restore = &mut self.history_restore;
        restore.feedback = match restore.state {
            Some(BackupState::None) => Some("Messenger has no PIN backup for this account".into()),
            Some(BackupState::Restored) => {
                Some("Messenger history restored   PgUp Older messages".into())
            }
            None => Some("Waiting for Messenger’s encrypted backup status".into()),
            _ if restore.attempts_left == Some(0) => {
                Some("Messenger has locked the backup after too many PIN attempts".into())
            }
            _ => {
                restore.pin = Some(String::new());
                None
            }
        };
    }

    fn pending_history_page(&self, room: i64) -> Option<Page> {
        self.history_requests
            .iter()
            .find(|request| request.room == room)
            .map(|request| request.page)
    }

    fn pending_page(&self) -> Option<Page> {
        self.timeline
            .and_then(|room| self.pending_history_page(room))
    }

    fn toggle_sidebar(&mut self) {
        self.sidebar_hidden = !self.sidebar_hidden;
        if self.sidebar_hidden {
            self.channel_search = None;
            if self.timeline.is_some() {
                self.editing = true;
            }
        }
    }

    fn open_channel_search(&mut self) {
        self.sidebar_hidden = false;
        self.message_search = None;
        self.clear_message_focus();
        self.editing = false;
        if self.channel_search.is_none() {
            self.channel_search = Some(ChannelSearch::new());
        }
        self.clamp_channel_search_selection(true);
    }

    fn open_message_search(&mut self) {
        if self.timeline.is_none() {
            return;
        }
        self.channel_search = None;
        self.clear_message_focus();
        if self.message_search.is_none() {
            self.message_search = Some(MessageSearch::new());
        }
    }

    fn room_display_name<'a>(
        room: &'a Conversation,
        usernames: &'a HashMap<i64, String>,
    ) -> &'a str {
        room.nickname
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .or_else(|| {
                room.user_id
                    .and_then(|id| usernames.get(&id).map(String::as_str))
            })
            .unwrap_or(&room.title)
    }

    fn room_matches_query(&self, room: &Conversation, query: &str) -> bool {
        if query.is_empty() {
            return true;
        }
        if contains_ignore_case(&room.title, query)
            || room
                .nickname
                .as_deref()
                .is_some_and(|name| contains_ignore_case(name, query))
            || room.user_id.is_some_and(|id| {
                self.usernames
                    .get(&id)
                    .is_some_and(|name| contains_ignore_case(name, query))
                    || self
                        .users
                        .get(&id)
                        .is_some_and(|name| contains_ignore_case(name, query))
            })
        {
            return true;
        }
        room.last_message
            .as_deref()
            .is_some_and(|message| contains_ignore_case(&last_message_preview(message), query))
    }

    fn channel_matches(&self) -> Vec<ChannelMatch> {
        let Some(search) = &self.channel_search else {
            return Vec::new();
        };
        let query = search.input.trimmed();
        let mut results = Vec::new();
        let mut seen_chat_ids = HashSet::new();
        let mut seen_dm_users = HashSet::new();
        for room in &self.rooms {
            if self.room_matches_query(room, query) {
                results.push(ChannelMatch::Room(room.id));
                seen_chat_ids.insert(room.id);
                if room.kind == ConversationKind::Direct
                    && let Some(user_id) = room.user_id
                {
                    seen_dm_users.insert((room.network, user_id));
                }
            }
        }
        if !query.is_empty() && search.remote_query == query {
            for hit in &search.remote {
                if let Some(chat_id) = hit.chat_id {
                    if !seen_chat_ids.insert(chat_id) {
                        continue;
                    }
                    if self.rooms.iter().any(|room| room.id == chat_id) {
                        results.push(ChannelMatch::Room(chat_id));
                    } else {
                        results.push(ChannelMatch::Remote(hit.clone()));
                    }
                } else if let Some(user_id) = hit.user_id {
                    if !seen_dm_users.insert((hit.network, user_id)) {
                        continue;
                    }
                    if let Some(room) = self.rooms.iter().find(|room| {
                        room.kind == ConversationKind::Direct
                            && room.network == hit.network
                            && room.user_id == Some(user_id)
                    }) {
                        if seen_chat_ids.insert(room.id) {
                            results.push(ChannelMatch::Room(room.id));
                        }
                    } else {
                        results.push(ChannelMatch::Remote(hit.clone()));
                    }
                }
            }
        }
        results
    }

    fn clamp_channel_search_selection(&mut self, reset: bool) {
        if self.channel_search.is_none() {
            return;
        }
        let len = self.channel_matches().len();
        if let Some(search) = &mut self.channel_search {
            search.clamp_selection(len, reset);
        }
    }

    fn search_deadline(&self) -> Option<Instant> {
        let channel = self
            .channel_search
            .as_ref()
            .and_then(|search| search.debounce);
        let message = self
            .message_search
            .as_ref()
            .and_then(|search| search.debounce);
        match (channel, message) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    async fn dispatch_pending_search(&mut self, helper: &mut Helper) -> io::Result<()> {
        let now = Instant::now();
        let due_channel = self
            .channel_search
            .as_ref()
            .and_then(|search| search.debounce)
            .is_some_and(|deadline| deadline <= now);
        if due_channel {
            self.dispatch_channel_search(helper).await?;
        }
        let due_message = self
            .message_search
            .as_ref()
            .and_then(|search| search.debounce)
            .is_some_and(|deadline| deadline <= now);
        if due_message {
            self.dispatch_message_search(helper).await?;
        }
        Ok(())
    }

    fn apply_cached_channel_search(&mut self) {
        let Some(query) = self
            .channel_search
            .as_ref()
            .map(|search| search.input.trimmed().to_owned())
        else {
            return;
        };
        if query.is_empty() {
            return;
        }
        let mut combined = Vec::new();
        let mut all_cached = false;
        let mut any_ready = false;
        for (index, network) in [(0, Network::Messenger), (1, Network::Instagram)] {
            if !self.ready_networks[index] {
                continue;
            }
            any_ready = true;
            if let Some(hits) = self.search_cache.get_channels(network, &query) {
                combined.extend(hits);
                all_cached = true;
            } else {
                all_cached = false;
                break;
            }
        }
        if any_ready
            && all_cached
            && let Some(search) = &mut self.channel_search
        {
            search.remote = combined;
            search.remote_query = query;
            search.debounce = None;
        }
    }

    async fn dispatch_channel_search(&mut self, helper: &mut Helper) -> io::Result<()> {
        let query = {
            let Some(search) = &mut self.channel_search else {
                return Ok(());
            };
            search.debounce = None;
            search.remote.clear();
            search.error = None;
            search.pending_requests.clear();
            let query = search.input.trimmed().to_owned();
            if query.is_empty() {
                search.remote_query.clear();
                return Ok(());
            }
            search.remote_query = query.clone();
            query
        };
        let mut sent = Vec::new();
        let mut cached_hits = Vec::new();
        for (index, network) in [(0, Network::Messenger), (1, Network::Instagram)] {
            if !self.ready_networks[index] {
                continue;
            }
            if let Some(hits) = self.search_cache.get_channels(network, &query) {
                cached_hits.extend(hits);
            } else {
                let id = helper
                    .request("search", json!({"network": network.name(), "query": query}))
                    .await?;
                sent.push((id, network, query.clone()));
            }
        }
        if let Some(search) = &mut self.channel_search
            && search.input.trimmed() == query
        {
            search.remote = cached_hits;
            search.pending_requests = sent;
        }
        self.clamp_channel_search_selection(false);
        Ok(())
    }

    fn insert_remote_room(&mut self, chat_id: i64, remote: &RemoteChannel) {
        if let Some(user_id) = remote.user_id
            && let Some(username) = remote
                .username
                .as_deref()
                .filter(|name| !name.trim().is_empty())
        {
            self.usernames
                .entry(user_id)
                .or_insert_with(|| username.to_owned());
        }
        if !self.rooms.iter().any(|room| room.id == chat_id) {
            self.rooms.push(Conversation {
                id: chat_id,
                network: remote.network,
                title: clean(&remote.title, 255, false),
                kind: remote.kind,
                user_id: remote.user_id,
                nickname: None,
                photo: None,
                outgoing_bubble_color: None,
                order: 0,
                encrypted: false,
                unread: 0,
                read_outbox: 0,
                readers: HashMap::new(),
                last_message: None,
            });
            self.rooms.sort_by_key(|room| Reverse(room.order));
        }
        if let Some(index) = self.rooms.iter().position(|room| room.id == chat_id) {
            self.selected.select(Some(index));
        }
    }

    async fn activate_channel_match(
        &mut self,
        index: usize,
        helper: &mut Helper,
    ) -> io::Result<bool> {
        let Some(matched) = self.channel_matches().get(index).cloned() else {
            return Ok(false);
        };
        match matched {
            ChannelMatch::Room(id) => {
                if let Some(pos) = self.rooms.iter().position(|room| room.id == id) {
                    self.selected.select(Some(pos));
                }
                self.channel_search = None;
                Ok(true)
            }
            ChannelMatch::Remote(remote) => {
                if let Some(chat_id) = remote.chat_id {
                    self.insert_remote_room(chat_id, &remote);
                    self.channel_search = None;
                    Ok(true)
                } else if let Some(user_id) = remote.user_id {
                    let id = helper
                        .request(
                            "open_dm",
                            json!({"network": remote.network.name(), "user_id": user_id}),
                        )
                        .await?;
                    if let Some(search) = &mut self.channel_search {
                        search.opening_dm = Some((id, remote));
                        search.error = None;
                    }
                    Ok(false)
                } else {
                    Ok(false)
                }
            }
        }
    }

    async fn channel_search_key(&mut self, key: KeyEvent, helper: &mut Helper) -> io::Result<bool> {
        let matches_len = self.channel_matches().len();
        let pressed = key.kind == KeyEventKind::Press;
        match key.code {
            KeyCode::Esc => {
                self.channel_search = None;
                Ok(false)
            }
            KeyCode::Up => {
                if let Some(search) = &mut self.channel_search {
                    search.select_step(-1, matches_len);
                }
                Ok(false)
            }
            KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(search) = &mut self.channel_search {
                    search.select_step(-1, matches_len);
                }
                Ok(false)
            }
            KeyCode::Down => {
                if let Some(search) = &mut self.channel_search {
                    search.select_step(1, matches_len);
                }
                Ok(false)
            }
            KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(search) = &mut self.channel_search {
                    search.select_step(1, matches_len);
                }
                Ok(false)
            }
            KeyCode::Enter if pressed => {
                let (busy, needs_dispatch, selected) = match &self.channel_search {
                    Some(search) => (
                        search.opening_dm.is_some(),
                        search.debounce.is_some()
                            && !search.input.trimmed().is_empty()
                            && matches_len == 0,
                        search.selected.selected().unwrap_or(0),
                    ),
                    None => return Ok(false),
                };
                if busy {
                    return Ok(false);
                }
                if needs_dispatch {
                    self.dispatch_channel_search(helper).await?;
                    return Ok(false);
                }
                if matches_len == 0 {
                    return Ok(false);
                }
                self.activate_channel_match(selected, helper).await
            }
            _ => {
                let changed = self
                    .channel_search
                    .as_mut()
                    .is_some_and(|search| search.input.edit(key));
                if changed {
                    if let Some(search) = &mut self.channel_search {
                        search.on_query_changed();
                    }
                    self.apply_cached_channel_search();
                    self.clamp_channel_search_selection(true);
                }
                Ok(false)
            }
        }
    }

    fn paste_channel_search(&mut self, text: &str) {
        let changed = self
            .channel_search
            .as_mut()
            .is_some_and(|search| search.input.paste(text));
        if changed {
            if let Some(search) = &mut self.channel_search {
                search.on_query_changed();
            }
            self.apply_cached_channel_search();
            self.clamp_channel_search_selection(true);
        }
    }

    fn handle_search_reply(&mut self, reply: &helper::Reply) -> Option<bool> {
        if let Some(search) = &mut self.channel_search {
            if let Some((req_id, _)) = &search.opening_dm
                && *req_id == reply.id
            {
                let (_, remote) = search.opening_dm.take().expect("matched open_dm");
                if let Some(error) = &reply.error {
                    search.error = Some(clean(&error.message, 180, false));
                    return Some(false);
                }
                if let Some(OpenDmReply { chat_id }) = reply
                    .result
                    .clone()
                    .and_then(|result| serde_json::from_value(result).ok())
                {
                    self.insert_remote_room(chat_id, &remote);
                    self.channel_search = None;
                    return Some(true);
                }
                search.error = Some("Helper did not return a chat ID".into());
                return Some(false);
            }
            if let Some(pos) = search
                .pending_requests
                .iter()
                .position(|(id, _, _)| *id == reply.id)
            {
                let (_, network, req_query) = search.pending_requests.remove(pos);
                if search.input.trimmed() != req_query {
                    return Some(false);
                }
                if let Some(error) = &reply.error {
                    if search.remote.is_empty() && search.pending_requests.is_empty() {
                        search.error = Some(clean(&error.message, 180, false));
                    }
                    return Some(false);
                }
                let Some(parsed) = reply
                    .result
                    .clone()
                    .and_then(|result| serde_json::from_value::<SearchReply>(result).ok())
                else {
                    return Some(false);
                };
                let mut network_hits = Vec::new();
                for hit in parsed.results.unwrap_or_default() {
                    let title = clean(&hit.title, 255, false);
                    if title.is_empty() {
                        continue;
                    }
                    let username = hit
                        .username
                        .as_deref()
                        .map(|name| clean(name, 255, false))
                        .filter(|name| !name.is_empty());
                    let channel = RemoteChannel {
                        network,
                        chat_id: hit.chat_id,
                        user_id: hit.user_id,
                        title,
                        username,
                        kind: hit.kind,
                    };
                    network_hits.push(channel.clone());
                    let duplicate = search.remote.iter().any(|existing| {
                        existing.network == network
                            && ((hit.chat_id.is_some() && existing.chat_id == hit.chat_id)
                                || (hit.user_id.is_some() && existing.user_id == hit.user_id))
                    });
                    if !duplicate {
                        search.remote.push(channel);
                    }
                }
                self.search_cache
                    .put_channels(network, &req_query, network_hits);
                self.clamp_channel_search_selection(false);
                return Some(false);
            }
        }

        let search = self.message_search.as_mut()?;
        if let Some((req_id, _)) = &search.jumping
            && *req_id == reply.id
        {
            let (_, hit) = search.jumping.take().expect("matched jump_message");
            if let Some(error) = &reply.error {
                search.error = Some(if error.code == "unknown_method" {
                    "Update tuimeta-helper with ./build-helper.sh for message jumping".into()
                } else {
                    clean(&error.message, 180, false)
                });
                return Some(false);
            }
            let Some(jump) = reply
                .result
                .clone()
                .and_then(|result| serde_json::from_value::<JumpMessageReply>(result).ok())
            else {
                search.error = Some("Helper returned an invalid jump response".into());
                return Some(false);
            };
            let target_id = jump.target_id.or(hit.message_id);
            if self.timeline != Some(hit.chat_id) {
                if !self.rooms.iter().any(|room| room.id == hit.chat_id) {
                    self.rooms.push(Conversation {
                        id: hit.chat_id,
                        network: Network::Messenger,
                        title: if hit.chat_title.is_empty() {
                            "Conversation".into()
                        } else {
                            clean(&hit.chat_title, 255, false)
                        },
                        kind: ConversationKind::Other,
                        user_id: None,
                        nickname: None,
                        photo: None,
                        outgoing_bubble_color: None,
                        order: 0,
                        encrypted: false,
                        unread: 0,
                        read_outbox: 0,
                        readers: HashMap::new(),
                        last_message: None,
                    });
                }
                if let Some(pos) = self.rooms.iter().position(|room| room.id == hit.chat_id) {
                    self.selected.select(Some(pos));
                }
                self.set_timeline(Some(hit.chat_id));
            }
            self.history_requests
                .retain(|request| request.room != hit.chat_id);
            self.history
                .accept_around_page(hit.chat_id, jump.page, jump.has_newer);
            self.message_search = None;
            self.editing = true;
            if let Some(id) = target_id.filter(|id| self.history.messages.contains_key(id)) {
                self.focus_message(id);
            } else if !self.history.messages.is_empty() {
                self.focus_visible_message();
            }
            return Some(false);
        }

        let pos = search
            .pending_requests
            .iter()
            .position(|(id, _, _, _)| *id == reply.id)?;
        let (_, req_network, req_query, req_scope) = search.pending_requests.remove(pos);
        if search.input.trimmed() != req_query || search.scope != req_scope {
            return Some(false);
        }
        if let Some(error) = &reply.error {
            if search.results.is_empty() && search.pending_requests.is_empty() {
                search.error = Some(if error.code == "unknown_method" {
                    "Update tuimeta-helper with ./build-helper.sh for API message search".into()
                } else {
                    clean(&error.message, 180, false)
                });
            }
            return Some(false);
        }
        let Some(parsed) = reply
            .result
            .clone()
            .and_then(|result| serde_json::from_value::<MessageSearchReply>(result).ok())
        else {
            return Some(false);
        };
        let mut bucket_hits = Vec::new();
        for mut hit in parsed.results.unwrap_or_default() {
            hit.chat_title = clean(&hit.chat_title, 255, false);
            hit.snippet = clean(&hit.snippet, 255, false);
            if hit.snippet.is_empty() {
                hit.snippet = req_query.clone();
            }
            bucket_hits.push(hit.clone());
            let duplicate = search.results.iter().any(|existing| {
                existing.chat_id == hit.chat_id
                    && ((hit.message_id.is_some() && existing.message_id == hit.message_id)
                        || (hit.net_message_id.is_some()
                            && existing.net_message_id == hit.net_message_id))
            });
            if !duplicate {
                search.results.push(hit);
            }
        }
        search.results.sort_by_key(|hit| {
            Reverse((
                hit.timestamp_ms,
                hit.date,
                hit.message_id.unwrap_or_default(),
            ))
        });
        let chat_id = (req_scope == MessageSearchScope::CurrentChat)
            .then_some(self.timeline)
            .flatten();
        self.search_cache
            .put_messages(chat_id, req_network, &req_query, bucket_hits);
        search.clamp_selection(true);
        Some(false)
    }

    fn active_search_query(&self) -> Option<&str> {
        self.message_search
            .as_ref()
            .map(|search| search.input.trimmed())
            .filter(|query| !query.is_empty())
            .or_else(|| {
                (!self.last_message_query.is_empty() && self.message_focus.is_some())
                    .then_some(self.last_message_query.as_str())
            })
    }

    fn apply_cached_message_search(&mut self) {
        let Some((query, scope)) = self
            .message_search
            .as_ref()
            .map(|search| (search.input.trimmed().to_owned(), search.scope))
        else {
            return;
        };
        if query.is_empty() {
            return;
        }
        match scope {
            MessageSearchScope::CurrentChat => {
                let Some(room) = self.timeline else {
                    return;
                };
                if let Some(hits) = self.search_cache.get_messages(Some(room), None, &query)
                    && let Some(search) = &mut self.message_search
                {
                    search.results = hits;
                    search.result_query = query;
                    search.debounce = None;
                    search.clamp_selection(true);
                }
            }
            MessageSearchScope::AllChats => {
                let mut combined = Vec::new();
                let mut all_cached = false;
                let mut any_ready = false;
                for (index, network) in [(0, Network::Messenger), (1, Network::Instagram)] {
                    if !self.ready_networks[index] {
                        continue;
                    }
                    any_ready = true;
                    if let Some(hits) = self.search_cache.get_messages(None, Some(network), &query)
                    {
                        combined.extend(hits);
                        all_cached = true;
                    } else {
                        all_cached = false;
                        break;
                    }
                }
                if any_ready
                    && all_cached
                    && let Some(search) = &mut self.message_search
                {
                    combined.sort_by_key(|hit| {
                        Reverse((
                            hit.timestamp_ms,
                            hit.date,
                            hit.message_id.unwrap_or_default(),
                        ))
                    });
                    search.results = combined;
                    search.result_query = query;
                    search.debounce = None;
                    search.clamp_selection(true);
                }
            }
        }
    }

    async fn dispatch_message_search(&mut self, helper: &mut Helper) -> io::Result<()> {
        let (query, scope) = {
            let Some(search) = &mut self.message_search else {
                return Ok(());
            };
            search.debounce = None;
            search.results.clear();
            search.error = None;
            search.pending_requests.clear();
            search.selected.select(None);
            let query = search.input.trimmed().to_owned();
            if query.is_empty() {
                search.result_query.clear();
                return Ok(());
            }
            search.result_query = query.clone();
            (query, search.scope)
        };
        let mut sent = Vec::new();
        let mut cached_hits = Vec::new();
        match scope {
            MessageSearchScope::CurrentChat => {
                let Some(room) = self.timeline else {
                    return Ok(());
                };
                if let Some(hits) = self.search_cache.get_messages(Some(room), None, &query) {
                    if let Some(search) = &mut self.message_search {
                        search.results = hits;
                        search.clamp_selection(true);
                    }
                    return Ok(());
                }
                let id = helper
                    .request("search_messages", json!({"chat_id": room, "query": query}))
                    .await?;
                sent.push((id, None, query.clone(), scope));
            }
            MessageSearchScope::AllChats => {
                for (index, network) in [(0, Network::Messenger), (1, Network::Instagram)] {
                    if !self.ready_networks[index] {
                        continue;
                    }
                    if let Some(hits) = self.search_cache.get_messages(None, Some(network), &query)
                    {
                        cached_hits.extend(hits);
                    } else {
                        let id = helper
                            .request(
                                "search_messages",
                                json!({"network": network.name(), "query": query}),
                            )
                            .await?;
                        sent.push((id, Some(network), query.clone(), scope));
                    }
                }
            }
        }
        if let Some(search) = &mut self.message_search
            && search.input.trimmed() == query
            && search.scope == scope
        {
            cached_hits.sort_by_key(|hit| {
                Reverse((
                    hit.timestamp_ms,
                    hit.date,
                    hit.message_id.unwrap_or_default(),
                ))
            });
            search.results = cached_hits;
            search.pending_requests = sent;
            search.clamp_selection(true);
        }
        Ok(())
    }

    fn record_saved_search_hits(&mut self, index: usize) {
        if let Some(search) = &self.message_search {
            self.last_message_hits = search.results.clone();
            self.last_message_hit_index = index;
            self.last_message_query = search.input.trimmed().to_owned();
        }
    }

    async fn jump_to_search_hit(
        &mut self,
        hit: MessageSearchHit,
        helper: &mut Helper,
    ) -> io::Result<()> {
        if self.timeline == Some(hit.chat_id)
            && let Some(id) = hit
                .message_id
                .filter(|id| self.history.messages.contains_key(id))
        {
            self.message_search = None;
            self.editing = true;
            self.focus_message(id);
            return Ok(());
        }
        let id = helper
            .request(
                "jump_message",
                json!({
                    "chat_id": hit.chat_id,
                    "message_id": hit.message_id,
                    "net_message_id": hit.net_message_id,
                    "timestamp_ms": hit.timestamp_ms,
                    "limit": 24,
                }),
            )
            .await?;
        if let Some(search) = &mut self.message_search {
            search.jumping = Some((id, hit));
            search.error = None;
        } else {
            let mut search = MessageSearch::new();
            search.input.paste(&self.last_message_query);
            search.results = self.last_message_hits.clone();
            search.selected.select(Some(self.last_message_hit_index));
            search.jumping = Some((id, hit));
            self.message_search = Some(search);
        }
        Ok(())
    }

    async fn step_saved_search_hit(
        &mut self,
        previous: bool,
        helper: &mut Helper,
    ) -> io::Result<()> {
        if self.last_message_hits.is_empty() {
            return Ok(());
        }
        let count = self.last_message_hits.len();
        self.last_message_hit_index = if previous {
            (self.last_message_hit_index + count - 1) % count
        } else {
            (self.last_message_hit_index + 1) % count
        };
        let hit = self.last_message_hits[self.last_message_hit_index].clone();
        self.jump_to_search_hit(hit, helper).await
    }

    async fn message_search_key(&mut self, key: KeyEvent, helper: &mut Helper) -> io::Result<()> {
        let pressed = key.kind == KeyEventKind::Press;
        match key.code {
            KeyCode::Esc => {
                self.message_search = None;
                self.history.stop_focusing_message();
            }
            KeyCode::Tab if pressed && key.modifiers.is_empty() => {
                if let Some(search) = &mut self.message_search {
                    search.scope = search.scope.toggle();
                    search.on_query_changed();
                }
                self.apply_cached_message_search();
                if self
                    .message_search
                    .as_ref()
                    .is_some_and(|search| search.debounce.is_some())
                {
                    self.dispatch_message_search(helper).await?;
                }
            }
            KeyCode::Up => {
                if let Some(search) = &mut self.message_search {
                    search.select_step(-1);
                }
            }
            KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(search) = &mut self.message_search {
                    search.select_step(-1);
                }
            }
            KeyCode::Down => {
                if let Some(search) = &mut self.message_search {
                    search.select_step(1);
                }
            }
            KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(search) = &mut self.message_search {
                    search.select_step(1);
                }
            }
            KeyCode::Enter if pressed => {
                let (busy, needs_dispatch, selected_idx, selected_hit) = match &self.message_search
                {
                    Some(search) => (
                        search.jumping.is_some(),
                        !search.input.trimmed().is_empty()
                            && (search.debounce.is_some()
                                || search.result_query != search.input.trimmed()),
                        search.selected.selected().unwrap_or(0),
                        search.selected_hit().cloned(),
                    ),
                    None => return Ok(()),
                };
                if busy {
                    return Ok(());
                }
                if needs_dispatch {
                    self.dispatch_message_search(helper).await?;
                } else if let Some(hit) = selected_hit {
                    self.record_saved_search_hits(selected_idx);
                    self.jump_to_search_hit(hit, helper).await?;
                }
            }
            _ => {
                let changed = self
                    .message_search
                    .as_mut()
                    .is_some_and(|search| search.input.edit(key));
                if changed {
                    if let Some(search) = &mut self.message_search {
                        search.on_query_changed();
                    }
                    self.apply_cached_message_search();
                }
            }
        }
        Ok(())
    }

    async fn paste_message_search(&mut self, text: &str, helper: &mut Helper) -> io::Result<()> {
        let changed = self
            .message_search
            .as_mut()
            .is_some_and(|search| search.input.paste(text));
        if changed {
            if let Some(search) = &mut self.message_search {
                search.on_query_changed();
            }
            self.apply_cached_message_search();
        }
        let _ = helper;
        Ok(())
    }

    fn jump_to_latest(&mut self) {
        let paging = matches!(self.pending_page(), Some(Page::Before(_) | Page::After(_)));
        if paging && let Some(room) = self.timeline {
            self.history_requests.retain(|request| request.room != room);
        }
        self.history.jump_to_latest(paging);
    }

    fn clear_history_cache_for_network(&mut self, network: Network) {
        let rooms: HashSet<i64> = self
            .rooms
            .iter()
            .filter(|room| room.network == network)
            .map(|room| room.id)
            .collect();
        self.history_cache.retain(|room| !rooms.contains(&room));
        self.history_requests
            .retain(|request| !rooms.contains(&request.room));
    }

    fn update(&mut self, event: helper::Event) -> bool {
        match event {
            helper::Event::EncryptedHistory {
                network: Network::Messenger,
                state,
                attempts_left,
            } => {
                let encrypted_room = self.timeline.filter(|_| self.in_encrypted_messenger_room());
                if state == BackupState::Restored && self.history_restore.state != Some(state) {
                    let encrypted_rooms: Vec<i64> = self
                        .rooms
                        .iter()
                        .filter(|room| room.network == Network::Messenger && room.encrypted)
                        .map(|room| room.id)
                        .collect();
                    self.history_cache
                        .retain(|room| !encrypted_rooms.contains(&room));
                    self.history_requests
                        .retain(|request| !encrypted_rooms.contains(&request.room));
                }
                let restore = &mut self.history_restore;
                if state == BackupState::Restored && restore.state != Some(state) {
                    restore.refresh_room = encrypted_room;
                }
                restore.state = Some(state);
                restore.attempts_left = attempts_left;
                if restore.pin.is_some() && restore.request.is_none() && !restore.can_enter_pin() {
                    restore.pin = None;
                    self.open_history_restore();
                }
            }
            helper::Event::Chat { mut chat } if chat.network != Network::Other => {
                let selected = self.selected_room();
                if let Some(position) = chat.readers.values().max() {
                    chat.read_outbox = chat.read_outbox.max(*position);
                }
                chat.title = clean(&chat.title, 255, false);
                chat.nickname = chat.nickname.as_deref().map(|name| clean(name, 255, false));
                if let Some(room) = self.rooms.iter_mut().find(|room| room.id == chat.id) {
                    chat.read_outbox = chat.read_outbox.max(room.read_outbox);
                    if chat.last_message.is_none() {
                        chat.last_message = room.last_message.take();
                    }
                    *room = chat;
                } else {
                    self.rooms.push(chat);
                }
                self.rooms.sort_by_key(|room| Reverse(room.order));
                self.reselect(selected);
                self.clamp_channel_search_selection(false);
            }
            helper::Event::ChatRemoved { chat_id } => {
                let selected = self.selected_room();
                self.rooms.retain(|room| room.id != chat_id);
                self.composers.remove(&chat_id);
                self.history_cache.remove(chat_id);
                self.history_requests
                    .retain(|request| request.room != chat_id);
                self.reselect(selected);
                self.clamp_channel_search_selection(false);
            }
            helper::Event::Read {
                chat_id,
                unread,
                outbox,
            } => {
                let Some(room) = self.rooms.iter_mut().find(|room| room.id == chat_id) else {
                    return false;
                };
                let unread_changed = unread.is_some_and(|unread| unread != room.unread);
                if let Some(unread) = unread {
                    room.unread = unread;
                }
                let previous = room.read_outbox;
                room.read_outbox = previous.max(outbox.unwrap_or_default());
                return unread_changed
                    || (room.read_outbox != previous && self.timeline == Some(chat_id));
            }
            helper::Event::User { user } => {
                self.users.insert(user.id, clean(&user.name, 255, false));
                if let Some(username) = user.username.filter(|name| !name.trim().is_empty()) {
                    self.usernames.insert(user.id, clean(&username, 255, false));
                }
                return self.rooms.iter().any(|room| room.user_id == Some(user.id))
                    || self
                        .current_room()
                        .is_some_and(|room| room.readers.contains_key(&user.id))
                    || self.history.messages.values().any(|message| {
                        message.sender_id == Some(user.id)
                            || message
                                .reply_to
                                .as_ref()
                                .is_some_and(|reply| reply.sender_id == Some(user.id))
                    });
            }
            helper::Event::Message { message } if message.state == MessageState::Sent => {
                self.search_cache.invalidate_room(message.chat_id);
                if Some(message.chat_id) != self.timeline {
                    if let Some(history) = self.history_cache.get_mut(message.chat_id) {
                        history.insert_live(message);
                    }
                    return false;
                }
                if self.history.is_new_incoming(&message)
                    && self.message_search.is_none()
                    && (self.message_focus.is_none() || self.history.is_scrolled_up())
                {
                    self.clear_message_focus();
                    if matches!(self.pending_page(), Some(Page::Before(_) | Page::After(_)))
                        && let Some(room) = self.timeline
                    {
                        self.history_requests.retain(|request| request.room != room);
                    }
                    if matches!(self.history.queued, Some(Page::Before(_) | Page::After(_))) {
                        self.history.queued = None;
                    }
                    self.history.jump_to_latest(false);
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
            } => {
                self.search_cache.invalidate_room(chat_id);
                if Some(chat_id) != self.timeline {
                    let loading = self.pending_history_page(chat_id).is_some();
                    if let Some(history) = self.history_cache.get_mut(chat_id) {
                        history.delete(message_ids, loading);
                    }
                    return false;
                }
                let loading = self.pending_page().is_some();
                self.history.delete(message_ids.clone(), loading);
                if self
                    .message_focus
                    .as_ref()
                    .is_some_and(|focus| message_ids.contains(&focus.id))
                {
                    self.clear_message_focus();
                } else if let Some(focus) = &mut self.message_focus {
                    let had_selection = focus.is_selecting();
                    if focus
                        .selection_anchor
                        .is_some_and(|anchor| message_ids.contains(&anchor))
                    {
                        focus.selection_anchor = None;
                    }
                    focus.selected.retain(|id| !message_ids.contains(id));
                    if had_selection && !focus.is_selecting() {
                        focus.action = None;
                    }
                }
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

    fn apply_history_reply(history: &mut History, request: &HistoryRequest, reply: helper::Reply) {
        if let Some(error) = reply.error {
            history.error = Some(clean(&error.message, 255, false));
        } else if let Some(page) = reply
            .result
            .and_then(|result| serde_json::from_value(result).ok())
        {
            history.accept_page(request.room, request.page, page);
        } else {
            history.error = Some("The helper returned an invalid history page".into());
        }
    }

    fn finish_history(&mut self, request: HistoryRequest, reply: helper::Reply) {
        if self.timeline != Some(request.room) {
            if let Some(history) = self.history_cache.get_mut(request.room) {
                Self::apply_history_reply(history, &request, reply);
            }
            return;
        }
        Self::apply_history_reply(&mut self.history, &request, reply);
        if let Some(focus) = &mut self.message_focus
            && let Some(older) = focus.moving_older.take()
        {
            let id = focus.id;
            if let Some(next) = self.adjacent_message(id, older) {
                self.move_focus_to(next);
            }
        }
        if let Some(mut focus) = self.message_focus.take() {
            if let Some(mut jump) = focus.jumping_to.take() {
                if self
                    .history
                    .messages
                    .get(&jump.target)
                    .is_some_and(selectable)
                {
                    self.focus_message(jump.target);
                } else {
                    let first = self.history.messages.first_key_value().map(|(&id, _)| id);
                    let last = self.history.messages.last_key_value().map(|(&id, _)| id);
                    let passed = (jump.older && first.is_some_and(|id| id <= jump.target))
                        || (!jump.older && last.is_some_and(|id| id >= jump.target));
                    if self.history.error.is_none()
                        && !passed
                        && jump.remaining_pages > 0
                        && self.history.request_more(jump.older, false)
                    {
                        jump.remaining_pages -= 1;
                        focus.jumping_to = Some(jump);
                        self.message_focus = Some(focus);
                    } else {
                        let feedback = if self.history.error.is_some() {
                            None
                        } else if jump.remaining_pages == 0 && !passed {
                            Some("Replied message is too far back in history".to_owned())
                        } else {
                            Some("Replied message is not available".to_owned())
                        };
                        if self.history.messages.contains_key(&focus.id) {
                            focus.feedback = feedback;
                            self.message_focus = Some(focus);
                        } else if let Some(fallback) = self
                            .history
                            .messages
                            .values()
                            .rev()
                            .find(|message| selectable(message))
                            .map(|message| message.id)
                        {
                            self.focus_message(fallback);
                            if let Some(current) = &mut self.message_focus {
                                current.feedback = feedback;
                            }
                        } else if let Some(feedback) = feedback {
                            self.status = feedback;
                        }
                    }
                }
            } else {
                self.message_focus = Some(focus);
            }
        }
    }

    async fn send_draft(&mut self, room: i64, helper: &mut Helper) -> io::Result<()> {
        let Some(conversation) = self.rooms.iter().find(|chat| chat.id == room) else {
            return Ok(());
        };
        let Some(composer) = self
            .composers
            .get_mut(&room)
            .filter(|draft| draft.sending.is_none())
        else {
            return Ok(());
        };
        let reply_to = composer.reply_to.as_ref().map(|reply| reply.message_id);
        let id = if let Some(attachment) = composer.attachments.front() {
            // Instagram sends captions as a separate message. Wait for the
            // image before sending the draft so retrying the text can't resend it.
            let caption = composer.message().filter(|_| {
                composer.attachments.len() == 1 && conversation.network != Network::Instagram
            });
            helper.request("send_files", json!({
                "chat_id": room, "files": [&attachment.upload], "caption": caption, "reply_to": reply_to,
            })).await?
        } else if let Some(text) = composer.message() {
            helper
                .request(
                    "send_text",
                    json!({
                        "chat_id": room, "text": text, "reply_to": reply_to,
                    }),
                )
                .await?
        } else {
            return Ok(());
        };
        composer.sending = Some(Send::Request(id));
        composer.error = None;
        Ok(())
    }

    fn finish_sent(&mut self, chat_id: i64, old_id: i64, message: Message) -> bool {
        let mut send_more = false;
        if let Some(composer) = self.composers.get_mut(&chat_id)
            && composer.sending == Some(Send::Message(old_id))
        {
            composer.sending = None;
            composer.reply_to = None;
            let sent_image = composer.attachments.pop_front().is_some();
            send_more = !composer.attachments.is_empty()
                || (sent_image
                    && composer.message().is_some()
                    && self
                        .rooms
                        .iter()
                        .any(|room| room.id == chat_id && room.network == Network::Instagram));
            if !send_more {
                self.composers.remove(&chat_id);
            }
        }
        self.search_cache.invalidate_room(chat_id);
        if Some(chat_id) == self.timeline {
            self.history.insert_live(message);
        } else if let Some(history) = self.history_cache.get_mut(chat_id) {
            history.insert_live(message);
        }
        send_more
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
            composer.sending = Some(Send::Message(receipt.message_id()));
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
        inline_image: bool,
        show_sender: bool,
    ) -> Vec<TimelineRow> {
        if let Some(service) = &message.service {
            return wrap_lines(&clean(service, 4000, true), width)
                .into_iter()
                .map(TimelineRow::Text)
                .collect();
        }
        let preview = MediaPreview::from_message(message);
        let raw_text = visible_text(message, preview);
        let text = clean(raw_text, 4000, true);
        let text_len = text.len();
        let attachment = message
            .unsupported
            .as_ref()
            .map(|label| clean(label, 80, false))
            .or_else(|| {
                message
                    .media
                    .as_ref()
                    .filter(|media| {
                        !(inline_image && media.image_title().is_some()
                            || preview.is_some_and(MediaPreview::has_video)
                                && media.kind == "video")
                    })
                    .map(|media| media_label(media, 80))
            });
        let body = match attachment {
            Some(label) if text.is_empty() => label,
            Some(label) => format!("{label} {text}"),
            None => text,
        };
        let mut lines = Vec::new();
        if show_sender && !message.outgoing && conversation_kind != ConversationKind::Direct {
            lines.push(TimelineRow::Text(Line::from(Span::styled(
                self.sender_name(message).to_owned(),
                Modifier::BOLD,
            ))));
        }

        if let Some(reply) = &message.reply_to {
            let quote = format!("↪ {}", self.reply_quote(reply, conversation_kind));
            if let Some(line) = textwrap::wrap(&quote, width).into_iter().next() {
                let alignment = if message.outgoing {
                    Alignment::Right
                } else {
                    Alignment::Left
                };
                let styled = Line::styled(line.into_owned(), Modifier::DIM).alignment(alignment);
                if let Some(target) = reply
                    .message_id
                    .filter(|&target| target > 0 && target != message.id)
                {
                    lines.push(TimelineRow::ReplyQuote(styled, target));
                } else {
                    lines.push(TimelineRow::Text(styled));
                }
            }
        }

        if !preview.is_some_and(|preview| preview.preview_only)
            && (!inline_image || !body.is_empty())
        {
            let palette = self.appearance.palette(self.theme_room());
            let background = if message.outgoing {
                self.current_room()
                    .filter(|room| {
                        room.network == Network::Messenger
                            && self
                                .theme_room()
                                .is_some_and(|id| self.appearance.use_messenger_color(id))
                    })
                    .and_then(|room| room.outgoing_bubble_color)
                    .map(|packed| rgb_color(packed as u32))
                    .unwrap_or(palette.outgoing)
            } else {
                palette.incoming
            };
            let prefix = body.len().saturating_sub(text_len);
            let found_links = links::in_message(message);
            let targets = links::unique_targets(&found_links);
            let ranges = found_links
                .iter()
                .filter_map(|link| {
                    let raw = link.range.as_ref()?;
                    if raw.end > raw_text.len() {
                        return None;
                    }
                    let index = targets
                        .iter()
                        .position(|target| *target == link.target.as_ref())?;
                    let start = prefix + clean(&raw_text[..raw.start], 4000, true).len();
                    let end = prefix + clean(&raw_text[..raw.end], 4000, true).len();
                    (start < end).then_some((start..end, index))
                })
                .collect::<Vec<_>>();
            let highlights = self
                .active_search_query()
                .map_or_else(Vec::new, |query| find_match_ranges(&body, query));
            lines.extend(
                message_bubble(
                    &body,
                    width,
                    message.outgoing,
                    background,
                    &ranges,
                    &highlights,
                )
                .into_iter()
                .map(TimelineRow::Bubble),
            );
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

    fn named_receipts(&self, room: &Conversation) -> HashMap<i64, Vec<&str>> {
        let mut receipts: HashMap<i64, Vec<&str>> = HashMap::new();
        for (&reader, &position) in &room.readers {
            if let Some(name) = self
                .users
                .get(&reader)
                .filter(|name| !name.trim().is_empty())
                && let Some(message) = self.history.last_read_outgoing(position)
            {
                receipts.entry(message).or_default().push(name);
            }
        }
        for names in receipts.values_mut() {
            names.sort_unstable();
        }
        receipts
    }

    #[cfg(test)]
    fn message_text_lines(
        &self,
        message: &Message,
        width: usize,
        kind: ConversationKind,
        inline_image: bool,
        show_sender: bool,
    ) -> Vec<Line<'static>> {
        self.message_lines(message, width, kind, inline_image, show_sender)
            .into_iter()
            .map(|row| match row {
                TimelineRow::Text(line)
                | TimelineRow::ReplyQuote(line, _)
                | TimelineRow::Bubble(BubbleRow { line, .. }) => line,
                _ => unreachable!("message text contains only headers and bubbles"),
            })
            .collect()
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

    fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        photos: &mut Photos,
        shared_media: &mut SharedMedia,
        clipboard: &Clipboard,
    ) {
        photos.begin_frame();
        shared_media.begin_frame();
        self.pointer.begin_frame();
        let theme_room = self.theme_room();
        let chrome = self.appearance.chrome(theme_room);
        frame.render_widget(
            Block::default().style(Style::new().fg(chrome.text).bg(chrome.canvas)),
            frame.area(),
        );
        if shared_media.viewer_open() {
            shared_media.draw_viewer(frame, photos, self.terminal_video());
            return;
        }
        if self.stories.is_open() {
            self.stories.draw(
                frame,
                photos,
                chrome,
                self.terminal_video(),
                shared_media.status(),
            );
            return;
        }
        let room_title = self
            .rooms
            .iter()
            .find(|room| Some(room.id) == self.timeline)
            .map(|room| room.title.as_str());
        if let Some(settings) = &mut self.settings {
            settings.draw(frame, &self.appearance, theme_room, room_title);
            return;
        }
        let outline = self.appearance.palette(theme_room).outline;
        let [content, footer] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(frame.area());
        let conversation = if self.sidebar_hidden {
            content
        } else {
            let [rooms, conversation] =
                Layout::horizontal([Constraint::Percentage(28), Constraint::Percentage(72)])
                    .areas(content);
            if self.channel_search.is_some() {
                self.draw_channel_search_sidebar(frame, rooms, photos, chrome);
            } else {
                const SIDEBAR_ITEM_ROWS: u16 = 2;
                const AVATAR_WIDTH: u16 = 4;
                let avatars = photos.supports_images() && rooms.width >= 20;
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |duration| duration.as_secs() as i64);
                let inner_width = usize::from(rooms.width.saturating_sub(4));
                let list = List::new(self.rooms.iter().map(|room| {
                    let name = Self::room_display_name(room, &self.usernames);
                    let time = room
                        .last_message
                        .as_deref()
                        .map(|message| format_relative_time(message.date, now))
                        .unwrap_or_default();
                    let preview = room
                        .last_message
                        .as_deref()
                        .map(last_message_preview)
                        .unwrap_or_default();
                    ListItem::new(vec![
                        sidebar_line(
                            name,
                            &time,
                            room.unread,
                            inner_width,
                            avatars,
                            chrome.accent,
                        ),
                        sidebar_preview_line(&preview, inner_width, avatars, room.unread > 0),
                    ])
                }))
                .block(
                    Block::bordered()
                        .style(chrome.panel())
                        .border_style(chrome.border)
                        .title(Line::styled(
                            " Chats ",
                            Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD),
                        )),
                )
                .highlight_symbol("› ")
                .highlight_spacing(HighlightSpacing::Always)
                .highlight_style(chrome.selection().add_modifier(Modifier::BOLD));
                frame.render_stateful_widget(list, rooms, &mut self.selected);
                self.pointer.sidebar = rooms;
                let visible_items = usize::from(rooms.height.saturating_sub(2) / SIDEBAR_ITEM_ROWS);
                for (row, room) in self
                    .rooms
                    .iter()
                    .skip(self.selected.offset())
                    .take(visible_items)
                    .enumerate()
                {
                    let item_y = rooms.y + 1 + row as u16 * SIDEBAR_ITEM_ROWS;
                    let area = Rect::new(
                        rooms.x + 1,
                        item_y,
                        rooms.width.saturating_sub(2),
                        SIDEBAR_ITEM_ROWS,
                    );
                    self.pointer.targets.push((area, Hit::Room(room.id)));
                    if self
                        .pointer
                        .position
                        .is_some_and(|position| area.contains(position))
                        && self.selected_room() != Some(room.id)
                    {
                        frame
                            .buffer_mut()
                            .set_style(area, Style::new().bg(chrome.selected));
                    }
                    if avatars
                        && let Some(photo) = room.photo.as_ref().filter(|photo| photo.file_id > 0)
                    {
                        photos.draw_avatar(
                            frame,
                            Rect::new(rooms.x + 3, item_y, AVATAR_WIDTH, SIDEBAR_ITEM_ROWS),
                            photo.file_id,
                        );
                    }
                }
            }
            conversation
        };

        let room = self
            .timeline
            .and_then(|id| self.rooms.iter().find(|room| room.id == id));
        let composer = room.and_then(|room| self.composers.get(&room.id));
        let has_reply = composer.is_some_and(|composer| composer.reply_to.is_some());
        let composer_height = if self.history_restore.pin.is_some() {
            conversation.height.min(3)
        } else if room.is_some() && conversation.height >= 6 {
            let wanted = 3
                + u16::from(has_reply)
                + 2 * u16::from(composer.is_some_and(|draft| !draft.attachments.is_empty()));
            wanted.min(conversation.height - 3)
        } else {
            0
        };
        let search_height = if let Some(search) = &self.message_search {
            let show_list =
                conversation.height >= 14 && (!search.results.is_empty() || search.error.is_some());
            if show_list {
                let list_rows = search.results.len().clamp(1, 5) as u16 + 2;
                3 + list_rows
            } else if conversation.height >= 9 {
                3
            } else if conversation.height >= 4 {
                1
            } else {
                0
            }
        } else {
            0
        };
        let [search_area, timeline, input] = Layout::vertical([
            Constraint::Length(search_height),
            Constraint::Min(0),
            Constraint::Length(composer_height),
        ])
        .areas(conversation);
        if search_height > 0 && self.message_search.is_some() {
            self.draw_message_search_panel(frame, search_area, chrome);
        }
        let restore = &self.history_restore;
        let room = self
            .timeline
            .and_then(|id| self.rooms.iter().find(|room| room.id == id));
        let composer = room.and_then(|room| self.composers.get(&room.id));
        let title = room.map_or_else(
            || Line::from(" Messages "),
            |room| Line::styled(room.title.as_str(), Modifier::BOLD),
        );
        let block = Block::bordered()
            .border_style(
                if self.editing && self.message_search.is_none() && self.channel_search.is_none() {
                    chrome.accent
                } else {
                    chrome.border
                },
            )
            .title(title);
        let inner = block.inner(timeline);
        frame.render_widget(block, timeline);
        self.pointer.timeline = timeline;
        let loading = self.history.queued.or(self.pending_page());
        let focused = self
            .message_focus
            .as_ref()
            .map(|focus| focus.id)
            .or_else(|| {
                self.message_search
                    .as_ref()
                    .and_then(MessageSearch::selected_hit)
                    .filter(|hit| Some(hit.chat_id) == self.timeline)
                    .and_then(|hit| hit.message_id)
                    .filter(|id| self.history.messages.contains_key(id))
            });
        let selected_ids = self
            .message_focus
            .as_ref()
            .map(|focus| focus.selected.clone())
            .unwrap_or_default();
        let voice = shared_media.voice_progress();
        if inner.width > 0 && inner.height > 0 {
            let rows = match room {
                Some(room) if !self.history.messages.is_empty() => {
                    let mut lines = Vec::new();
                    let mut previous_side = None;
                    let mut previous_sender = None;
                    let (sent, read) = self.history.delivery_markers(room.read_outbox);
                    let named_receipts = self.named_receipts(room);
                    for message in self.history.messages.values() {
                        let side = message.service.is_none().then_some(message.outgoing);
                        if let Some(outgoing) = side
                            && previous_side == side
                            && (outgoing
                                || room.kind == ConversationKind::Direct
                                || message.sender_id.is_some()
                                    && message.sender_id == previous_sender)
                        {
                            lines.push((
                                LinePosition {
                                    message: message.id,
                                    row: 0,
                                },
                                TimelineRow::Text(Line::default()),
                            ));
                        }
                        let image = photos.inline_preview(message);
                        let text = self.message_lines(
                            message,
                            usize::from(inner.width),
                            room.kind,
                            image.is_some(),
                            message.sender_id.is_none() || message.sender_id != previous_sender,
                        );
                        previous_sender = if side == Some(false) {
                            message.sender_id
                        } else {
                            None
                        };
                        let text_rows = text.len();
                        lines.extend(text.into_iter().enumerate().map(|(index, row)| {
                            (
                                LinePosition {
                                    message: message.id,
                                    row: index + 1,
                                },
                                row,
                            )
                        }));
                        if let Some((id, title)) = image {
                            lines.extend((0..photos::CARD_ROWS).map(|offset| {
                                (
                                    LinePosition {
                                        message: message.id,
                                        row: text_rows + usize::from(offset) + 1,
                                    },
                                    TimelineRow::Image {
                                        id,
                                        offset,
                                        outgoing: message.outgoing,
                                        title,
                                    },
                                )
                            }));
                        }
                        let mut reaction_row =
                            text_rows + image.map_or(0, |_| usize::from(photos::CARD_ROWS)) + 1;
                        if MediaPreview::from_message(message).is_some() {
                            lines.extend((0..photos::CARD_ROWS).map(|offset| {
                                (
                                    LinePosition {
                                        message: message.id,
                                        row: reaction_row + usize::from(offset),
                                    },
                                    TimelineRow::SharedPreview { offset },
                                )
                            }));
                            reaction_row += usize::from(photos::CARD_ROWS);
                        }
                        if let Some(progress) =
                            voice.filter(|progress| progress.message_id == message.id)
                        {
                            lines.push((
                                LinePosition {
                                    message: message.id,
                                    row: reaction_row,
                                },
                                TimelineRow::Text(voice_progress_line(
                                    progress,
                                    inner.width,
                                    message.outgoing,
                                )),
                            ));
                            reaction_row += 1;
                        }
                        let markers = if let Some(names) = named_receipts.get(&message.id) {
                            wrap_lines(&read_by_label(names), usize::from(inner.width))
                                .into_iter()
                                .map(|line| {
                                    line.patch_style(Style::new().fg(chrome.accent))
                                        .right_aligned()
                                })
                                .collect()
                        } else if sent == Some(message.id) {
                            vec![Line::styled("Sent", chrome.muted).right_aligned()]
                        } else if read == Some(message.id) {
                            vec![Line::styled("Read", chrome.accent).right_aligned()]
                        } else {
                            Vec::new()
                        };
                        previous_side = side;
                        lines.extend(
                            reaction_lines(message, usize::from(inner.width))
                                .into_iter()
                                .map(TimelineRow::Text)
                                .chain(markers.into_iter().map(TimelineRow::Receipt))
                                .enumerate()
                                .map(|(index, row)| {
                                    (
                                        LinePosition {
                                            message: message.id,
                                            row: reaction_row + index,
                                        },
                                        row,
                                    )
                                }),
                        );
                    }
                    self.history
                        .visible(lines, usize::from(inner.height), focused)
                }
                Some(_) => {
                    self.history.visible::<TimelineRow>(
                        Vec::new(),
                        usize::from(inner.height),
                        None,
                    );
                    vec![(
                        LinePosition::default(),
                        TimelineRow::Text(Line::from(if loading.is_some() {
                            "Loading messages…"
                        } else {
                            "No recent messages"
                        })),
                    )]
                }
                None if self.rooms.is_empty() && self.status.is_empty() => {
                    vec![(
                        LinePosition::default(),
                        TimelineRow::Text(Line::from("No conversations yet")),
                    )]
                }
                None => Vec::new(),
            };
            for (row, (position, item)) in rows.iter().enumerate() {
                if position.row != 0
                    && let Some(message) = self
                        .history
                        .messages
                        .get(&position.message)
                        .filter(|message| selectable(message))
                {
                    let area = item.hitbox(inner, row as u16, message.outgoing);
                    if !area.is_empty() {
                        self.pointer.targets.push((area, Hit::Message(message.id)));
                        if let TimelineRow::ReplyQuote(_, target) = item {
                            self.pointer
                                .targets
                                .push((area, Hit::ReplyTarget(message.id, *target)));
                        }
                        if let TimelineRow::Bubble(bubble) = item {
                            for (columns, index) in &bubble.links {
                                let start = columns.start.min(area.width);
                                let end = columns.end.min(area.width);
                                if start < end {
                                    self.pointer.targets.push((
                                        Rect::new(area.x + start, area.y, end - start, 1),
                                        Hit::Link(message.id, *index),
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            let hovered_hit = self.pointer.hit();
            let hovered =
                if let Some(Hit::Message(id) | Hit::Link(id, _) | Hit::ReplyTarget(id, _)) =
                    hovered_hit
                {
                    Some(id)
                } else {
                    None
                };
            let mut previews = Vec::new();
            let mut cards = Vec::new();
            let mut marker_rows: Vec<(i64, u16)> = Vec::new();
            let lines: Vec<_> = rows
                .into_iter()
                .enumerate()
                .map(|(row, (position, item))| {
                    let highlights = item.highlights();
                    let focused_highlight = focused == Some(position.message) && highlights;
                    let selected_highlight = selected_ids.contains(&position.message) && highlights;
                    let active = focused_highlight || selected_highlight;
                    let hovered = hovered == Some(position.message) && position.row != 0;
                    if active && !marker_rows.iter().any(|(id, _)| *id == position.message) {
                        marker_rows.push((position.message, row as u16));
                    }
                    match item {
                        TimelineRow::Bubble(BubbleRow { line, .. }) if active => {
                            line.patch_style(Modifier::REVERSED)
                        }
                        TimelineRow::Bubble(BubbleRow { line, .. }) if hovered => {
                            line.patch_style(Modifier::BOLD)
                        }
                        TimelineRow::ReplyQuote(line, _)
                            if matches!(
                                hovered_hit,
                                Some(Hit::ReplyTarget(id, _)) if id == position.message
                            ) =>
                        {
                            line.patch_style(Modifier::UNDERLINED)
                        }
                        TimelineRow::Text(line)
                        | TimelineRow::ReplyQuote(line, _)
                        | TimelineRow::Bubble(BubbleRow { line, .. })
                        | TimelineRow::Receipt(line) => line,
                        TimelineRow::Image {
                            id,
                            offset,
                            outgoing,
                            title,
                        } => {
                            if row == 0 || offset == 0 {
                                previews.push((
                                    id,
                                    row as u16,
                                    offset,
                                    outgoing,
                                    active || hovered,
                                    title,
                                ));
                            }
                            Line::default()
                        }
                        TimelineRow::SharedPreview { offset } => {
                            if row == 0 || offset == 0 {
                                cards.push((
                                    position.message,
                                    row as u16,
                                    offset,
                                    active || hovered,
                                ));
                            }
                            Line::default()
                        }
                    }
                })
                .collect();
            frame.render_widget(Paragraph::new(lines), inner);
            for (id, row, skipped, outgoing, selected, title) in previews {
                photos.draw_card(
                    frame,
                    inner,
                    Some(id),
                    photos::PreviewCard {
                        row,
                        skipped,
                        outgoing,
                        selected,
                        title,
                        caption: None,
                        highlight: outline,
                    },
                );
            }
            for (id, row, skipped, selected) in cards {
                if let Some(message) = self.history.messages.get(&id)
                    && let Some(preview) = MediaPreview::from_message(message)
                {
                    let thumbnail = if photos.supports_images() {
                        shared_media.thumbnail(preview)
                    } else {
                        None
                    };
                    let caption = message
                        .link_preview
                        .as_ref()
                        .map(|link| clean(&link.title, 40, false))
                        .filter(|title| !title.trim().is_empty() && !title.contains("://"));
                    photos.draw_card(
                        frame,
                        inner,
                        thumbnail,
                        photos::PreviewCard {
                            row,
                            skipped,
                            outgoing: message.outgoing,
                            selected,
                            title: preview.label(),
                            caption: caption.as_deref(),
                            highlight: outline,
                        },
                    );
                }
            }
            if inner.width > photos::CARD_COLUMNS {
                for (id, row) in marker_rows {
                    let Some(message) = self.history.messages.get(&id) else {
                        continue;
                    };
                    let is_focused = focused == Some(id);
                    let is_selected = selected_ids.contains(&id);
                    let symbol = match (is_focused, is_selected) {
                        (true, true) => "▣",
                        (true, false) => {
                            if message.outgoing {
                                "▸"
                            } else {
                                "◂"
                            }
                        }
                        (false, true) => "✓",
                        (false, false) => continue,
                    };
                    let x = if message.outgoing {
                        inner.x
                    } else {
                        inner.right() - 1
                    };
                    let style = if is_selected {
                        Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD)
                    } else {
                        Style::new().add_modifier(Modifier::BOLD)
                    };
                    frame.render_widget(
                        Paragraph::new(Line::styled(symbol, style)),
                        Rect::new(x, inner.y + row, 1, 1),
                    );
                }
            }
        }
        if composer_height > 0 {
            if let Some(pin) = &restore.pin {
                frame.render_widget(
                    Paragraph::new("•".repeat(pin.len())).block(
                        Block::bordered()
                            .style(chrome.panel())
                            .border_style(chrome.border)
                            .title(" Messenger backup PIN "),
                    ),
                    input,
                );
            } else if let Some(focus) = &self.message_focus
                && let Some(action) = focus.action
            {
                let targets = self.draw_message_actions(frame, input, focus.id, action, chrome);
                self.pointer.targets.extend(targets);
            } else {
                self.pointer.targets.push((input, Hit::Compose));
                composer.unwrap_or(&Composer::default()).draw(
                    frame,
                    input,
                    self.editing
                        && focused.is_none()
                        && self.channel_search.is_none()
                        && self.message_search.is_none(),
                    photos,
                    chrome,
                );
            }
        }
        let send_error = composer.and_then(|composer| composer.error.as_deref());
        let restore_offered = self.in_encrypted_messenger_room() && restore.can_enter_pin();
        let selection_hint = self
            .message_focus
            .as_ref()
            .filter(|focus| focus.is_selecting())
            .map(|focus| {
                if focus.selection_anchor.is_some() {
                    format!(
                        "{} selected   ↑/↓ Extend   Space Finish   Enter Actions   Esc Clear",
                        focus.selected.len()
                    )
                } else {
                    format!(
                        "{} selected   ↑/↓ Move   Space Toggle   Enter Actions   Esc Clear",
                        focus.selected.len()
                    )
                }
            });
        let footer_text = if restore.pin.is_some() {
            if restore.request.is_some() {
                "Checking Messenger PIN…   Esc Close"
            } else if let Some(feedback) = &restore.feedback {
                feedback
            } else {
                "6-digit PIN   Enter Restore history   Esc Cancel"
            }
        } else if let Some(search) = &self.channel_search {
            if search.opening_dm.is_some() {
                "Opening conversation…   Esc Cancel"
            } else if let Some(error) = search.error.as_deref() {
                error
            } else if search.is_searching() {
                "Searching chats and contacts…   ↑/↓ Move   Enter Open   Esc Cancel"
            } else {
                "Type to filter chats & people   ↑/↓ Move   Enter Open   Esc Cancel"
            }
        } else if let Some(search) = &self.message_search {
            if search.jumping.is_some() {
                "Jumping to message…   Esc Cancel"
            } else if let Some(error) = search.error.as_deref() {
                error
            } else if search.is_searching() {
                "Searching messages via API…   Tab Scope   Esc Cancel"
            } else {
                "↑/↓ Results   Enter Jump   Tab Scope (This chat/All)   Esc Close"
            }
        } else if let Some(focus) = &self.message_focus {
            match focus.action {
                Some(MessageAction::ConfirmDelete) => "y Unsend   Esc Cancel",
                Some(MessageAction::PickReaction(_)) => {
                    "1–9 Quick react   ←/→ Emoji   Enter Apply   Esc Back"
                }
                Some(MessageAction::CustomReaction) => {
                    "Type or paste one emoji   Enter Apply   Esc Back"
                }
                Some(_) => "←/→ Action   Enter Select   Esc Back",
                None if focus.jumping_to.is_some() => "Jumping to replied message…   Esc Cancel",
                None if focus.moving_older.is_some() => "Loading messages…   ← Chats   Esc Write",
                None if self
                    .message_requests
                    .iter()
                    .any(|(_, room)| self.timeline == Some(*room)) =>
                {
                    "Updating message…"
                }
                None if focus.feedback.is_some() => {
                    focus.feedback.as_deref().expect("checked feedback")
                }
                None if selection_hint.is_some() => {
                    selection_hint.as_deref().expect("checked selection hint")
                }
                None if self.reply_target(focus.id).is_some() => {
                    send_error.or(shared_media.status()).unwrap_or(
                        "↑/↓ Messages   Space Select   Enter Actions   g Jump to reply   ← Chats   Esc Write",
                    )
                }
                None => send_error.or(shared_media.status()).unwrap_or(
                    "↑/↓ Messages   Space Select   Enter Actions   ← Chats   Esc Write   1–9 Quick react",
                ),
            }
        } else if self.timeline.is_some_and(|room| clipboard.reading(room)) {
            "Reading clipboard…   Esc Chats"
        } else if let Some(status) = send_error.or(shared_media.status()) {
            status
        } else if !self.editing
            && let Some(feedback) = &restore.feedback
        {
            feedback
        } else if !self.status.is_empty() {
            &self.status
        } else if let Some(error) = self.history.error.as_deref() {
            error
        } else if let Some(page) = loading.filter(|page| *page != Page::Latest) {
            page.loading_text()
        } else if self.history.at_start && !self.editing {
            if restore_offered {
                "Start of available history   r Restore history   t Settings   Ctrl+F/PgDn Newer"
            } else {
                "Start of available history   Ctrl+F/PgDn Newer   t Settings   n/N Unread"
            }
        } else if self.editing && composer.is_some_and(|draft| !draft.attachments.is_empty()) {
            "↑ Messages   Enter Send   Ctrl+X Remove last image   Ctrl+V Paste   Esc Chats"
        } else if self.editing && has_reply {
            "↑ Messages   Enter Send   Ctrl+V Paste   Ctrl+R Clear reply   Esc Chats"
        } else if self.editing {
            "↑ Messages   Enter Send   Ctrl+V Paste   Alt+B Sidebar   ← at start / Esc Chats"
        } else if restore.request.is_some() {
            "Checking Messenger PIN…"
        } else if restore_offered {
            "r Restore history   t Settings   ↑/↓ Chats   Enter Write   PgUp/PgDn Scroll"
        } else {
            BROWSE_CONTROLS
        };
        frame.render_widget(
            Paragraph::new(footer_text).style(chrome.panel().fg(chrome.muted)),
            footer,
        );
    }

    fn draw_message_actions(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        id: i64,
        action: MessageAction,
        chrome: Chrome,
    ) -> Vec<(Rect, Hit)> {
        let title = match action {
            MessageAction::PickReaction(_) => " React ",
            MessageAction::CustomReaction => " Custom reaction ",
            _ => " Message actions ",
        };
        let block = Block::bordered()
            .style(chrome.panel())
            .border_style(chrome.accent)
            .title(title);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let highlight = chrome
            .selection()
            .fg(chrome.accent)
            .add_modifier(Modifier::BOLD);
        if action == MessageAction::CustomReaction {
            frame.render_widget(Paragraph::new(self.reaction_input.as_str()), inner);
            return Vec::new();
        }
        let targets = self.focus_targets();
        let targets = if targets.is_empty() {
            vec![id]
        } else {
            targets
        };
        if let MessageAction::PickReaction(index) = action {
            let has_own = self.targets_have_own_reaction(&targets);
            let selected = index.min(self.reaction_choice_count_for(&targets).saturating_sub(1));
            let mut items: Vec<_> = self
                .appearance
                .reactions
                .iter()
                .enumerate()
                .map(|(index, emoji)| {
                    let mut style = if index == selected {
                        highlight
                    } else {
                        Style::new()
                    };
                    if targets.iter().any(|target| {
                        self.own_reaction(*target)
                            .is_some_and(|own| same_emoji(own, emoji))
                    }) {
                        style = style.add_modifier(Modifier::UNDERLINED);
                    }
                    let label = if index < REACTION_KEYS {
                        format!(" {} {emoji} ", index + 1)
                    } else {
                        format!(" {emoji} ")
                    };
                    Span::styled(label, style)
                })
                .collect();
            let custom = self.appearance.reactions.len();
            items.push(Span::styled(
                " Custom… ",
                if selected == custom {
                    highlight
                } else {
                    Style::new()
                },
            ));
            if has_own {
                let style = if selected == custom + 1 {
                    highlight
                } else {
                    Style::new()
                };
                items.push(Span::styled(" Remove ", style));
            }
            return draw_action_items(frame, inner, items, selected, self.pointer.position);
        }
        if action == MessageAction::ConfirmDelete {
            let prompt = if targets.len() > 1 {
                format!("Unsend {} messages for everyone?", targets.len())
            } else {
                "Unsend this message for everyone?".into()
            };
            frame.render_widget(Paragraph::new(prompt), inner);
            return Vec::new();
        }
        let actions = self.focus_actions();
        let link_count = actions
            .iter()
            .filter(|action| matches!(action, MessageAction::OpenLink(_)))
            .count();
        let selected = actions
            .iter()
            .position(|choice| *choice == action)
            .unwrap_or(0);
        let items = actions
            .into_iter()
            .enumerate()
            .map(|(index, choice)| {
                let label = match choice {
                    MessageAction::Play => " Play ",
                    MessageAction::Listen => " Listen ",
                    MessageAction::PlayWindow => " Play in window ",
                    MessageAction::OpenPost => " Open post ",
                    MessageAction::OpenStory => " Open story ",
                    MessageAction::OpenImage => " Open image ",
                    MessageAction::JumpToReply => " Jump to reply ",
                    MessageAction::Reply => " Reply ",
                    MessageAction::React => " React ",
                    MessageAction::Delete => " Delete ",
                    MessageAction::OpenInstagram => " Open Instagram ",
                    MessageAction::OpenLink(link) if link_count > 1 => {
                        return Span::styled(
                            format!(" Open link {} ", link + 1),
                            if index == selected {
                                highlight
                            } else {
                                Style::new()
                            },
                        );
                    }
                    MessageAction::OpenLink(_) => " Open link ",
                    _ => unreachable!("only top-level actions are listed"),
                };
                Span::styled(
                    label,
                    if index == selected {
                        highlight
                    } else {
                        Style::new()
                    },
                )
            })
            .collect();
        draw_action_items(frame, inner, items, selected, self.pointer.position)
    }

    fn draw_channel_search_sidebar(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        photos: &mut Photos,
        chrome: Chrome,
    ) {
        const SIDEBAR_ITEM_ROWS: u16 = 2;
        const AVATAR_WIDTH: u16 = 4;
        let search_height = if area.height >= 6 { 3 } else { 1 };
        let [search_area, list_area] =
            Layout::vertical([Constraint::Length(search_height), Constraint::Min(0)]).areas(area);
        self.pointer.sidebar = list_area;

        let matches = self.channel_matches();
        let (is_searching, error, count) = {
            let search = self
                .channel_search
                .as_ref()
                .expect("channel search is open");
            if search_height == 3 {
                let block = Block::bordered()
                    .style(chrome.panel())
                    .border_style(chrome.accent)
                    .title(Line::styled(
                        " Search chats ",
                        Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD),
                    ));
                let inner = block.inner(search_area);
                frame.render_widget(block, search_area);
                search
                    .input
                    .draw(frame, inner, "Name, @user, or text…", chrome);
            } else {
                search
                    .input
                    .draw(frame, search_area, "Search chats…", chrome);
            }
            (search.is_searching(), search.error.clone(), matches.len())
        };

        let title = if self
            .channel_search
            .as_ref()
            .is_some_and(|search| search.input.is_empty())
        {
            format!(" Chats ({count}) ")
        } else {
            format!(" Matches ({count}) ")
        };
        let list_block = Block::bordered()
            .style(chrome.panel())
            .border_style(chrome.border)
            .title(Line::styled(
                title,
                Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD),
            ));

        if matches.is_empty() {
            let inner = list_block.inner(list_area);
            frame.render_widget(list_block, list_area);
            let message = if let Some(error) = error {
                error
            } else if is_searching {
                "Searching…".into()
            } else {
                "No matching chats".into()
            };
            frame.render_widget(Paragraph::new(message).style(chrome.muted), inner);
            return;
        }

        let avatars = photos.supports_images() && list_area.width >= 20;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs() as i64);
        let inner_width = usize::from(list_area.width.saturating_sub(4));

        let mut items = Vec::with_capacity(matches.len());
        let mut avatar_ids = Vec::with_capacity(matches.len());
        for matched in &matches {
            match matched {
                ChannelMatch::Room(id) => {
                    if let Some(room) = self.rooms.iter().find(|room| room.id == *id) {
                        let name = Self::room_display_name(room, &self.usernames);
                        let time = room
                            .last_message
                            .as_deref()
                            .map(|message| format_relative_time(message.date, now))
                            .unwrap_or_default();
                        let preview = room
                            .last_message
                            .as_deref()
                            .map(last_message_preview)
                            .unwrap_or_default();
                        items.push(ListItem::new(vec![
                            sidebar_line(
                                name,
                                &time,
                                room.unread,
                                inner_width,
                                avatars,
                                chrome.accent,
                            ),
                            sidebar_preview_line(&preview, inner_width, avatars, room.unread > 0),
                        ]));
                        avatar_ids.push(
                            room.photo
                                .as_ref()
                                .map(|photo| photo.file_id)
                                .filter(|&id| id > 0),
                        );
                    }
                }
                ChannelMatch::Remote(remote) => {
                    let badge = match remote.network {
                        Network::Messenger => "FB",
                        Network::Instagram => "IG",
                        Network::Other => "",
                    };
                    let subline = remote.username.as_deref().map_or_else(
                        || {
                            if remote.kind == ConversationKind::Direct {
                                "Start DM".to_owned()
                            } else {
                                "Open chat".to_owned()
                            }
                        },
                        |name| format!("@{name}"),
                    );
                    items.push(ListItem::new(vec![
                        sidebar_line(&remote.title, badge, 0, inner_width, avatars, chrome.accent),
                        sidebar_preview_line(&subline, inner_width, avatars, false),
                    ]));
                    avatar_ids.push(None);
                }
            }
        }

        let item_count = items.len();
        let list = List::new(items)
            .block(list_block)
            .highlight_symbol("› ")
            .highlight_spacing(HighlightSpacing::Always)
            .highlight_style(chrome.selection().add_modifier(Modifier::BOLD));

        let (offset, selected_index) = {
            let search = self
                .channel_search
                .as_mut()
                .expect("channel search is open");
            search.clamp_selection(item_count, false);
            frame.render_stateful_widget(list, list_area, &mut search.selected);
            (search.selected.offset(), search.selected.selected())
        };

        let visible_items = usize::from(list_area.height.saturating_sub(2) / SIDEBAR_ITEM_ROWS);
        for (row, (match_index, photo_id)) in avatar_ids
            .into_iter()
            .enumerate()
            .skip(offset)
            .take(visible_items)
            .enumerate()
        {
            let item_y = list_area.y + 1 + row as u16 * SIDEBAR_ITEM_ROWS;
            let row_area = Rect::new(
                list_area.x + 1,
                item_y,
                list_area.width.saturating_sub(2),
                SIDEBAR_ITEM_ROWS,
            );
            self.pointer
                .targets
                .push((row_area, Hit::SearchRoom(match_index)));
            if self
                .pointer
                .position
                .is_some_and(|position| row_area.contains(position))
                && selected_index != Some(match_index)
            {
                frame
                    .buffer_mut()
                    .set_style(row_area, Style::new().bg(chrome.selected));
            }
            if avatars && let Some(file_id) = photo_id {
                photos.draw_avatar(
                    frame,
                    Rect::new(list_area.x + 3, item_y, AVATAR_WIDTH, SIDEBAR_ITEM_ROWS),
                    file_id,
                );
            }
        }
    }

    fn draw_message_search_panel(&mut self, frame: &mut Frame<'_>, area: Rect, chrome: Chrome) {
        if area.is_empty() {
            return;
        }
        let input_height = if area.height >= 3 { 3 } else { 1 };
        let [input_area, results_area] =
            Layout::vertical([Constraint::Length(input_height), Constraint::Min(0)]).areas(area);

        {
            let search = self
                .message_search
                .as_ref()
                .expect("message search is open");
            let count = search.status_label();
            if input_height >= 3 {
                let mut block = Block::bordered()
                    .style(chrome.panel())
                    .border_style(chrome.accent)
                    .title(Line::styled(
                        " Find in messages ",
                        Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD),
                    ));
                if !count.is_empty() {
                    block = block.title(Line::styled(count, chrome.muted).right_aligned());
                }
                let inner = block.inner(input_area);
                frame.render_widget(block, input_area);
                search.input.draw(
                    frame,
                    inner,
                    "Search via API… (Tab scope, Enter jump)",
                    chrome,
                );
            } else {
                search
                    .input
                    .draw(frame, input_area, "Find in messages…", chrome);
            }
        }

        if results_area.height < 3 {
            return;
        }
        self.pointer.message_search = results_area;
        let block = Block::bordered()
            .style(chrome.panel())
            .border_style(chrome.border)
            .title(Line::styled(" Matches ", chrome.muted));

        let (error, scope, hit_count) = {
            let search = self
                .message_search
                .as_ref()
                .expect("message search is open");
            (search.error.clone(), search.scope, search.results.len())
        };
        if let Some(error) = error {
            let inner = block.inner(results_area);
            frame.render_widget(block, results_area);
            frame.render_widget(Paragraph::new(error).style(chrome.muted), inner);
            return;
        }
        if hit_count == 0 {
            return;
        }

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs() as i64);
        let inner_width = usize::from(results_area.width.saturating_sub(4));
        let items: Vec<ListItem<'_>> = self
            .message_search
            .as_ref()
            .expect("message search is open")
            .results
            .iter()
            .map(|hit| {
                let time = format_relative_time(hit.date, now);
                let label = if scope == MessageSearchScope::AllChats && !hit.chat_title.is_empty() {
                    format!("{}: {}", hit.chat_title, hit.snippet)
                } else {
                    hit.snippet.clone()
                };
                ListItem::new(sidebar_line(
                    &label,
                    &time,
                    0,
                    inner_width,
                    false,
                    chrome.accent,
                ))
            })
            .collect();
        let list = List::new(items)
            .block(block)
            .highlight_symbol("› ")
            .highlight_spacing(HighlightSpacing::Always)
            .highlight_style(chrome.selection().add_modifier(Modifier::BOLD));

        let (offset, selected_index) = {
            let search = self
                .message_search
                .as_mut()
                .expect("message search is open");
            search.clamp_selection(false);
            frame.render_stateful_widget(list, results_area, &mut search.selected);
            (search.selected.offset(), search.selected.selected())
        };
        let visible_rows = usize::from(results_area.height.saturating_sub(2));
        for row in 0..visible_rows.min(hit_count.saturating_sub(offset)) {
            let match_index = offset + row;
            let row_area = Rect::new(
                results_area.x + 1,
                results_area.y + 1 + row as u16,
                results_area.width.saturating_sub(2),
                1,
            );
            self.pointer
                .targets
                .push((row_area, Hit::SearchMessage(match_index)));
            if self
                .pointer
                .position
                .is_some_and(|position| row_area.contains(position))
                && selected_index != Some(match_index)
            {
                frame
                    .buffer_mut()
                    .set_style(row_area, Style::new().bg(chrome.selected));
            }
        }
    }
}

fn sidebar_line(
    name: &str,
    time: &str,
    unread: u64,
    width: usize,
    avatar: bool,
    accent: Color,
) -> Line<'static> {
    let prefix = if avatar { "     " } else { "" };
    let count = if unread == 0 {
        String::new()
    } else {
        unread.to_string()
    };
    let max_right = width.saturating_sub(prefix.len());
    let count = if count.len() > max_right {
        ""
    } else {
        count.as_str()
    };
    let time_sep = if !time.is_empty() && !count.is_empty() {
        1
    } else {
        0
    };
    let time = if !time.is_empty() && time.len() + time_sep + count.len() + 2 <= max_right {
        time
    } else {
        ""
    };
    let time_sep = if !time.is_empty() && !count.is_empty() {
        " "
    } else {
        ""
    };
    let right_len = time.len() + time_sep.len() + count.len();
    let available = width.saturating_sub(prefix.len() + right_len);
    let name_width = available.saturating_sub(usize::from(right_len > 0));
    let (end, used) = truncate_to_width(name, name_width);
    let mut spans = vec![Span::raw(prefix)];
    let name_style = if unread > 0 {
        Style::new().add_modifier(Modifier::BOLD)
    } else {
        Style::new()
    };
    spans.push(Span::styled(name[..end].to_owned(), name_style));
    spans.push(Span::raw(" ".repeat(available - used)));
    if !time.is_empty() {
        spans.push(Span::styled(
            time.to_owned(),
            Style::new().add_modifier(Modifier::DIM),
        ));
    }
    if !time_sep.is_empty() {
        spans.push(Span::raw(time_sep));
    }
    if !count.is_empty() {
        spans.push(Span::styled(
            count.to_owned(),
            Style::new().fg(accent).add_modifier(Modifier::BOLD),
        ));
    }
    Line::from(spans)
}

fn sidebar_preview_line(preview: &str, width: usize, avatar: bool, unread: bool) -> Line<'static> {
    let prefix = if avatar { "     " } else { "" };
    let max_width = width.saturating_sub(prefix.len());
    let (end, _) = truncate_to_width(preview, max_width);
    let text = if end < preview.len() && max_width > 1 {
        let (cut, _) = truncate_to_width(preview, max_width - 1);
        format!("{}…", &preview[..cut])
    } else {
        preview[..end].to_owned()
    };
    let style = if unread {
        Style::new()
    } else {
        Style::new().add_modifier(Modifier::DIM)
    };
    Line::from(vec![Span::raw(prefix), Span::styled(text, style)])
}

fn truncate_to_width(value: &str, max_width: usize) -> (usize, usize) {
    let mut used = 0;
    let mut end = 0;
    for (index, grapheme) in value.grapheme_indices(true) {
        let next = used + Span::raw(grapheme).width();
        if next > max_width {
            break;
        }
        used = next;
        end = index + grapheme.len();
    }
    (end, used)
}

fn format_relative_time(date: i64, now: i64) -> String {
    if date <= 0 {
        return String::new();
    }
    let age = now.saturating_sub(date);
    if age < 60 {
        "now".into()
    } else if age < 3600 {
        format!("{}m", age / 60)
    } else if age < 86_400 {
        format!("{}h", age / 3600)
    } else if age < 7 * 86_400 {
        format!("{}d", age / 86_400)
    } else if age < 365 * 86_400 {
        format!("{}w", age / (7 * 86_400))
    } else {
        format!("{}y", age / (365 * 86_400))
    }
}

fn last_message_preview(message: &Message) -> String {
    let snippet = if let Some(service) = &message.service {
        clean(service, 84, false)
    } else {
        message_snippet(message)
    };
    if snippet.is_empty() {
        return String::new();
    }
    if message.outgoing {
        format!("You: {snippet}")
    } else {
        snippet
    }
}

fn draw_action_items(
    frame: &mut Frame<'_>,
    area: Rect,
    mut items: Vec<Span<'_>>,
    selected: usize,
    pointer: Option<Position>,
) -> Vec<(Rect, Hit)> {
    let mut targets = Vec::new();
    let selected_end: usize = items.iter().take(selected + 1).map(Span::width).sum();
    let width = usize::from(area.width);
    let offset = selected_end
        .saturating_sub(width)
        .min(usize::from(u16::MAX));
    let mut start = 0_usize;
    for (index, item) in items.iter_mut().enumerate() {
        let end = start + item.width();
        let left = start.saturating_sub(offset).min(width) as u16;
        let right = end.saturating_sub(offset).min(width) as u16;
        if right > left && area.height > 0 {
            let item_area = Rect::new(area.x + left, area.y, right - left, 1);
            targets.push((item_area, Hit::Action(index)));
            if pointer.is_some_and(|position| item_area.contains(position)) {
                item.style = item.style.add_modifier(Modifier::UNDERLINED);
            }
        }
        start = end;
    }
    frame.render_widget(
        Paragraph::new(Line::from(items)).scroll((0, offset as u16)),
        area,
    );
    targets
}

fn same_emoji(left: &str, right: &str) -> bool {
    let without_presentation = |ch: &char| !matches!(ch, '\u{fe0e}' | '\u{fe0f}');
    left.chars()
        .filter(without_presentation)
        .eq(right.chars().filter(without_presentation))
}

fn read_by_label(names: &[&str]) -> String {
    match names.split_last() {
        Some((last, others)) if !others.is_empty() => {
            format!("Read by {} and {last}", others.join(", "))
        }
        Some((name, _)) => format!("Read by {name}"),
        None => "Read".into(),
    }
}

fn reaction_lines(message: &Message, width: usize) -> Vec<Line<'static>> {
    let alignment = if message.outgoing {
        Alignment::Right
    } else {
        Alignment::Left
    };
    let mut lines = Vec::new();
    let mut chips = Vec::new();
    let mut used = 0;
    for reaction in &message.reactions {
        let emoji = DEFAULT_REACTIONS
            .iter()
            .copied()
            .find(|emoji| same_emoji(emoji, &reaction.emoji));
        let emoji = emoji.map_or_else(|| clean(&reaction.emoji, 32, false), str::to_owned);
        if emoji.trim().is_empty() || reaction.count == 0 {
            continue;
        }
        let style = if reaction.mine {
            Style::new().add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            Style::new()
        };
        let chip = Span::styled(format!(" {emoji} {} ", reaction.count), style);
        let size = chip.width();
        if !chips.is_empty() && used + size > width {
            lines.push(Line::from(std::mem::take(&mut chips)).alignment(alignment));
            used = 0;
        }
        chips.push(chip);
        used += size;
    }
    if !chips.is_empty() {
        lines.push(Line::from(chips).alignment(alignment));
    }
    lines
}

fn selectable(message: &Message) -> bool {
    message.id > 0 && message.service.is_none()
}

fn visible_text<'a>(message: &'a Message, preview: Option<MediaPreview<'_>>) -> &'a str {
    let text = message.text.as_str();
    if let Some(preview) = preview.filter(|preview| preview.is_story())
        && let Some((before, last)) = text.rsplit_once('\n')
        && preview.covers_link(last.trim())
    {
        return before;
    }
    text
}

fn message_snippet(message: &Message) -> String {
    let preview = MediaPreview::from_message(message);
    if let Some(preview) = preview.filter(|preview| preview.preview_only) {
        return preview.label().into();
    }
    let text = clean(visible_text(message, preview).trim(), 84, false);
    if !text.is_empty() {
        return text;
    }
    if let Some(unsupported) = &message.unsupported {
        return clean(unsupported, 84, false);
    }
    if let Some(media) = &message.media {
        return media_label(media, 40);
    }
    "Message".into()
}

fn media_label(media: &Media, limit: usize) -> String {
    if media.kind == "sticker" {
        return "[Sticker]".into();
    }
    if let Some(label) = media.audio_label() {
        if media.duration == 0 {
            return format!("[{label}]");
        }
        return format!(
            "[{label} · {}:{:02}]",
            media.duration / 60,
            media.duration % 60
        );
    }
    format!("[{}]", clean(&media.kind, limit, false))
}

fn media_clock(seconds: u32) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn voice_progress_line(progress: VoiceProgress, width: u16, outgoing: bool) -> Line<'static> {
    let total = if progress.duration == 0 {
        "--:--".into()
    } else {
        media_clock(progress.duration)
    };
    let label = format!(
        "{}/{}  {}",
        media_clock(progress.elapsed),
        total,
        progress.speed
    );
    let steps = usize::from(PROGRESS_STEPS);
    let bar_width = usize::from(width)
        .saturating_sub(label.chars().count() + 1)
        .min(steps);
    let mut spans = Vec::new();
    if let Some(filled) = progress.filled.filter(|_| bar_width > 0) {
        let filled = usize::from(filled) * bar_width / steps;
        spans.push(Span::styled(
            "━".repeat(filled),
            Style::new().fg(Color::Cyan),
        ));
        spans.push(Span::styled("─".repeat(bar_width - filled), Modifier::DIM));
        spans.push(Span::raw(" "));
    }
    spans.push(Span::raw(label));
    Line::from(spans).alignment(if outgoing {
        Alignment::Right
    } else {
        Alignment::Left
    })
}

fn wrap_lines(text: &str, width: usize) -> Vec<Line<'static>> {
    textwrap::wrap(text, width)
        .into_iter()
        .map(|line| Line::from(line.into_owned()))
        .collect()
}

fn message_bubble(
    text: &str,
    width: usize,
    outgoing: bool,
    background: Color,
    links: &[(Range<usize>, usize)],
    highlights: &[Range<usize>],
) -> Vec<BubbleRow> {
    let padding = usize::from(width >= 5);
    let text_width = (width * 3 / 4).saturating_sub(2 * padding).max(1);
    let rows = textwrap::wrap(text, text_width);
    let widest = rows
        .iter()
        .map(|row| Span::raw(row.as_ref()).width())
        .max()
        .unwrap_or_default();
    let alignment = if outgoing {
        Alignment::Right
    } else {
        Alignment::Left
    };
    let style = Style::new()
        .fg(bubble_foreground(background))
        .bg(background);
    let link_style = style.add_modifier(Modifier::UNDERLINED).fg(
        if bubble_foreground(background) == Color::Black {
            Color::Rgb(0, 49, 142)
        } else {
            Color::Rgb(142, 204, 255)
        },
    );
    let highlight_style = Style::new()
        .fg(Color::Black)
        .bg(Color::Rgb(245, 200, 76))
        .add_modifier(Modifier::BOLD);
    let mut next = 0;
    rows.into_iter()
        .map(|row| {
            let left = " ".repeat(padding);
            let right = " ".repeat(widest - Span::raw(row.as_ref()).width() + padding);
            let mut spans = vec![Span::styled(left, style)];
            let mut clickable = Vec::new();
            let row_len = row.len();
            let mut row_links = Vec::new();
            let mut row_highlights = Vec::new();
            let mut bounds = vec![0, row_len];
            if (!links.is_empty() || !highlights.is_empty())
                && let Some(found) = text[next..].find(row.as_ref())
            {
                let start = next + found;
                next = start + row_len;
                for (link, index) in links {
                    let from = link.start.saturating_sub(start);
                    let to = link.end.saturating_sub(start).min(row_len);
                    if from < to && row.is_char_boundary(from) && row.is_char_boundary(to) {
                        row_links.push((from..to, *index));
                        let start_col = padding + Span::raw(&row[..from]).width();
                        let end_col = padding + Span::raw(&row[..to]).width();
                        clickable.push((start_col as u16..end_col as u16, *index));
                        bounds.push(from);
                        bounds.push(to);
                    }
                }
                for highlight in highlights {
                    let from = highlight.start.saturating_sub(start);
                    let to = highlight.end.saturating_sub(start).min(row_len);
                    if from < to && row.is_char_boundary(from) && row.is_char_boundary(to) {
                        row_highlights.push(from..to);
                        bounds.push(from);
                        bounds.push(to);
                    }
                }
            }
            bounds.sort_unstable();
            bounds.dedup();
            for pair in bounds.windows(2) {
                let (from, to) = (pair[0], pair[1]);
                let is_link = row_links
                    .iter()
                    .any(|(range, _)| range.start <= from && to <= range.end);
                let is_highlighted = row_highlights
                    .iter()
                    .any(|range| range.start <= from && to <= range.end);
                let mut seg_style = if is_highlighted {
                    highlight_style
                } else if is_link {
                    link_style
                } else {
                    style
                };
                if is_highlighted && is_link {
                    seg_style = seg_style.add_modifier(Modifier::UNDERLINED);
                }
                spans.push(Span::styled(row[from..to].to_owned(), seg_style));
            }
            spans.push(Span::styled(right, style));
            BubbleRow {
                line: Line::from(spans).alignment(alignment),
                links: clickable,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use crate::appearance::{INCOMING_BACKGROUND, OUTGOING_BACKGROUND};
    use ratatui::{buffer::Buffer, layout::Rect, widgets::Widget};

    use super::*;

    #[test]
    fn a_wrapped_url_keeps_its_blue_clickable_spans() {
        let text = "See https://example.test/a/very/long/address now";
        let end = text.rfind(' ').unwrap();
        let rows = message_bubble(text, 22, false, INCOMING_BACKGROUND, &[(4..end, 0)], &[]);
        let blue = Color::Rgb(142, 204, 255);
        let colored = rows
            .iter()
            .flat_map(|row| row.line.spans.iter())
            .filter(|span| span.style.fg == Some(blue))
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert_eq!(colored, &text[4..end]);
        assert!(rows.iter().filter(|row| !row.links.is_empty()).count() > 1);
        assert!(
            rows.iter()
                .flat_map(|row| &row.links)
                .all(|(range, index)| range.start < range.end && *index == 0)
        );
    }

    #[test]
    fn selection_highlights_the_body_without_highlighting_sender_or_quote() {
        let chat = Chat::default();
        let message = serde_json::from_value(json!({
            "id": 2, "chat_id": 1, "outgoing": false, "text": "The reply",
            "reply_to": {"message_id": 1, "text": "The original"}
        }))
        .unwrap();
        let rows = chat.message_lines(&message, 80, ConversationKind::Other, false, true);
        assert_eq!(
            rows.iter().map(TimelineRow::highlights).collect::<Vec<_>>(),
            [false, false, true]
        );
    }

    #[test]
    fn outgoing_bubble_has_a_right_aligned_background_across_wrapped_lines() {
        let area = Rect::new(0, 0, 16, 3);
        let mut buffer = Buffer::empty(area);
        let mut lines = wrap_lines("Incoming", usize::from(area.width));
        lines.extend(
            message_bubble(
                "one two three four",
                usize::from(area.width),
                true,
                OUTGOING_BACKGROUND,
                &[],
                &[],
            )
            .into_iter()
            .map(|bubble| bubble.line),
        );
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
            date: 0,
            edited: false,
            history: false,
            deletable: false,
            text: "one two three four".into(),
            entities: Vec::new(),
            link_preview: None,
            media: None,
            reply_to: None,
            reactions: Box::default(),
            service: None,
            unsupported: None,
            state: MessageState::Sent,
        };
        let area = Rect::new(0, 0, 16, 3);
        let mut buffer = Buffer::empty(area);
        let width = usize::from(area.width);
        Paragraph::new(chat.message_text_lines(
            &message,
            width,
            ConversationKind::Other,
            false,
            true,
        ))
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
        Paragraph::new(chat.message_text_lines(
            &message,
            width,
            ConversationKind::Other,
            false,
            false,
        ))
        .render(area, &mut buffer);
        assert_eq!(buffer[(0, 0)].bg, INCOMING_BACKGROUND);

        buffer.reset();
        Paragraph::new(chat.message_text_lines(
            &message,
            width,
            ConversationKind::Direct,
            false,
            true,
        ))
        .render(area, &mut buffer);
        assert_eq!(buffer[(0, 0)].bg, INCOMING_BACKGROUND);
        assert_eq!(buffer[(1, 0)].symbol(), "o");
        assert_eq!(buffer[(0, 2)].bg, Color::Reset);
    }

    #[test]
    fn sidebar_reserves_the_right_edge_for_unread_counts() {
        let area = Rect::new(0, 0, 16, 1);
        let mut buffer = Buffer::empty(area);
        Paragraph::new(sidebar_line(
            "かな 👋 longer name",
            "5m",
            27,
            16,
            true,
            Color::Cyan,
        ))
        .render(area, &mut buffer);
        assert_eq!(buffer[(5, 0)].symbol(), "か");
        assert_eq!(buffer[(11, 0)].symbol(), "5");
        assert_eq!(buffer[(12, 0)].symbol(), "m");
        assert_eq!(buffer[(14, 0)].symbol(), "2");
        assert_eq!(buffer[(15, 0)].symbol(), "7");

        assert_eq!(format_relative_time(1000, 1030), "now");
        assert_eq!(format_relative_time(1000, 1300), "5m");
        assert_eq!(format_relative_time(1000, 1000 + 7200), "2h");
        assert_eq!(format_relative_time(1000, 1000 + 3 * 86_400), "3d");
        let preview = sidebar_preview_line("You: Hello there friend!", 16, true, false);
        assert_eq!(preview.to_string(), "     You: Hello…");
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
                code: "not_logged_in".into(),
                message: "Session expired".into(),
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
        assert!(!chat.finish_sent(
            1,
            -2,
            Message {
                id: 42,
                chat_id: 1,
                sender_id: None,
                outgoing: true,
                date: 0,
                edited: false,
                history: false,
                deletable: true,
                text: "Keep this draft".into(),
                entities: Vec::new(),
                link_preview: None,
                media: None,
                reply_to: None,
                reactions: Box::default(),
                service: None,
                unsupported: None,
                state: MessageState::Sent,
            },
        ));
        assert!(!chat.composers.contains_key(&1));
        assert_eq!(chat.history.messages[&42].text, "Keep this draft");
    }

    #[test]
    fn new_incoming_messages_jump_to_the_bottom_while_updates_leave_the_view_alone() {
        let mut chat = Chat {
            timeline: Some(1),
            editing: true,
            ..Chat::default()
        };
        let event = |id, history, edited| {
            serde_json::from_value::<helper::Event>(json!({
                "event": "message", "message": {
                    "id": id, "chat_id": 1, "outgoing": false, "text": "Message",
                    "history": history, "edited": edited,
                }
            }))
            .unwrap()
        };
        let last_visible = |chat: &mut Chat| {
            let rows = chat
                .history
                .messages
                .keys()
                .map(|&message| (LinePosition { message, row: 1 }, ()))
                .collect();
            chat.history
                .visible(rows, 3, None)
                .last()
                .unwrap()
                .0
                .message
        };
        chat.history.queued = None;
        for id in 1..=12 {
            chat.update(event(id, false, false));
        }
        assert_eq!(last_visible(&mut chat), 12);
        chat.history.scroll(true, false);
        assert_eq!(last_visible(&mut chat), 10);
        chat.update(event(12, false, true));
        chat.update(event(12, false, false));
        chat.update(event(4, true, false));
        assert_eq!(last_visible(&mut chat), 10);

        chat.composers
            .entry(1)
            .or_default()
            .paste("Keep this draft");
        chat.focus_message(10);
        chat.history_requests.push(HistoryRequest {
            id: 1,
            room: 1,
            page: Page::Before(1),
        });
        chat.update(event(13, false, false));
        assert_eq!(last_visible(&mut chat), 13);
        assert!(chat.history_requests.is_empty());
        assert!(chat.message_focus.is_none());
        assert_eq!(chat.composers[&1].message(), Some("Keep this draft"));
    }

    #[test]
    fn switching_chats_restores_cached_history_and_routes_pending_pages() {
        let message = |id, chat_id, text| -> Message {
            serde_json::from_value(json!({
                "id": id, "chat_id": chat_id, "outgoing": false, "text": text
            }))
            .unwrap()
        };
        let mut chat = Chat {
            timeline: Some(1),
            ..Chat::default()
        };
        chat.history.queued = None;
        chat.history.insert_live(message(10, 1, "Ten"));
        chat.history.insert_live(message(11, 1, "Eleven"));
        chat.history_requests.push(HistoryRequest {
            id: 7,
            room: 1,
            page: Page::Before(10),
        });

        chat.set_timeline(Some(2));
        assert!(chat.history.messages.is_empty());
        assert_eq!(chat.history.queued, Some(Page::Latest));
        assert!(
            chat.history_cache
                .get_mut(1)
                .is_some_and(|history| history.messages.len() == 2)
        );

        let request = chat.history_requests.remove(0);
        chat.finish_history(
            request,
            helper::Reply {
                id: 7,
                result: Some(json!({
                    "messages": [
                        {"id": 5, "chat_id": 1, "outgoing": false, "text": "Five"}
                    ],
                    "has_more": false
                })),
                error: None,
            },
        );

        chat.history.queued = None;
        chat.history.insert_live(message(20, 2, "Twenty"));
        chat.set_timeline(Some(1));
        assert!(chat.history.queued.is_none());
        assert!(chat.history.messages.contains_key(&5));
        assert!(chat.history.messages.contains_key(&10));
        assert!(chat.history.messages.contains_key(&11));

        chat.set_timeline(Some(2));
        assert!(chat.history.messages.contains_key(&20));
    }

    #[test]
    fn inactive_room_updates_reach_the_cached_history() {
        let mut chat = Chat {
            timeline: Some(1),
            ..Chat::default()
        };
        chat.history.queued = None;
        chat.history.insert_live(
            serde_json::from_value(json!({
                "id": 10, "chat_id": 1, "outgoing": false, "text": "Before"
            }))
            .unwrap(),
        );
        chat.set_timeline(Some(2));

        chat.update(
            serde_json::from_value(json!({
                "event": "message",
                "message": {
                    "id": 12, "chat_id": 1, "outgoing": false, "text": "While away"
                }
            }))
            .unwrap(),
        );
        chat.update(
            serde_json::from_value(json!({
                "event": "message_deleted",
                "chat_id": 1,
                "message_ids": [10]
            }))
            .unwrap(),
        );

        chat.set_timeline(Some(1));
        assert!(!chat.history.messages.contains_key(&10));
        assert_eq!(
            chat.history
                .messages
                .get(&12)
                .map(|message| message.text.as_str()),
            Some("While away")
        );
    }

    #[test]
    fn reply_selection_stays_on_the_chosen_message_when_a_new_one_arrives() {
        let room = Conversation {
            id: 1,
            network: Network::Instagram,
            title: "Alice".into(),
            kind: ConversationKind::Direct,
            user_id: None,
            nickname: None,
            photo: None,
            outgoing_bubble_color: None,
            order: 0,
            encrypted: false,
            unread: 0,
            read_outbox: 0,
            readers: HashMap::new(),
            last_message: None,
        };
        let mut chat = Chat {
            rooms: vec![room],
            timeline: Some(1),
            editing: true,
            ..Chat::default()
        };
        for id in [11, 12] {
            let message = serde_json::from_value(json!({
                "id": id, "chat_id": 1, "outgoing": false, "text": format!("Message {id}")
            }))
            .unwrap();
            chat.history.insert_live(message);
        }
        chat.focus_visible_message();
        chat.history.insert_live(
            serde_json::from_value(json!({
                "id": 13, "chat_id": 1, "outgoing": false, "text": "New message"
            }))
            .unwrap(),
        );
        let id = chat.message_focus.as_ref().unwrap().id;
        chat.reply_to_message(id);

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
        let lines = chat.message_text_lines(&reply, 36, ConversationKind::Direct, false, true);

        assert_eq!(lines[0].spans[0].content, "↪ Can you make it?");
        assert_eq!(lines[0].alignment, Some(Alignment::Right));
        assert_eq!(lines[1].spans[1].content, "Yes");
    }

    #[test]
    fn a_reel_only_message_has_actions_and_no_text_bubble() {
        let url = "https://www.instagram.com/reel/ABC123/?igsh=abc";
        let mut message: Message = serde_json::from_value(json!({
            "id": 20, "chat_id": 1, "outgoing": true, "deletable": true, "text": url,
            "link_preview": {"url": url, "title": "Shared reel", "image": {"file_id": 12}}
        }))
        .unwrap();
        let mut chat = Chat::default();
        assert!(
            chat.message_text_lines(&message, 80, ConversationKind::Direct, false, true)
                .is_empty()
        );
        assert_eq!(message_snippet(&message), "Reel");

        message.text = format!("{url} This is worth watching");
        let lines = chat.message_text_lines(&message, 80, ConversationKind::Direct, false, true);
        assert!(
            lines
                .iter()
                .any(|line| line.to_string().contains("worth watching"))
        );
        chat.history.insert_live(message);
        assert!(
            chat.message_actions(20)
                == [
                    MessageAction::Play,
                    MessageAction::Reply,
                    MessageAction::React,
                    MessageAction::Delete,
                    MessageAction::OpenInstagram,
                ]
        );
    }

    #[test]
    fn a_shared_post_opens_in_the_viewer_and_keeps_message_actions() {
        let url = "https://www.instagram.com/p/ABC123/?img_index=2";
        let mut message: Message = serde_json::from_value(json!({
            "id": 20, "chat_id": 1, "outgoing": true, "deletable": true, "text": url
        }))
        .unwrap();
        let mut chat = Chat::default();
        assert!(
            chat.message_text_lines(&message, 80, ConversationKind::Direct, false, true)
                .is_empty()
        );
        assert_eq!(message_snippet(&message), "Post");

        message.text = format!("Look at the second slide {url}");
        let lines = chat.message_text_lines(&message, 80, ConversationKind::Direct, false, true);
        assert!(
            lines
                .iter()
                .any(|line| line.to_string().contains("second slide"))
        );
        chat.history.insert_live(message);
        assert!(
            chat.message_actions(20)
                == [
                    MessageAction::OpenPost,
                    MessageAction::Reply,
                    MessageAction::React,
                    MessageAction::Delete,
                    MessageAction::OpenInstagram,
                ]
        );
    }

    #[test]
    fn a_story_reply_shows_clean_text_a_story_preview_and_open_story_action() {
        let url =
            "https://www.instagram.com/stories/maya.lens/3400000000000000099/?reel_id=200200200";
        let message: Message = serde_json::from_value(json!({
            "id": 21,
            "chat_id": 1,
            "outgoing": false,
            "text": format!("Haha no way!\n{url}"),
            "link_preview": {
                "url": url,
                "title": "Replied to your story",
                "image": {"file_id": 42}
            }
        }))
        .unwrap();
        let preview = MediaPreview::from_message(&message).expect("story preview");
        assert!(preview.is_story());
        assert!(!preview.preview_only);
        assert_eq!(preview.label(), "Story");
        assert_eq!(message_snippet(&message), "Haha no way!");

        let mut chat = Chat::default();
        let lines = chat.message_text_lines(&message, 80, ConversationKind::Direct, false, true);
        let rendered: String = lines.iter().map(ToString::to_string).collect();
        assert!(rendered.contains("Haha no way!"));
        assert!(!rendered.contains("instagram.com/stories"));

        chat.history.insert_live(message);
        assert!(
            chat.message_actions(21)
                == [
                    MessageAction::OpenStory,
                    MessageAction::Reply,
                    MessageAction::React,
                    MessageAction::OpenInstagram,
                ]
        );
    }

    #[test]
    fn a_chat_photo_opens_from_message_actions_when_kitty_is_available() {
        let mut chat = Chat {
            kitty_graphics: true,
            ..Chat::default()
        };
        for (id, view_once) in [(20, false), (21, true)] {
            let message = serde_json::from_value(json!({
                "id": id, "chat_id": 1, "outgoing": false,
                "media": {"kind": "photo", "file_id": 12, "view_once": view_once}
            }))
            .unwrap();
            chat.history.insert_live(message);
        }

        assert!(chat.message_actions(20)[0] == MessageAction::OpenImage);
        assert!(!chat.message_actions(21).contains(&MessageAction::OpenImage));
        chat.kitty_graphics = false;
        assert!(!chat.message_actions(20).contains(&MessageAction::OpenImage));
    }

    #[test]
    fn voice_messages_show_duration_and_open_the_listen_action() {
        let mut chat = Chat::default();
        let message = serde_json::from_value(json!({
            "id": 20, "chat_id": 1, "outgoing": false,
            "media": {"kind": "voice", "file_id": 12, "duration": 65}
        }))
        .unwrap();
        assert_eq!(message_snippet(&message), "[Voice message · 1:05]");
        chat.history.insert_live(message);
        assert!(chat.message_actions(20)[0] == MessageAction::Listen);

        chat.history
            .messages
            .get_mut(&20)
            .unwrap()
            .media
            .as_mut()
            .unwrap()
            .view_once = true;
        assert!(!chat.message_actions(20).contains(&MessageAction::Listen));
    }

    #[test]
    fn voice_progress_shows_elapsed_time_and_speed_with_or_without_room_for_a_bar() {
        let progress = VoiceProgress {
            message_id: 20,
            elapsed: 5,
            duration: 10,
            filled: Some(PROGRESS_STEPS / 2),
            speed: "1.5×",
        };
        let line = voice_progress_line(progress, 40, true);
        assert_eq!(line.alignment, Some(Alignment::Right));
        assert_eq!(line.to_string(), "━━━━━━────── 0:05/0:10  1.5×");
        let line = voice_progress_line(progress, 15, false);
        assert_eq!(line.to_string(), "0:05/0:10  1.5×");
    }

    #[test]
    fn chats_interleave_by_recency_without_changing_the_selected_chat() {
        let mut chat = Chat::default();
        let chat_event = |id, network, order| {
            serde_json::from_value(json!({
                "event": "chat",
                "chat": {"id": id, "network": network, "title": "Room", "kind": "dm", "order": order}
            }))
            .unwrap()
        };
        let room_ids = |chat: &Chat| chat.rooms.iter().map(|room| room.id).collect::<Vec<_>>();

        for (id, network, order) in [
            (1, "messenger", 40),
            (2, "messenger", 20),
            (3, "instagram", 30),
            (4, "instagram", 10),
        ] {
            chat.update(chat_event(id, network, order));
        }
        assert_eq!(room_ids(&chat), [1, 3, 2, 4]);
        chat.selected.select(Some(1));

        chat.update(chat_event(4, "instagram", 50));
        assert_eq!(room_ids(&chat), [4, 1, 3, 2]);
        assert_eq!(chat.selected_room(), Some(3));
    }

    #[test]
    fn unread_navigation_wraps_and_uses_the_helpers_latest_count() {
        let mut chat = Chat::default();
        for (id, unread) in [(1, 2), (2, 0), (3, 5)] {
            let event = serde_json::from_value(json!({
                "event": "chat",
                "chat": {"id": id, "network": "instagram", "title": "Room", "kind": "dm", "unread": unread}
            }))
            .unwrap();
            chat.update(event);
        }

        assert_eq!(chat.selected_room(), Some(1));
        chat.select_unread(false);
        assert_eq!(chat.selected_room(), Some(3));
        chat.select_unread(false);
        assert_eq!(chat.selected_room(), Some(1));
        chat.select_unread(true);
        assert_eq!(chat.selected_room(), Some(3));

        let outbox =
            serde_json::from_value(json!({"event": "read", "chat_id": 3, "outbox": 42})).unwrap();
        assert!(!chat.update(outbox));
        assert_eq!(chat.rooms[2].unread, 5);
        let inbox = serde_json::from_value(json!({
            "event": "read", "chat_id": 3, "inbox": 43, "unread": 0
        }))
        .unwrap();
        assert!(chat.update(inbox));
        assert_eq!(chat.selected_room(), Some(3));

        chat.select_unread(false);
        assert_eq!(chat.selected_room(), Some(1));
        chat.update(helper::Event::Read {
            chat_id: 1,
            unread: Some(0),
            outbox: None,
        });
        chat.select_room(1);
        chat.select_unread(false);
        assert_eq!(chat.selected_room(), Some(2));
    }

    #[test]
    fn outgoing_markers_follow_the_read_position_without_reverting_on_stale_updates() {
        let mut chat = Chat {
            timeline: Some(1),
            ..Chat::default()
        };
        let snapshot = |read_outbox| {
            serde_json::from_value(json!({
                "event": "chat",
                "chat": {"id": 1, "network": "messenger", "title": "Room", "kind": "dm", "read_outbox": read_outbox}
            }))
            .unwrap()
        };
        let message = |id, outgoing, state| {
            serde_json::from_value(
                json!({"id": id, "chat_id": 1, "outgoing": outgoing, "state": state}),
            )
            .unwrap()
        };
        for (id, outgoing, state) in [
            (7, true, "sent"),
            (8, true, "sent"),
            (9, false, "sent"),
            (10, true, "sent"),
            (11, true, "sent"),
            (12, true, "pending"),
        ] {
            chat.history.insert_live(message(id, outgoing, state));
        }
        chat.update(snapshot(10));
        assert_eq!(
            chat.history.delivery_markers(chat.rooms[0].read_outbox),
            (Some(11), Some(10))
        );
        assert_eq!(chat.history.delivery_markers(9), (Some(11), Some(8)));

        assert!(chat.update(helper::Event::Read {
            chat_id: 1,
            unread: None,
            outbox: Some(11)
        }));
        assert!(!chat.update(helper::Event::Read {
            chat_id: 1,
            unread: None,
            outbox: Some(10)
        }));
        chat.update(snapshot(10));
        assert_eq!(
            chat.history.delivery_markers(chat.rooms[0].read_outbox),
            (None, Some(11))
        );
    }

    #[test]
    fn named_receipts_group_readers_on_the_latest_outgoing_message_they_read() {
        let mut chat = Chat {
            timeline: Some(1),
            users: HashMap::from([
                (1, "John Doe".into()),
                (2, "Jan Kowalski".into()),
                (3, "Marie Curie".into()),
            ]),
            ..Chat::default()
        };
        let snapshot = |marie| {
            serde_json::from_value(json!({
            "event": "chat", "chat": {"id": 1, "network": "messenger", "title": "Group", "kind": "group",
                "readers": {"1": 12, "2": 13, "3": marie, "4": 12}}
        })).unwrap()
        };
        for (id, outgoing) in [(10, true), (12, true), (13, false), (14, true)] {
            chat.history.insert_live(
                serde_json::from_value(json!({
                    "id": id, "chat_id": 1, "outgoing": outgoing, "text": "Message"
                }))
                .unwrap(),
            );
        }
        chat.update(snapshot(10));
        let markers = chat.named_receipts(chat.current_room().unwrap());
        assert_eq!(
            read_by_label(&markers[&12]),
            "Read by Jan Kowalski and John Doe"
        );
        assert_eq!(read_by_label(&markers[&10]), "Read by Marie Curie");
        assert!(!markers.contains_key(&13));

        chat.update(snapshot(14));
        let markers = chat.named_receipts(chat.current_room().unwrap());
        assert_eq!(read_by_label(&markers[&14]), "Read by Marie Curie");
        assert!(!markers.contains_key(&10));
    }

    #[test]
    fn reactions_display_counts_and_distinguish_the_owners_emoji() {
        let message = serde_json::from_value(json!({
            "id": 20, "chat_id": 1, "outgoing": true, "text": "Great",
            "reactions": [
                {"emoji": "❤", "count": 3, "mine": true},
                {"emoji": "😂", "count": 2, "mine": false}
            ]
        }))
        .unwrap();
        let lines = reaction_lines(&message, 7);

        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].alignment, Some(Alignment::Right));
        assert_eq!(lines[0].spans[0].content, " ❤️ 3 ");
        assert!(
            lines[0].spans[0]
                .style
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );
        assert_eq!(lines[1].spans[0].content, " 😂 2 ");
        assert!(
            !lines[1].spans[0]
                .style
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );
        assert!(same_emoji("❤️", "❤"));
    }

    #[test]
    fn toggling_sidebar_expands_conversation_to_full_width_and_restores_split() {
        let dir = tempfile::tempdir().unwrap();
        let mut photos = Photos::new(dir.path().to_path_buf());
        let mut shared_media = SharedMedia::new(dir.path().to_path_buf());
        let clipboard = Clipboard::default();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();

        let room = Conversation {
            id: 1,
            network: Network::Messenger,
            title: "Alice".into(),
            kind: ConversationKind::Direct,
            user_id: Some(2),
            nickname: None,
            photo: None,
            outgoing_bubble_color: None,
            order: 1,
            encrypted: false,
            unread: 0,
            read_outbox: 0,
            readers: HashMap::new(),
            last_message: None,
        };
        let mut chat = Chat {
            rooms: vec![room],
            timeline: Some(1),
            ..Chat::default()
        };
        chat.selected.select(Some(0));

        terminal
            .draw(|frame| chat.draw(frame, &mut photos, &mut shared_media, &clipboard))
            .unwrap();
        assert!(chat.pointer.sidebar.width > 0);
        assert!(chat.pointer.timeline.width < 80);

        chat.toggle_sidebar();
        assert!(chat.sidebar_hidden);
        assert!(chat.editing);
        terminal
            .draw(|frame| chat.draw(frame, &mut photos, &mut shared_media, &clipboard))
            .unwrap();
        assert_eq!(chat.pointer.sidebar, Rect::default());
        assert_eq!(chat.pointer.timeline.width, 80);

        chat.toggle_sidebar();
        assert!(!chat.sidebar_hidden);
        terminal
            .draw(|frame| chat.draw(frame, &mut photos, &mut shared_media, &clipboard))
            .unwrap();
        assert!(chat.pointer.sidebar.width > 0);
        assert!(chat.pointer.timeline.width < 80);
    }

    #[test]
    fn jumping_to_loaded_reply_focuses_the_original_message() {
        let mut chat = Chat {
            timeline: Some(1),
            ..Chat::default()
        };
        for value in [
            json!({"id": 10, "chat_id": 1, "outgoing": false, "text": "Original"}),
            json!({
                "id": 11,
                "chat_id": 1,
                "outgoing": true,
                "text": "Reply",
                "reply_to": {"message_id": 10, "text": "Original"}
            }),
            json!({
                "id": 12,
                "chat_id": 1,
                "outgoing": false,
                "text": "Unlinked reply",
                "reply_to": {"text": "Someone"}
            }),
        ] {
            chat.history
                .insert_live(serde_json::from_value(value).unwrap());
        }

        assert!(
            chat.message_actions(11)
                .contains(&MessageAction::JumpToReply)
        );
        assert!(
            !chat
                .message_actions(10)
                .contains(&MessageAction::JumpToReply)
        );
        assert!(
            !chat
                .message_actions(12)
                .contains(&MessageAction::JumpToReply)
        );

        chat.focus_message(11);
        chat.jump_to_message(11, 10);
        assert_eq!(chat.message_focus.as_ref().map(|focus| focus.id), Some(10));
        assert!(chat.message_focus.as_ref().unwrap().jumping_to.is_none());
    }

    #[test]
    fn jumping_to_older_reply_pages_history_and_focuses_target() {
        let mut chat = Chat {
            timeline: Some(1),
            ..Chat::default()
        };
        chat.history.queued = None;
        chat.history.accept_page(
            1,
            Page::Latest,
            serde_json::from_value(json!({
                "messages": [
                    {
                        "id": 25,
                        "chat_id": 1,
                        "outgoing": true,
                        "text": "Replying to older",
                        "reply_to": {"message_id": 5, "text": "Older original"}
                    }
                ],
                "has_more": true
            }))
            .unwrap(),
        );

        chat.focus_message(25);
        chat.jump_to_message(25, 5);
        assert!(chat.history.queued == Some(Page::Before(25)));
        assert_eq!(
            chat.message_focus
                .as_ref()
                .and_then(|focus| focus.jumping_to),
            Some(JumpTarget {
                target: 5,
                older: true,
                remaining_pages: MAX_JUMP_PAGES,
            })
        );

        let page = chat.history.queued.take().unwrap();
        chat.finish_history(
            HistoryRequest {
                id: 1,
                room: 1,
                page,
            },
            helper::Reply {
                id: 1,
                result: Some(json!({
                    "messages": [
                        {"id": 5, "chat_id": 1, "outgoing": false, "text": "Older original"}
                    ],
                    "has_more": false
                })),
                error: None,
            },
        );
        assert_eq!(chat.message_focus.as_ref().map(|focus| focus.id), Some(5));
        assert!(chat.message_focus.as_ref().unwrap().jumping_to.is_none());
        assert!(chat.history.queued.is_none());
    }

    #[test]
    fn jumping_to_missing_reply_in_loaded_range_shows_feedback_without_paging() {
        let mut chat = Chat {
            timeline: Some(1),
            ..Chat::default()
        };
        chat.history.queued = None;
        for value in [
            json!({"id": 10, "chat_id": 1, "outgoing": false, "text": "Earlier"}),
            json!({
                "id": 15,
                "chat_id": 1,
                "outgoing": true,
                "text": "Reply to deleted",
                "reply_to": {"message_id": 12, "text": "Deleted"}
            }),
        ] {
            chat.history
                .insert_live(serde_json::from_value(value).unwrap());
        }

        chat.focus_message(15);
        chat.jump_to_message(15, 12);
        assert!(chat.history.queued.is_none());
        let focus = chat.message_focus.as_ref().unwrap();
        assert_eq!(focus.id, 15);
        assert!(focus.jumping_to.is_none());
        assert_eq!(
            focus.feedback.as_deref(),
            Some("Replied message is not available")
        );
    }

    #[test]
    fn channel_search_filters_local_rooms_and_deduplicates_remote_hits() {
        let mut chat = Chat::default();
        for event in [
            json!({
                "event": "chat",
                "chat": {
                    "id": 8,
                    "network": "messenger",
                    "title": "Alice Example",
                    "kind": "dm",
                    "user_id": 2,
                    "order": 100,
                    "last_message": {"id": 1, "chat_id": 8, "outgoing": false, "text": "See you at coffee"}
                }
            }),
            json!({
                "event": "chat",
                "chat": {
                    "id": 9,
                    "network": "messenger",
                    "title": "Weekend Trip",
                    "kind": "group",
                    "order": 90,
                    "nickname": "Climbing crew"
                }
            }),
            json!({
                "event": "chat",
                "chat": {
                    "id": 22,
                    "network": "instagram",
                    "title": "Maya Lopez",
                    "kind": "dm",
                    "user_id": 15,
                    "order": 80
                }
            }),
        ] {
            chat.update(serde_json::from_value(event).unwrap());
        }
        chat.usernames.insert(15, "maya.lens".into());

        chat.open_channel_search();
        assert_eq!(chat.channel_matches().len(), 3);

        chat.paste_channel_search("coffee");
        assert_eq!(chat.channel_matches(), vec![ChannelMatch::Room(8)]);

        chat.message_search = None;
        if let Some(search) = &mut chat.channel_search {
            search
                .input
                .edit(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
            search.on_query_changed();
        }
        chat.paste_channel_search("lens");
        assert_eq!(chat.channel_matches(), vec![ChannelMatch::Room(22)]);

        if let Some(search) = &mut chat.channel_search {
            search
                .input
                .edit(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
            search.on_query_changed();
        }
        chat.paste_channel_search("nakamura");
        {
            let search = chat.channel_search.as_mut().unwrap();
            search.remote_query = "nakamura".into();
            search.pending_requests = vec![(50, Network::Messenger, "nakamura".into())];
        }
        let reply = helper::Reply {
            id: 50,
            result: Some(json!({
                "results": [
                    {"chat_id": 8, "user_id": 2, "title": "Alice Example", "kind": "dm"},
                    {"user_id": 6, "title": "Eve Nakamura", "username": "eve.nakamura", "kind": "dm"}
                ]
            })),
            error: None,
        };
        assert_eq!(chat.handle_search_reply(&reply), Some(false));
        let matches = chat.channel_matches();
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0], ChannelMatch::Room(8));
        assert!(matches!(
            &matches[1],
            ChannelMatch::Remote(remote) if remote.user_id == Some(6) && remote.title == "Eve Nakamura"
        ));

        let remote_candidate = match &matches[1] {
            ChannelMatch::Remote(remote) => remote.clone(),
            ChannelMatch::Room(_) => unreachable!(),
        };
        if let Some(search) = &mut chat.channel_search {
            search.opening_dm = Some((51, remote_candidate));
        }
        let open_reply = helper::Reply {
            id: 51,
            result: Some(json!({"chat_id": 48})),
            error: None,
        };
        assert_eq!(chat.handle_search_reply(&open_reply), Some(true));
        assert!(chat.channel_search.is_none());
        assert_eq!(chat.selected_room(), Some(48));
        assert!(
            chat.rooms
                .iter()
                .any(|room| room.id == 48 && room.title == "Eve Nakamura")
        );
    }

    #[test]
    fn api_message_search_caches_steps_and_jumps_around_hit() {
        let mut chat = Chat {
            timeline: Some(1),
            ..Chat::default()
        };
        chat.update(
            serde_json::from_value(json!({
                "event": "chat",
                "chat": {"id": 1, "network": "messenger", "title": "Project", "kind": "group"}
            }))
            .unwrap(),
        );
        chat.history.queued = None;
        chat.history.insert_live(
            serde_json::from_value(json!({
                "id": 25, "chat_id": 1, "outgoing": false, "text": "Latest chatter"
            }))
            .unwrap(),
        );

        chat.open_message_search();
        if let Some(search) = &mut chat.message_search {
            search.input.paste("coffee");
            search.result_query = "coffee".into();
            search.pending_requests =
                vec![(70, None, "coffee".into(), MessageSearchScope::CurrentChat)];
        }
        let search_reply = helper::Reply {
            id: 70,
            result: Some(json!({
                "results": [
                    {
                        "chat_id": 1,
                        "chat_title": "Project",
                        "message_id": 5,
                        "net_message_id": "mid.$old",
                        "date": 1700000000,
                        "timestamp_ms": 1700000000000i64,
                        "snippet": "Old coffee plan"
                    },
                    {
                        "chat_id": 1,
                        "chat_title": "Project",
                        "message_id": 25,
                        "date": 1700000010,
                        "timestamp_ms": 1700000010000i64,
                        "snippet": "Coffee update"
                    }
                ]
            })),
            error: None,
        };
        assert_eq!(chat.handle_search_reply(&search_reply), Some(false));
        {
            let search = chat.message_search.as_ref().unwrap();
            assert_eq!(search.results.len(), 2);
            assert_eq!(search.results[0].message_id, Some(25));
            assert_eq!(search.results[1].message_id, Some(5));
            assert_eq!(search.status_label(), " This chat · 1/2 ");
        }
        assert_eq!(
            chat.search_cache
                .get_messages(Some(1), None, "COFFEE")
                .unwrap()
                .len(),
            2
        );

        if let Some(search) = &mut chat.message_search {
            search.select_step(1);
            let hit = search.selected_hit().cloned().unwrap();
            search.jumping = Some((71, hit));
        }
        let jump_reply = helper::Reply {
            id: 71,
            result: Some(json!({
                "messages": [
                    {"id": 4, "chat_id": 1, "outgoing": false, "text": "Before"},
                    {"id": 5, "chat_id": 1, "outgoing": false, "text": "Old coffee plan"}
                ],
                "has_more": true,
                "has_newer": true,
                "backup_more": false,
                "target_id": 5
            })),
            error: None,
        };
        assert_eq!(chat.handle_search_reply(&jump_reply), Some(false));
        assert!(chat.message_search.is_none());
        assert_eq!(chat.message_focus.as_ref().map(|focus| focus.id), Some(5));
        assert!(chat.history.has_older());
        assert!(chat.history.has_newer());
    }

    #[test]
    fn range_selection_extends_and_finishes_before_individual_toggles() {
        let mut chat = Chat {
            timeline: Some(1),
            ..Chat::default()
        };
        chat.history.queued = None;
        for id in [10, 11, 12, 13] {
            chat.history.insert_live(
                serde_json::from_value(json!({
                    "id": id, "chat_id": 1, "outgoing": id != 11, "deletable": true, "text": "Message"
                }))
                .unwrap(),
            );
        }
        chat.focus_message(12);
        chat.toggle_selection(12);
        assert_eq!(chat.focus_targets(), [12]);
        assert_eq!(
            chat.message_focus.as_ref().unwrap().selection_anchor,
            Some(12)
        );

        chat.move_message(true);
        assert_eq!(chat.message_focus.as_ref().unwrap().id, 11);
        assert_eq!(chat.focus_targets(), [11, 12]);
        chat.move_message(true);
        assert_eq!(chat.message_focus.as_ref().unwrap().id, 10);
        assert_eq!(chat.focus_targets(), [10, 11, 12]);

        chat.move_message(false);
        assert_eq!(chat.focus_targets(), [11, 12]);
        chat.move_message(false);
        assert_eq!(chat.focus_targets(), [12]);
        chat.move_message(false);
        assert_eq!(chat.message_focus.as_ref().unwrap().id, 13);
        assert_eq!(chat.focus_targets(), [12, 13]);

        chat.toggle_selection(13);
        assert_eq!(chat.message_focus.as_ref().unwrap().selection_anchor, None);
        assert_eq!(chat.focus_targets(), [12, 13]);

        chat.move_message(true);
        assert_eq!(chat.message_focus.as_ref().unwrap().id, 12);
        assert_eq!(chat.focus_targets(), [12, 13]);
        chat.move_message(true);
        assert_eq!(chat.message_focus.as_ref().unwrap().id, 11);
        chat.toggle_selection(11);
        assert_eq!(chat.focus_targets(), [11, 12, 13]);
        chat.toggle_selection(11);
        assert_eq!(chat.focus_targets(), [12, 13]);

        chat.clear_message_focus();
        assert!(chat.message_focus.is_none());
    }

    #[test]
    fn selection_actions_require_every_target_to_be_deletable() {
        let mut chat = Chat {
            timeline: Some(1),
            ..Chat::default()
        };
        chat.history.queued = None;
        for value in [
            json!({"id": 10, "chat_id": 1, "outgoing": true, "deletable": true, "text": "One"}),
            json!({"id": 11, "chat_id": 1, "outgoing": true, "deletable": true, "text": "Two"}),
            json!({"id": 12, "chat_id": 1, "outgoing": false, "text": "Three"}),
        ] {
            chat.history
                .insert_live(serde_json::from_value(value).unwrap());
        }
        chat.focus_message(10);
        chat.toggle_selection(10);
        assert_eq!(
            chat.focus_actions(),
            [MessageAction::React, MessageAction::Delete]
        );

        chat.move_message(false);
        chat.toggle_selection(11);
        assert_eq!(chat.focus_targets(), [10, 11]);
        assert_eq!(
            chat.focus_actions(),
            [MessageAction::React, MessageAction::Delete]
        );

        chat.move_message(false);
        chat.toggle_selection(12);
        assert_eq!(chat.focus_targets(), [10, 11, 12]);
        assert_eq!(chat.focus_actions(), [MessageAction::React]);
    }

    #[test]
    fn deleting_a_selected_message_prunes_the_selection_and_clears_removed_focus() {
        let mut chat = Chat {
            timeline: Some(1),
            ..Chat::default()
        };
        chat.history.queued = None;
        for id in [10, 11] {
            chat.history.insert_live(
                serde_json::from_value(json!({
                    "id": id, "chat_id": 1, "outgoing": true, "deletable": true, "text": "Message"
                }))
                .unwrap(),
            );
        }
        chat.focus_message(10);
        chat.toggle_selection(10);
        chat.move_message(false);
        chat.toggle_selection(11);
        chat.move_message(true);
        assert_eq!(chat.message_focus.as_ref().unwrap().id, 10);
        assert_eq!(chat.focus_targets(), [10, 11]);

        assert!(chat.update(helper::Event::MessageDeleted {
            chat_id: 1,
            message_ids: vec![11],
        }));
        assert_eq!(chat.focus_targets(), [10]);
        assert!(!chat.history.messages.contains_key(&11));

        assert!(chat.update(helper::Event::MessageDeleted {
            chat_id: 1,
            message_ids: vec![10],
        }));
        assert!(chat.message_focus.is_none());
    }

    #[test]
    fn multi_message_reactions_track_common_ownership_and_removal() {
        let mut chat = Chat::default();
        for value in [
            json!({
                "id": 10, "chat_id": 1, "outgoing": false, "text": "One",
                "reactions": [{"emoji": "❤", "count": 1, "mine": true}]
            }),
            json!({
                "id": 11, "chat_id": 1, "outgoing": false, "text": "Two",
                "reactions": [{"emoji": "❤️", "count": 1, "mine": true}]
            }),
            json!({"id": 12, "chat_id": 1, "outgoing": false, "text": "Three"}),
        ] {
            chat.history
                .insert_live(serde_json::from_value(value).unwrap());
        }
        assert_eq!(chat.common_own_reaction(&[10, 11]), Some("❤"));
        assert_eq!(chat.common_own_reaction(&[10, 12]), None);
        assert!(chat.targets_have_own_reaction(&[10, 12]));
        assert!(!chat.targets_have_own_reaction(&[12]));

        let palette = chat.appearance.reactions.len();
        assert_eq!(chat.reaction_choice_count_for(&[10, 11]), palette + 2);
        assert_eq!(chat.reaction_choice_count_for(&[12]), palette + 1);
    }

    #[test]
    fn message_bubble_highlights_matches_without_breaking_links() {
        let text = "Check https://example.test/coffee now";
        let url_start = text.find("https").unwrap();
        let url_end = text.find(" now").unwrap();
        let highlights = find_match_ranges(text, "coffee");
        let rows = message_bubble(
            text,
            60,
            false,
            INCOMING_BACKGROUND,
            &[(url_start..url_end, 0)],
            &highlights,
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].links.len(), 1);
        let highlighted: String = rows[0]
            .line
            .spans
            .iter()
            .filter(|span| span.style.bg == Some(Color::Rgb(245, 200, 76)))
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(highlighted, "coffee");
        assert!(
            rows[0]
                .line
                .spans
                .iter()
                .find(|span| span.content.as_ref() == "coffee")
                .unwrap()
                .style
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );
    }
}
