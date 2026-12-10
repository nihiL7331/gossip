use std::{
    collections::{HashMap, HashSet},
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
    text::Line,
    widgets::Paragraph,
};
use ratatui_image::{
    picker::{Picker, ProtocolType, cap_parser::QueryStdioOptions},
    sliced::{SignedPosition, SlicedImage, SlicedProtocol},
};
use serde_json::json;
use tokio::{task::JoinHandle, time::Instant};

use crate::{
    helper::{DownloadedFile, Helper, Message, Reply, local_file},
    reels,
};

pub const ROWS: u16 = 6;
pub const MAX_COLUMNS: u16 = 26;
const CACHE_SIZE: usize = 8;
const FAILED_LIMIT: usize = 96;
const FILE_LIMIT: u64 = 20 * 1024 * 1024;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(45);

struct Preview {
    image: DynamicImage,
    protocol: Option<(u16, SlicedProtocol)>,
    drawn: u64,
}

struct Download {
    id: i32,
    request: u64,
    deadline: Instant,
}

pub struct Photos {
    picker: Option<Picker>,
    root: PathBuf,
    visible: Vec<i32>,
    previews: HashMap<i32, Preview>,
    failed: HashSet<i32>,
    download: Option<Download>,
    decoding: Option<(i32, JoinHandle<Option<DynamicImage>>)>,
    clock: u64,
}

impl Photos {
    pub fn new(root: PathBuf) -> Self {
        Self {
            picker: kitty_picker(),
            root,
            visible: Vec::new(),
            previews: HashMap::new(),
            failed: HashSet::new(),
            download: None,
            decoding: None,
            clock: 0,
        }
    }

    pub fn file_id(&self, message: &Message) -> Option<i32> {
        self.picker.as_ref()?;
        message
            .media
            .as_ref()
            .filter(|media| media.kind == "photo" && !media.view_once)
            .and_then(|media| {
                media
                    .thumbnail
                    .as_ref()
                    .map(|thumbnail| thumbnail.file_id)
                    .filter(|id| *id > 0)
                    .or_else(|| {
                        (media.size <= FILE_LIMIT && media.file_id > 0).then_some(media.file_id)
                    })
            })
            .or_else(|| reels::thumbnail(message))
    }

    pub fn begin_frame(&mut self) {
        self.visible.clear();
        self.clock += 1;
    }

    pub fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        id: i32,
        row: u16,
        skipped: u16,
        outgoing: bool,
    ) {
        self.visible.push(id);
        if let Some(preview) = self.previews.get_mut(&id) {
            preview.drawn = self.clock;
            let width = area.width.min(MAX_COLUMNS);
            if preview
                .protocol
                .as_ref()
                .is_none_or(|(columns, _)| *columns != width)
                && let Some(picker) = &self.picker
            {
                preview.protocol = SlicedProtocol::new(
                    picker,
                    preview.image.clone(),
                    Some(Size::new(width, ROWS)),
                )
                .ok()
                .map(|protocol| (width, protocol));
            }
            if let Some((_, protocol)) = &preview.protocol {
                let x = if outgoing {
                    area.width.saturating_sub(protocol.size().width)
                } else {
                    0
                };
                let position = SignedPosition::from((x as i16, row as i16 - skipped as i16));
                frame.render_widget(SlicedImage::new(protocol, position), area);
                return;
            }
        }
        let label = if self.failed.contains(&id) || self.previews.contains_key(&id) {
            "Preview unavailable"
        } else if self
            .download
            .as_ref()
            .is_some_and(|download| download.id == id)
            || self
                .decoding
                .as_ref()
                .is_some_and(|(decoding, _)| *decoding == id)
        {
            "Loading preview…"
        } else {
            "[preview]"
        };
        let alignment = if outgoing {
            Alignment::Right
        } else {
            Alignment::Left
        };
        frame.render_widget(
            Paragraph::new(Line::from(label).alignment(alignment)),
            Rect::new(area.x, area.y + row, area.width, 1),
        );
    }

    pub async fn request_visible(&mut self, helper: &mut Helper) -> std::io::Result<()> {
        if self.download.is_none()
            && self.decoding.is_none()
            && let Some(id) = self
                .wanted()
                .into_iter()
                .find(|id| !self.previews.contains_key(id) && !self.failed.contains(id))
        {
            let request = helper
                .request("download", json!({"file_id": id, "priority": "low"}))
                .await?;
            self.download = Some(Download {
                id,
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
            .is_some_and(|download| download.id == file.id)
            || (!file.done && file.error.is_none())
        {
            return false;
        }
        if file.error.is_none()
            && let Some(path) = file.path
        {
            self.download = None;
            let root = self.root.clone();
            self.decoding = Some((
                file.id,
                tokio::task::spawn_blocking(move || decode(&root, &path)),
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
            self.mark_failed(download.id);
        }
    }

    pub async fn decoded(&mut self) {
        let Some((id, task)) = self.decoding.as_mut() else {
            return future::pending().await;
        };
        let image = task.await.ok().flatten();
        let id = *id;
        self.decoding = None;
        if let Some(image) = image {
            if self.previews.len() >= CACHE_SIZE {
                let wanted = self.wanted();
                let Some((&oldest, _)) = self
                    .previews
                    .iter()
                    .filter(|(id, _)| !wanted.contains(id))
                    .min_by_key(|(_, preview)| preview.drawn)
                else {
                    return;
                };
                self.previews.remove(&oldest);
            }
            self.previews.insert(
                id,
                Preview {
                    image,
                    protocol: None,
                    drawn: self.clock,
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

    fn wanted(&self) -> Vec<i32> {
        let mut seen = HashSet::new();
        self.visible
            .iter()
            .rev()
            .copied()
            .filter(|id| seen.insert(*id))
            .take(CACHE_SIZE)
            .collect()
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

fn decode(root: &Path, path: &Path) -> Option<DynamicImage> {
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
    Some(reader.decode().ok()?.thumbnail(512, 512))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_decoder_only_reads_bounded_files_from_the_helper_directory() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("helper");
        std::fs::create_dir(&root).unwrap();
        let photo = root.join("photo.png");
        DynamicImage::new_rgb8(640, 320).save(&photo).unwrap();

        let preview = decode(&root, &photo).unwrap();
        assert_eq!((preview.width(), preview.height()), (512, 256));

        let external = directory.path().join("external.png");
        std::fs::copy(&photo, &external).unwrap();
        assert!(decode(&root, &external).is_none());
        std::fs::OpenOptions::new()
            .write(true)
            .open(&photo)
            .unwrap()
            .set_len(FILE_LIMIT + 1)
            .unwrap();
        assert!(decode(&root, &photo).is_none());
    }
}
