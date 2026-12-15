use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    process::{Child, Command},
    sync::watch,
    time::{sleep, timeout},
};

use super::{
    CookieEntry,
    browser_sessions::{read_chromium_cookies_db, read_firefox_cookies_db},
    build_cookie_header, network_spec,
};
use crate::helper::Network;

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const POLL_INTERVAL: Duration = Duration::from_millis(750);
const CDP_IO_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserKind {
    Chromium,
    Firefox,
}

#[derive(Clone, Debug)]
pub struct BrowserBinary {
    pub name: String,
    pub path: PathBuf,
    pub kind: BrowserKind,
}

struct CandidateSpec {
    binary: &'static str,
    display_name: &'static str,
    kind: BrowserKind,
}

const CHROMIUM_CANDIDATES: &[CandidateSpec] = &[
    CandidateSpec {
        binary: "helium",
        display_name: "Helium",
        kind: BrowserKind::Chromium,
    },
    CandidateSpec {
        binary: "helium-browser",
        display_name: "Helium",
        kind: BrowserKind::Chromium,
    },
    CandidateSpec {
        binary: "google-chrome",
        display_name: "Google Chrome",
        kind: BrowserKind::Chromium,
    },
    CandidateSpec {
        binary: "google-chrome-stable",
        display_name: "Google Chrome",
        kind: BrowserKind::Chromium,
    },
    CandidateSpec {
        binary: "chromium",
        display_name: "Chromium",
        kind: BrowserKind::Chromium,
    },
    CandidateSpec {
        binary: "chromium-browser",
        display_name: "Chromium",
        kind: BrowserKind::Chromium,
    },
    CandidateSpec {
        binary: "brave-browser",
        display_name: "Brave",
        kind: BrowserKind::Chromium,
    },
    CandidateSpec {
        binary: "brave",
        display_name: "Brave",
        kind: BrowserKind::Chromium,
    },
    CandidateSpec {
        binary: "vivaldi",
        display_name: "Vivaldi",
        kind: BrowserKind::Chromium,
    },
    CandidateSpec {
        binary: "vivaldi-stable",
        display_name: "Vivaldi",
        kind: BrowserKind::Chromium,
    },
    CandidateSpec {
        binary: "microsoft-edge",
        display_name: "Microsoft Edge",
        kind: BrowserKind::Chromium,
    },
    CandidateSpec {
        binary: "microsoft-edge-stable",
        display_name: "Microsoft Edge",
        kind: BrowserKind::Chromium,
    },
    CandidateSpec {
        binary: "opera",
        display_name: "Opera",
        kind: BrowserKind::Chromium,
    },
    CandidateSpec {
        binary: "thorium-browser",
        display_name: "Thorium",
        kind: BrowserKind::Chromium,
    },
];

const FIREFOX_CANDIDATES: &[CandidateSpec] = &[
    CandidateSpec {
        binary: "firefox",
        display_name: "Firefox",
        kind: BrowserKind::Firefox,
    },
    CandidateSpec {
        binary: "firefox-esr",
        display_name: "Firefox ESR",
        kind: BrowserKind::Firefox,
    },
    CandidateSpec {
        binary: "zen",
        display_name: "Zen",
        kind: BrowserKind::Firefox,
    },
    CandidateSpec {
        binary: "zen-browser",
        display_name: "Zen",
        kind: BrowserKind::Firefox,
    },
    CandidateSpec {
        binary: "librewolf",
        display_name: "LibreWolf",
        kind: BrowserKind::Firefox,
    },
    CandidateSpec {
        binary: "floorp",
        display_name: "Floorp",
        kind: BrowserKind::Firefox,
    },
];

pub fn find_login_browser() -> Option<BrowserBinary> {
    if let Some(desktop) = default_desktop_browser() {
        for binary in desktop_to_binaries(&desktop) {
            if let Some(spec) = CHROMIUM_CANDIDATES
                .iter()
                .chain(FIREFOX_CANDIDATES.iter())
                .find(|candidate| candidate.binary == *binary)
                && let Some(path) = find_in_path(spec.binary)
            {
                return Some(BrowserBinary {
                    name: spec.display_name.to_owned(),
                    path,
                    kind: spec.kind,
                });
            }
        }
    }

    for spec in CHROMIUM_CANDIDATES.iter().chain(FIREFOX_CANDIDATES.iter()) {
        if let Some(path) = find_in_path(spec.binary) {
            return Some(BrowserBinary {
                name: spec.display_name.to_owned(),
                path,
                kind: spec.kind,
            });
        }
    }
    None
}

