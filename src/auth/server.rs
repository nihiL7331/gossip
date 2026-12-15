use std::{
    collections::HashMap, error::Error, io, net::SocketAddr, process::Stdio, sync::Arc,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    process::Command,
    sync::{Mutex, oneshot, watch},
    task::JoinHandle,
    time::{sleep, timeout},
};

use super::{
    DetectedSession,
    browser_login::{self, BrowserBinary},
    browser_sessions, network_spec, parse_manual_cookies, random_hex,
};
use crate::helper::Network;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_GRACE: Duration = Duration::from_millis(1500);

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginBrowserStatus {
    Idle,
    Waiting,
    Captured,
    Error,
}

#[derive(Clone, Debug, Serialize)]
pub struct BrowserLoginState {
    pub available: bool,
    pub browser_name: Option<String>,
    pub network: Option<String>,
    pub status: LoginBrowserStatus,
    pub message: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PublicSession {
    pub id: String,
    pub browser: String,
    pub profile: String,
    pub account_id: String,
    pub cookie_count: usize,
}

impl From<&DetectedSession> for PublicSession {
    fn from(session: &DetectedSession) -> Self {
        Self {
            id: session.id.clone(),
            browser: session.browser.clone(),
            profile: session.profile.clone(),
            account_id: session.account_id.clone(),
            cookie_count: session.cookie_count,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct PublicNetworkState {
    pub network: String,
    pub title: String,
    pub sessions: Vec<PublicSession>,
    pub connected: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct PublicAuthState {
    pub multi_network: bool,
    pub networks: Vec<PublicNetworkState>,
    pub browser_login: BrowserLoginState,
    pub completed: bool,
}

pub struct NetworkState {
    pub network: Network,
    pub title: String,
    pub sessions: Vec<DetectedSession>,
    pub connected: Option<String>,
}

pub struct AuthServerState {
    pub multi_network: bool,
    pub networks: Vec<NetworkState>,
    pub auth_token: String,
    pub expected_origin: String,
    pub login_browser: Option<BrowserBinary>,
    pub login_network: Option<Network>,
    pub login_status: LoginBrowserStatus,
    pub login_message: Option<String>,
    pub login_cancel: Option<watch::Sender<bool>>,
    pub login_task: Option<JoinHandle<()>>,
    pub completed: bool,
    pub result_tx: Option<oneshot::Sender<Vec<(Network, String)>>>,
}

fn managed_networks(target: Option<Network>) -> Vec<Network> {
    match target {
        Some(network) => vec![network],
        None => vec![Network::Messenger, Network::Instagram],
    }
}

fn parse_network_name(name: &str) -> Option<Network> {
    match name {
        "messenger" => Some(Network::Messenger),
        "instagram" => Some(Network::Instagram),
        _ => None,
    }
}

fn detect_for_networks(targets: &[Network]) -> Vec<(Network, Vec<DetectedSession>)> {
    targets
        .iter()
        .map(|&network| (network, browser_sessions::detect_sessions(network)))
        .collect()
}

impl AuthServerState {
    pub fn new(
        target: Option<Network>,
        auth_token: String,
        port: u16,
        initial_sessions: Vec<(Network, Vec<DetectedSession>)>,
        login_browser: Option<BrowserBinary>,
        result_tx: oneshot::Sender<Vec<(Network, String)>>,
    ) -> Self {
        let mut sessions_by_net = initial_sessions;
        let networks = managed_networks(target)
            .into_iter()
            .map(|network| {
                let title = network_spec(network)
                    .map_or_else(|| network.name(), |spec| spec.title)
                    .to_owned();
                let sessions = sessions_by_net
                    .iter()
                    .position(|(n, _)| *n == network)
                    .map(|idx| sessions_by_net.swap_remove(idx).1)
                    .unwrap_or_default();
                NetworkState {
                    network,
                    title,
                    sessions,
                    connected: None,
                }
            })
            .collect();

        Self {
            multi_network: target.is_none(),
            networks,
            auth_token,
            expected_origin: format!("http://127.0.0.1:{port}"),
            login_browser,
            login_network: None,
            login_status: LoginBrowserStatus::Idle,
            login_message: None,
            login_cancel: None,
            login_task: None,
            completed: false,
            result_tx: Some(result_tx),
        }
    }

    pub fn public_state(&self) -> PublicAuthState {
        PublicAuthState {
            multi_network: self.multi_network,
            networks: self
                .networks
                .iter()
                .map(|net| PublicNetworkState {
                    network: net.network.name().to_owned(),
                    title: net.title.clone(),
                    sessions: net.sessions.iter().map(PublicSession::from).collect(),
                    connected: net.connected.is_some(),
                })
                .collect(),
            browser_login: BrowserLoginState {
                available: self.login_browser.is_some(),
                browser_name: self.login_browser.as_ref().map(|b| b.name.clone()),
                network: self.login_network.map(|n| n.name().to_owned()),
                status: self.login_status.clone(),
                message: self.login_message.clone(),
            },
            completed: self.completed,
        }
    }

    fn resolve_network(&self, name: Option<&str>) -> Result<Network, &'static str> {
        if let Some(name) = name {
            let parsed = parse_network_name(name).ok_or("Unknown network.")?;
            if self.networks.iter().any(|net| net.network == parsed) {
                Ok(parsed)
            } else {
                Err("Network is not part of this auth session.")
            }
        } else {
            self.networks
                .first()
                .map(|net| net.network)
                .ok_or("No network configured.")
        }
    }

    fn total_sessions(&self) -> usize {
        self.networks.iter().map(|net| net.sessions.len()).sum()
    }

    fn record_connection(&mut self, network: Network, cookies: String) {
        if let Some(net) = self.networks.iter_mut().find(|net| net.network == network) {
            net.connected = Some(cookies);
        }
        if !self.multi_network || self.networks.iter().all(|net| net.connected.is_some()) {
            self.finish();
        }
    }

    fn finish(&mut self) {
        let entries: Vec<(Network, String)> = self
            .networks
            .iter()
            .filter_map(|net| {
                net.connected
                    .as_ref()
                    .map(|cookies| (net.network, cookies.clone()))
            })
            .collect();
        if entries.is_empty() {
            return;
        }
        self.completed = true;
        if let Some(cancel) = self.login_cancel.take() {
            let _ = cancel.send(true);
        }
        if let Some(tx) = self.result_tx.take() {
            let _ = tx.send(entries);
        }
    }

    async fn abort_login_browser(&mut self) {
        if let Some(cancel) = self.login_cancel.take() {
            let _ = cancel.send(true);
        }
        if let Some(task) = self.login_task.take() {
            let _ = timeout(Duration::from_secs(2), task).await;
        }
        self.login_network = None;
        self.login_status = LoginBrowserStatus::Idle;
        self.login_message = None;
    }
}

pub async fn run_auth_server(
    target: Option<Network>,
) -> Result<Vec<(Network, String)>, Box<dyn Error>> {
    let auth_token = random_hex(32)?;
    let targets = managed_networks(target);
    let initial_sessions = tokio::task::spawn_blocking(move || detect_for_networks(&targets))
        .await
        .unwrap_or_default();
    let login_browser = tokio::task::spawn_blocking(browser_login::find_login_browser)
        .await
        .ok()
        .flatten();

    let (listener, addr, state, result_rx) =
        start_server_with_state(target, auth_token.clone(), initial_sessions, login_browser)
            .await?;

    let url = format!("http://127.0.0.1:{}/?token={auth_token}", addr.port());
    let detected_count = state.lock().await.total_sessions();
    let target_label = target.map_or("Messenger / Instagram", Network::name);
    eprintln!("Detected {detected_count} logged-in browser session(s) for {target_label}.");
    eprintln!("Open this URL in your browser to sign in:\n  {url}");
    eprintln!("Press Ctrl+C to cancel.");

    open_in_browser(&url);

    let accept_state = Arc::clone(&state);
    let accept_task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let conn_state = Arc::clone(&accept_state);
            tokio::spawn(async move {
                let _ = serve_connection(stream, conn_state).await;
            });
        }
    });

