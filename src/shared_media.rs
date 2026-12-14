use std::{
    borrow::Cow,
    collections::VecDeque,
    ffi::OsString,
    future, io,
    path::{Path, PathBuf},
    process::Stdio,
    rc::Rc,
    time::Duration,
};

use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::{Constraint, Layout},
    text::Line,
    widgets::{Block, Paragraph},
};
use serde::Deserialize;
use serde_json::json;
use tokio::{
    process::{Child, Command},
    time::Instant,
};

#[cfg(unix)]
use crate::voice::VoicePlayer;
use crate::voice::VoiceProgress;

use crate::{
    helper::{DownloadedFile, Helper, Media, Message, Reply, clean, local_file},
    photos::{ImageFiles, Photos},
};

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
    Post {
        code: &'a str,
        url: &'a str,
    },
    Reel(&'a str),
    ReelShare(&'a str),
    Story {
        media_id: &'a str,
        reel_id: Option<&'a str>,
        username: Option<&'a str>,
        url: &'a str,
    },
}

impl<'a> InstagramLink<'a> {
    fn code(self) -> Option<Cow<'a, str>> {
        match self {
            Self::Post { code, .. } | Self::Reel(code) => Some(Cow::Borrowed(code)),
            Self::Story {
                media_id,
                reel_id: Some(reel_id),
                ..
            } => Some(Cow::Owned(format!("story-{media_id}-{reel_id}"))),
            Self::Story {
                media_id,
                reel_id: None,
                ..
            } => Some(Cow::Owned(format!("story-{media_id}"))),
            Self::ReelShare(_) => None,
        }
    }

    fn username(self) -> Option<&'a str> {
        match self {
            Self::Story { username, .. } => username,
            _ => None,
        }
    }

    fn same_target(self, other: Self) -> bool {
        match (self, other) {
            (Self::Story { media_id: a, .. }, Self::Story { media_id: b, .. }) => a == b,
            _ => self == other || self.code().zip(other.code()).is_some_and(|(a, b)| a == b),
        }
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
    pub fn covers_link(self, url: &str) -> bool {
        self.link
            .zip(instagram_link(url))
            .is_some_and(|(current, other)| current.same_target(other))
    }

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

    fn code(self) -> Option<Cow<'a, str>> {
        self.link.and_then(InstagramLink::code)
    }

    fn username(self) -> Option<&'a str> {
        self.link.and_then(InstagramLink::username)
    }

    pub fn is_post(self) -> bool {
        matches!(self.link, Some(InstagramLink::Post { .. }))
    }

    pub fn is_story(self) -> bool {
        matches!(self.link, Some(InstagramLink::Story { .. }))
    }

    pub fn is_viewable(self) -> bool {
        self.is_post() || self.is_story()
    }

    pub fn has_link(self) -> bool {
        self.link.is_some()
    }

    pub fn label(self) -> &'static str {
        match self.link {
            Some(InstagramLink::Post { .. }) => "Post",
            Some(InstagramLink::Story { .. }) => "Story",
            Some(_) => "Reel",
            None => "Video",
        }
    }
}

#[derive(Default)]
struct Resolved {
    video: Option<Video>,
    thumbnail: Option<i32>,
    post: Option<Rc<Post>>,
}

#[derive(Deserialize)]
struct PostReply {
    post: Post,
}

#[derive(Deserialize)]
struct Post {
    media: Vec<Media>,
    #[serde(default)]
    caption: String,
}

struct PostViewer {
    post: Option<Rc<Post>>,
    slide: usize,
    caption_scroll: u16,
    url: String,
    story: bool,
    fallback_thumbnail: Option<i32>,
}

enum Viewer {
    Post(PostViewer),
    Image(ImageFiles),
}

impl PostViewer {
    fn media(&self) -> Option<&Media> {
        self.post.as_ref()?.media.get(self.slide)
    }

    fn set_post(&mut self, post: Rc<Post>) {
        self.slide = self.slide.min(post.media.len().saturating_sub(1));
        self.post = Some(post);
    }
}

#[derive(Clone, Copy)]
enum Load {
    Thumbnail,
    ViewPost { story: bool },
    Play { in_terminal: bool },
}

