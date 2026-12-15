use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::File,
    future,
    io::BufReader,
    path::{Path, PathBuf},
    time::Duration,
};

use image::{DynamicImage, ImageReader, Limits};
use ratatui::{
    Frame,
    layout::{Alignment, Rect, Size},
    style::{Color, Style},
    text::Line,
    widgets::Paragraph,
};
use ratatui_image::{
    Resize,
    picker::{Picker, ProtocolType, cap_parser::QueryStdioOptions},
    sliced::{SignedPosition, SlicedImage, SlicedProtocol},
};
use serde_json::json;
use tokio::{task::JoinHandle, time::Instant};

use crate::{
    clipboard::Attachment,
    helper::{DownloadedFile, Helper, Media, Message, Reply, local_file},
};

pub const CARD_ROWS: u16 = 8;
pub const CARD_COLUMNS: u16 = 18;
const CACHE_SIZE: usize = 24;
const AVATAR_CACHE_SIZE: usize = 128;
const FAILED_LIMIT: usize = 96;
const FILE_LIMIT: u64 = 20 * 1024 * 1024;
const AVATAR_EDGE: u32 = 96;
const PREVIEW_EDGE: u32 = 512;
const FULLSCREEN_EDGE: u32 = 1280;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(45);

pub struct PreviewCard<'a> {
    pub row: u16,
    pub skipped: u16,
    pub outgoing: bool,
    pub selected: bool,
    pub title: &'static str,
    pub caption: Option<&'a str>,
    pub highlight: Color,
}

#[derive(Clone, Copy)]
pub struct ImageFiles {
    original: Option<i32>,
    thumbnail: Option<i32>,
    title: &'static str,
}

impl ImageFiles {
    pub fn from_message(message: &Message) -> Option<Self> {
        let media = message.media.as_ref()?;
        let title = media.image_title()?;
        if media.view_once {
            return None;
        }
        let supported = media.kind != "sticker"
            || media.mime.as_deref().is_none_or(|mime| {
                matches!(
                    mime,
                    "" | "application/octet-stream"
                        | "image/gif"
                        | "image/jpeg"
                        | "image/png"
                        | "image/webp"
                )
            });
        let original =
            (supported && media.file_id > 0 && media.size <= FILE_LIMIT).then_some(media.file_id);
        let thumbnail = media
            .thumbnail
            .as_ref()
            .map(|thumbnail| thumbnail.file_id)
            .filter(|id| *id > 0 && (supported || *id != media.file_id));
        original.or(thumbnail).map(|_| Self {
            original,
            thumbnail,
            title,
        })
    }
}

enum ImagePlacement {
    Inline { top: i16, alignment: Alignment },
    Avatar,
    Fullscreen,
}

struct Preview {
    image: DynamicImage,
    protocol: Option<((Size, bool), SlicedProtocol)>,
    drawn: u64,
    large: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ImageKind {
    Avatar,
    Preview,
    Fullscreen,
}

#[derive(Clone, Copy)]
struct ImageRequest {
    id: i32,
    kind: ImageKind,
}

struct Download {
    image: ImageRequest,
    request: u64,
    deadline: Instant,
}

pub struct Photos {
    picker: Option<Picker>,
    root: PathBuf,
    visible: Vec<i32>,
    avatars: Vec<i32>,
    fullscreen: Option<i32>,
    previews: HashMap<i32, Preview>,
    avatar_cache: HashMap<i32, Preview>,
    drafts: HashMap<String, SlicedProtocol>,
    failed: HashSet<i32>,
    download: Option<Download>,
    decoding: Option<(ImageRequest, JoinHandle<Option<DynamicImage>>)>,
    clock: u64,
}

impl Photos {
    pub fn new(root: PathBuf) -> Self {
        Self {
            picker: kitty_picker(),
            root,
            visible: Vec::new(),
            avatars: Vec::new(),
            fullscreen: None,
            previews: HashMap::new(),
            avatar_cache: HashMap::new(),
            drafts: HashMap::new(),
            failed: HashSet::new(),
            download: None,
            decoding: None,
            clock: 0,
        }
    }