fn desktop_to_binaries(desktop: &str) -> &'static [&'static str] {
    let lower = desktop.trim().to_ascii_lowercase();
    if lower.contains("helium") {
        &["helium", "helium-browser"]
    } else if lower.contains("chrome") {
        &["google-chrome", "google-chrome-stable"]
    } else if lower.contains("chromium") {
        &["chromium", "chromium-browser"]
    } else if lower.contains("brave") {
        &["brave-browser", "brave"]
    } else if lower.contains("vivaldi") {
        &["vivaldi", "vivaldi-stable"]
    } else if lower.contains("edge") {
        &["microsoft-edge", "microsoft-edge-stable"]
    } else if lower.contains("opera") {
        &["opera"]
    } else if lower.contains("thorium") {
        &["thorium-browser"]
    } else if lower.contains("firefox") {
        &["firefox", "firefox-esr"]
    } else if lower.contains("zen") {
        &["zen", "zen-browser"]
    } else if lower.contains("librewolf") {
        &["librewolf"]
    } else if lower.contains("floorp") {
        &["floorp"]
    } else {
        &[]
    }
}

fn default_desktop_browser() -> Option<String> {
    let mut child = std::process::Command::new("xdg-settings")
        .args(["get", "default-web-browser"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                let output = child.wait_with_output().ok()?;
                let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                return (!text.is_empty()).then_some(text);
            }
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        }
    }
}

fn find_in_path(binary: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        match &mut self.child {
            Some(child) => child.try_wait(),
            None => Ok(None),
        }
    }

    async fn shutdown(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill().await;
            let _ = timeout(Duration::from_secs(2), child.wait()).await;
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.start_kill();
        }
    }
}

pub async fn run_isolated_login(
    network: Network,
    browser: BrowserBinary,
    mut cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    let spec = network_spec(network).ok_or_else(|| "Unsupported network".to_owned())?;
    let profile_dir =
        tempfile::tempdir().map_err(|error| format!("Could not create temp profile: {error}"))?;

    let mut command = Command::new(&browser.path);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    match browser.kind {
        BrowserKind::Chromium => {
            command
                .arg(format!("--user-data-dir={}", profile_dir.path().display()))
                .arg("--remote-debugging-port=0")
                .arg("--no-first-run")
                .arg("--no-default-browser-check")
                .arg("--password-store=basic")
                .arg("--new-window")
                .arg(spec.login_url);
        }
        BrowserKind::Firefox => {
            command
                .arg("--new-instance")
                .arg("--profile")
                .arg(profile_dir.path())
                .arg(spec.login_url);
        }
    }

    let child = command
        .spawn()
        .map_err(|error| format!("Could not launch {}: {error}", browser.name))?;
    let mut guard = ChildGuard::new(child);

    loop {
        if *cancel.borrow() {
            guard.shutdown().await;
            return Err("Login window cancelled".to_owned());
        }

        let entries = match browser.kind {
            BrowserKind::Chromium => poll_chromium_cookies(profile_dir.path(), network).await,
            BrowserKind::Firefox => {
                let db = profile_dir.path().join("cookies.sqlite");
                if db.is_file() {
                    read_firefox_cookies_db(&db, network)
                } else {
                    Vec::new()
                }
            }
        };

        if let Some((_, cookie_header, _)) = build_cookie_header(network, &entries) {
            guard.shutdown().await;
            return Ok(cookie_header);
        }

        if let Ok(Some(_status)) = guard.try_wait() {
            // Check cookies one final time after browser exits in case it flushed on close.
            let final_entries = match browser.kind {
                BrowserKind::Chromium => read_chromium_profile_db(profile_dir.path(), network),
                BrowserKind::Firefox => {
                    let db = profile_dir.path().join("cookies.sqlite");
                    if db.is_file() {
                        read_firefox_cookies_db(&db, network)
                    } else {
                        Vec::new()
                    }
                }
            };
            if let Some((_, cookie_header, _)) = build_cookie_header(network, &final_entries) {
                return Ok(cookie_header);
            }
            return Err(format!(
                "{} window closed before login completed.",
                browser.name
            ));
        }

        tokio::select! {
            _ = cancel.changed() => {
                if *cancel.borrow() {
                    guard.shutdown().await;
                    return Err("Login window cancelled".to_owned());
                }
            }
            () = sleep(POLL_INTERVAL) => {}
        }
    }
}

async fn poll_chromium_cookies(profile_dir: &Path, network: Network) -> Vec<CookieEntry> {
    if let Ok(raw) = fs::read_to_string(profile_dir.join("DevToolsActivePort")) {
        let mut lines = raw.lines();
        if let Some(port) = lines
            .next()
            .and_then(|line| line.trim().parse::<u16>().ok())
            && let Some(ws_path) = lines.next().map(str::trim).filter(|s| s.starts_with('/'))
        {
            if let Ok(entries) = cdp_get_cookies(port, ws_path, "Storage.getCookies").await
                && !entries.is_empty()
            {
                return entries;
            }
            if let Ok(Some(page_ws_path)) = cdp_first_page_ws_path(port).await
                && let Ok(entries) =
                    cdp_get_cookies(port, &page_ws_path, "Network.getAllCookies").await
                && !entries.is_empty()
            {
                return entries;
            }
        }
    }

    read_chromium_profile_db(profile_dir, network)
}