enum Work {
    Resolve {
        code: String,
        load: Load,
    },
    Video {
        video: Video,
        in_terminal: bool,
    },
    Audio {
        file: i32,
        video: PathBuf,
        in_terminal: bool,
    },
    Listen {
        file: i32,
        kind: AudioKind,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum External {
    Video,
    Browser,
    Audio(AudioKind),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AudioKind {
    Post,
    VoiceMessage { id: i64, duration: u32 },
}

pub struct Playback {
    video: PathBuf,
    audio: Option<PathBuf>,
}

impl Playback {
    pub async fn run(self) -> io::Result<std::process::ExitStatus> {
        video_command(&self.video, self.audio.as_deref(), true)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status()
            .await
    }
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
    external: Option<(Child, External)>,
    #[cfg(unix)]
    voice: Option<VoicePlayer>,
    playback: Option<Playback>,
    viewer: Option<Viewer>,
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
            #[cfg(unix)]
            voice: None,
            playback: None,
            viewer: None,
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

    fn resolved(&self, code: &str) -> Option<&Resolved> {
        self.resolved
            .iter()
            .find_map(|(key, value)| (key == code).then_some(value))
    }

    pub fn thumbnail(&mut self, preview: MediaPreview<'_>) -> Option<i32> {
        if preview.thumbnail.is_some() {
            return preview.thumbnail;
        }
        let code = preview.code()?;
        if let Some(resolved) = self.resolved(&code) {
            return resolved.thumbnail;
        }
        if !preview.is_story() && self.instagram_ready && self.visible_code.is_none() {
            self.visible_code = Some(code.into_owned());
        }
        None
    }

    pub async fn request_visible(&mut self, helper: &mut Helper) -> io::Result<()> {
        if self.pending.is_none()
            && let Some(code) = self.visible_code.take()
        {
            self.resolve(code, None, Load::Thumbnail, helper).await?;
        }
        Ok(())
    }

    pub async fn open(
        &mut self,
        preview: MediaPreview<'_>,
        in_terminal: bool,
        helper: &mut Helper,
    ) -> io::Result<()> {
        self.stop_voice().await;
        if self.external.is_some()
            || self.pending.as_ref().is_some_and(|pending| {
                matches!(pending.work, Work::Video { .. } | Work::Audio { .. })
            })
        {
            return Ok(());
        }
        let load = Load::Play { in_terminal };
        if let Some(video) = preview
            .video
            .or_else(|| self.resolved(&preview.code()?)?.video)
        {
            if self.pending.is_some() {
                self.cancel(helper).await?;
            }
            self.download_video(video, in_terminal, helper).await?;
        } else if let Some(code) = preview.code() {
            self.open_resolved(&code, preview.username(), load, helper)
                .await?;
        }
        Ok(())
    }

    pub async fn view_post(
        &mut self,
        preview: MediaPreview<'_>,
        helper: &mut Helper,
    ) -> io::Result<()> {
        let Some(code) = preview.code() else {
            return Ok(());
        };
        let (url, story) = match preview.link {
            Some(InstagramLink::Post { url, .. }) => (url, false),
            Some(InstagramLink::Story { url, .. }) => (url, true),
            _ => return Ok(()),
        };
        let post = self
            .resolved(&code)
            .and_then(|resolved| resolved.post.clone());
        let mut viewer = PostViewer {
            post: None,
            slide: if story { 0 } else { shared_slide(url) },
            caption_scroll: 0,
            url: url.to_owned(),
            story,
            fallback_thumbnail: preview.thumbnail,
        };
        self.status.clear();
        if let Some(post) = post {
            self.cancel(helper).await?;
            viewer.set_post(post);
        } else {
            self.open_resolved(&code, preview.username(), Load::ViewPost { story }, helper)
                .await?;
        }
        self.viewer = Some(Viewer::Post(viewer));
        self.start_post_audio(helper).await
    }

    pub async fn view_image(&mut self, files: ImageFiles, helper: &mut Helper) -> io::Result<()> {
        self.cancel(helper).await?;
        self.status.clear();
        self.viewer = Some(Viewer::Image(files));
        Ok(())
    }

    pub async fn play_media(
        &mut self,
        media: &Media,
        in_terminal: bool,
        helper: &mut Helper,
    ) -> io::Result<()> {
        let Some(video) = Video::from_media(media) else {
            return Ok(());
        };
        self.stop_voice().await;
        if self.external.is_some()
            || self.pending.as_ref().is_some_and(|pending| {
                matches!(pending.work, Work::Video { .. } | Work::Audio { .. })
            })
        {
            return Ok(());
        }
        if self.pending.is_some() {
            self.cancel(helper).await?;
        }
        self.download_video(video, in_terminal, helper).await
    }

    async fn open_resolved(
        &mut self,
        code: &str,
        username: Option<&str>,
        load: Load,
        helper: &mut Helper,
    ) -> io::Result<()> {
        if let Some(pending) = &mut self.pending
            && let Work::Resolve {
                code: current,
                load: purpose,
            } = &mut pending.work
            && current == code
        {
            *purpose = load;
            self.status = load.status().into();
            return Ok(());
        }
        self.cancel(helper).await?;
        self.resolve(code.to_owned(), username, load, helper).await
    }

    pub fn viewer_open(&self) -> bool {
        self.viewer.is_some()
    }

    pub async fn viewer_key(
        &mut self,
        key: KeyCode,
        in_terminal: bool,
        helper: &mut Helper,
    ) -> io::Result<()> {
        if key == KeyCode::Esc {
            return self.close(helper).await;
        }
        let Some(Viewer::Post(viewer)) = &mut self.viewer else {
            return Ok(());
        };
        match key {
            KeyCode::Left | KeyCode::Right if let Some(post) = &viewer.post => {
                let next = if key == KeyCode::Left {
                    viewer.slide.saturating_sub(1)
                } else {
                    (viewer.slide + 1).min(post.media.len().saturating_sub(1))
                };
                if next != viewer.slide {
                    viewer.slide = next;
                    self.cancel(helper).await?;
                    self.status.clear();
                    self.start_post_audio(helper).await?;
                }
            }
            KeyCode::PageUp => viewer.caption_scroll = viewer.caption_scroll.saturating_sub(3),
            KeyCode::PageDown => viewer.caption_scroll = viewer.caption_scroll.saturating_add(3),
            KeyCode::Enter | KeyCode::Char('w')
                if self
                    .external
                    .as_ref()
                    .is_none_or(|(_, kind)| *kind == External::Audio(AudioKind::Post))
                    && self.pending.as_ref().is_none_or(|pending| {
                        matches!(
                            pending.work,
                            Work::Listen {
                                kind: AudioKind::Post,
                                ..
                            }
                        )
                    }) =>
            {
                if let Some(video) = viewer.media().and_then(Video::from_media) {
                    self.stop_audio().await;
                    self.download_video(video, in_terminal && key == KeyCode::Enter, helper)
                        .await?;
                }
            }
            KeyCode::Char('o')
                if self
                    .external
                    .as_ref()
                    .is_none_or(|(_, kind)| *kind == External::Audio(AudioKind::Post)) =>
            {
                let mut browser = Command::new("xdg-open");
                browser.stdin(Stdio::null());
                browser.arg(&viewer.url);
                self.stop_audio().await;
                self.launch(browser, External::Browser);
            }
            _ => {}
        }
        Ok(())
    }

    pub fn draw_viewer(&mut self, frame: &mut Frame<'_>, photos: &mut Photos, in_terminal: bool) {
        let [content, footer] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(frame.area());
        let viewer = match self.viewer.as_mut().expect("viewer is open") {
            Viewer::Image(files) => {
                photos.draw_fullscreen(frame, content, *files);
                frame.render_widget(Paragraph::new("Esc Chat"), footer);
                return;
            }
            Viewer::Post(viewer) => viewer,
        };
        let kind = if viewer.story {
            "Instagram story"
        } else {
            "Instagram post"
        };
        let title = viewer.post.as_ref().map_or_else(
            || format!(" {kind} "),
            |post| {
                if viewer.story && post.media.len() == 1 {
                    format!(" {kind} ")
                } else {
                    format!(" {kind} · {}/{} ", viewer.slide + 1, post.media.len())
                }
            },
        );
        let block = Block::bordered().title(title);
        let inner = block.inner(content);
        frame.render_widget(block, content);
        let mut caption_scrolls = false;
        if let Some(post) = &viewer.post {
            let caption_lines = if post.caption.is_empty() || inner.height < 6 {
                Vec::new()
            } else {
                textwrap::wrap(&post.caption, usize::from(inner.width.max(1)))
                    .into_iter()
                    .map(Line::from)
                    .collect::<Vec<_>>()
            };
            let lines = caption_lines.len() as u16;
            let caption_height = lines.min(inner.height / 3);
            caption_scrolls = lines > caption_height;
            let [image, caption] =
                Layout::vertical([Constraint::Min(0), Constraint::Length(caption_height)])
                    .areas(inner);
            let media = viewer.media();
            let id = media.and_then(Photos::post_file_id);
            photos.draw_post(
                frame,
                image,
                id,
                media.is_some_and(|media| Video::from_media(media).is_some()),
            );
            if caption_height > 0 {
                viewer.caption_scroll = viewer.caption_scroll.min(lines - caption_height);
                frame.render_widget(
                    Paragraph::new(caption_lines).scroll((viewer.caption_scroll, 0)),
                    caption,
                );
            }
        } else if let Some(id) = viewer.fallback_thumbnail {
            photos.draw_post(frame, inner, Some(id), false);
        }
        let mut controls = String::new();
        if viewer
            .post
            .as_ref()
            .is_some_and(|post| post.media.len() > 1)
        {
            controls.push_str("←/→ Slides   ");
        }
        if viewer.media().and_then(Video::from_media).is_some() {
            controls.push_str("Enter Play   ");
            if in_terminal {
                controls.push_str("w Play in window   ");
            }
        }
        if caption_scrolls {
            controls.push_str("PgUp/PgDn Caption   ");
        }
        controls.push_str("o Browser   Esc Chat");
        frame.render_widget(Paragraph::new(self.status().unwrap_or(&controls)), footer);
    }

    pub fn take_playback(&mut self) -> Option<Playback> {
        self.playback.take()
    }

    pub fn playback_finished(&mut self, result: io::Result<std::process::ExitStatus>) {
        self.status = match result {
            Ok(status) if status.success() => String::new(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                "Install mpv to play videos".into()
            }
            _ if self.viewer.is_some() => {
                "Terminal playback failed. Press w to play in a window.".into()
            }
            _ => "Terminal playback failed. Try Play in window.".into(),
        };
    }

    pub async fn open_browser(&mut self, preview: MediaPreview<'_>) {
        if let Some(link) = preview.link {
            let url = match link {
                InstagramLink::Reel(code) => format!("https://www.instagram.com/reel/{code}/"),
                InstagramLink::Post { url, .. }
                | InstagramLink::Story { url, .. }
                | InstagramLink::ReelShare(url) => url.to_owned(),
            };
            self.open_url(&url).await;
        }
    }

    pub async fn open_url(&mut self, url: &str) {
        self.stop_voice().await;
        if self.external.is_none() {
            let mut browser = Command::new("xdg-open");
            browser.stdin(Stdio::null()).arg(url);
            self.launch(browser, External::Browser);
        }
    }

    async fn resolve(
        &mut self,
        code: String,
        username: Option<&str>,
        load: Load,
        helper: &mut Helper,
    ) -> io::Result<()> {
        let mut params = json!({"network": "instagram", "code": code});
        if let Some(username) = username {
            params["username"] = json!(username);
        }
        let id = helper.request("load_post", params).await?;
        self.pending = Some(Pending {
            request: id,
            deadline: Instant::now() + TIMEOUT,
            work: Work::Resolve { code, load },
        });
        if !matches!(load, Load::Thumbnail) {
            self.status = load.status().into();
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
            let Work::Resolve { code, load } = self.pending.take().expect("matched request").work
            else {
                unreachable!();
            };
            let post = reply
                .result
                .as_ref()
                .and_then(|result| PostReply::deserialize(result).ok())
                .map(|mut reply| {
                    reply.post.caption = clean(&reply.post.caption, 2400, true);
                    Rc::new(reply.post)
                });
            let media = post
                .as_ref()
                .map(|post| post.media.as_slice())
                .unwrap_or_default();
            let video = media.iter().find_map(Video::from_media);
            let thumbnail = media.iter().find_map(|media| {
                let image = media.thumbnail.as_ref()?;
                (!media.view_once && image.file_id > 0).then_some(image.file_id)
            });
            match load {
                Load::Play { in_terminal } => {
                    if let Some(video) = video {
                        self.download_video(video, in_terminal, helper).await?;
                    } else {
                        self.status =
                            load_error(reply, "Instagram did not provide a playable video");
                    }
                }
                Load::ViewPost { .. } => {
                    if let (Some(Viewer::Post(viewer)), Some(post)) = (&mut self.viewer, &post)
                        && !post.media.is_empty()
                    {
                        viewer.set_post(post.clone());
                        self.status.clear();
                        self.start_post_audio(helper).await?;
                    } else {
                        self.status = load_error(reply, "Instagram did not provide any media");
                    }
                }
                Load::Thumbnail => {}
            }
            self.remember(
                code,
                Resolved {
                    video,
                    thumbnail,
                    post: post.filter(|post| !post.media.is_empty()),
                },
            );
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
            Work::Video { video, .. } => video.file,
            Work::Audio { file, .. } | Work::Listen { file, .. } => *file,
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
                video: Video {
                    audio: Some(audio), ..
                },
                in_terminal,
            } => {
                let id = helper
                    .request("download", json!({"file_id": audio, "priority": "high"}))
                    .await?;
                self.set_pending(
                    id,
                    Work::Audio {
                        file: audio,
                        video: path,
                        in_terminal,
                    },
                    "Downloading audio…",
                );
            }
            Work::Video { in_terminal, .. } => self.play(path, None, in_terminal),
            Work::Audio {
                video, in_terminal, ..
            } => self.play(video, Some(path), in_terminal),
            Work::Listen { kind, .. } => self.play_audio(&path, kind).await,
            Work::Resolve { .. } => unreachable!("only a download matches a file event"),
        }
        Ok(true)
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.pending.as_ref().map(|pending| pending.deadline)
    }

    pub async fn close(&mut self, helper: &mut Helper) -> io::Result<()> {
        self.cancel(helper).await?;
        self.viewer = None;
        self.status.clear();
        Ok(())
    }

    pub async fn timeout(&mut self, helper: &mut Helper) -> io::Result<()> {
        let preview = match self.pending.as_ref().map(|pending| &pending.work) {
            Some(Work::Resolve {
                code,
                load: Load::Thumbnail,
            }) => Some(code.clone()),
            _ => None,
        };
        self.cancel_pending(helper).await?;
        if let Some(code) = preview {
            self.remember(code, Resolved::default());
        } else {
            self.status = "Loading the media timed out".into();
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
        self.stop_audio().await;
        self.cancel_pending(helper).await
    }

    async fn cancel_pending(&mut self, helper: &mut Helper) -> io::Result<()> {
        if let Some(pending) = self.pending.take()
            && matches!(pending.work, Work::Resolve { .. })
        {
            helper
                .request("cancel", json!({"id": pending.request}))
                .await?;
        }
        Ok(())
    }

    pub async fn listen(
        &mut self,
        id: i64,
        file: i32,
        duration: u32,
        helper: &mut Helper,
    ) -> io::Result<()> {
        self.stop_voice().await;
        if self.external.is_some() {
            self.status = "Close the current player before listening".into();
            return Ok(());
        }
        self.cancel(helper).await?;
        self.download_audio(file, AudioKind::VoiceMessage { id, duration }, helper)
            .await
    }

    pub async fn stop_voice(&mut self) {
        if self.pending.as_ref().is_some_and(|pending| {
            matches!(
                pending.work,
                Work::Listen {
                    kind: AudioKind::VoiceMessage { .. },
                    ..
                }
            )
        }) || self.external.as_ref().is_some_and(|(_, kind)| {
            matches!(kind, External::Audio(AudioKind::VoiceMessage { .. }))
        }) {
            self.stop_audio().await;
            self.status.clear();
        }
    }

    pub fn voice_progress(&self) -> Option<VoiceProgress> {
        #[cfg(unix)]
        {
            self.voice.as_ref().map(VoicePlayer::progress)
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    pub async fn change_voice_speed(&mut self, step: isize) {
        #[cfg(unix)]
        if let Some(voice) = &mut self.voice
            && voice.change_speed(step).await.is_err()
        {
            self.status = "Could not change playback speed   s Stop".into();
        }
        #[cfg(not(unix))]
        let _ = step;
    }

    async fn play_audio(&mut self, path: &Path, kind: AudioKind) {
        let mut player = mpv_command();
        player.args([
            "--terminal=no",
            "--no-video",
            "--force-window=no",
            "--audio-display=no",
        ]);
        #[cfg(unix)]
        let voice = if let AudioKind::VoiceMessage { id, duration } = kind {
            match VoicePlayer::prepare(id, duration).await {
                Ok((voice, input)) => {
                    player.arg("--input-ipc-client=fd://0").stdin(input);
                    Some(voice)
                }
                Err(_) => None,
            }
        } else {
            None
        };
        player.arg("--").arg(path);
        self.launch(player, External::Audio(kind));
        #[cfg(unix)]
        if self.external.is_some() {
            if voice.is_some() {
                self.status = "Playing audio   +/− Speed   s Stop   Esc Write".into();
            }
            self.voice = voice;
        }
    }

    async fn start_post_audio(&mut self, helper: &mut Helper) -> io::Result<()> {
        if self.pending.is_some() || self.external.is_some() {
            return Ok(());
        }
        let Some(Viewer::Post(viewer)) = &self.viewer else {
            return Ok(());
        };
        let Some(video) = viewer.media().and_then(Video::from_media) else {
            return Ok(());
        };
        self.download_audio(video.audio.unwrap_or(video.file), AudioKind::Post, helper)
            .await
    }

    async fn download_audio(
        &mut self,
        file: i32,
        kind: AudioKind,
        helper: &mut Helper,
    ) -> io::Result<()> {
        let id = helper
            .request("download", json!({"file_id": file, "priority": "high"}))
            .await?;
        let status = match kind {
            AudioKind::Post => "Loading post audio…   Esc Chat",
            AudioKind::VoiceMessage { .. } => "Loading audio…   s Stop   Esc Write",
        };
        self.set_pending(id, Work::Listen { file, kind }, status);
        Ok(())
    }

    async fn stop_audio(&mut self) {
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| matches!(pending.work, Work::Listen { .. }))
        {
            self.pending = None;
        }
        if self
            .external
            .as_ref()
            .is_some_and(|(_, kind)| matches!(kind, External::Audio(_)))
            && let Some((mut player, _)) = self.external.take()
        {
            #[cfg(unix)]
            {
                self.voice = None;
            }
            let _ = player.kill().await;
        }
    }

    async fn download_video(
        &mut self,
        video: Video,
        in_terminal: bool,
        helper: &mut Helper,
    ) -> io::Result<()> {
        let id = helper
            .request(
                "download",
                json!({"file_id": video.file, "priority": "high"}),
            )
            .await?;
        self.set_pending(id, Work::Video { video, in_terminal }, "Downloading video…");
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

    fn play(&mut self, video: PathBuf, audio: Option<PathBuf>, in_terminal: bool) {
        if in_terminal {
            self.playback = Some(Playback { video, audio });
        } else {
            self.launch(
                video_command(&video, audio.as_deref(), false),
                External::Video,
            );
        }
    }

    fn launch(&mut self, mut command: Command, kind: External) {
        let name = if kind == External::Browser {
            "xdg-open"
        } else {
            "mpv"
        };
        match command
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(kind != External::Browser)
            .spawn()
        {
            Ok(child) => {
                self.external = Some((child, kind));
                self.status = match kind {
                    External::Video => "Playing in mpv",
                    External::Browser => "Opening browser…",
                    External::Audio(AudioKind::Post) => "",
                    External::Audio(AudioKind::VoiceMessage { .. }) => {
                        "Playing audio   s Stop   Esc Write"
                    }
                }
                .into();
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.status = format!("Install {name} to use this action");
            }
            Err(_) => self.status = format!("Could not start {name}"),
        }
    }

    pub async fn player_event(&mut self) {
        let Some((child, kind)) = &mut self.external else {
            return future::pending().await;
        };
        #[cfg(unix)]
        let result = if let Some(voice) = &mut self.voice {
            tokio::select! {
                result = child.wait() => result,
                () = voice.changed() => return,
            }
        } else {
            child.wait().await
        };
        #[cfg(not(unix))]
        let result = child.wait().await;
        #[cfg(unix)]
        {
            self.voice = None;
        }
        let kind = *kind;
        self.external = None;
        self.status = match (result.is_ok_and(|status| status.success()), kind) {
            (true, _) | (_, External::Audio(AudioKind::Post)) => String::new(),
            (false, External::Video) => "mpv could not play this video".into(),
            (false, External::Audio(AudioKind::VoiceMessage { .. })) => {
                "mpv could not play this audio".into()
            }
            (false, External::Browser) => "Could not open the link in the browser".into(),
        };
    }
}

impl Load {
    fn status(self) -> &'static str {
        match self {
            Self::Thumbnail => "",
            Self::ViewPost { story: true } => "Opening story…",
            Self::ViewPost { story: false } => "Opening post…",
            Self::Play { .. } => "Finding reel…",
        }
    }
}

fn load_error(reply: &Reply, fallback: &str) -> String {
    reply.error.as_ref().map_or_else(
        || fallback.to_owned(),
        |error| clean(&error.message, 180, false),
    )
}

fn shared_slide(url: &str) -> usize {
    url.split_once('?')
        .and_then(|(_, query)| query.split('#').next())
        .and_then(|query| {
            query
                .split('&')
                .find_map(|arg| arg.strip_prefix("img_index="))
        })
        .and_then(|index| index.parse::<usize>().ok())
        .unwrap_or(1)
        .saturating_sub(1)
}

fn mpv_command() -> Command {
    let mut command = Command::new("mpv");
    command.stdin(Stdio::null()).args([
        "--no-config",
        "--load-scripts=no",
        "--ytdl=no",
        "--access-references=no",
        "--autoload-files=no",
    ]);
    command
}

fn video_command(path: &Path, audio: Option<&Path>, in_terminal: bool) -> Command {
    let mut command = mpv_command();
    if in_terminal {
        command.args([
            "--vo=kitty",
            "--vo-kitty-use-shm=yes",
            "--profile=sw-fast",
            "--really-quiet",
            "--term-osd=no",
            "--osd-level=0",
        ]);
    } else {
        command.arg("--terminal=no");
    }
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
    let (path, query) = match path.split_once('?') {
        Some((path, rest)) => (path, rest.split('#').next()),
        None => (path.split('#').next()?, None),
    };
    let path = path.trim_end_matches('/');
    let (prefix, code) = path.rsplit_once('/')?;
    if let Some(user) = prefix.strip_prefix("stories/") {
        if !(1..=24).contains(&code.len()) || !code.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        if user.is_empty()
            || user.len() > 30
            || !user
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.'))
        {
            return None;
        }
        let reel_id = query.and_then(|query| {
            query
                .split('&')
                .find_map(|arg| arg.strip_prefix("reel_id="))
                .filter(|id| {
                    (1..=24).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_digit())
                })
        });
        return Some(InstagramLink::Story {
            media_id: code,
            reel_id,
            username: (user != "direct").then_some(user),
            url: trimmed,
        });
    }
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
        let story =
            "https://www.instagram.com/stories/maya.lens/3400000000000000099/?reel_id=200200200";
        assert_eq!(
            instagram_link(story),
            Some(InstagramLink::Story {
                media_id: "3400000000000000099",
                reel_id: Some("200200200"),
                username: Some("maya.lens"),
                url: story,
            })
        );
        let direct_story =
            "https://www.instagram.com/stories/direct/3400000000000000099?reel_id=200200200";
        assert_eq!(
            instagram_link(direct_story),
            Some(InstagramLink::Story {
                media_id: "3400000000000000099",
                reel_id: Some("200200200"),
                username: None,
                url: direct_story,
            })
        );
        for invalid in [
            "https://instagram.com.example.org/reel/Ab/",
            "https://instagram.com@other.example/reel/Ab/",
            "https://instagram.com/p/Ab/extra",
            "https://instagram.com/reel/Ab/extra",
            "https://instagram.com/reel/%2fetc",
            "https://instagram.com/stories/maya.lens/notdigits/",
            "https://instagram.com/stories/maya.lens/",
        ] {
            assert_eq!(instagram_link(invalid), None);
        }
    }
}