    pub fn inline_preview(&self, message: &Message) -> Option<(i32, &'static str)> {
        self.picker.as_ref()?;
        let files = ImageFiles::from_message(message)?;
        let id = if message.media.as_ref()?.kind == "sticker" {
            // A sticker's thumbnail can be JPEG even when the file has alpha.
            files
                .original
                .filter(|id| !self.failed.contains(id))
                .or(files.thumbnail)
                .or(files.original)
        } else {
            files.thumbnail.or(files.original)
        };
        Some((id?, files.title))
    }

    pub fn begin_frame(&mut self) {
        self.visible.clear();
        self.avatars.clear();
        self.fullscreen = None;
        self.clock += 1;
    }

    pub fn supports_images(&self) -> bool {
        self.picker.is_some()
    }

    pub fn draw_avatar(&mut self, frame: &mut Frame<'_>, area: Rect, id: i32) {
        self.draw_image(frame, area, id, area.as_size(), ImagePlacement::Avatar);
    }

    pub fn draw_draft_images(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        images: &VecDeque<Attachment>,
    ) {
        const WIDTH: u16 = 8;
        let visible = usize::from(area.width / (WIDTH + 1));
        let skip = images.len().saturating_sub(visible);
        self.drafts.retain(|path, _| {
            images
                .iter()
                .skip(skip)
                .any(|image| image.upload.path == *path)
        });
        for (index, image) in images.iter().enumerate().skip(skip) {
            let tile = Rect::new(
                area.x + (index - skip) as u16 * (WIDTH + 1),
                area.y,
                WIDTH,
                area.height,
            );
            let path = &image.upload.path;
            if !self.drafts.contains_key(path)
                && let (Some(picker), Some(preview)) = (&self.picker, &image.preview)
                && let Ok(protocol) = SlicedProtocol::new_with_resize(
                    picker,
                    preview.clone(),
                    tile.as_size(),
                    Resize::default(),
                )
            {
                self.drafts.insert(path.clone(), protocol);
            }
            if let Some(protocol) = self.drafts.get(path) {
                let center = tile.width.saturating_sub(protocol.size().width) / 2;
                frame.render_widget(
                    SlicedImage::new(protocol, SignedPosition::from((center as i16, 0))),
                    tile,
                );
            } else {
                frame.render_widget(Paragraph::new(format!("Image {}", index + 1)), tile);
            }
        }
    }

    pub fn post_file_id(media: &Media) -> Option<i32> {
        if media.view_once {
            return None;
        }
        if media.kind == "photo" && media.file_id > 0 && (1..=FILE_LIMIT).contains(&media.size) {
            return Some(media.file_id);
        }
        media
            .thumbnail
            .as_ref()
            .map(|thumbnail| thumbnail.file_id)
            .filter(|id| *id > 0)
    }

    pub fn draw_post(&mut self, frame: &mut Frame<'_>, area: Rect, id: Option<i32>, video: bool) {
        if area.is_empty() {
            return;
        }
        let label = if let Some(id) = id.filter(|_| self.supports_images()) {
            if self.draw_image(
                frame,
                area,
                id,
                area.as_size(),
                ImagePlacement::Inline {
                    top: 0,
                    alignment: Alignment::Center,
                },
            ) {
                return;
            }
            self.label(id)
        } else if video {
            "Video"
        } else {
            "Image unavailable · o Open in browser"
        };
        frame.render_widget(
            Paragraph::new(label).centered(),
            Rect::new(area.x, area.y + area.height / 2, area.width, 1),
        );
    }

    pub fn draw_fullscreen(&mut self, frame: &mut Frame<'_>, area: Rect, files: ImageFiles) {
        if area.is_empty() {
            return;
        }
        let id = files
            .original
            .filter(|id| !self.failed.contains(id) || self.previews.contains_key(id))
            .or(files.thumbnail);
        self.fullscreen = id;
        if let Some(id) = id
            && self.draw_image(frame, area, id, area.as_size(), ImagePlacement::Fullscreen)
        {
            return;
        }
        if let Some(thumbnail) = files
            .thumbnail
            .filter(|thumbnail| Some(*thumbnail) != id && self.previews.contains_key(thumbnail))
            && self.draw_image(
                frame,
                area,
                thumbnail,
                area.as_size(),
                ImagePlacement::Fullscreen,
            )
        {
            return;
        }
        let label =
            if id.is_none_or(|id| self.failed.contains(&id) || self.previews.contains_key(&id)) {
                "Image unavailable"
            } else {
                "Loading image…"
            };
        frame.render_widget(
            Paragraph::new(label).centered(),
            Rect::new(area.x, area.y + area.height / 2, area.width, 1),
        );
    }