    let outcome = tokio::select! {
        res = result_rx => {
            sleep(SHUTDOWN_GRACE).await;
            res.map_err(|_| io::Error::other("Authentication failed").into())
        }
        _ = tokio::signal::ctrl_c() => {
            let mut locked = state.lock().await;
            locked.abort_login_browser().await;
            Err("Authentication cancelled".into())
        }
    };

    accept_task.abort();
    {
        let mut locked = state.lock().await;
        if outcome.is_err() {
            locked.abort_login_browser().await;
        } else if let Some(task) = locked.login_task.take() {
            let _ = timeout(Duration::from_secs(2), task).await;
        }
    }
    outcome
}

pub async fn start_server_with_state(
    target: Option<Network>,
    auth_token: String,
    sessions: Vec<(Network, Vec<DetectedSession>)>,
    login_browser: Option<BrowserBinary>,
) -> io::Result<(
    TcpListener,
    SocketAddr,
    Arc<Mutex<AuthServerState>>,
    oneshot::Receiver<Vec<(Network, String)>>,
)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (result_tx, result_rx) = oneshot::channel();
    let state = Arc::new(Mutex::new(AuthServerState::new(
        target,
        auth_token,
        addr.port(),
        sessions,
        login_browser,
        result_tx,
    )));
    Ok((listener, addr, state, result_rx))
}

fn open_in_browser(url: &str) {
    let _ = Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

struct ParsedRequest {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn serve_connection(
    mut stream: TcpStream,
    state: Arc<Mutex<AuthServerState>>,
) -> io::Result<()> {
    let response = match timeout(REQUEST_TIMEOUT, read_http_request(&mut stream)).await {
        Ok(Ok(req)) => handle_request(req, &state).await,
        Ok(Err(resp)) => resp,
        Err(_) => HttpResponse::text(408, "Request Timeout", "Request timed out"),
    };
    stream.write_all(&response.into_bytes()).await?;
    stream.flush().await
}

async fn read_http_request(stream: &mut TcpStream) -> Result<ParsedRequest, HttpResponse> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    let header_end;
    loop {
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|_| HttpResponse::text(400, "Bad Request", "Read error"))?;
        if n == 0 {
            return Err(HttpResponse::text(400, "Bad Request", "Empty request"));
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            header_end = pos;
            break;
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err(HttpResponse::text(
                431,
                "Request Header Fields Too Large",
                "Headers too large",
            ));
        }
    }

    let head = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| HttpResponse::text(400, "Bad Request", "Invalid UTF-8 headers"))?;
    let mut lines = head.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| HttpResponse::text(400, "Bad Request", "Missing request line"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| HttpResponse::text(400, "Bad Request", "Missing method"))?
        .to_owned();
    let target = parts
        .next()
        .ok_or_else(|| HttpResponse::text(400, "Bad Request", "Missing target"))?
        .to_owned();
    let _version = parts
        .next()
        .ok_or_else(|| HttpResponse::text(400, "Bad Request", "Missing HTTP version"))?;

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }

    let content_length = headers
        .get("content-length")
        .and_then(|val| val.parse::<usize>().ok())
        .unwrap_or(0);
    if content_length > MAX_BODY_BYTES {
        return Err(HttpResponse::text(
            413,
            "Payload Too Large",
            "Request body too large",
        ));
    }

    let body_start = header_end + 4;
    let mut body = buf[body_start..].to_vec();
    while body.len() < content_length {
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|_| HttpResponse::text(400, "Bad Request", "Incomplete body"))?;
        if n == 0 {
            return Err(HttpResponse::text(400, "Bad Request", "Incomplete body"));
        }
        body.extend_from_slice(&chunk[..n]);
        if body.len() > MAX_BODY_BYTES {
            return Err(HttpResponse::text(
                413,
                "Payload Too Large",
                "Request body too large",
            ));
        }
    }
    body.truncate(content_length);

    Ok(ParsedRequest {
        method,
        target,
        headers,
        body,
    })
}