fn read_chromium_profile_db(profile_dir: &Path, network: Network) -> Vec<CookieEntry> {
    for rel in ["Default/Network/Cookies", "Default/Cookies"] {
        let db = profile_dir.join(rel);
        if db.is_file() {
            let entries = read_chromium_cookies_db(&db, network, &[]);
            if !entries.is_empty() {
                return entries;
            }
        }
    }
    Vec::new()
}

async fn cdp_first_page_ws_path(port: u16) -> io::Result<Option<String>> {
    timeout(CDP_IO_TIMEOUT, async {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
        let req = format!(
            "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await?;
        let mut resp = Vec::new();
        stream.take(512 * 1024).read_to_end(&mut resp).await?;
        let text = String::from_utf8_lossy(&resp);
        let Some((_, body)) = text.split_once("\r\n\r\n") else {
            return Ok(None);
        };
        let Ok(Value::Array(targets)) = serde_json::from_str::<Value>(body) else {
            return Ok(None);
        };
        for target in targets {
            if target.get("type").and_then(Value::as_str) == Some("page")
                && let Some(ws_url) = target.get("webSocketDebuggerUrl").and_then(Value::as_str)
                && let Some(path) = ws_url_path(ws_url)
            {
                return Ok(Some(path));
            }
        }
        Ok(None)
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "CDP /json/list timed out"))?
}

fn ws_url_path(ws_url: &str) -> Option<String> {
    let rest = ws_url.strip_prefix("ws://")?;
    let (_, path) = rest.split_once('/')?;
    Some(format!("/{path}"))
}

pub async fn cdp_get_cookies(
    port: u16,
    ws_path: &str,
    method: &str,
) -> io::Result<Vec<CookieEntry>> {
    timeout(CDP_IO_TIMEOUT, async {
        let stream = TcpStream::connect(("127.0.0.1", port)).await?;
        let mut reader = BufReader::new(stream);

        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|error| io::Error::other(error.to_string()))?;
        let key = BASE64.encode(nonce);

        let handshake = format!(
            "GET {ws_path} HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {key}\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        reader.get_mut().write_all(handshake.as_bytes()).await?;

        let mut status_line = String::new();
        reader.read_line(&mut status_line).await?;
        if !status_line.contains("101") {
            return Err(io::Error::other("WebSocket upgrade failed"));
        }

        let expected_accept = websocket_accept_key(&key);
        let mut accept_ok = false;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, value)) = trimmed.split_once(':')
                && name.trim().eq_ignore_ascii_case("sec-websocket-accept")
                && value.trim() == expected_accept
            {
                accept_ok = true;
            }
        }
        if !accept_ok {
            return Err(io::Error::other("Invalid Sec-WebSocket-Accept"));
        }

        let payload = serde_json::to_vec(&json!({ "id": 1, "method": method }))?;
        write_ws_frame(reader.get_mut(), 0x81, &payload).await?;

        let mut fragmented = Vec::new();
        loop {
            let (opcode, fin, data) = read_ws_frame(&mut reader).await?;
            match opcode {
                0x8 => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "WS closed")),
                0x9 => {
                    // Ping -> Pong
                    write_ws_frame(reader.get_mut(), 0x8A, &data).await?;
                }
                0xA => {} // Pong
                0x1 | 0x0 => {
                    if opcode == 0x1 {
                        fragmented.clear();
                    }
                    fragmented.extend_from_slice(&data);
                    if !fin {
                        continue;
                    }
                    let Ok(msg) = serde_json::from_slice::<Value>(&fragmented) else {
                        fragmented.clear();
                        continue;
                    };
                    if msg.get("id").and_then(Value::as_u64) != Some(1) {
                        fragmented.clear();
                        continue;
                    }
                    if msg.get("error").is_some() {
                        return Err(io::Error::other("CDP returned error"));
                    }
                    let cookies = msg
                        .get("result")
                        .and_then(|res| res.get("cookies"))
                        .and_then(Value::as_array)
                        .ok_or_else(|| io::Error::other("Missing CDP cookies array"))?;
                    return Ok(parse_cdp_cookies(cookies));
                }
                _ => {}
            }
        }
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "CDP WebSocket timed out"))?
}

