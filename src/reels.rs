use std::{
    collections::HashSet,
    ffi::OsString,
    future, io,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    widgets::{Block, List, ListState, Paragraph},
};
use serde::Deserialize;
use serde_json::json;
use tokio::{
    process::{Child, Command},
    time::Instant,
};

use crate::helper::{DownloadedFile, Helper, Media, Message, Reply, clean, local_file};

const TIMEOUT: Duration = Duration::from_secs(60);
const MAX_CLIPS: usize = 32;

#[derive(Clone, Copy)]
struct Video {
    file: i32,
    audio: Option<i32>,
}

impl Video {
    fn from_media(media: &Media) -> Option<Self> {
        (media.kind == "video" && media.file_id > 0 && !media.view_once).then_some(Self {
            file: media.file_id,
            audio: (media.audio > 0 && media.audio != media.file_id).then_some(media.audio),
        })
    }
}

struct Clip {
    label: String,
    code: Option<String>,
    video: Option<Video>,
}

#[derive(Deserialize)]
struct PostReply {
    post: Post,
}

#[derive(Deserialize)]
struct Post {
    media: Vec<Media>,
}

enum Work {
    Resolve,
    Video { file: i32, audio: Option<i32> },
    Audio { file: i32, video: PathBuf },
}

struct Pending {
    request: u64,
    deadline: Instant,
    work: Work,
}

struct Chooser {
    clips: Vec<Clip>,
    selected: ListState,
}

pub struct Reels {
    root: PathBuf,
    chooser: Option<Chooser>,
    pending: Option<Pending>,
    external: Option<(Child, bool)>,
    status: String,
}