async fn handle_request(req: ParsedRequest, state: &Arc<Mutex<AuthServerState>>) -> HttpResponse {
    let (path, query) = match req.target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (req.target.as_str(), None),
    };

    if path == "/" && req.method == "GET" {
        let token_param =
            query.and_then(|q| q.split('&').find_map(|pair| pair.strip_prefix("token=")));
        let valid = {
            let locked = state.lock().await;
            token_param.is_some_and(|tok| ct_eq(tok.as_bytes(), locked.auth_token.as_bytes()))
        };
        if !valid {
            return HttpResponse::text(403, "Forbidden", "Missing or invalid auth token.");
        }
        return HttpResponse::html(INDEX_HTML);
    }

    if path.starts_with("/api/") {
        let token_ok = {
            let locked = state.lock().await;
            if let Some(origin) = req.headers.get("origin")
                && !origin.eq_ignore_ascii_case(&locked.expected_origin)
            {
                return HttpResponse::json(403, "Forbidden", json!({"error": "Invalid origin"}));
            }
            req.headers
                .get("x-gossip-token")
                .is_some_and(|tok| ct_eq(tok.as_bytes(), locked.auth_token.as_bytes()))
        };
        if !token_ok {
            return HttpResponse::json(403, "Forbidden", json!({"error": "Unauthorized"}));
        }

        return match (req.method.as_str(), path) {
            ("GET", "/api/state") => {
                let locked = state.lock().await;
                HttpResponse::json(200, "OK", json!(locked.public_state()))
            }
            ("POST", "/api/rescan") => {
                let targets: Vec<Network> = {
                    let locked = state.lock().await;
                    if locked.completed {
                        return HttpResponse::json(200, "OK", json!(locked.public_state()));
                    }
                    locked.networks.iter().map(|net| net.network).collect()
                };
                let detected = tokio::task::spawn_blocking(move || detect_for_networks(&targets))
                    .await
                    .unwrap_or_default();
                let mut locked = state.lock().await;
                for (network, sessions) in detected {
                    if let Some(net) = locked
                        .networks
                        .iter_mut()
                        .find(|net| net.network == network)
                    {
                        net.sessions = sessions;
                    }
                }
                HttpResponse::json(200, "OK", json!(locked.public_state()))
            }
            ("POST", "/api/select") => {
                #[derive(Deserialize)]
                struct SelectBody {
                    id: String,
                    network: Option<String>,
                }
                let Ok(body) = serde_json::from_slice::<SelectBody>(&req.body) else {
                    return HttpResponse::json(
                        400,
                        "Bad Request",
                        json!({"error": "Invalid JSON body"}),
                    );
                };
                let mut locked = state.lock().await;
                if locked.completed {
                    return HttpResponse::json(
                        200,
                        "OK",
                        json!({"ok": true, "state": locked.public_state()}),
                    );
                }
                let matched = if let Some(name) = body.network.as_deref() {
                    let network = match locked.resolve_network(Some(name)) {
                        Ok(network) => network,
                        Err(err) => {
                            return HttpResponse::json(400, "Bad Request", json!({"error": err}));
                        }
                    };
                    locked
                        .networks
                        .iter()
                        .find(|net| net.network == network)
                        .and_then(|net| {
                            net.sessions
                                .iter()
                                .find(|session| session.id == body.id)
                                .map(|session| (network, session.cookie_header.clone()))
                        })
                } else {
                    locked.networks.iter().find_map(|net| {
                        net.sessions
                            .iter()
                            .find(|session| session.id == body.id)
                            .map(|session| (net.network, session.cookie_header.clone()))
                    })
                };
                let Some((network, cookies)) = matched else {
                    return HttpResponse::json(
                        404,
                        "Not Found",
                        json!({"error": "Session not found; try refreshing."}),
                    );
                };
                locked.record_connection(network, cookies);
                HttpResponse::json(
                    200,
                    "OK",
                    json!({"ok": true, "state": locked.public_state()}),
                )
            }
            ("POST", "/api/login-browser") => {
                #[derive(Default, Deserialize)]
                struct LoginBody {
                    network: Option<String>,
                }
                let body: LoginBody = if req.body.is_empty() {
                    LoginBody::default()
                } else {
                    let Ok(parsed) = serde_json::from_slice(&req.body) else {
                        return HttpResponse::json(
                            400,
                            "Bad Request",
                            json!({"error": "Invalid JSON body"}),
                        );
                    };
                    parsed
                };

                let mut locked = state.lock().await;
                if locked.completed {
                    return HttpResponse::json(200, "OK", json!(locked.public_state()));
                }
                let network = match locked.resolve_network(body.network.as_deref()) {
                    Ok(network) => network,
                    Err(err) => {
                        return HttpResponse::json(400, "Bad Request", json!({"error": err}));
                    }
                };
                let Some(browser) = locked.login_browser.clone() else {
                    return HttpResponse::json(
                        400,
                        "Bad Request",
                        json!({"error": "No supported browser binary found on PATH."}),
                    );
                };
                if matches!(locked.login_status, LoginBrowserStatus::Waiting) {
                    return HttpResponse::json(200, "OK", json!(locked.public_state()));
                }

                let (cancel_tx, cancel_rx) = watch::channel(false);
                locked.login_cancel = Some(cancel_tx);
                locked.login_network = Some(network);
                locked.login_status = LoginBrowserStatus::Waiting;
                locked.login_message = Some(format!("Sign in inside the {} window.", browser.name));

                let shared = Arc::clone(state);
                let task = tokio::spawn(async move {
                    let result =
                        browser_login::run_isolated_login(network, browser, cancel_rx).await;
                    let mut locked = shared.lock().await;
                    if locked.completed {
                        return;
                    }
                    match result {
                        Ok(cookies) => {
                            locked.record_connection(network, cookies);
                            if locked.completed {
                                locked.login_status = LoginBrowserStatus::Captured;
                                locked.login_message =
                                    Some("Connected. Returning to Gossip…".to_owned());
                            } else {
                                locked.login_network = None;
                                locked.login_status = LoginBrowserStatus::Idle;
                                locked.login_message = None;
                            }
                        }
                        Err(message) => {
                            locked.login_network = None;
                            if locked.login_cancel.is_some() {
                                locked.login_status = LoginBrowserStatus::Error;
                                locked.login_message = Some(message);
                            } else {
                                locked.login_status = LoginBrowserStatus::Idle;
                                locked.login_message = None;
                            }
                        }
                    }
                    locked.login_cancel = None;
                });
                locked.login_task = Some(task);
                HttpResponse::json(200, "OK", json!(locked.public_state()))
            }
            ("POST", "/api/login-browser/cancel") => {
                let mut locked = state.lock().await;
                locked.abort_login_browser().await;
                HttpResponse::json(200, "OK", json!(locked.public_state()))
            }
            ("POST", "/api/manual") => {
                #[derive(Deserialize)]
                struct ManualBody {
                    cookies: String,
                    network: Option<String>,
                }
                let Ok(body) = serde_json::from_slice::<ManualBody>(&req.body) else {
                    return HttpResponse::json(
                        400,
                        "Bad Request",
                        json!({"error": "Invalid JSON body"}),
                    );
                };
                let mut locked = state.lock().await;
                if locked.completed {
                    return HttpResponse::json(
                        200,
                        "OK",
                        json!({"ok": true, "state": locked.public_state()}),
                    );
                }
                let network = match locked.resolve_network(body.network.as_deref()) {
                    Ok(network) => network,
                    Err(err) => {
                        return HttpResponse::json(400, "Bad Request", json!({"error": err}));
                    }
                };
                match parse_manual_cookies(network, &body.cookies) {
                    Ok(cookies) => {
                        locked.record_connection(network, cookies);
                        HttpResponse::json(
                            200,
                            "OK",
                            json!({"ok": true, "state": locked.public_state()}),
                        )
                    }
                    Err(error) => HttpResponse::json(400, "Bad Request", json!({"error": error})),
                }
            }
            ("POST", "/api/finish") => {
                let mut locked = state.lock().await;
                if locked.completed {
                    return HttpResponse::json(
                        200,
                        "OK",
                        json!({"ok": true, "state": locked.public_state()}),
                    );
                }
                if !locked.networks.iter().any(|net| net.connected.is_some()) {
                    return HttpResponse::json(
                        400,
                        "Bad Request",
                        json!({"error": "Connect at least one account first."}),
                    );
                }
                locked.finish();
                HttpResponse::json(
                    200,
                    "OK",
                    json!({"ok": true, "state": locked.public_state()}),
                )
            }
            _ => HttpResponse::json(404, "Not Found", json!({"error": "Not found"})),
        };
    }

    HttpResponse::text(404, "Not Found", "Not found")
}

pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

struct HttpResponse {
    status: u16,
    reason: &'static str,
    content_type: &'static str,
    body: Vec<u8>,
}

impl HttpResponse {
    fn html(body: &str) -> Self {
        Self {
            status: 200,
            reason: "OK",
            content_type: "text/html; charset=utf-8",
            body: body.as_bytes().to_vec(),
        }
    }

    fn text(status: u16, reason: &'static str, body: &str) -> Self {
        Self {
            status,
            reason,
            content_type: "text/plain; charset=utf-8",
            body: body.as_bytes().to_vec(),
        }
    }

    fn json(status: u16, reason: &'static str, value: serde_json::Value) -> Self {
        Self {
            status,
            reason,
            content_type: "application/json; charset=utf-8",
            body: serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec()),
        }
    }

    fn into_bytes(self) -> Vec<u8> {
        let header = format!(
            "HTTP/1.1 {} {}\r\n\
             Content-Type: {}\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\
             Cache-Control: no-store\r\n\
             Referrer-Policy: no-referrer\r\n\
             X-Content-Type-Options: nosniff\r\n\
             X-Frame-Options: DENY\r\n\
             Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'\r\n\r\n",
            self.status,
            self.reason,
            self.content_type,
            self.body.len()
        );
        let mut out = header.into_bytes();
        out.extend_from_slice(&self.body);
        out
    }
}