    pub fn reset_protocols(&mut self) {
        self.drafts.clear();
        for preview in self
            .previews
            .values_mut()
            .chain(self.avatar_cache.values_mut())
        {
            preview.protocol = None;
        }
    }

    pub fn draw_card(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        thumbnail: Option<i32>,
        clip: PreviewCard<'_>,
    ) {
        let PreviewCard {
            row,
            skipped,
            outgoing,
            selected,
            title,
            caption,
            highlight,
        } = clip;
        let width = area.width.min(CARD_COLUMNS);
        let x = if outgoing {
            area.right() - width
        } else {
            area.x
        };
        let height = (CARD_ROWS - skipped).min(area.height - row);
        let y = area.y + row;
        let border = if selected {
            Style::new().fg(highlight)
        } else {
            Style::new().fg(Color::DarkGray)
        };
        let inside = usize::from(width.saturating_sub(2));

        for index in 0..height {
            let at = skipped + index;
            let row = Rect::new(x, y + index, width, 1);
            let line = if at == 0 {
                let title = if title.len() <= inside { title } else { "" };
                Line::styled(format!("┌{:─^inside$}┐", title), border)
            } else if at == CARD_ROWS - 1 {
                Line::styled(format!("└{}┘", "─".repeat(inside)), border)
            } else {
                if width > 1 {
                    frame
                        .buffer_mut()
                        .set_string(x + width - 1, row.y, "│", border);
                }
                Line::styled("│", border)
            };
            frame.render_widget(Paragraph::new(line), row);
        }
        if inside == 0 {
            return;
        }

        let inner = Rect::new(
            x + 1,
            y + u16::from(skipped == 0),
            inside as u16,
            height
                .saturating_sub(u16::from(skipped == 0) + u16::from(skipped + height == CARD_ROWS)),
        );
        let top = 1_i16 - skipped as i16 - i16::from(skipped == 0);
        if let Some(id) = thumbnail
            && self.draw_image(
                frame,
                inner,
                id,
                Size::new(inside as u16, CARD_ROWS - 2),
                ImagePlacement::Inline {
                    top,
                    alignment: Alignment::Center,
                },
            )
        {
            return;
        }
        let label_row = CARD_ROWS / 2;
        if (skipped..skipped + height).contains(&label_row) {
            let label = if let Some(id) = thumbnail {
                self.label(id)
            } else {
                caption.unwrap_or("▶")
            };
            frame.render_widget(
                Paragraph::new(label).centered(),
                Rect::new(x + 1, y + label_row - skipped, inside as u16, 1),
            );
        }
    }

    fn draw_image(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        id: i32,
        size: Size,
        placement: ImagePlacement,
    ) -> bool {
        let is_avatar = matches!(placement, ImagePlacement::Avatar);
        if is_avatar {
            self.avatars.push(id);
        } else {
            self.visible.push(id);
        }
        let cache = if is_avatar {
            &mut self.avatar_cache
        } else {
            &mut self.previews
        };
        let (Some(picker), Some(preview)) = (&self.picker, cache.get_mut(&id)) else {
            return false;
        };
        preview.drawn = self.clock;
        let fullscreen = matches!(placement, ImagePlacement::Fullscreen);
        let target = (size, fullscreen);
        if preview
            .protocol
            .as_ref()
            .is_none_or(|(current, _)| *current != target)
        {
            let resize = if fullscreen {
                Resize::Scale(Some(image::imageops::FilterType::Triangle))
            } else {
                Resize::default()
            };
            preview.protocol =
                SlicedProtocol::new_with_resize(picker, preview.image.clone(), size, resize)
                    .ok()
                    .map(|protocol| (target, protocol));
        }
        if let Some((_, protocol)) = &preview.protocol {
            let padding = area.width.saturating_sub(protocol.size().width);
            let (x, y) = match placement {
                ImagePlacement::Inline { top, alignment } => {
                    let x = match alignment {
                        Alignment::Left => 0,
                        Alignment::Center => padding / 2,
                        Alignment::Right => padding,
                    };
                    (x, top)
                }
                ImagePlacement::Fullscreen => {
                    let top = area.height.saturating_sub(protocol.size().height) / 2;
                    (padding / 2, top as i16)
                }
                ImagePlacement::Avatar => {
                    let top = area.height.saturating_sub(protocol.size().height) / 2;
                    (padding / 2, top as i16)
                }
            };
            let position = SignedPosition::from((x as i16, y));
            frame.render_widget(SlicedImage::new(protocol, position), area);
            return true;
        }
        false
    }

