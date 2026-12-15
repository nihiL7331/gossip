use std::{
    collections::HashMap,
    env, io,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use futures_util::StreamExt;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use tokio::{
    io::AsyncWriteExt,
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};
use tokio_util::codec::{FramedRead, LinesCodec};

const MAX_FRAME: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    Messenger,
    Instagram,
    #[serde(other)]
    Other,
}

impl Network {
    pub fn name(self) -> &'static str {
        match self {
            Self::Messenger => "messenger",
            Self::Instagram => "instagram",
            Self::Other => "other",
        }
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountState {
    Ready,
    LoggedOut,
    Connecting,
    Error,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupState {
    None,
    Locked,
    Restored,
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
pub struct Conversation {
    pub id: i64,
    pub network: Network,
    pub title: String,
    pub kind: ConversationKind,
    pub user_id: Option<i64>,
    pub nickname: Option<String>,
    pub photo: Option<Thumbnail>,
    pub outgoing_bubble_color: Option<i64>,
    #[serde(default)]
    pub order: i64,
    #[serde(default)]
    pub encrypted: bool,
    #[serde(default)]
    pub unread: u64,
    #[serde(default)]
    pub read_outbox: i64,
    #[serde(default, deserialize_with = "reader_positions")]
    pub readers: HashMap<i64, i64>,
    pub last_message: Option<Box<Message>>,
}

fn reader_positions<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<HashMap<i64, i64>, D::Error> {
    // Tagged events buffer JSON object keys as strings before deserializing a chat.
    Ok(HashMap::<String, i64>::deserialize(deserializer)?
        .into_iter()
        .filter_map(|(id, position)| id.parse().ok().map(|id| (id, position)))
        .collect())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum ConversationKind {
    #[serde(rename = "dm")]
    Direct,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
pub struct Message {
    pub id: i64,
    pub chat_id: i64,
    pub sender_id: Option<i64>,
    pub outgoing: bool,
    #[serde(default)]
    pub date: i64,
    #[serde(default)]
    pub edited: bool,
    #[serde(default)]
    pub history: bool,
    #[serde(default)]
    pub deletable: bool,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub entities: Vec<LinkEntity>,
    pub link_preview: Option<Box<LinkPreview>>,
    pub media: Option<Media>,
    pub reply_to: Option<Box<MessageReply>>,
    #[serde(default)]
    pub reactions: Box<[Reaction]>,
    pub service: Option<String>,
    pub unsupported: Option<String>,
    #[serde(default)]
    pub state: MessageState,
}

#[derive(Deserialize)]
pub struct MessageReply {
    pub message_id: Option<i64>,
    pub sender_id: Option<i64>,
    #[serde(default)]
    pub text: String,
}

#[derive(Deserialize)]
pub struct Reaction {
    pub emoji: String,
    pub count: u32,
    pub mine: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageState {
    #[default]
    Sent,
    Pending,
    Failed,
}

#[derive(Deserialize)]
pub struct Media {
    pub kind: String,
    pub mime: Option<String>,
    #[serde(default)]
    pub file_id: i32,
    pub thumbnail: Option<Thumbnail>,
    #[serde(default)]
    pub view_once: bool,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub duration: u32,
    #[serde(default)]
    pub audio: i32,
}

impl Media {
    pub fn image_title(&self) -> Option<&'static str> {
        match self.kind.as_str() {
            "photo" => Some("Image"),
            "sticker" => Some("Sticker"),
            _ => None,
        }
    }

    pub fn audio_label(&self) -> Option<&'static str> {
        match self.kind.as_str() {
            "voice" => Some("Voice message"),
            "audio" => Some("Audio"),
            _ => None,
        }
    }

    pub fn audio_file(&self) -> Option<i32> {
        (self.audio_label().is_some() && self.file_id > 0 && !self.view_once)
            .then_some(self.file_id)
    }
}

#[derive(Deserialize)]
pub struct LinkEntity {
    #[serde(rename = "type")]
    pub kind: String,
    pub url: Option<String>,
    pub offset: Option<i64>,
    pub length: Option<i64>,
}

#[derive(Deserialize)]
pub struct LinkPreview {
    pub url: String,
    #[serde(default)]
    pub title: String,
    pub image: Option<Thumbnail>,
}

#[derive(Deserialize)]
pub struct Thumbnail {
    pub file_id: i32,
}

#[derive(Deserialize)]
pub struct DownloadedFile {
    pub id: i32,
    pub done: bool,
    pub path: Option<PathBuf>,
    pub error: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Hello {
        version: u64,
    },
    Account {
        network: Network,
        state: AccountState,
        error: Option<String>,
    },
    EncryptedHistory {
        network: Network,
        state: BackupState,
        attempts_left: Option<u32>,
    },
    Chat {
        chat: Conversation,
    },
    ChatRemoved {
        chat_id: i64,
    },
    Read {
        chat_id: i64,
        unread: Option<u64>,
        outbox: Option<i64>,
    },
    User {
        user: User,
    },
    Message {
        message: Message,
    },
    MessageSent {
        chat_id: i64,
        old_id: i64,
        message: Message,
    },
    MessageFailed {
        chat_id: i64,
        old_id: i64,
        error: String,
    },
    MessageDeleted {
        chat_id: i64,
        message_ids: Vec<i64>,
    },
    File {
        file: DownloadedFile,
    },
    Error {
        message: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
pub struct User {
    pub id: i64,
    pub name: String,
    pub username: Option<String>,
}

#[derive(Deserialize)]
pub struct Reply {
    pub id: u64,
    pub result: Option<Value>,
    pub error: Option<ReplyError>,
}

#[derive(Deserialize)]
pub struct ReplyError {
    #[serde(default)]
    pub code: String,
    pub message: String,
}

pub fn local_file(root: &Path, path: &Path) -> Option<PathBuf> {
    let path = path.canonicalize().ok()?;
    (path.starts_with(root.canonicalize().ok()?) && path.is_file()).then_some(path)
}

pub fn clean(value: &str, limit: usize, multiline: bool) -> String {
    value
        .chars()
        .filter_map(|ch| match ch {
            '\n' if multiline => Some('\n'),
            '\r' | '\t' | '\n' => Some(' '),
            ch if ch.is_control() => None,
            ch => Some(ch),
        })
        .take(limit)
        .collect()
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum Frame {
    Event(Event),
    Reply(Reply),
}

pub struct Helper {
    child: Child,
    input: ChildStdin,
    output: FramedRead<ChildStdout, LinesCodec>,
    next_id: u64,
}

impl Helper {
    pub async fn start(data: &Path, fake: bool) -> io::Result<Self> {
        let executable = env::var_os("GOSSIP_HELPER")
            .or_else(|| {
                let sibling = env::current_exe().ok()?.with_file_name("tuimeta-helper");
                sibling.is_file().then(|| sibling.into_os_string())
            })
            .unwrap_or_else(|| "tuimeta-helper".into());
        let mut command = Command::new(executable);
        command.arg("--data-dir").arg(data);
        if fake {
            command.arg("--fake");
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                if error.kind() == io::ErrorKind::NotFound {
                    io::Error::new(error.kind(), "Install tuimeta-helper or set GOSSIP_HELPER")
                } else {
                    error
                }
            })?;
        let input = child.stdin.take().expect("piped helper stdin");
        let output = child.stdout.take().expect("piped helper stdout");
        let mut helper = Self {
            child,
            input,
            output: FramedRead::new(output, LinesCodec::new_with_max_length(MAX_FRAME)),
            next_id: 1,
        };
        match timeout(Duration::from_secs(5), helper.receive()).await {
            Ok(Ok(Frame::Event(Event::Hello { version: 12 }))) => Ok(helper),
            Ok(Ok(Frame::Event(Event::Hello { version }))) => Err(io::Error::other(format!(
                "Unsupported tuimeta-helper protocol {version}"
            ))),
            Ok(Err(error)) => Err(error),
            _ => Err(io::Error::other(
                "tuimeta-helper did not send its startup message",
            )),
        }
    }

    pub async fn request(&mut self, method: &str, params: Value) -> io::Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        let mut line = serde_json::to_vec(&json!({"id": id, "method": method, "params": params}))?;
        line.push(b'\n');
        self.input.write_all(&line).await?;
        Ok(id)
    }

    pub async fn receive(&mut self) -> io::Result<Frame> {
        let line = self
            .output
            .next()
            .await
            .ok_or_else(|| io::Error::other("tuimeta-helper disconnected"))?
            .map_err(io::Error::other)?;
        serde_json::from_str(&line)
            .map_err(|_| io::Error::other("Invalid response from tuimeta-helper"))
    }

    pub async fn shutdown(self) {
        let Self {
            mut child, input, ..
        } = self;
        drop(input);
        if timeout(Duration::from_secs(3), child.wait()).await.is_err() {
            let _ = child.kill().await;
        }
    }
}
