use std::{
    future,
    io::{Cursor, ErrorKind, Write},
    process::Stdio,
    time::Duration,
};

use image::{DynamicImage, ImageFormat, ImageReader, Limits};
use serde::Serialize;
use tempfile::NamedTempFile;
use tokio::{io::AsyncReadExt, process::Command, task::JoinHandle, time::timeout};

use crate::helper::Network;

const TIMEOUT: Duration = Duration::from_secs(3);
const IMAGE_LIMIT: u64 = 20 * 1024 * 1024;
const INSTAGRAM_IMAGE_LIMIT: u64 = 8_000_000;
const TEXT_LIMIT: u64 = 64 * 1024;
const TARGET_LIMIT: u64 = 16 * 1024;

#[derive(Default)]
pub struct Clipboard {
    pending: Option<(i64, JoinHandle<Result<Paste, String>>)>,
}

pub enum Paste {
    Image(Attachment),
    Text(String),
}

pub struct Attachment {
    // The helper opens the file by path when Enter is pressed. Keep it alive
    // with the draft so a failed send can be retried.
    _file: NamedTempFile,
    pub upload: UploadFile,
    pub preview: Option<DynamicImage>,
}

#[derive(Serialize)]
pub struct UploadFile {
    pub path: String,
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i64,
    ctime_ns: i64,
}

impl Clipboard {
    pub fn start(&mut self, room: i64, network: Network) {
        if self.pending.is_none() {
            self.pending = Some((
                room,
                tokio::spawn(async move {
                    timeout(TIMEOUT, read(network))
                        .await
                        .unwrap_or_else(|_| Err("The clipboard did not respond".into()))
                }),
            ));
        }
    }

    pub fn reading(&self, room: i64) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|(active, _)| *active == room)
    }

    pub fn cancel(&mut self) {
        if let Some((_, task)) = self.pending.take() {
            task.abort();
        }
    }

    pub async fn finished(&mut self) -> (i64, Result<Paste, String>) {
        let Some((room, task)) = &mut self.pending else {
            return future::pending().await;
        };
        let result = task
            .await
            .unwrap_or_else(|_| Err("Could not read the clipboard".into()));
        let room = *room;
        self.pending = None;
        (room, result)
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        self.cancel();
    }
}

async fn read(network: Network) -> Result<Paste, String> {
    let targets = read_target("TARGETS", TARGET_LIMIT).await?;
    if targets.len() as u64 > TARGET_LIMIT {
        return Err("The clipboard advertised too many formats".into());
    }
    let targets = String::from_utf8_lossy(&targets);
    if let Some(target) = ["image/png", "image/jpeg", "image/webp"]
        .into_iter()
        .find(|target| targets.lines().any(|line| line.trim() == *target))
    {
        let limit = if network == Network::Instagram {
            INSTAGRAM_IMAGE_LIMIT
        } else {
            IMAGE_LIMIT
        };
        let bytes = read_target(target, limit).await?;
        if bytes.len() as u64 > limit {
            let max = if network == Network::Instagram {
                "8 MB"
            } else {
                "20 MiB"
            };
            return Err(format!("Clipboard image exceeds the {max} limit"));
        }
        let attachment = tokio::task::spawn_blocking(move || stage_image(&bytes))
            .await
            .map_err(|_| "Could not stage clipboard image".to_owned())??;
        return Ok(Paste::Image(attachment));
    }

    if let Some(target) = [
        "UTF8_STRING",
        "text/plain;charset=utf-8",
        "text/plain",
        "STRING",
    ]
    .into_iter()
    .find(|target| targets.lines().any(|line| line.trim() == *target))
    {
        let bytes = read_target(target, TEXT_LIMIT).await?;
        if bytes.len() as u64 > TEXT_LIMIT {
            return Err("Clipboard text is too long".into());
        }
        let text = if target == "STRING" {
            bytes.into_iter().map(char::from).collect()
        } else {
            String::from_utf8_lossy(&bytes).into_owned()
        };
        return Ok(Paste::Text(text));
    }
    Err("Clipboard has no PNG, JPEG, WebP, or text".into())
}

async fn read_target(target: &str, limit: u64) -> Result<Vec<u8>, String> {
    let mut child = Command::new("xclip")
        .args(["-selection", "clipboard", "-out", "-target", target])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            if error.kind() == ErrorKind::NotFound {
                "Install xclip to paste from the X11 clipboard"
            } else {
                "Could not start xclip"
            }
            .to_owned()
        })?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .expect("piped xclip stdout")
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| "Could not read from xclip".to_owned())?;
    if bytes.len() as u64 > limit {
        // Waiting after hitting the cap could block if xclip is still writing.
        return Ok(bytes);
    }
    if !child.wait().await.is_ok_and(|status| status.success()) {
        return Err("Could not read the X11 clipboard".into());
    }
    Ok(bytes)
}

fn stage_image(bytes: &[u8]) -> Result<Attachment, String> {
    let (format, suffix) = match image::guess_format(bytes) {
        Ok(ImageFormat::Png) => (ImageFormat::Png, ".png"),
        Ok(ImageFormat::Jpeg) => (ImageFormat::Jpeg, ".jpg"),
        Ok(ImageFormat::WebP) => (ImageFormat::WebP, ".webp"),
        _ => return Err("Clipboard image is not PNG, JPEG, or WebP".into()),
    };
    ImageReader::with_format(Cursor::new(bytes), format)
        .into_dimensions()
        .map_err(|_| "Clipboard image is damaged".to_owned())?;
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(48 * 1024 * 1024);
    reader.limits(limits);
    let preview = reader.decode().ok().map(|image| image.thumbnail(128, 128));

    let stage_error = |error| format!("Could not stage clipboard image: {error}");
    let mut file = tempfile::Builder::new()
        .prefix("clipboard-")
        .suffix(suffix)
        .tempfile()
        .map_err(stage_error)?;
    file.write_all(bytes).map_err(stage_error)?;
    let path = file
        .path()
        .canonicalize()
        .map_err(stage_error)?
        .into_os_string()
        .into_string()
        .map_err(|_| "The temporary image path is not UTF-8".to_owned())?;
    let meta = file.as_file().metadata().map_err(stage_error)?;

    #[cfg(unix)]
    let (dev, ino, mtime_ns, ctime_ns) = {
        use std::os::unix::fs::MetadataExt;
        (
            meta.dev(),
            meta.ino(),
            meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
            meta.ctime() * 1_000_000_000 + meta.ctime_nsec(),
        )
    };
    #[cfg(not(unix))]
    let (dev, ino, mtime_ns, ctime_ns) = {
        let mtime = meta.modified().map_err(stage_error)?;
        let nanos = mtime
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| "Clipboard file has an invalid timestamp".to_owned())?
            .as_nanos() as i64;
        (0, 0, nanos, 0)
    };

    let upload = UploadFile {
        path,
        dev,
        ino,
        size: meta.len(),
        mtime_ns,
        ctime_ns,
    };
    Ok(Attachment {
        _file: file,
        upload,
        preview,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_image_exists_until_its_draft_drops_it() {
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 2)
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        let attachment = stage_image(png.get_ref()).unwrap();
        let path = attachment.upload.path.clone();
        assert!(path.ends_with(".png"));
        assert_eq!(std::fs::read(&path).unwrap(), png.into_inner());
        drop(attachment);
        assert!(!std::path::Path::new(&path).exists());
        assert!(stage_image(b"not an image").is_err());
    }
}