    fn label(&self, id: i32) -> &'static str {
        if self.failed.contains(&id) || self.previews.contains_key(&id) {
            "Preview unavailable"
        } else if self
            .download
            .as_ref()
            .is_some_and(|download| download.image.id == id)
            || self
                .decoding
                .as_ref()
                .is_some_and(|(decoding, _)| decoding.id == id)
        {
            "Loading preview…"
        } else {
            "[preview]"
        }
    }

    pub async fn request_visible(&mut self, helper: &mut Helper) -> std::io::Result<()> {
        if self.download.is_none()
            && self.decoding.is_none()
            && let Some(image) = self.wanted_requests().into_iter().find(|image| {
                !self.failed.contains(&image.id)
                    && match image.kind {
                        ImageKind::Avatar => !self.avatar_cache.contains_key(&image.id),
                        ImageKind::Preview => !self.previews.contains_key(&image.id),
                        ImageKind::Fullscreen => self
                            .previews
                            .get(&image.id)
                            .is_none_or(|preview| !preview.large),
                    }
            })
        {
            let priority = if image.kind == ImageKind::Fullscreen {
                "high"
            } else {
                "low"
            };
            let request = helper
                .request(
                    "download",
                    json!({"file_id": image.id, "priority": priority}),
                )
                .await?;
            self.download = Some(Download {
                image,
                request,
                deadline: Instant::now() + DOWNLOAD_TIMEOUT,
            });
        }
        Ok(())
    }

    pub fn handle_reply(&mut self, reply: &Reply) -> bool {
        if self
            .download
            .as_ref()
            .is_some_and(|download| download.request == reply.id)
        {
            if reply.error.is_some() {
                self.fail_download();
            }
            return true;
        }
        false
    }

    pub fn handle_file(&mut self, file: DownloadedFile) -> bool {
        if !self
            .download
            .as_ref()
            .is_some_and(|download| download.image.id == file.id)
            || (!file.done && file.error.is_none())
        {
            return false;
        }
        if file.error.is_none()
            && let Some(path) = file.path
        {
            let image = self.download.take().expect("matched image download").image;
            let root = self.root.clone();
            let edge = match image.kind {
                ImageKind::Avatar => AVATAR_EDGE,
                ImageKind::Preview => PREVIEW_EDGE,
                ImageKind::Fullscreen => FULLSCREEN_EDGE,
            };
            self.decoding = Some((
                image,
                tokio::task::spawn_blocking(move || decode(&root, &path, edge)),
            ));
        } else {
            self.fail_download();
        }
        true
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.download.as_ref().map(|download| download.deadline)
    }

    pub fn fail_download(&mut self) {
        if let Some(download) = self.download.take() {
            self.mark_failed(download.image.id);
        }
    }

    pub async fn decoded(&mut self) {
        let Some((request, task)) = self.decoding.as_mut() else {
            return future::pending().await;
        };
        let image = task.await.ok().flatten();
        let ImageRequest { id, kind } = *request;
        self.decoding = None;
        if let Some(image) = image {
            let large = kind == ImageKind::Fullscreen;
            if large {
                for preview in self.previews.values_mut().filter(|preview| preview.large) {
                    preview.image = preview.image.thumbnail(PREVIEW_EDGE, PREVIEW_EDGE);
                    preview.protocol = None;
                    preview.large = false;
                }
            }
            let (cache, limit, keep): (&mut HashMap<i32, Preview>, usize, Vec<i32>) =
                if kind == ImageKind::Avatar {
                    let keep = self.wanted_avatars();
                    (&mut self.avatar_cache, AVATAR_CACHE_SIZE, keep)
                } else {
                    let keep = self.wanted_previews();
                    (&mut self.previews, CACHE_SIZE, keep)
                };
            if cache.len() >= limit && !cache.contains_key(&id) {
                let Some((&oldest, _)) = cache
                    .iter()
                    .filter(|(id, _)| !keep.contains(id))
                    .min_by_key(|(_, preview)| preview.drawn)
                else {
                    return;
                };
                cache.remove(&oldest);
            }
            cache.insert(
                id,
                Preview {
                    image,
                    protocol: None,
                    drawn: self.clock,
                    large,
                },
            );
        } else {
            self.mark_failed(id);
        }
    }

