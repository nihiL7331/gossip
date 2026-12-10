use std::{
    collections::VecDeque,
    ffi::OsString,
    future, io,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde::Deserialize;
use serde_json::json;
use tokio::{
    process::{Child, Command},
    time::Instant,
};

use crate::helper::{DownloadedFile, Helper, Media, Message, Reply, clean, local_file};

const TIMEOUT: Duration = Duration::from_secs(60);
const PREVIEW_CACHE_SIZE: usize = 64;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InstagramLink<'a> {
    Post { code: &'a str, url: &'a str },
    Reel(&'a str),
    ReelShare(&'a str),
}

impl<'a> InstagramLink<'a> {
    fn code(self) -> Option<&'a str> {
        match self {
            Self::Post { code, .. } | Self::Reel(code) => Some(code),
            Self::ReelShare(_) => None,
        }
    }

    fn same_target(self, other: Self) -> bool {
        self == other || self.code().zip(other.code()).is_some_and(|(a, b)| a == b)
    }
}

#[derive(Clone, Copy)]
pub struct MediaPreview<'a> {
    link: Option<InstagramLink<'a>>,
    video: Option<Video>,
    thumbnail: Option<i32>,
    pub preview_only: bool,
}

impl<'a> MediaPreview<'a> {
    pub fn from_message(message: &'a Message) -> Option<Self> {
        if message.service.is_some() {
            return None;
        }
        let video = message.media.as_ref().and_then(Video::from_media);
        let text = message.text.trim();
        let bare_link = instagram_link(text);
        let link = bare_link.or_else(|| instagram_links(message).next());
        if link.is_none() && video.is_none() {
            return None;
        }
        let thumbnail = message
            .media
            .as_ref()
            .filter(|_| video.is_some())
            .and_then(|media| media.thumbnail.as_ref())
            .or_else(|| {
                let preview = message.link_preview.as_ref()?;
                let shared = instagram_link(&preview.url)?;
                preview
                    .image
                    .as_ref()
                    .filter(|_| link.is_some_and(|link| link.same_target(shared)))
            })
            .map(|image| image.file_id)
            .filter(|id| *id > 0);
        Some(Self {
            link,
            video,
            thumbnail,
            preview_only: message.unsupported.is_none()
                && (message.media.is_none() || video.is_some())
                && (bare_link.is_some() || text.is_empty()),
        })
    }

    pub fn has_video(self) -> bool {
        self.video.is_some()
    }

    pub fn can_play(self) -> bool {
        self.has_video() || matches!(self.link, Some(InstagramLink::Reel(_)))
    }

    fn code(self) -> Option<&'a str> {
        self.link.and_then(InstagramLink::code)
    }

    pub fn has_link(self) -> bool {
        self.link.is_some()
    }

    pub fn label(self) -> &'static str {
        match self.link {
            Some(InstagramLink::Post { .. }) => "Post",
            Some(_) => "Reel",
            None => "Video",
        }
    }
}

#[derive(Clone, Copy)]
struct Resolved {
    video: Option<Video>,
    thumbnail: Option<i32>,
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
    Resolve { code: String, play: bool },
    Video { file: i32, audio: Option<i32> },
    Audio { file: i32, video: PathBuf },
}

struct Pending {
    request: u64,
    deadline: Instant,
    work: Work,
}

pub struct SharedMedia {
    root: PathBuf,
    resolved: VecDeque<(String, Resolved)>,
    visible_code: Option<String>,
    instagram_ready: bool,
    pending: Option<Pending>,
    external: Option<(Child, bool)>,
    status: String,
}