impl Reels {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            chooser: None,
            pending: None,
            external: None,
            status: String::new(),
        }
    }

    pub fn open<'a>(&mut self, messages: impl Iterator<Item = &'a Message>) {
        let mut clips = Vec::new();
        let mut seen = HashSet::new();
        for message in messages {
            let video = message.media.as_ref().and_then(Video::from_media);
            let mut codes = reel_links(message)
                .filter(|code| seen.insert((*code).to_owned()))
                .peekable();
            let label = message
                .link_preview
                .as_ref()
                .map(|link| link.title.as_str())
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| message.text.lines().next().unwrap_or(""));
            let label = clean(label, 84, false);
            if let Some(code) = codes.next() {
                let mut direct = if codes.peek().is_none() { video } else { None };
                for code in std::iter::once(code)
                    .chain(codes)
                    .take(MAX_CLIPS - clips.len())
                {
                    let title = if label.trim().is_empty() || reel_code(label.trim()) == Some(code)
                    {
                        code
                    } else {
                        label.as_str()
                    };
                    clips.push(Clip {
                        label: format!("Reel  {title}"),
                        code: Some(code.to_owned()),
                        video: direct.take(),
                    });
                }
            } else if let Some(video) = video {
                clips.push(Clip {
                    label: if label.trim().is_empty() {
                        "Video attachment".into()
                    } else {
                        format!("Video  {label}")
                    },
                    code: None,
                    video: Some(video),
                });
            }
            if clips.len() >= MAX_CLIPS {
                break;
            }
        }
        let mut selected = ListState::default();
        if !clips.is_empty() {
            selected.select(Some(0));
        }
        self.chooser = Some(Chooser { clips, selected });
        if self.external.is_none() {
            self.status.clear();
        }
    }

    pub fn is_open(&self) -> bool {
        self.chooser.is_some()
    }

    pub async fn key(&mut self, code: KeyCode, helper: &mut Helper) -> io::Result<()> {
        if matches!(code, KeyCode::Esc | KeyCode::Char('v')) {
            self.close(helper).await?;
            return Ok(());
        }
        if self.pending.is_some() || self.external.is_some() {
            return Ok(());
        }
        let Some(chooser) = &mut self.chooser else {
            return Ok(());
        };
        let Some(index) = chooser.selected.selected() else {
            return Ok(());
        };
        let clip = &chooser.clips[index];
        match code {
            KeyCode::Up | KeyCode::Char('k') => {
                chooser.selected.select(Some(index.saturating_sub(1)))
            }
            KeyCode::Down | KeyCode::Char('j') => chooser
                .selected
                .select(Some((index + 1).min(chooser.clips.len() - 1))),
            KeyCode::Enter => {
                if let Some(video) = clip.video {
                    self.download_video(video, helper).await?;
                } else if let Some(code) = &clip.code {
                    let id = helper
                        .request("load_post", json!({"network": "instagram", "code": code}))
                        .await?;
                    self.set_pending(id, Work::Resolve, "Finding reel…");
                }
            }
            KeyCode::Char('o') => {
                if let Some(code) = &clip.code {
                    let mut browser = Command::new("xdg-open");
                    browser.arg(format!("https://www.instagram.com/reel/{code}/"));
                    self.launch(browser, false);
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub async fn handle_reply(&mut self, reply: &Reply, helper: &mut Helper) -> io::Result<bool> {
        let Some(pending) = &self.pending else {
            return Ok(false);
        };
        if pending.request != reply.id {
            return Ok(false);
        }
        if let Some(error) = &reply.error {
            self.pending = None;
            self.status = clean(&error.message, 180, false);
        } else if matches!(pending.work, Work::Resolve) {
            self.pending = None;
            let video = reply
                .result
                .as_ref()
                .and_then(|result| PostReply::deserialize(result).ok())
                .and_then(|result| result.post.media.iter().find_map(Video::from_media));
            if let Some(video) = video {
                self.download_video(video, helper).await?;
            } else {
                self.status = "Instagram did not provide a playable video".into();
            }
        }
        Ok(true)
    }

    pub async fn handle_file(
        &mut self,
        file: &DownloadedFile,
        helper: &mut Helper,
    ) -> io::Result<bool> {
        let Some(pending) = &self.pending else {
            return Ok(false);
        };
        let id = match &pending.work {
            Work::Video { file, .. } | Work::Audio { file, .. } => *file,
            Work::Resolve => return Ok(false),
        };
        if id != file.id || (!file.done && file.error.is_none()) {
            return Ok(false);
        }
        let pending = self.pending.take().expect("matched download");
        if let Some(error) = &file.error {
            self.status = clean(error, 180, false);
            return Ok(true);
        }
        let Some(path) = file
            .path
            .as_deref()
            .and_then(|path| local_file(&self.root, path))
        else {
            self.status = "The downloaded media file is unavailable".into();
            return Ok(true);
        };
        match pending.work {
            Work::Video {
                audio: Some(audio), ..
            } => {
                let id = helper
                    .request("download", json!({"file_id": audio, "priority": "high"}))
                    .await?;
                self.set_pending(
                    id,
                    Work::Audio {
                        file: audio,
                        video: path,
                    },
                    "Downloading audio…",
                );
            }
            Work::Video { audio: None, .. } => self.play(&path, None),
            Work::Audio { video, .. } => self.play(&video, Some(&path)),
            Work::Resolve => unreachable!("only a download matches a file event"),
        }
        Ok(true)
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.pending.as_ref().map(|pending| pending.deadline)
    }

    pub async fn close(&mut self, helper: &mut Helper) -> io::Result<()> {
        self.cancel(helper).await?;
        self.chooser = None;
        Ok(())
    }

    pub async fn timeout(&mut self, helper: &mut Helper) -> io::Result<()> {
        self.cancel(helper).await?;
        self.status = "Loading the video timed out".into();
        Ok(())
    }

    async fn cancel(&mut self, helper: &mut Helper) -> io::Result<()> {
        if let Some(pending) = self.pending.take()
            && matches!(pending.work, Work::Resolve)
        {
            helper
                .request("cancel", json!({"id": pending.request}))
                .await?;
        }
        Ok(())
    }

    async fn download_video(&mut self, video: Video, helper: &mut Helper) -> io::Result<()> {
        let id = helper
            .request(
                "download",
                json!({"file_id": video.file, "priority": "high"}),
            )
            .await?;
        self.set_pending(
            id,
            Work::Video {
                file: video.file,
                audio: video.audio,
            },
            "Downloading video…",
        );
        Ok(())
    }

    fn set_pending(&mut self, request: u64, work: Work, status: &str) {
        self.pending = Some(Pending {
            request,
            deadline: Instant::now() + TIMEOUT,
            work,
        });
        self.status = status.into();
    }

    fn play(&mut self, path: &Path, audio: Option<&Path>) {
        self.launch(video_command(path, audio), true);
    }

    fn launch(&mut self, mut command: Command, video: bool) {
        let name = if video { "mpv" } else { "xdg-open" };
        match command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(video)
            .spawn()
        {
            Ok(child) => {
                self.external = Some((child, video));
                self.status = if video {
                    "Playing in mpv"
                } else {
                    "Opening Instagram…"
                }
                .into();
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.status = format!("Install {name} to use this action");
            }
            Err(_) => self.status = format!("Could not start {name}"),
        }
    }

    pub async fn finished(&mut self) {
        let Some((child, video)) = &mut self.external else {
            return future::pending().await;
        };
        let result = child.wait().await;
        let video = *video;
        self.external = None;
        self.status = match (result.is_ok_and(|status| status.success()), video) {
            (true, _) => String::new(),
            (false, true) => "mpv could not play this video".into(),
            (false, false) => "Could not open Instagram in the browser".into(),
        };
    }

    pub fn draw(&mut self, frame: &mut Frame<'_>, area: Rect, footer: Rect) {
        let Some(chooser) = &mut self.chooser else {
            return;
        };
        let block = Block::bordered().title(" Reels and videos ");
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if chooser.clips.is_empty() {
            frame.render_widget(
                Paragraph::new("No reels or videos in the loaded messages"),
                inner,
            );
        } else {
            let [list_area, status_area] =
                Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(inner);
            let list = List::new(chooser.clips.iter().map(|clip| clip.label.as_str()))
                .highlight_symbol("› ")
                .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
            frame.render_stateful_widget(list, list_area, &mut chooser.selected);
            frame.render_widget(Paragraph::new(self.status.as_str()), status_area);
        }
        let has_link = chooser
            .selected
            .selected()
            .is_some_and(|index| chooser.clips[index].code.is_some());
        let controls = if chooser.clips.is_empty() {
            "Esc Chats"
        } else if has_link {
            "↑/↓ Select   Enter Play   o Open Instagram   Esc Chats"
        } else {
            "↑/↓ Select   Enter Play   Esc Chats"
        };
        frame.render_widget(Paragraph::new(controls), footer);
    }
}

fn video_command(path: &Path, audio: Option<&Path>) -> Command {
    let mut command = Command::new("mpv");
    command.args([
        "--no-config",
        "--terminal=no",
        "--load-scripts=no",
        "--ytdl=no",
        "--access-references=no",
        "--autoload-files=no",
    ]);
    if let Some(audio) = audio {
        let mut option = OsString::from("--audio-file=");
        option.push(audio.as_os_str());
        command.arg(option);
    }
    command.arg("--").arg(path);
    command
}

fn reel_links(message: &Message) -> impl Iterator<Item = &str> {
    message
        .link_preview
        .iter()
        .map(|preview| preview.url.as_str())
        .chain(
            message
                .entities
                .iter()
                .filter(|entity| entity.kind == "link")
                .filter_map(|entity| entity.url.as_deref()),
        )
        .chain(message.text.split_whitespace())
        .filter_map(reel_code)
}

pub fn thumbnail(message: &Message) -> Option<i32> {
    if let Some(media) = &message.media
        && Video::from_media(media).is_some()
    {
        return media
            .thumbnail
            .as_ref()
            .map(|thumbnail| thumbnail.file_id)
            .filter(|id| *id > 0);
    }
    let preview = message.link_preview.as_ref()?;
    reel_code(&preview.url)?;
    preview
        .image
        .as_ref()
        .map(|thumbnail| thumbnail.file_id)
        .filter(|id| *id > 0)
}

fn reel_code(url: &str) -> Option<&str> {
    let trimmed = url.trim_matches(['(', ')', '[', ']', '<', '>', '"', '\'', ',', '.', '!']);
    let (scheme, address) = trimmed.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return None;
    }
    let (host, path) = address.split_once('/')?;
    if !["instagram.com", "www.instagram.com", "m.instagram.com"]
        .iter()
        .any(|valid| host.eq_ignore_ascii_case(valid))
    {
        return None;
    }
    let path = path.split(['?', '#']).next()?.trim_end_matches('/');
    let (prefix, code) = path.rsplit_once('/')?;
    let kind = if let Some((user, kind)) = prefix.split_once('/') {
        if user.is_empty()
            || !user
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.'))
        {
            return None;
        }
        kind
    } else {
        prefix
    };
    (matches!(kind, "reel" | "reels")
        && (1..=64).contains(&code.len())
        && code
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')))
    .then_some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reel_links_accept_share_urls_and_reject_other_hosts_and_paths() {
        assert_eq!(
            reel_code("(https://www.instagram.com/reel/Ab_c-1/?igsh=abc)"),
            Some("Ab_c-1")
        );
        assert_eq!(
            reel_code("https://instagram.com/example.name/reels/ABC/#fragment"),
            Some("ABC")
        );
        for invalid in [
            "https://instagram.com.example.org/reel/Ab/",
            "https://instagram.com@other.example/reel/Ab/",
            "https://instagram.com/p/Ab/",
            "https://instagram.com/reel/Ab/extra",
            "https://instagram.com/reel/%2fetc",
        ] {
            assert_eq!(reel_code(invalid), None);
        }
    }
}