    fn mark_failed(&mut self, id: i32) {
        if self.failed.len() >= FAILED_LIMIT {
            let wanted = self.wanted();
            self.failed.retain(|id| wanted.contains(id));
        }
        self.failed.insert(id);
    }

    fn wanted_previews(&self) -> Vec<i32> {
        let mut seen = HashSet::new();
        self.visible
            .iter()
            .rev()
            .copied()
            .filter(|id| seen.insert(*id))
            .take(CACHE_SIZE)
            .collect()
    }

    fn wanted_avatars(&self) -> Vec<i32> {
        let mut seen = HashSet::new();
        self.avatars
            .iter()
            .copied()
            .filter(|id| seen.insert(*id))
            .take(AVATAR_CACHE_SIZE)
            .collect()
    }

    fn wanted_requests(&self) -> Vec<ImageRequest> {
        let mut requests: Vec<_> = self
            .wanted_previews()
            .into_iter()
            .map(|id| ImageRequest {
                id,
                kind: if self.fullscreen == Some(id) {
                    ImageKind::Fullscreen
                } else {
                    ImageKind::Preview
                },
            })
            .collect();
        requests.extend(self.wanted_avatars().into_iter().map(|id| ImageRequest {
            id,
            kind: ImageKind::Avatar,
        }));
        requests
    }

    fn wanted(&self) -> Vec<i32> {
        let mut ids = self.wanted_previews();
        ids.extend(self.wanted_avatars());
        ids
    }
}

#[cfg(unix)]
fn kitty_picker() -> Option<Picker> {
    use std::{
        io::{self, Write},
        time::Instant,
    };

    use ratatui_image::{
        FontSize,
        picker::cap_parser::{Parser, Response},
    };
    use rustix::event::{PollFd, PollFlags, poll};

    let fallback = Picker::halfblocks();
    let query = Parser::query(fallback.tmux_detected(), QueryStdioOptions::default());
    {
        let mut stdout = io::stdout().lock();
        stdout.write_all(query.as_bytes()).ok()?;
        stdout.flush().ok()?;
    }

    // Read only within the probe deadline, before crossterm starts reading keys.
    let input = io::stdin();
    let mut fds = [PollFd::new(&input, PollFlags::IN)];
    let deadline = Instant::now() + Duration::from_millis(250);
    let mut parser = Parser::default();
    let mut kitty = false;
    let mut cell = None;
    'probe: while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let timeout = remaining.try_into().ok()?;
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => break,
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => return None,
            Ok(_) if !fds[0].revents().contains(PollFlags::IN) => break,
            Ok(_) => {}
        }
        let mut byte = [0];
        if rustix::io::read(&input, &mut byte).ok()? == 0 {
            break;
        }
        for response in parser.push(char::from(byte[0])) {
            match response {
                Response::Kitty => kitty = true,
                Response::CellSize(Some((width, height))) if width > 0 && height > 0 => {
                    cell = Some(FontSize::new(width, height));
                }
                Response::Status => break 'probe,
                _ => {}
            }
        }
    }
    if !kitty {
        return None;
    }
    let size = cell
        .or_else(|| {
            let window = crossterm::terminal::window_size().ok()?;
            let width = window.width.checked_div(window.columns)?;
            let height = window.height.checked_div(window.rows)?;
            (width > 0 && height > 0).then_some(FontSize::new(width, height))
        })
        .unwrap_or_else(|| fallback.font_size());
    // The probe already supplied the cell size, so the picker only needs to encode.
    #[allow(deprecated)]
    let mut picker = Picker::from_fontsize(size);
    picker.set_protocol_type(ProtocolType::Kitty);
    Some(picker)
}