const INDEX_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Gossip</title>
<style>
  :root {
    color-scheme: light dark;
    --bg: #fafaf9;
    --surface: #f2f2f0;
    --hover: rgba(0, 0, 0, 0.035);
    --text: #141416;
    --muted: #6b6e76;
    --line: rgba(0, 0, 0, 0.09);
    --btn-bg: #141416;
    --btn-fg: #ffffff;
    --danger: #c43b3f;
    --ease-out: cubic-bezier(0.23, 1, 0.32, 1);
  }
  @media (prefers-color-scheme: dark) {
    :root {
      --bg: #0e0f11;
      --surface: #16181c;
      --hover: rgba(255, 255, 255, 0.045);
      --text: #f2f2f3;
      --muted: #8b8d94;
      --line: rgba(255, 255, 255, 0.09);
      --btn-bg: #f2f2f3;
      --btn-fg: #0e0f11;
      --danger: #e56b6f;
    }
  }
  * { box-sizing: border-box; }
  ::selection {
    background: var(--text);
    color: var(--bg);
  }
  body {
    margin: 0;
    min-height: 100vh;
    background: var(--bg);
    color: var(--text);
    caret-color: var(--text);
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Inter, Roboto, sans-serif;
    font-size: 0.9375rem;
    line-height: 1.5;
    -webkit-font-smoothing: antialiased;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 48px 20px;
  }
  main {
    width: 100%;
    max-width: 400px;
  }
  h1 {
    margin: 0 0 6px;
    font-size: 1.5rem;
    font-weight: 600;
    letter-spacing: -0.025em;
    line-height: 1.25;
  }
  .subtitle {
    margin: 0 0 24px;
    color: var(--muted);
    font-size: 0.9375rem;
  }
  .tabs {
    display: flex;
    gap: 20px;
    border-bottom: 1px solid var(--line);
    margin-bottom: 22px;
  }
  .tab {
    position: relative;
    padding: 8px 0 10px;
    font-size: 0.9375rem;
    font-weight: 500;
    color: var(--muted);
    display: inline-flex;
    align-items: center;
    gap: 6px;
    transition: color 150ms ease;
  }
  .tab[aria-selected="true"] {
    color: var(--text);
  }
  .tab[aria-selected="true"]::after {
    content: "";
    position: absolute;
    left: 0;
    right: 0;
    bottom: -1px;
    height: 1.5px;
    background: var(--text);
  }
  @media (hover: hover) and (pointer: fine) {
    .tab:hover { color: var(--text); }
  }
  .section-head {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    margin-bottom: 8px;
  }
  .section-label {
    font-size: 0.8125rem;
    color: var(--muted);
    font-weight: 500;
  }
  button {
    font: inherit;
    color: inherit;
    background: none;
    border: 0;
    padding: 0;
    cursor: pointer;
    outline: none;
  }
  button:focus-visible,
  summary:focus-visible,
  textarea:focus-visible {
    outline: 2px solid var(--text);
    outline-offset: 2px;
  }
  button:disabled {
    opacity: 0.45;
    cursor: default;
  }
  .ghost-btn {
    font-size: 0.8125rem;
    color: var(--muted);
    padding: 2px 4px;
    border-radius: 4px;
    transition: color 150ms ease;
  }
  @media (hover: hover) and (pointer: fine) {
    .ghost-btn:hover:not(:disabled) { color: var(--text); }
  }
  .sessions-list {
    border-top: 1px solid var(--line);
    border-bottom: 1px solid var(--line);
  }
  .session-row {
    width: 100%;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 12px 6px;
    text-align: left;
    border-radius: 6px;
    transition: background-color 150ms ease, transform 150ms var(--ease-out);
  }
  .session-row + .session-row {
    border-top: 1px solid var(--line);
  }
  @media (hover: hover) and (pointer: fine) {
    .session-row:hover:not(:disabled) { background: var(--hover); }
    .session-row:hover:not(:disabled) .arrow {
      color: var(--text);
      transform: translateX(2px);
    }
  }
  .session-row:active:not(:disabled) {
    transform: scale(0.99);
  }
  .session-left {
    display: flex;
    align-items: center;
    gap: 12px;
    min-width: 0;
  }
  .monogram {
    width: 28px;
    height: 28px;
    flex-shrink: 0;
    border-radius: 7px;
    background: var(--surface);
    border: 1px solid var(--line);
    display: grid;
    place-items: center;
    font-size: 0.8125rem;
    font-weight: 600;
    color: var(--text);
  }
  .session-text { min-width: 0; }
  .session-name {
    font-weight: 500;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .session-id {
    font-size: 0.8125rem;
    color: var(--muted);
    font-variant-numeric: tabular-nums;
  }
  .arrow {
    flex-shrink: 0;
    color: var(--muted);
    transition: transform 160ms var(--ease-out), color 150ms ease;
  }
  .empty {
    margin: 0;
    padding: 14px 2px;
    color: var(--muted);
    font-size: 0.875rem;
  }
  .divider {
    display: flex;
    align-items: center;
    gap: 12px;
    margin: 22px 0;
    color: var(--muted);
    font-size: 0.8125rem;
  }
  .divider::before,
  .divider::after {
    content: "";
    flex: 1;
    height: 1px;
    background: var(--line);
  }
  .primary-btn {
    width: 100%;
    height: 40px;
    padding: 0 16px;
    border-radius: 8px;
    background: var(--btn-bg);
    color: var(--btn-fg);
    font-weight: 500;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 8px;
    transition: transform 150ms var(--ease-out), opacity 150ms ease;
  }
  @media (hover: hover) and (pointer: fine) {
    .primary-btn:hover:not(:disabled) { opacity: 0.88; }
  }
  .primary-btn:active:not(:disabled) {
    transform: scale(0.985);
  }
  .secondary-btn {
    height: 34px;
    padding: 0 14px;
    border-radius: 7px;
    border: 1px solid var(--line);
    background: var(--surface);
    font-size: 0.875rem;
    font-weight: 500;
    transition: transform 150ms var(--ease-out), border-color 150ms ease;
  }
  .secondary-btn.full {
    width: 100%;
    height: 40px;
    margin-top: 12px;
  }
  @media (hover: hover) and (pointer: fine) {
    .secondary-btn:hover:not(:disabled) { border-color: var(--muted); }
  }
  .secondary-btn:active:not(:disabled) {
    transform: scale(0.985);
  }
  .connected-panel {
    border-top: 1px solid var(--line);
    border-bottom: 1px solid var(--line);
    padding: 16px 0;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    margin-bottom: 18px;
  }
  .connected-label {
    display: inline-flex;
    align-items: center;
    gap: 8px;
    font-weight: 500;
  }
  .login-meta {
    margin-top: 8px;
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 12px;
    min-height: 20px;
  }
  .note {
    margin: 0;
    font-size: 0.8125rem;
    color: var(--muted);
  }
  .error-inline {
    margin: 12px 0 0;
    font-size: 0.8125rem;
    color: var(--danger);
  }
  .pulse-dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: currentColor;
    animation: pulse 1.3s ease-in-out infinite;
  }
  @keyframes pulse {
    0%, 100% { opacity: 0.35; }
    50% { opacity: 1; }
  }
  details {
    margin-top: 26px;
  }
  summary {
    list-style: none;
    font-size: 0.8125rem;
    color: var(--muted);
    cursor: pointer;
    display: inline-block;
    border-radius: 4px;
    transition: color 150ms ease;
  }
  summary::-webkit-details-marker { display: none; }
  @media (hover: hover) and (pointer: fine) {
    summary:hover { color: var(--text); }
  }
  textarea {
    width: 100%;
    min-height: 76px;
    margin-top: 10px;
    padding: 10px 12px;
    border-radius: 8px;
    border: 1px solid var(--line);
    background: var(--surface);
    color: var(--text);
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 0.8125rem;
    line-height: 1.45;
    resize: vertical;
  }
  .done {
    text-align: center;
    padding: 24px 0;
  }
  .done-icon {
    width: 36px;
    height: 36px;
    margin: 0 auto 14px;
    border-radius: 50%;
    border: 1px solid var(--line);
    background: var(--surface);
    display: grid;
    place-items: center;
  }
  .done h1 { margin-bottom: 6px; }
  .done p { margin: 0; color: var(--muted); }
  @media (prefers-reduced-motion: reduce) {
    *, *::before, *::after {
      transition-duration: 0.01ms !important;
      animation-duration: 0.01ms !important;
    }
  }