impl SharedMedia {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            resolved: VecDeque::new(),
            visible_code: None,
            instagram_ready: false,
            pending: None,
            external: None,
            status: String::new(),
        }
    }

    pub fn status(&self) -> Option<&str> {
        (!self.status.is_empty()).then_some(self.status.as_str())
    }

    pub fn set_instagram_ready(&mut self, ready: bool) {
        self.instagram_ready = ready;
    }

    pub fn begin_frame(&mut self) {
        self.visible_code = None;
    }

    fn resolved(&self, code: &str) -> Option<Resolved> {
        self.resolved
            .iter()
            .find_map(|(key, value)| (key == code).then_some(*value))
    }

    pub fn thumbnail(&mut self, preview: MediaPreview<'_>) -> Option<i32> {
        if preview.thumbnail.is_some() {
            return preview.thumbnail;
        }
        let code = preview.code()?;
        if let Some(resolved) = self.resolved(code) {
            return resolved.thumbnail;
        }
        if self.instagram_ready && self.visible_code.is_none() {
            self.visible_code = Some(code.to_owned());
        }
        None
    }

    pub async fn request_visible(&mut self, helper: &mut Helper) -> io::Result<()> {
        if self.pending.is_none()
            && let Some(code) = self.visible_code.take()
        {
            self.resolve(code, false, helper).await?;
        }
        Ok(())
    }

    pub async fn open(&mut self, preview: MediaPreview<'_>, helper: &mut Helper) -> io::Result<()> {
        if self.external.is_some() {
            return Ok(());
        }
        if let Some(pending) = &mut self.pending {
            match &mut pending.work {
                Work::Resolve { code, play }
                    if preview.video.is_none() && Some(code.as_str()) == preview.code() =>
                {
                    *play = true;
                    self.status = "Finding reel…".into();
                    return Ok(());
                }
                Work::Resolve { play: false, .. } => self.cancel(helper).await?,
                _ => return Ok(()),
            }
        }
        if let Some(video) = preview
            .video
            .or_else(|| self.resolved(preview.code()?)?.video)
        {
            self.download_video(video, helper).await?;
        } else if let Some(code) = preview.code() {
            self.resolve(code.to_owned(), true, helper).await?;
        }
        Ok(())
    }

    pub fn open_browser(&mut self, preview: MediaPreview<'_>) {
        if let Some(link) = preview.link
            && self.external.is_none()
        {
            let url = match link {
                InstagramLink::Reel(code) => format!("https://www.instagram.com/reel/{code}/"),
                InstagramLink::Post { url, .. } | InstagramLink::ReelShare(url) => url.to_owned(),
            };
            let mut browser = Command::new("xdg-open");
            browser.arg(url);
            self.launch(browser, false);
        }
    }

    async fn resolve(&mut self, code: String, play: bool, helper: &mut Helper) -> io::Result<()> {
        let id = helper
            .request("load_post", json!({"network": "instagram", "code": code}))
            .await?;
        self.pending = Some(Pending {
            request: id,
            deadline: Instant::now() + TIMEOUT,
            work: Work::Resolve { code, play },
        });
        if play {
            self.status = "Finding reel…".into();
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
        if matches!(pending.work, Work::Resolve { .. }) {
            let Work::Resolve { code, play } = self.pending.take().expect("matched request").work
            else {
                unreachable!();
            };
            let post = reply
                .result
                .as_ref()
                .and_then(|result| PostReply::deserialize(result).ok());
            let media = post
                .as_ref()
                .map(|post| post.post.media.as_slice())
                .unwrap_or_default();
            let resolved = Resolved {
                video: media.iter().find_map(Video::from_media),
                thumbnail: media.iter().find_map(|media| {
                    let image = media.thumbnail.as_ref()?;
                    (image.file_id > 0).then_some(image.file_id)
                }),
            };
            self.remember(code, resolved);
            if play {
                if let Some(video) = resolved.video {
                    self.download_video(video, helper).await?;
                } else {
                    self.status = reply.error.as_ref().map_or_else(
                        || "Instagram did not provide a playable video".into(),
                        |error| clean(&error.message, 180, false),
                    );
                }
            }
        } else if let Some(error) = &reply.error {
            self.pending = None;
            self.status = clean(&error.message, 180, false);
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
            Work::Resolve { .. } => return Ok(false),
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
            Work::Resolve { .. } => unreachable!("only a download matches a file event"),
        }
        Ok(true)
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.pending.as_ref().map(|pending| pending.deadline)
    }

    pub async fn close(&mut self, helper: &mut Helper) -> io::Result<()> {
        self.cancel(helper).await?;
        self.status.clear();
        Ok(())
    }

    pub async fn timeout(&mut self, helper: &mut Helper) -> io::Result<()> {
        let preview = match self.pending.as_ref().map(|pending| &pending.work) {
            Some(Work::Resolve { code, play: false }) => Some(code.clone()),
            _ => None,
        };
        self.cancel(helper).await?;
        if let Some(code) = preview {
            self.remember(
                code,
                Resolved {
                    video: None,
                    thumbnail: None,
                },
            );
        } else {
            self.status = "Loading the video timed out".into();
        }
        Ok(())
    }

    fn remember(&mut self, code: String, resolved: Resolved) {
        self.resolved.retain(|(key, _)| key != &code);
        if self.resolved.len() >= PREVIEW_CACHE_SIZE {
            self.resolved.pop_front();
        }
        self.resolved.push_back((code, resolved));
    }

    async fn cancel(&mut self, helper: &mut Helper) -> io::Result<()> {
        if let Some(pending) = self.pending.take()
            && matches!(pending.work, Work::Resolve { .. })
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

fn instagram_links(message: &Message) -> impl Iterator<Item = InstagramLink<'_>> {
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
        .filter_map(instagram_link)
}

fn instagram_link(url: &str) -> Option<InstagramLink<'_>> {
    let trimmed = url.trim_matches(['(', ')', '[', ']', '<', '>', '"', '\'', ',', '.', '!']);
    if trimmed
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return None;
    }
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
    if !(1..=64).contains(&code.len())
        || !code
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return None;
    }
    match (prefix, kind) {
        ("share/reel", _) => Some(InstagramLink::ReelShare(trimmed)),
        (_, "reel" | "reels") => Some(InstagramLink::Reel(code)),
        (_, "p") => Some(InstagramLink::Post { code, url: trimmed }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instagram_links_accept_share_urls_and_reject_other_hosts_and_paths() {
        assert_eq!(
            instagram_link("(https://www.instagram.com/reel/Ab_c-1/?igsh=abc)"),
            Some(InstagramLink::Reel("Ab_c-1"))
        );
        assert_eq!(
            instagram_link("https://instagram.com/example.name/reels/ABC/#fragment"),
            Some(InstagramLink::Reel("ABC"))
        );
        let share = "https://www.instagram.com/share/reel/BaC/?igsh=abc";
        assert_eq!(instagram_link(share), Some(InstagramLink::ReelShare(share)));
        let post = "https://www.instagram.com/p/Ab_c-1/?img_index=2";
        assert_eq!(
            instagram_link(post),
            Some(InstagramLink::Post {
                code: "Ab_c-1",
                url: post
            })
        );
        for invalid in [
            "https://instagram.com.example.org/reel/Ab/",
            "https://instagram.com@other.example/reel/Ab/",
            "https://instagram.com/p/Ab/extra",
            "https://instagram.com/reel/Ab/extra",
            "https://instagram.com/reel/%2fetc",
        ] {
            assert_eq!(instagram_link(invalid), None);
        }
    }
}