#[cfg(not(unix))]
fn kitty_picker() -> Option<Picker> {
    let terminal = std::env::var("TERM");
    let advertises_kitty = matches!(terminal.as_deref(), Ok("xterm-kitty" | "xterm-ghostty"))
        || (std::env::var_os("KITTY_WINDOW_ID").is_some() && std::env::var_os("TMUX").is_none());
    if !advertises_kitty {
        return None;
    }
    Picker::from_query_stdio_with_options(QueryStdioOptions {
        timeout: Duration::from_millis(250),
        ..QueryStdioOptions::default()
    })
    .ok()
    .filter(|picker| {
        picker.protocol_type() == ProtocolType::Kitty
            && picker.font_size().width > 0
            && picker.font_size().height > 0
    })
}

fn decode(root: &Path, path: &Path, edge: u32) -> Option<DynamicImage> {
    let path = local_file(root, path)?;
    let metadata = path.metadata().ok()?;
    if metadata.len() > FILE_LIMIT {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut reader = ImageReader::new(BufReader::new(file))
        .with_guessed_format()
        .ok()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(48 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    if image.width().max(image.height()) > edge {
        Some(image.thumbnail(edge, edge))
    } else {
        Some(image)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn animated_gif_uses_its_first_frame_and_preserves_transparency() {
        let directory = tempfile::tempdir().unwrap();
        let sticker = directory.path().join("sticker.gif");
        let mut first = image::RgbaImage::new(2, 1);
        first.put_pixel(1, 0, image::Rgba([255, 0, 0, 255]));
        let second = image::RgbaImage::from_pixel(2, 1, image::Rgba([0, 0, 255, 255]));
        let mut encoder = image::codecs::gif::GifEncoder::new(File::create(&sticker).unwrap());
        encoder.encode_frame(image::Frame::new(first)).unwrap();
        encoder.encode_frame(image::Frame::new(second)).unwrap();
        drop(encoder);

        let decoded = decode(directory.path(), &sticker, PREVIEW_EDGE)
            .unwrap()
            .to_rgba8();
        assert_eq!(decoded.get_pixel(0, 0).0[3], 0);
        assert_eq!(decoded.get_pixel(1, 0).0, [255, 0, 0, 255]);
    }

    #[test]
    fn sticker_uses_a_still_thumbnail_when_its_full_file_is_unsupported() {
        let mut message: Message = serde_json::from_value(json!({
            "id": 20, "chat_id": 1, "outgoing": false,
            "media": {"kind": "sticker", "file_id": 12, "mime": "video/mp4", "thumbnail": {"file_id": 12}}
        })).unwrap();
        assert!(ImageFiles::from_message(&message).is_none());
        message
            .media
            .as_mut()
            .unwrap()
            .thumbnail
            .as_mut()
            .unwrap()
            .file_id = 13;
        let image = ImageFiles::from_message(&message).unwrap();
        assert_eq!(image.title, "Sticker");
        assert_eq!(image.thumbnail, Some(13));
        assert_eq!(image.original, None);
    }

    #[test]
    fn preview_decoder_only_reads_bounded_files_from_the_helper_directory() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("helper");
        std::fs::create_dir(&root).unwrap();
        let photo = root.join("photo.png");
        DynamicImage::new_rgb8(640, 320).save(&photo).unwrap();

        let preview = decode(&root, &photo, PREVIEW_EDGE).unwrap();
        assert_eq!((preview.width(), preview.height()), (512, 256));
        let fullscreen = decode(&root, &photo, FULLSCREEN_EDGE).unwrap();
        assert_eq!((fullscreen.width(), fullscreen.height()), (640, 320));

        let external = directory.path().join("external.png");
        std::fs::copy(&photo, &external).unwrap();
        assert!(decode(&root, &external, PREVIEW_EDGE).is_none());
        std::fs::OpenOptions::new()
            .write(true)
            .open(&photo)
            .unwrap()
            .set_len(FILE_LIMIT + 1)
            .unwrap();
        assert!(decode(&root, &photo, PREVIEW_EDGE).is_none());
    }
}