</style>
</head>
<body>
<main>
  <div id="auth-view">
    <h1 id="title">Connect to Gossip</h1>
    <p id="subtitle" class="subtitle">Pick an existing session to continue to Gossip.</p>

    <div id="tabs" class="tabs" role="tablist" hidden></div>

    <div id="connected-panel" class="connected-panel" hidden>
      <span class="connected-label">
        <svg width="15" height="15" viewBox="0 0 16 16" fill="none" aria-hidden="true">
          <path d="M3.5 8.5L6.5 11.5L12.5 5" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/>
        </svg>
        <span id="connected-text">Connected</span>
      </span>
      <button id="switch-btn" class="ghost-btn" type="button">Switch account</button>
    </div>

    <div id="connect-body">
      <div class="section-head">
        <span class="section-label">Browser sessions</span>
        <button id="rescan-btn" class="ghost-btn" type="button">Refresh</button>
      </div>
      <div id="sessions-list" class="sessions-list"></div>

      <div class="divider">or</div>

      <button id="login-btn" class="primary-btn" type="button">Sign in with another account</button>
      <div class="login-meta">
        <p id="login-note" class="note"></p>
        <button id="cancel-login-btn" class="ghost-btn" type="button" hidden>Cancel</button>
      </div>
    </div>

    <button id="finish-btn" class="primary-btn" type="button" hidden>Continue to Gossip</button>

    <p id="error" class="error-inline" hidden></p>

    <details id="manual-details">
      <summary>Paste cookie header manually</summary>
      <textarea id="manual-input" placeholder="name=value; name2=value2" autocomplete="off" spellcheck="false"></textarea>
      <button id="manual-btn" class="secondary-btn" style="margin-top: 8px;" type="button">Continue</button>
    </details>
  </div>

  <div id="done-view" class="done" hidden>
    <div class="done-icon" aria-hidden="true">
      <svg width="18" height="18" viewBox="0 0 18 18" fill="none">
        <path d="M4 9.5L7.25 12.75L14 5.5" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"/>
      </svg>
    </div>
    <h1 id="done-title">Connected</h1>
    <p>You can close this tab and return to your terminal.</p>
  </div>