fn parse_cdp_cookies(items: &[Value]) -> Vec<CookieEntry> {
    let mut entries = Vec::with_capacity(items.len());
    for item in items {
        let Some(host) = item.get("domain").and_then(Value::as_str) else {
            continue;
        };
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(value) = item.get("value").and_then(Value::as_str) else {
            continue;
        };
        let expires = item.get("expires").and_then(Value::as_f64).unwrap_or(-1.0);
        let last_updated = if expires > 0.0 {
            expires as i64
        } else {
            i64::MAX
        };
        entries.push(CookieEntry {
            host: host.to_owned(),
            name: name.to_owned(),
            value: value.to_owned(),
            last_updated,
        });
    }
    entries
}

pub fn websocket_accept_key(client_key: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(client_key.as_bytes());
    hasher.update(WS_GUID.as_bytes());
    BASE64.encode(hasher.finalize())
}

async fn write_ws_frame<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    first_byte: u8,
    payload: &[u8],
) -> io::Result<()> {
    let mut mask = [0u8; 4];
    getrandom::fill(&mut mask).map_err(|error| io::Error::other(error.to_string()))?;

    let mut frame = Vec::with_capacity(14 + payload.len());
    frame.push(first_byte);
    let len = payload.len();
    if len < 126 {
        frame.push(0x80 | (len as u8));
    } else if len <= u16::MAX as usize {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (i, byte) in payload.iter().enumerate() {
        frame.push(byte ^ mask[i % 4]);
    }
    writer.write_all(&frame).await?;
    writer.flush().await
}

async fn read_ws_frame<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
) -> io::Result<(u8, bool, Vec<u8>)> {
    let mut header = [0u8; 2];
    reader.read_exact(&mut header).await?;
    let fin = header[0] & 0x80 != 0;
    let opcode = header[0] & 0x0F;
    let masked = header[1] & 0x80 != 0;
    let len_code = header[1] & 0x7F;

    let payload_len: usize = match len_code {
        0..=125 => usize::from(len_code),
        126 => {
            let mut ext = [0u8; 2];
            reader.read_exact(&mut ext).await?;
            usize::from(u16::from_be_bytes(ext))
        }
        _ => {
            let mut ext = [0u8; 8];
            reader.read_exact(&mut ext).await?;
            let raw = u64::from_be_bytes(ext);
            usize::try_from(raw).map_err(|_| io::Error::other("WS frame too large"))?
        }
    };

    if payload_len > 16 * 1024 * 1024 {
        return Err(io::Error::other("WS frame exceeded limit"));
    }

    let mask = if masked {
        let mut buf = [0u8; 4];
        reader.read_exact(&mut buf).await?;
        Some(buf)
    } else {
        None
    };

    let mut payload = vec![0u8; payload_len];
    reader.read_exact(&mut payload).await?;
    if let Some(mask) = mask {
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
    }
    Ok((opcode, fin, payload))
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn computes_rfc6455_accept_key() {
        assert_eq!(
            websocket_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[tokio::test]
    async fn cdp_websocket_client_fetches_cookies_over_localhost() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut key = String::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some((name, val)) = line.split_once(':')
                    && name.trim().eq_ignore_ascii_case("sec-websocket-key")
                {
                    key = val.trim().to_owned();
                }
            }
            let accept = websocket_accept_key(&key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            reader.get_mut().write_all(resp.as_bytes()).await.unwrap();

            let (opcode, fin, req_bytes) = read_ws_frame(&mut reader).await.unwrap();
            assert_eq!(opcode, 0x1);
            assert!(fin);
            let req: Value = serde_json::from_slice(&req_bytes).unwrap();
            assert_eq!(req["method"], "Storage.getCookies");

            let body = serde_json::to_vec(&json!({
                "id": 1,
                "result": {
                    "cookies": [
                        {"domain": ".instagram.com", "name": "sessionid", "value": "s_123", "expires": 9999999999.0},
                        {"domain": ".instagram.com", "name": "ds_user_id", "value": "555", "expires": 9999999999.0},
                        {"domain": ".instagram.com", "name": "csrftoken", "value": "c_456", "expires": 9999999999.0}
                    ]
                }
            }))
            .unwrap();
            let mut frame = vec![0x81];
            assert!(body.len() >= 126);
            frame.push(126);
            frame.extend_from_slice(&(body.len() as u16).to_be_bytes());
            frame.extend_from_slice(&body);
            reader.get_mut().write_all(&frame).await.unwrap();
        });

        let entries = cdp_get_cookies(port, "/devtools/browser/test", "Storage.getCookies")
            .await
            .unwrap();
        server.await.unwrap();

        let (account, header, count) = build_cookie_header(Network::Instagram, &entries).unwrap();
        assert_eq!(account, "555");
        assert_eq!(count, 3);
        assert_eq!(header, "csrftoken=c_456; ds_user_id=555; sessionid=s_123");
    }
}