</main>
<script>
(() => {
  const token = new URLSearchParams(window.location.search).get("token") || "";
  const authView = document.getElementById("auth-view");
  const doneView = document.getElementById("done-view");
  const titleEl = document.getElementById("title");
  const subtitleEl = document.getElementById("subtitle");
  const tabsEl = document.getElementById("tabs");
  const connectedPanel = document.getElementById("connected-panel");
  const connectedText = document.getElementById("connected-text");
  const switchBtn = document.getElementById("switch-btn");
  const connectBody = document.getElementById("connect-body");
  const finishBtn = document.getElementById("finish-btn");
  const manualDetails = document.getElementById("manual-details");
  const doneTitleEl = document.getElementById("done-title");
  const errorEl = document.getElementById("error");
  const sessionsEl = document.getElementById("sessions-list");
  const rescanBtn = document.getElementById("rescan-btn");
  const loginBtn = document.getElementById("login-btn");
  const loginNote = document.getElementById("login-note");
  const cancelLoginBtn = document.getElementById("cancel-login-btn");
  const manualInput = document.getElementById("manual-input");
  const manualBtn = document.getElementById("manual-btn");

  let pollTimer = null;
  let busy = false;
  let activeNetwork = null;
  let replaceConnected = false;
  let lastState = null;

  function shortName(network) {
    if (network === "messenger") return "Messenger";
    if (network === "instagram") return "Instagram";
    return network || "Gossip";
  }

  function sessionLabel(session) {
    const browser = (session.browser || "").trim();
    const profile = (session.profile || "").trim();
    if (!profile || profile === "Default") return browser;
    if (browser && profile.toLowerCase().includes(browser.toLowerCase())) return profile;
    return browser ? `${browser} · ${profile}` : profile;
  }

  async function api(path, method = "GET", body = null) {
    const headers = { "X-Gossip-Token": token };
    const opts = { method, headers };
    if (body !== null) {
      headers["Content-Type"] = "application/json";
      opts.body = JSON.stringify(body);
    }
    const resp = await fetch(path, opts);
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) {
      throw new Error(data.error || `Request failed (${resp.status})`);
    }
    return data;
  }

  function showError(msg) {
    if (!msg) {
      errorEl.hidden = true;
      errorEl.textContent = "";
      return;
    }
    errorEl.hidden = false;
    errorEl.textContent = msg;
  }

  function setDone(state) {
    if (pollTimer) {
      clearInterval(pollTimer);
      pollTimer = null;
    }
    authView.hidden = true;
    doneView.hidden = false;
    const connected = (state && state.networks ? state.networks : []).filter((n) => n.connected);
    if (connected.length === 1) {
      doneTitleEl.textContent = `Connected to ${shortName(connected[0].network)}`;
    } else {
      doneTitleEl.textContent = "Connected";
    }
    showError(null);
  }

  function pickDefaultNetwork(state) {
    const networks = state.networks || [];
    if (networks.length === 0) return null;
    if (activeNetwork && networks.some((n) => n.network === activeNetwork)) {
      return activeNetwork;
    }
    const withSessions = networks.find((n) => n.sessions && n.sessions.length > 0);
    return (withSessions || networks[0]).network;
  }

  function renderState(state) {
    lastState = state;
    if (state.completed) {
      setDone(state);
      return;
    }

    const networks = state.networks || [];
    activeNetwork = pickDefaultNetwork(state);
    const current = networks.find((n) => n.network === activeNetwork) || networks[0];
    const anyConnected = networks.some((n) => n.connected);

    if (state.multi_network) {
      titleEl.textContent = "Connect accounts";
      subtitleEl.textContent = "Pick an existing session or sign in to continue to Gossip.";
      document.title = "Connect accounts · Gossip";
      tabsEl.hidden = false;
      tabsEl.innerHTML = "";
      for (const net of networks) {
        const tab = document.createElement("button");
        tab.className = "tab";
        tab.type = "button";
        tab.setAttribute("role", "tab");
        tab.setAttribute("aria-selected", net.network === activeNetwork ? "true" : "false");
        tab.appendChild(document.createTextNode(shortName(net.network)));
        if (net.connected) {
          const check = document.createElementNS("http://www.w3.org/2000/svg", "svg");
          check.setAttribute("width", "13");
          check.setAttribute("height", "13");
          check.setAttribute("viewBox", "0 0 16 16");
          check.setAttribute("fill", "none");
          check.setAttribute("aria-hidden", "true");
          const p = document.createElementNS("http://www.w3.org/2000/svg", "path");
          p.setAttribute("d", "M3.5 8.5L6.5 11.5L12.5 5");
          p.setAttribute("stroke", "currentColor");
          p.setAttribute("stroke-width", "1.8");
          p.setAttribute("stroke-linecap", "round");
          p.setAttribute("stroke-linejoin", "round");
          check.appendChild(p);
          tab.appendChild(check);
        }
        tab.addEventListener("click", () => {
          activeNetwork = net.network;
          replaceConnected = false;
          showError(null);
          renderState(lastState);
        });
        tabsEl.appendChild(tab);
      }
    } else if (current) {
      const name = shortName(current.network);
      titleEl.textContent = `Connect ${name}`;
      subtitleEl.textContent = "Pick an existing session to continue to Gossip.";
      document.title = `Connect ${name} · Gossip`;
      tabsEl.hidden = true;
    }

    const showConnectedPanel = current && current.connected && !replaceConnected;
    connectedPanel.hidden = !showConnectedPanel;
    connectBody.hidden = showConnectedPanel;
    manualDetails.hidden = showConnectedPanel;

    if (showConnectedPanel) {
      connectedText.textContent = `${shortName(current.network)} is connected.`;
    }

    if (anyConnected) {
      finishBtn.hidden = false;
      finishBtn.disabled = busy;
      finishBtn.className = showConnectedPanel ? "primary-btn" : "secondary-btn full";
      finishBtn.textContent = "Continue to Gossip";
    } else {
      finishBtn.hidden = true;
    }

    sessionsEl.innerHTML = "";
    const sessions = current && current.sessions ? current.sessions : [];
    if (sessions.length === 0) {
      const empty = document.createElement("p");
      empty.className = "empty";
      empty.textContent = "No browser sessions detected.";
      sessionsEl.appendChild(empty);
    } else {
      for (const s of sessions) {
        const row = document.createElement("button");
        row.className = "session-row";
        row.type = "button";
        row.disabled = busy;
        row.addEventListener("click", () => selectSession(s.id, current.network));

        const left = document.createElement("div");
        left.className = "session-left";

        const monogram = document.createElement("div");
        monogram.className = "monogram";
        monogram.setAttribute("aria-hidden", "true");
        monogram.textContent = (s.browser || "?").charAt(0).toUpperCase();

        const text = document.createElement("div");
        text.className = "session-text";

        const name = document.createElement("div");
        name.className = "session-name";
        name.textContent = sessionLabel(s);

        const idLine = document.createElement("div");
        idLine.className = "session-id";
        idLine.textContent = `ID ${s.account_id}`;

        text.append(name, idLine);
        left.append(monogram, text);

        const arrow = document.createElementNS("http://www.w3.org/2000/svg", "svg");
        arrow.setAttribute("class", "arrow");
        arrow.setAttribute("width", "16");
        arrow.setAttribute("height", "16");
        arrow.setAttribute("viewBox", "0 0 16 16");
        arrow.setAttribute("fill", "none");
        arrow.setAttribute("aria-hidden", "true");
        const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
        path.setAttribute("d", "M6 3.5L10.5 8L6 12.5");
        path.setAttribute("stroke", "currentColor");
        path.setAttribute("stroke-width", "1.6");
        path.setAttribute("stroke-linecap", "round");
        path.setAttribute("stroke-linejoin", "round");
        arrow.appendChild(path);

        row.append(left, arrow);
        sessionsEl.appendChild(row);
      }
    }

    const bl = state.browser_login || {};
    const active = bl.status === "waiting";
    loginBtn.replaceChildren();
    if (!bl.available) {
      loginBtn.disabled = true;
      loginBtn.textContent = "Sign in with another account";
      loginNote.textContent = "No supported browser found on PATH.";
      cancelLoginBtn.hidden = true;
    } else if (active) {
      loginBtn.disabled = true;
      const dot = document.createElement("span");
      dot.className = "pulse-dot";
      dot.setAttribute("aria-hidden", "true");
      loginBtn.append(dot, document.createTextNode(`Waiting for ${bl.browser_name}…`));
      loginNote.textContent = bl.message || `Sign in inside the ${bl.browser_name} window.`;
      cancelLoginBtn.hidden = false;
    } else {
      loginBtn.disabled = busy;
      loginBtn.textContent = "Sign in with another account";
      loginNote.textContent = bl.status === "error" && bl.message
        ? bl.message
        : `Opens a private ${bl.browser_name} window.`;
      cancelLoginBtn.hidden = true;
    }

    if (active && !pollTimer) {
      pollTimer = setInterval(refreshState, 1000);
    } else if (!active && pollTimer) {
      clearInterval(pollTimer);
      pollTimer = null;
    }
  }

  async function refreshState() {
    try {
      const state = await api("/api/state");
      renderState(state);
    } catch (err) {
      if (pollTimer) {
        clearInterval(pollTimer);
        pollTimer = null;
      }
      showError(err.message);
    }
  }

  async function selectSession(id, network) {
    busy = true;
    showError(null);
    try {
      const res = await api("/api/select", "POST", { id, network });
      busy = false;
      replaceConnected = false;
      renderState(res.state);
    } catch (err) {
      busy = false;
      showError(err.message);
      refreshState();
    }
  }

  switchBtn.addEventListener("click", () => {
    replaceConnected = true;
    if (lastState) renderState(lastState);
  });

  finishBtn.addEventListener("click", async () => {
    busy = true;
    showError(null);
    try {
      const res = await api("/api/finish", "POST", {});
      setDone(res.state);
    } catch (err) {
      busy = false;
      showError(err.message);
    }
  });

  rescanBtn.addEventListener("click", async () => {
    rescanBtn.disabled = true;
    showError(null);
    try {
      const state = await api("/api/rescan", "POST", {});
      renderState(state);
    } catch (err) {
      showError(err.message);
    } finally {
      rescanBtn.disabled = false;
    }
  });

  loginBtn.addEventListener("click", async () => {
    showError(null);
    try {
      const state = await api("/api/login-browser", "POST", { network: activeNetwork });
      renderState(state);
    } catch (err) {
      showError(err.message);
    }
  });

  cancelLoginBtn.addEventListener("click", async () => {
    showError(null);
    try {
      const state = await api("/api/login-browser/cancel", "POST", {});
      renderState(state);
    } catch (err) {
      showError(err.message);
    }
  });

  manualBtn.addEventListener("click", async () => {
    showError(null);
    manualBtn.disabled = true;
    try {
      const res = await api("/api/manual", "POST", {
        cookies: manualInput.value,
        network: activeNetwork,
      });
      manualBtn.disabled = false;
      manualInput.value = "";
      replaceConnected = false;
      renderState(res.state);
    } catch (err) {
      showError(err.message);
      manualBtn.disabled = false;
    }
  });

  refreshState();
})();
</script>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use tokio::io::AsyncReadExt;

    use super::*;

    async fn send_raw_http(port: u16, request: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        let status = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u16>()
            .unwrap();
        (status, body.to_owned())
    }

    fn spawn_test_server(
        listener: TcpListener,
        state: Arc<Mutex<AuthServerState>>,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let conn_state = Arc::clone(&state);
                tokio::spawn(async move {
                    let _ = serve_connection(stream, conn_state).await;
                });
            }
        })
    }

    #[tokio::test]
    async fn server_enforces_tokens_never_leaks_cookies_and_selects_session() {
        let sessions = vec![(
            Network::Messenger,
            vec![DetectedSession {
                id: "sess_test_1".into(),
                browser: "Helium".into(),
                profile: "Default".into(),
                account_id: "12345".into(),
                cookie_count: 3,
                cookie_header: "c_user=12345; datr=supersecret_datr; xs=supersecret_xs".into(),
            }],
        )];
        let (listener, addr, state, result_rx) =
            start_server_with_state(Some(Network::Messenger), "tok_abc".into(), sessions, None)
                .await
                .unwrap();
        let server_task = spawn_test_server(listener, state);
        let port = addr.port();

        // Missing/wrong token is rejected on both GET / and /api/state.
        let (status, _) = send_raw_http(
            port,
            &format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert_eq!(status, 403);

        let (status, _) = send_raw_http(
            port,
            &format!(
                "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Gossip-Token: wrong\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(status, 403);

        // Foreign Origin is rejected even with valid token.
        let (status, _) = send_raw_http(
            port,
            &format!(
                "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://evil.example\r\nX-Gossip-Token: tok_abc\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(status, 403);

        // Valid GET / returns HTML.
        let (status, html) = send_raw_http(
            port,
            &format!(
                "GET /?token=tok_abc HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(status, 200);
        assert!(html.contains("Gossip"));
        assert!(html.contains("Connect"));

        // Valid GET /api/state returns metadata without ever exposing cookie values.
        let (status, state_json) = send_raw_http(
            port,
            &format!(
                "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Gossip-Token: tok_abc\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(status, 200);
        assert!(state_json.contains("sess_test_1"));
        assert!(!state_json.contains("supersecret_xs"));
        assert!(!state_json.contains("supersecret_datr"));

        // Selecting session resolves result_rx with the full cookie header.
        let body = r#"{"id":"sess_test_1"}"#;
        let (status, _) = send_raw_http(
            port,
            &format!(
                "POST /api/select HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nX-Gossip-Token: tok_abc\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            ),
        )
        .await;
        assert_eq!(status, 200);
        let result = result_rx.await.unwrap();
        assert_eq!(result.len(), 1);
        assert!(result[0].0 == Network::Messenger);
        assert_eq!(
            result[0].1,
            "c_user=12345; datr=supersecret_datr; xs=supersecret_xs"
        );
        server_task.abort();
    }

    #[tokio::test]
    async fn server_validates_and_accepts_manual_cookie_fallback() {
        let (listener, addr, state, result_rx) =
            start_server_with_state(Some(Network::Instagram), "tok_xyz".into(), Vec::new(), None)
                .await
                .unwrap();
        let server_task = spawn_test_server(listener, state);
        let port = addr.port();

        let bad_body = r#"{"cookies":"sessionid=only_one"}"#;
        let (status, err_json) = send_raw_http(
            port,
            &format!(
                "POST /api/manual HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Gossip-Token: tok_xyz\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                bad_body.len(),
                bad_body
            ),
        )
        .await;
        assert_eq!(status, 400);
        assert!(err_json.contains("ds_user_id"));

        let good_body = r#"{"cookies":"sessionid=s1; ds_user_id=99; csrftoken=c1"}"#;
        let (status, _) = send_raw_http(
            port,
            &format!(
                "POST /api/manual HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Gossip-Token: tok_xyz\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                good_body.len(),
                good_body
            ),
        )
        .await;
        assert_eq!(status, 200);
        let result = result_rx.await.unwrap();
        assert_eq!(result.len(), 1);
        assert!(result[0].0 == Network::Instagram);
        assert_eq!(result[0].1, "csrftoken=c1; ds_user_id=99; sessionid=s1");
        server_task.abort();
    }

    #[tokio::test]
    async fn multi_network_server_connects_one_or_both_and_finishes_cleanly() {
        let sessions = vec![(
            Network::Instagram,
            vec![DetectedSession {
                id: "sess_ig_1".into(),
                browser: "Helium".into(),
                profile: "Default".into(),
                account_id: "777".into(),
                cookie_count: 3,
                cookie_header: "csrftoken=c7; ds_user_id=777; sessionid=supersecret_ig".into(),
            }],
        )];
        let (listener, addr, state, result_rx) =
            start_server_with_state(None, "tok_multi".into(), sessions, None)
                .await
                .unwrap();
        let server_task = spawn_test_server(listener, state);
        let port = addr.port();

        // Cannot finish before connecting at least one network.
        let (status, _) = send_raw_http(
            port,
            &format!(
                "POST /api/finish HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Gossip-Token: tok_multi\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            ),
        )
        .await;
        assert_eq!(status, 400);

        // Select Instagram session; server stays open so user can optionally connect Messenger too.
        let select_body = r#"{"id":"sess_ig_1","network":"instagram"}"#;
        let (status, select_json) = send_raw_http(
            port,
            &format!(
                "POST /api/select HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Gossip-Token: tok_multi\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                select_body.len(),
                select_body
            ),
        )
        .await;
        assert_eq!(status, 200);
        assert!(select_json.contains(r#""completed":false"#));
        assert!(!select_json.contains("supersecret_ig"));

        // Finish with just Instagram connected.
        let (status, finish_json) = send_raw_http(
            port,
            &format!(
                "POST /api/finish HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Gossip-Token: tok_multi\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            ),
        )
        .await;
        assert_eq!(status, 200);
        assert!(finish_json.contains(r#""completed":true"#));

        let result = result_rx.await.unwrap();
        assert_eq!(result.len(), 1);
        assert!(result[0].0 == Network::Instagram);
        assert_eq!(
            result[0].1,
            "csrftoken=c7; ds_user_id=777; sessionid=supersecret_ig"
        );
        server_task.abort();
    }
}
