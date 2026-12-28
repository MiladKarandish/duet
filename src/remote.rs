//! Optional phone remote: a tiny HTTP server on the local network that lets
//! each listener control their own volume, mute and sync delay from a phone,
//! see live headphone readiness, and start or end Movie Night.
//!
//! Design choices:
//! - **Off by default.** Nothing listens until the user turns it on; closing
//!   Duet or switching the remote off closes the socket.
//! - **Ephemeral per-listener tokens.** Every time the remote is enabled, a
//!   fresh 128-bit token is generated for each listener. Links die with the
//!   server, so an old QR code or URL never grants access again.
//! - **Strict, small HTTP surface.** Only a handful of fixed routes exist, with
//!   bounded request/header sizes and I/O timeouts. The per-listener page is
//!   embedded (no external assets) and only calls same-origin JSON endpoints.
//! - **Own controls + shared session.** A token identifies one listener and
//!   can change only that listener's volume, mute and delay. Shared actions
//!   (any valid listener link) are pause/resume and starting or ending
//!   Movie Night, plus read-only headphone readiness and listener state.
//!   There is no API for changing devices, profiles or master volume.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::engine::Snapshot;
use crate::media::MediaControl;
use crate::model::MAX_DELAY_MS;
use crate::worker::EngineCommand;

const MAX_HEADER_BYTES: usize = 8 * 1024;
const MAX_BODY_BYTES: usize = 1024;
const MAX_CONNECTIONS: usize = 24;
const MAX_TOKEN_LEN: usize = 64;
const IO_TIMEOUT: Duration = Duration::from_secs(3);
/// Upper bound for receiving one complete request, so a slow client cannot
/// occupy a connection thread indefinitely.
const REQUEST_DEADLINE: Duration = Duration::from_secs(5);
const ACCEPT_POLL: Duration = Duration::from_millis(15);

const APP_HTML: &str = include_str!("remote/app.html");
const LANDING_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light dark">
<title>Duet Remote</title>
<style>
body { margin: 0; min-height: 100vh; display: grid; place-items: center; background: #f5f2ec; color: #1b1b1f; font-family: system-ui, sans-serif; }
@media (prefers-color-scheme: dark) { body { background: #111114; color: #f3f1ee; } }
main { max-width: 420px; padding: 32px 24px; text-align: center; line-height: 1.5; }
h1 { margin: 0 0 10px; font-size: 26px; letter-spacing: -0.02em; }
p { margin: 0; opacity: .72; }
</style>
</head>
<body>
<main>
<h1>Duet Remote</h1>
<p>This is Duet's phone remote. Open the personal link shown in Duet on your computer, or scan your QR code, to control your headphones.</p>
</main>
</body>
</html>
"#;

const SECURITY_HEADERS: &str = "Cache-Control: no-store\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'\r\n";

/// A phone link for one listener. `url` embeds the listener's secret token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteLink {
    pub listener_id: String,
    pub listener_name: String,
    pub url: String,
}

#[derive(Debug, Clone, Default)]
struct ListenerState {
    name: String,
    volume: u8,
    muted: bool,
    delay_ms: u32,
    status: String,
    active: bool,
}

#[derive(Debug, Clone, Default)]
struct RemoteState {
    profile: String,
    running: bool,
    /// True when every listener has an assigned headphone connected.
    ready: bool,
    /// Human-readable blockers while `ready` is false.
    waiting_for: Vec<String>,
    /// True when at least one assigned headphone is connected (manual start
    /// is allowed with partial headphones, matching the desktop button).
    can_start: bool,
    /// Whether Hands-off Movie Night auto-start is enabled.
    auto_session: bool,
    listeners: HashMap<String, ListenerState>,
}

#[derive(Default)]
struct Shared {
    /// Listener ids in profile order.
    order: Vec<String>,
    tokens: HashMap<String, String>,
    state: RemoteState,
}

impl Shared {
    fn from_snapshot(snapshot: &Snapshot) -> Result<Self> {
        let mut shared = Self::default();
        shared.refresh_fields(snapshot);
        shared.ensure_tokens()?;
        Ok(shared)
    }

    /// Update the data exposed to phones and register/forget listeners.
    fn refresh_fields(&mut self, snapshot: &Snapshot) {
        let mut listeners = HashMap::new();
        let mut order = Vec::with_capacity(snapshot.profile.listeners.len());
        for listener in &snapshot.profile.listeners {
            let view = snapshot
                .session
                .listeners
                .iter()
                .find(|view| view.id == listener.id);
            let data = match view {
                Some(view) => ListenerState {
                    name: listener.name.clone(),
                    volume: view.volume,
                    muted: view.muted,
                    delay_ms: view.delay_ms,
                    status: view.status.label(),
                    active: view.status.is_active(),
                },
                None => ListenerState {
                    name: listener.name.clone(),
                    volume: listener.volume,
                    muted: listener.muted,
                    delay_ms: listener.delay_ms,
                    status: "Stopped".to_string(),
                    active: false,
                },
            };
            listeners.insert(listener.id.clone(), data);
            order.push(listener.id.clone());
        }
        let ready = crate::hands_off::headphones_ready(&snapshot.profile, &snapshot.devices);
        let waiting_for = if ready {
            Vec::new()
        } else {
            crate::hands_off::unready_reasons(&snapshot.profile, &snapshot.devices)
        };
        let any_connected = snapshot.profile.listeners.iter().any(|listener| {
            listener
                .device
                .as_deref()
                .map(|device| {
                    snapshot
                        .devices
                        .iter()
                        .any(|candidate| candidate.sink_name == device)
                })
                .unwrap_or(false)
        });
        self.state = RemoteState {
            profile: snapshot.profile.name.clone(),
            running: snapshot.session.running,
            ready,
            waiting_for,
            can_start: any_connected,
            auto_session: snapshot.config.hands_off.auto_session,
            listeners,
        };
        self.order = order;
        self.tokens
            .retain(|id, _| self.state.listeners.contains_key(id));
    }

    fn ensure_tokens(&mut self) -> Result<()> {
        let missing: Vec<String> = self
            .order
            .iter()
            .filter(|id| !self.tokens.contains_key(*id))
            .cloned()
            .collect();
        for id in missing {
            let token = self
                .unique_token()
                .context("could not generate a remote access token")?;
            self.tokens.insert(id, token);
        }
        Ok(())
    }

    fn unique_token(&self) -> io::Result<String> {
        loop {
            let token = new_token()?;
            if !self.tokens.values().any(|existing| existing == &token) {
                return Ok(token);
            }
        }
    }

    /// Create tokens for listeners added while the remote is already running.
    fn ensure_new_tokens_best_effort(&mut self) {
        let missing: Vec<String> = self
            .order
            .iter()
            .filter(|id| !self.tokens.contains_key(*id))
            .cloned()
            .collect();
        for id in missing {
            if let Ok(token) = self.unique_token() {
                self.tokens.insert(id, token);
            }
        }
    }

    fn id_for_token(&self, token: &str) -> Option<&str> {
        self.tokens
            .iter()
            .find(|(_, value)| value.as_str() == token)
            .map(|(id, _)| id.as_str())
    }
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The running phone-remote server. Dropping it closes the listening socket.
pub struct RemoteServer {
    host: String,
    port: u16,
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl RemoteServer {
    /// Start listening on an ephemeral port on all interfaces and advertise
    /// the machine's primary LAN IPv4 address in the links.
    pub fn start(
        cmd_tx: Sender<EngineCommand>,
        snapshot: &Snapshot,
        media: Arc<dyn MediaControl>,
    ) -> Result<Self> {
        let host = detect_lan_ipv4().context(
            "no Wi-Fi or Ethernet address found — connect this computer to the same network as the phone",
        )?;
        Self::start_on(cmd_tx, snapshot, "0.0.0.0:0", &host.to_string(), media)
    }

    fn start_on(
        cmd_tx: Sender<EngineCommand>,
        snapshot: &Snapshot,
        bind_addr: &str,
        host: &str,
        media: Arc<dyn MediaControl>,
    ) -> Result<Self> {
        let shared = Arc::new(Mutex::new(Shared::from_snapshot(snapshot)?));
        let listener = TcpListener::bind(bind_addr)
            .with_context(|| format!("could not listen on {bind_addr}"))?;
        listener
            .set_nonblocking(true)
            .context("could not configure the remote listener")?;
        let port = listener
            .local_addr()
            .context("could not read the remote address")?
            .port();
        let stop = Arc::new(AtomicBool::new(false));
        let accept_thread = spawn_accept_loop(
            listener,
            Arc::clone(&shared),
            Arc::clone(&stop),
            cmd_tx,
            Arc::clone(&media),
        )?;
        Ok(Self {
            host: host.to_string(),
            port,
            shared,
            stop,
            accept_thread: Some(accept_thread),
        })
    }

    /// Make the latest engine state visible to connected phones.
    pub fn update_from_snapshot(&self, snapshot: &Snapshot) {
        let mut shared = lock(&self.shared);
        shared.refresh_fields(snapshot);
        shared.ensure_new_tokens_best_effort();
    }

    /// Current link for every listener that has a token, in profile order.
    pub fn links(&self) -> Vec<RemoteLink> {
        let shared = lock(&self.shared);
        let mut links = Vec::new();
        for id in &shared.order {
            let Some(token) = shared.tokens.get(id) else {
                continue;
            };
            let Some(listener) = shared.state.listeners.get(id) else {
                continue;
            };
            links.push(RemoteLink {
                listener_id: id.clone(),
                listener_name: listener.name.clone(),
                url: format!("http://{}:{}/r/{}", self.host, self.port, token),
            });
        }
        links
    }
}

impl Drop for RemoteServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_accept_loop(
    listener: TcpListener,
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
    cmd_tx: Sender<EngineCommand>,
    media: Arc<dyn MediaControl>,
) -> Result<JoinHandle<()>> {
    let active = Arc::new(AtomicUsize::new(0));
    thread::Builder::new()
        .name("duet-remote".to_string())
        .spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _peer)) => {
                        if active.load(Ordering::Relaxed) >= MAX_CONNECTIONS {
                            let _ = stream.shutdown(std::net::Shutdown::Both);
                            continue;
                        }
                        active.fetch_add(1, Ordering::Relaxed);
                        let shared = Arc::clone(&shared);
                        let cmd_tx = cmd_tx.clone();
                        let media = Arc::clone(&media);
                        let counter = Arc::clone(&active);
                        let spawned = thread::Builder::new()
                            .name("duet-remote-http".to_string())
                            .spawn(move || {
                                let _ = handle_connection(stream, &shared, &cmd_tx, media.as_ref());
                                counter.fetch_sub(1, Ordering::Relaxed);
                            });
                        if spawned.is_err() {
                            active.fetch_sub(1, Ordering::Relaxed);
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(ACCEPT_POLL);
                    }
                    Err(_) => {
                        // Transient accept error (resource limits, etc.); back
                        // off briefly and retry unless we are shutting down.
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        })
        .context("could not start the phone-remote server thread")
}

fn new_token() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let mut token = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(token, "{byte:02x}");
    }
    Ok(token)
}

/// Pick the machine's LAN IPv4 address for the phone links.
///
/// A plain UDP route lookup is not enough on machines with a VPN: the tunnel
/// often owns `0.0.0.0/1` / `128.0.0.0/1` routes and would win, advertising an
/// address phones on the local Wi-Fi cannot reach. Instead, enumerate global
/// IPv4 addresses and prefer the physical interface carrying the default
/// route, skipping tunnels, bridges and container interfaces.
fn detect_lan_ipv4() -> Option<Ipv4Addr> {
    let addresses = std::process::Command::new("ip")
        .args(["-4", "-o", "addr", "show", "scope", "global"])
        .output()
        .ok()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    let routes = std::process::Command::new("ip")
        .args(["-4", "route", "show", "default"])
        .output()
        .ok()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    if let Some(ip) = parse_lan_ipv4(&addresses, &routes) {
        return Some(ip);
    }
    // Fallback for systems without `ip`: the kernel's own route selection.
    if let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) {
        if socket.connect((Ipv4Addr::new(192, 0, 2, 1), 80)).is_ok() {
            if let Ok(local) = socket.local_addr() {
                if let IpAddr::V4(ip) = local.ip() {
                    if !ip.is_loopback() && !ip.is_unspecified() {
                        return Some(ip);
                    }
                }
            }
        }
    }
    None
}

/// True for interface names that look like a physical LAN/Wi-Fi adapter.
fn is_lan_interface(name: &str) -> bool {
    if name == "lo" {
        return false;
    }
    const VIRTUAL_PREFIXES: &[&str] = &[
        "tun",
        "tap",
        "wg",
        "tailscale",
        "zt",
        "docker",
        "br-",
        "virbr",
        "veth",
        "podman",
        "vboxnet",
        "vmnet",
        "utun",
        "dummy",
    ];
    !VIRTUAL_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// Parse `ip -4 -o addr show scope global` and `ip -4 route show default`
/// output into a LAN IPv4 address. Prefers the default-route interface when
/// it is a physical adapter, then any physical adapter, then any address.
fn parse_lan_ipv4(address_output: &str, default_routes: &str) -> Option<Ipv4Addr> {
    let mut candidates: Vec<(&str, Ipv4Addr)> = Vec::new();
    for line in address_output.lines() {
        let mut parts = line.split_whitespace();
        let Some(index) = parts.next() else { continue };
        if !index.ends_with(':') {
            continue;
        }
        let Some(name) = parts.next() else { continue };
        while let Some(token) = parts.next() {
            if token == "inet" {
                if let Some(cidr) = parts.next() {
                    if let Some(ip) = cidr
                        .split('/')
                        .next()
                        .and_then(|address| address.parse::<Ipv4Addr>().ok())
                    {
                        if !ip.is_loopback() && !ip.is_unspecified() {
                            candidates.push((name, ip));
                        }
                    }
                }
                break;
            }
        }
    }
    for line in default_routes.lines() {
        let mut parts = line.split_whitespace();
        while let Some(token) = parts.next() {
            if token == "dev" {
                if let Some(device) = parts.next() {
                    if is_lan_interface(device) {
                        if let Some((_, ip)) = candidates.iter().find(|(name, _)| *name == device) {
                            return Some(*ip);
                        }
                    }
                }
                break;
            }
        }
    }
    candidates
        .iter()
        .find(|(name, _)| is_lan_interface(name))
        .or_else(|| candidates.first())
        .map(|(_, ip)| *ip)
}

// --- HTTP ------------------------------------------------------------------

struct Request {
    method: String,
    path: String,
    content_type: Option<String>,
    body: Vec<u8>,
}

impl Request {
    fn is_json(&self) -> bool {
        self.content_type
            .as_deref()
            .map(|value| {
                value
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("application/json")
            })
            .unwrap_or(false)
    }
}

struct Response {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
}

impl Response {
    fn new(status: u16, content_type: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            content_type,
            body: body.into(),
        }
    }

    fn html(body: &'static str) -> Self {
        Self::new(200, "text/html; charset=utf-8", body.as_bytes())
    }

    fn json(status: u16, value: Value) -> Self {
        let body = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
        Self::new(status, "application/json", body)
    }

    fn error(status: u16) -> Self {
        Self::json(status, json!({ "error": reason_phrase(status) }))
    }
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    }
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

fn read_request(stream: &mut TcpStream) -> Result<Option<Request>, u16> {
    let started = Instant::now();
    let mut buffer: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        if let Some(position) = find_header_end(&buffer) {
            break position;
        }
        if buffer.len() > MAX_HEADER_BYTES {
            return Err(431);
        }
        if started.elapsed() > REQUEST_DEADLINE {
            return Err(408);
        }
        let read = match stream.read(&mut chunk) {
            Ok(0) if buffer.is_empty() => return Ok(None),
            Ok(0) => return Err(400),
            Ok(read) => read,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Ok(None),
        };
        buffer.extend_from_slice(&chunk[..read]);
    };
    if header_end > MAX_HEADER_BYTES {
        return Err(431);
    }

    let head = std::str::from_utf8(&buffer[..header_end]).map_err(|_| 400u16)?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().ok_or(400u16)?;
    let mut parts = request_line.split(' ');
    let method = parts.next().ok_or(400u16)?;
    let target = parts.next().ok_or(400u16)?;
    let version = parts.next().ok_or(400u16)?;
    if parts.next().is_some()
        || !version.starts_with("HTTP/1.")
        || !target.starts_with('/')
        || target.len() > 512
        || method.is_empty()
        || !method.bytes().all(|byte| byte.is_ascii_uppercase())
    {
        return Err(400);
    }

    let mut content_length = 0usize;
    let mut saw_content_length = false;
    let mut content_type = None;
    for line in lines {
        let (name, value) = line.split_once(':').ok_or(400u16)?;
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            if saw_content_length {
                return Err(400);
            }
            saw_content_length = true;
            content_length = value.parse::<usize>().map_err(|_| 400u16)?;
            if content_length > MAX_BODY_BYTES {
                return Err(413);
            }
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(400);
        } else if name.eq_ignore_ascii_case("content-type") {
            content_type = Some(value.to_string());
        }
    }
    if method == "POST" && !saw_content_length {
        return Err(411);
    }

    let body_start = (header_end + 4).min(buffer.len());
    let mut body = buffer[body_start..].to_vec();
    body.truncate(content_length);
    while body.len() < content_length {
        if started.elapsed() > REQUEST_DEADLINE {
            return Err(408);
        }
        let remaining = content_length - body.len();
        let read_len = remaining.min(chunk.len());
        match stream.read(&mut chunk[..read_len]) {
            Ok(0) => return Err(400),
            Ok(read) => body.extend_from_slice(&chunk[..read]),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Err(408),
        }
    }

    let path = target.split('?').next().unwrap_or(target).to_string();
    Ok(Some(Request {
        method: method.to_string(),
        path,
        content_type,
        body,
    }))
}

fn write_response(stream: &mut TcpStream, response: &Response) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n{}\r\n",
        response.status,
        reason_phrase(response.status),
        response.content_type,
        response.body.len(),
        SECURITY_HEADERS
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&response.body)?;
    stream.flush()
}

fn handle_connection(
    mut stream: TcpStream,
    shared: &Mutex<Shared>,
    cmd_tx: &Sender<EngineCommand>,
    media: &dyn MediaControl,
) -> io::Result<()> {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_nodelay(true);
    let response = match read_request(&mut stream) {
        Ok(Some(request)) => route(&request, shared, cmd_tx, media),
        Ok(None) => return Ok(()),
        Err(status) => Response::error(status),
    };
    write_response(&mut stream, &response)
}

fn route(
    request: &Request,
    shared: &Mutex<Shared>,
    cmd_tx: &Sender<EngineCommand>,
    media: &dyn MediaControl,
) -> Response {
    let segments: Vec<&str> = request
        .path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();

    match (request.method.as_str(), segments.as_slice()) {
        ("GET", []) => Response::html(LANDING_HTML),
        ("GET", ["r", token]) => {
            if valid_token(shared, token) {
                Response::html(APP_HTML)
            } else {
                Response::error(404)
            }
        }
        ("GET", ["api", token, "state"]) => match state_json(shared, media, token) {
            Some(value) => Response::json(200, value),
            None => Response::error(404),
        },
        ("POST", ["api", token, "volume"]) => post_volume(request, shared, cmd_tx, token),
        ("POST", ["api", token, "mute"]) => post_mute(request, shared, cmd_tx, token),
        ("POST", ["api", token, "delay"]) => post_delay(request, shared, cmd_tx, token),
        ("POST", ["api", token, "pause"]) => post_pause(request, shared, media, token),
        ("POST", ["api", token, "session"]) => post_session(request, shared, cmd_tx, token),
        (_, ["api", _, "state" | "volume" | "mute" | "delay" | "pause" | "session"])
        | (_, ["r", _]) => Response::error(405),
        _ => Response::error(404),
    }
}

fn valid_token(shared: &Mutex<Shared>, token: &str) -> bool {
    if token.is_empty() || token.len() > MAX_TOKEN_LEN {
        return false;
    }
    lock(shared).id_for_token(token).is_some()
}

fn state_json(shared: &Mutex<Shared>, media: &dyn MediaControl, token: &str) -> Option<Value> {
    let (state, listener) = {
        let shared = lock(shared);
        if token.is_empty() || token.len() > MAX_TOKEN_LEN {
            return None;
        }
        let id = shared.id_for_token(token)?;
        let listener = shared.state.listeners.get(id)?.clone();
        (shared.state.clone(), listener)
    };
    // Query the media player after releasing the shared lock (busctl/mpv IPC
    // can take a moment).
    let playback = media.status();
    Some(json!({
        "app": "Duet",
        "profile": state.profile,
        "running": state.running,
        "ready": state.ready,
        "waiting_for": state.waiting_for,
        "can_start": state.can_start,
        "auto_session": state.auto_session,
        "name": listener.name,
        "volume": listener.volume,
        "muted": listener.muted,
        "delay_ms": listener.delay_ms,
        "delay_max_ms": MAX_DELAY_MS,
        "status": listener.status,
        "active": listener.active,
        "can_pause": playback.can_pause,
        "paused": playback.paused,
        "player": playback.player,
    }))
}

#[derive(Deserialize)]
struct VolumePayload {
    volume: u8,
}

#[derive(Deserialize)]
struct MutePayload {
    muted: bool,
}

#[derive(Deserialize)]
struct DelayPayload {
    delay_ms: u32,
}

fn post_volume(
    request: &Request,
    shared: &Mutex<Shared>,
    cmd_tx: &Sender<EngineCommand>,
    token: &str,
) -> Response {
    let Some(id) = authorized_id(shared, token) else {
        return Response::error(404);
    };
    if !request.is_json() {
        return Response::error(415);
    }
    let Ok(payload) = serde_json::from_slice::<VolumePayload>(&request.body) else {
        return Response::error(400);
    };
    if payload.volume > 100 {
        return Response::error(400);
    }
    send_command(
        cmd_tx,
        EngineCommand::SetVolume {
            id,
            volume: payload.volume,
        },
    )
}

fn post_mute(
    request: &Request,
    shared: &Mutex<Shared>,
    cmd_tx: &Sender<EngineCommand>,
    token: &str,
) -> Response {
    let Some(id) = authorized_id(shared, token) else {
        return Response::error(404);
    };
    if !request.is_json() {
        return Response::error(415);
    }
    let Ok(payload) = serde_json::from_slice::<MutePayload>(&request.body) else {
        return Response::error(400);
    };
    send_command(
        cmd_tx,
        EngineCommand::SetMuted {
            id,
            muted: payload.muted,
        },
    )
}

fn post_delay(
    request: &Request,
    shared: &Mutex<Shared>,
    cmd_tx: &Sender<EngineCommand>,
    token: &str,
) -> Response {
    let Some(id) = authorized_id(shared, token) else {
        return Response::error(404);
    };
    if !request.is_json() {
        return Response::error(415);
    }
    let Ok(payload) = serde_json::from_slice::<DelayPayload>(&request.body) else {
        return Response::error(400);
    };
    if payload.delay_ms > MAX_DELAY_MS {
        return Response::error(400);
    }
    send_command(
        cmd_tx,
        EngineCommand::SetDelay {
            id,
            delay_ms: payload.delay_ms,
        },
    )
}

#[derive(Deserialize)]
struct SessionPayload {
    running: bool,
}

fn post_session(
    request: &Request,
    shared: &Mutex<Shared>,
    cmd_tx: &Sender<EngineCommand>,
    token: &str,
) -> Response {
    // Validate the token and read the session state under one lock so a
    // listener removed concurrently cannot still trigger a shared action.
    let (running, can_start) = {
        let shared = lock(shared);
        if token.is_empty() || token.len() > MAX_TOKEN_LEN {
            return Response::error(404);
        }
        let Some(id) = shared.id_for_token(token) else {
            return Response::error(404);
        };
        if !shared.state.listeners.contains_key(id) {
            return Response::error(404);
        }
        (shared.state.running, shared.state.can_start)
    };
    if !request.is_json() {
        return Response::error(415);
    }
    let Ok(payload) = serde_json::from_slice::<SessionPayload>(&request.body) else {
        return Response::error(400);
    };
    if payload.running {
        if running {
            // Already running: idempotent, no engine command needed.
            return Response::json(200, json!({ "ok": true, "running": true }));
        }
        if !can_start {
            return Response::json(409, json!({ "error": "no headphones are connected" }));
        }
        if cmd_tx.send(EngineCommand::Start).is_err() {
            return Response::error(503);
        }
    } else {
        if !running {
            // Do not send Stop when already stopped: a redundant Stop would
            // count as a manual stop and suppress Hands-off auto-start.
            return Response::json(200, json!({ "ok": true, "running": false }));
        }
        if cmd_tx.send(EngineCommand::Stop).is_err() {
            return Response::error(503);
        }
    }
    Response::json(200, json!({ "ok": true, "running": payload.running }))
}

fn post_pause(
    request: &Request,
    shared: &Mutex<Shared>,
    media: &dyn MediaControl,
    token: &str,
) -> Response {
    if authorized_id(shared, token).is_none() {
        return Response::error(404);
    }
    if !request.is_json() {
        return Response::error(415);
    }
    match media.toggle() {
        Ok(status) => Response::json(
            200,
            json!({
                "ok": true,
                "paused": status.paused,
                "player": status.player,
            }),
        ),
        Err(_) => Response::json(409, json!({ "error": "no controllable media player" })),
    }
}

fn authorized_id(shared: &Mutex<Shared>, token: &str) -> Option<String> {
    if token.is_empty() || token.len() > MAX_TOKEN_LEN {
        return None;
    }
    let shared = lock(shared);
    shared
        .id_for_token(token)
        .filter(|id| shared.state.listeners.contains_key(*id))
        .map(str::to_string)
}

fn send_command(cmd_tx: &Sender<EngineCommand>, command: EngineCommand) -> Response {
    if cmd_tx.send(command).is_err() {
        Response::error(503)
    } else {
        Response::json(200, json!({ "ok": true }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{ListenerStatus, ListenerView, SessionView};
    use crate::media::MediaStatus;
    use crate::model::{AppConfig, Listener};
    use std::io::Write;
    use std::net::SocketAddr;
    use std::sync::mpsc::{self, Receiver};

    fn test_snapshot(running: bool, volume_a: u8, delay_b: u32) -> Snapshot {
        let mut config = AppConfig::default();
        {
            let profile = config.active_profile_mut();
            profile.name = "Movie Night".to_string();
            profile.listeners[0] = Listener::new("a", "Milad");
            profile.listeners[0].volume = volume_a;
            profile.listeners[1] = Listener::new("b", "Sara");
            profile.listeners[1].delay_ms = delay_b;
        }
        let profile = config.active_profile().clone();
        let listeners = profile
            .listeners
            .iter()
            .enumerate()
            .map(|(index, listener)| ListenerView {
                id: listener.id.clone(),
                name: listener.name.clone(),
                device: None,
                volume: listener.volume,
                muted: false,
                delay_ms: listener.delay_ms,
                status: if running && index == 0 {
                    ListenerStatus::Active { stream_index: 42 }
                } else if running {
                    ListenerStatus::Waiting {
                        reason: "Waiting for headphones to connect".to_string(),
                    }
                } else {
                    ListenerStatus::Stopped
                },
            })
            .collect();
        Snapshot {
            config,
            profile,
            devices: Vec::new(),
            default_sink: None,
            session: SessionView {
                running,
                mix_present: running,
                listeners,
            },
            warnings: Vec::new(),
            notice: None,
            app_streams: Vec::new(),
            calibration_playing: false,
        }
    }

    /// Test double for media playback: flips pause state, counts attempts and
    /// can simulate a missing/failing player.
    struct FakeMedia {
        status: Mutex<MediaStatus>,
        attempts: AtomicUsize,
        fail: AtomicBool,
    }

    impl FakeMedia {
        fn playing(player: &str) -> Self {
            Self {
                status: Mutex::new(MediaStatus {
                    can_pause: true,
                    paused: false,
                    player: Some(player.to_string()),
                }),
                attempts: AtomicUsize::new(0),
                fail: AtomicBool::new(false),
            }
        }

        fn attempts(&self) -> usize {
            self.attempts.load(Ordering::SeqCst)
        }
    }

    impl MediaControl for FakeMedia {
        fn status(&self) -> MediaStatus {
            self.status.lock().unwrap().clone()
        }

        fn toggle(&self) -> Result<MediaStatus> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            if self.fail.load(Ordering::SeqCst) {
                return Err(anyhow::anyhow!("simulated player failure"));
            }
            let mut status = self.status.lock().unwrap();
            if !status.can_pause {
                return Err(anyhow::anyhow!("no controllable media player"));
            }
            status.paused = !status.paused;
            Ok(status.clone())
        }
    }

    fn test_server_with(
        running: bool,
        media: Arc<dyn MediaControl>,
    ) -> (RemoteServer, Receiver<EngineCommand>) {
        let (tx, rx) = mpsc::channel();
        let server = RemoteServer::start_on(
            tx,
            &test_snapshot(running, 70, 140),
            "127.0.0.1:0",
            "127.0.0.1",
            media,
        )
        .unwrap();
        (server, rx)
    }

    fn test_server(running: bool) -> (RemoteServer, Receiver<EngineCommand>) {
        test_server_with(running, Arc::new(FakeMedia::playing("mpv")))
    }

    fn http(
        addr: SocketAddr,
        method: &str,
        path: &str,
        content_type: Option<&str>,
        body: &[u8],
    ) -> (u16, String, String) {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut request = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n");
        if let Some(content_type) = content_type {
            request.push_str(&format!("Content-Type: {content_type}\r\n"));
        }
        request.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
        stream.write_all(request.as_bytes()).unwrap();
        stream.write_all(body).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        let status = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (status, head.to_string(), body.to_string())
    }

    fn server_addr(links: &[RemoteLink]) -> SocketAddr {
        let url = &links[0].url;
        let rest = url.strip_prefix("http://").unwrap();
        let host_port = rest.split('/').next().unwrap();
        host_port.parse().unwrap()
    }

    #[test]
    fn tokens_are_fresh_unique_and_links_follow_listener_order() {
        let (server, _rx) = test_server(true);
        let links = server.links();
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].listener_name, "Milad");
        assert_eq!(links[1].listener_name, "Sara");
        let token_a = links[0].url.rsplit('/').next().unwrap();
        let token_b = links[1].url.rsplit('/').next().unwrap();
        assert_eq!(token_a.len(), 32);
        assert!(token_a.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(token_a, token_b);
        assert!(links[0].url.starts_with("http://127.0.0.1:"));

        // A second server gets new tokens: links do not survive a restart.
        let (server2, _rx2) = test_server(true);
        let links2 = server2.links();
        assert_ne!(
            links[0].url.rsplit('/').next().unwrap(),
            links2[0].url.rsplit('/').next().unwrap()
        );
    }

    #[test]
    fn server_serves_page_and_state_and_routes_control_commands() {
        let (server, rx) = test_server(true);
        let links = server.links();
        let addr = server_addr(&links);
        let token_a = links[0].url.rsplit('/').next().unwrap().to_string();
        let token_b = links[1].url.rsplit('/').next().unwrap().to_string();

        // Landing page has no secrets, listener page is token-protected.
        let (status, head, body) = http(addr, "GET", "/", None, b"");
        assert_eq!(status, 200);
        assert!(head.contains("text/html"));
        assert!(head.contains("Content-Security-Policy: default-src 'none'"));
        assert!(head.contains("Cache-Control: no-store"));
        assert!(head.contains("X-Content-Type-Options: nosniff"));
        assert!(head.contains("Referrer-Policy: no-referrer"));
        assert!(body.contains("Duet Remote"));
        let (status, _head, body) = http(addr, "GET", &format!("/r/{token_a}"), None, b"");
        assert_eq!(status, 200);
        assert!(body.contains("id=\"volume\""));
        assert!(body.contains("id=\"delay\""));
        assert!(body.contains("id=\"session-toggle\""));
        assert!(body.contains("id=\"readiness\""));
        let (status, _, _) = http(addr, "GET", "/r/not-a-token", None, b"");
        assert_eq!(status, 404);
        let (status, _, _) = http(addr, "GET", "/r/", None, b"");
        assert_eq!(status, 404);

        // State endpoint.
        let (status, head, body) = http(addr, "GET", &format!("/api/{token_a}/state"), None, b"");
        assert_eq!(status, 200);
        assert!(head.contains("application/json"));
        let state: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(state["name"], "Milad");
        assert_eq!(state["profile"], "Movie Night");
        assert_eq!(state["running"], true);
        assert_eq!(state["volume"], 70);
        assert_eq!(state["muted"], false);
        assert_eq!(state["delay_ms"], 0);
        assert_eq!(state["delay_max_ms"], MAX_DELAY_MS);
        assert_eq!(state["active"], true);
        assert_eq!(state["status"], "Active");
        assert_eq!(state["can_pause"], true);
        assert_eq!(state["paused"], false);
        assert_eq!(state["player"], "mpv");
        assert_eq!(state["ready"], false);
        assert_eq!(state["can_start"], false);
        assert_eq!(state["auto_session"], false);
        assert_eq!(state["waiting_for"].as_array().unwrap().len(), 2);
        let (_, _, body_b) = http(addr, "GET", &format!("/api/{token_b}/state"), None, b"");
        let state_b: Value = serde_json::from_str(&body_b).unwrap();
        assert_eq!(state_b["name"], "Sara");
        assert_eq!(state_b["delay_ms"], 140);
        assert_eq!(state_b["active"], false);
        let (status, _, _) = http(addr, "GET", "/api/nope/state", None, b"");
        assert_eq!(status, 404);

        // Volume for listener A only.
        let (status, _, body) = http(
            addr,
            "POST",
            &format!("/api/{token_a}/volume"),
            Some("application/json"),
            br#"{"volume":55}"#,
        );
        assert_eq!(status, 200);
        assert_eq!(body, r#"{"ok":true}"#);
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            EngineCommand::SetVolume { id, volume: 55 } if id == "a"
        ));

        // Mute and delay for listener B.
        let (status, _, _) = http(
            addr,
            "POST",
            &format!("/api/{token_b}/mute"),
            Some("application/json; charset=utf-8"),
            br#"{"muted":true}"#,
        );
        assert_eq!(status, 200);
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            EngineCommand::SetMuted { id, muted: true } if id == "b"
        ));
        let (status, _, _) = http(
            addr,
            "POST",
            &format!("/api/{token_b}/delay"),
            Some("application/json"),
            br#"{"delay_ms":600}"#,
        );
        assert_eq!(status, 200);
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            EngineCommand::SetDelay { id, delay_ms: 600 } if id == "b"
        ));

        // Updated engine state becomes visible to the phone.
        server.update_from_snapshot(&test_snapshot(true, 55, 180));
        let (_, _, body) = http(addr, "GET", &format!("/api/{token_a}/state"), None, b"");
        let state: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(state["volume"], 55);
        // Tokens survive snapshots so phones stay connected.
        let links_after = server.links();
        assert_eq!(links_after[0].url, links[0].url);
        assert_eq!(links_after[1].url, links[1].url);
    }

    #[test]
    fn server_rejects_bad_requests_without_touching_the_engine() {
        let (server, rx) = test_server(false);
        let links = server.links();
        let addr = server_addr(&links);
        let token = links[0].url.rsplit('/').next().unwrap().to_string();

        type Case<'a> = (u16, &'a str, String, Option<&'a str>, &'a [u8]);
        let cases: Vec<Case> = vec![
            // Unknown/invalid token.
            (
                404,
                "POST",
                "/api/nope/volume".into(),
                Some("application/json"),
                br#"{"volume":50}"#,
            ),
            (
                404,
                "POST",
                "/api/nope/mute".into(),
                Some("application/json"),
                br#"{"muted":true}"#,
            ),
            (
                404,
                "POST",
                "/api/nope/delay".into(),
                Some("application/json"),
                br#"{"delay_ms":10}"#,
            ),
            // Wrong methods.
            (405, "GET", format!("/api/{token}/volume"), None, b""),
            (
                405,
                "POST",
                format!("/api/{token}/state"),
                Some("application/json"),
                b"{}",
            ),
            // Missing/wrong content type (blocks simple cross-site forms).
            (
                415,
                "POST",
                format!("/api/{token}/volume"),
                None,
                br#"{"volume":50}"#,
            ),
            (
                415,
                "POST",
                format!("/api/{token}/volume"),
                Some("application/x-www-form-urlencoded"),
                br#"{"volume":50}"#,
            ),
            // Malformed or out-of-range payloads.
            (
                400,
                "POST",
                format!("/api/{token}/volume"),
                Some("application/json"),
                b"not json",
            ),
            (
                400,
                "POST",
                format!("/api/{token}/volume"),
                Some("application/json"),
                br#"{"volume":101}"#,
            ),
            (
                400,
                "POST",
                format!("/api/{token}/volume"),
                Some("application/json"),
                br#"{"volume":-1}"#,
            ),
            (
                400,
                "POST",
                format!("/api/{token}/mute"),
                Some("application/json"),
                br#"{"muted":"yes"}"#,
            ),
            (
                400,
                "POST",
                format!("/api/{token}/delay"),
                Some("application/json"),
                br#"{"delay_ms":601}"#,
            ),
            (
                400,
                "POST",
                format!("/api/{token}/delay"),
                Some("application/json"),
                br#"{"delay_ms":-5}"#,
            ),
            // Unknown route.
            (404, "GET", "/api".into(), None, b""),
        ];
        for (expected, method, path, content_type, body) in cases {
            let (status, _, _) = http(addr, method, &path, content_type, body);
            assert_eq!(status, expected, "{method} {path}");
        }
        // A declared payload larger than the limit is refused from the headers
        // alone (the body is never read).
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
            .write_all(
                format!(
                    "POST /api/{token}/volume HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                    MAX_BODY_BYTES + 1
                )
                .as_bytes(),
            )
            .unwrap();
        let mut oversized_response = String::new();
        stream.read_to_string(&mut oversized_response).unwrap();
        assert!(
            oversized_response.starts_with("HTTP/1.1 413 "),
            "response was: {oversized_response}"
        );
        // No rejected request produced a command.
        assert!(rx.try_recv().is_err());

        // Offline state is still editable and reported as not running.
        let (status, _, body) = http(addr, "GET", &format!("/api/{token}/state"), None, b"");
        assert_eq!(status, 200);
        let state: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(state["running"], false);
        assert_eq!(state["active"], false);
        assert_eq!(state["status"], "Stopped");

        // Missing Content-Length on POST.
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .write_all(
                format!(
                    "POST /api/{token}/volume HTTP/1.1\r\nContent-Type: application/json\r\n\r\n"
                )
                .as_bytes(),
            )
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(
            response.starts_with("HTTP/1.1 411 "),
            "response was: {response}"
        );

        // Oversized headers are refused before the end of the header block.
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let request = format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Pad: {}\r\n\r\n",
            "a".repeat(MAX_HEADER_BYTES)
        );
        let _ = stream.write_all(request.as_bytes());
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(
            response.starts_with("HTTP/1.1 431 "),
            "response was: {response}"
        );
    }

    #[test]
    fn pages_never_embed_tokens_or_listener_names_and_names_are_json_escaped() {
        let mut snapshot = test_snapshot(true, 10, 20);
        let hostile = "<script>alert('x')</script> & \"quoted\"";
        snapshot.profile.listeners[0].name = hostile.to_string();
        snapshot.session.listeners[0].name = hostile.to_string();
        let (tx, _rx) = mpsc::channel();
        let server = RemoteServer::start_on(
            tx,
            &snapshot,
            "127.0.0.1:0",
            "127.0.0.1",
            Arc::new(FakeMedia::playing("mpv")),
        )
        .unwrap();
        let links = server.links();
        assert_eq!(links[0].listener_name, hostile);
        let token = links[0].url.rsplit('/').next().unwrap().to_string();
        let addr = server_addr(&links);

        let (status, _, body) = http(addr, "GET", &format!("/r/{token}"), None, b"");
        assert_eq!(status, 200);
        assert!(
            !body.contains(&token),
            "token must not be embedded in the page"
        );
        assert!(
            !body.contains(hostile),
            "names must not be embedded in the page"
        );
        assert!(!body.contains("<script>alert"));
        // Dynamic values are rendered with textContent, never as HTML.
        assert!(body.contains("textContent"));
        assert!(!body.contains("innerHTML"));

        let (status, _, body) = http(addr, "GET", &format!("/api/{token}/state"), None, b"");
        assert_eq!(status, 200);
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["name"], hostile);
    }

    #[test]
    fn handles_concurrent_state_requests_for_both_listeners() {
        let (server, _rx) = test_server(true);
        let links = server.links();
        let addr = server_addr(&links);
        let tokens: Vec<String> = links
            .iter()
            .map(|link| link.url.rsplit('/').next().unwrap().to_string())
            .collect();
        let workers: Vec<_> = (0..8)
            .map(|worker| {
                let token = tokens[worker % 2].clone();
                thread::spawn(move || {
                    for _ in 0..6 {
                        let (status, _, body) =
                            http(addr, "GET", &format!("/api/{token}/state"), None, b"");
                        assert_eq!(status, 200);
                        let state: Value = serde_json::from_str(&body).unwrap();
                        assert!(state["name"] == "Milad" || state["name"] == "Sara");
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
    }

    #[test]
    fn session_endpoint_reports_readiness_and_starts_and_stops_movie_night() {
        let server_snapshot = test_snapshot(false, 70, 140);
        let (tx, rx) = mpsc::channel();
        let server = RemoteServer::start_on(
            tx,
            &server_snapshot,
            "127.0.0.1:0",
            "127.0.0.1",
            Arc::new(FakeMedia::playing("mpv")),
        )
        .unwrap();
        let links = server.links();
        let addr = server_addr(&links);
        let token_a = links[0].url.rsplit('/').next().unwrap().to_string();
        let token_b = links[1].url.rsplit('/').next().unwrap().to_string();

        // Nothing assigned/connected yet: readiness explains both listeners.
        let (_, _, body) = http(addr, "GET", &format!("/api/{token_a}/state"), None, b"");
        let state: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(state["running"], false);
        assert_eq!(state["ready"], false);
        assert_eq!(state["can_start"], false);
        assert_eq!(state["auto_session"], false);
        assert_eq!(
            state["waiting_for"],
            json!([
                "Milad (no headphone assigned)",
                "Sara (no headphone assigned)"
            ])
        );

        // Asking to start without any connected assigned headphone is refused
        // without touching the engine.
        let (status, _, body) = http(
            addr,
            "POST",
            &format!("/api/{token_a}/session"),
            Some("application/json"),
            br#"{"running":true}"#,
        );
        assert_eq!(status, 409);
        let reply: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(reply["error"], "no headphones are connected");
        assert!(rx.try_recv().is_err());

        // Partial readiness: one assigned headphone connected allows a manual
        // partial start, while readiness still names the missing one.
        let devices = crate::demo::devices();
        let mut partial = test_snapshot(false, 70, 140);
        partial.config.hands_off.auto_session = true;
        partial.profile.listeners[0].device = Some(devices[0].sink_name.clone());
        partial.profile.listeners[1].device = Some(devices[1].sink_name.clone());
        partial.devices = vec![devices[0].clone()];
        server.update_from_snapshot(&partial);
        let (_, _, body) = http(addr, "GET", &format!("/api/{token_a}/state"), None, b"");
        let state: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(state["ready"], false);
        assert_eq!(state["can_start"], true);
        assert_eq!(state["auto_session"], true);
        assert_eq!(state["waiting_for"], json!(["Sara's headphone"]));

        // Start from listener A's token.
        let (status, _, body) = http(
            addr,
            "POST",
            &format!("/api/{token_a}/session"),
            Some("application/json"),
            br#"{"running":true}"#,
        );
        assert_eq!(status, 200);
        let reply: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["running"], true);
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            EngineCommand::Start
        ));

        // Both headphones connected and session running.
        let mut running = test_snapshot(true, 70, 140);
        running.config.hands_off.auto_session = true;
        running.profile.listeners[0].device = Some(devices[0].sink_name.clone());
        running.profile.listeners[1].device = Some(devices[1].sink_name.clone());
        running.devices = devices.clone();
        server.update_from_snapshot(&running);
        let (_, _, body) = http(addr, "GET", &format!("/api/{token_b}/state"), None, b"");
        let state: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(state["running"], true);
        assert_eq!(state["ready"], true);
        assert_eq!(state["can_start"], true);
        assert_eq!(state["waiting_for"], json!([]));

        // Start is idempotent while already running (no duplicate command).
        let (status, _, body) = http(
            addr,
            "POST",
            &format!("/api/{token_b}/session"),
            Some("application/json"),
            br#"{"running":true}"#,
        );
        assert_eq!(status, 200);
        let reply: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(reply["running"], true);
        assert!(rx.try_recv().is_err());

        // End from the other listener's token.
        let (status, _, body) = http(
            addr,
            "POST",
            &format!("/api/{token_b}/session"),
            Some("application/json"),
            br#"{"running":false}"#,
        );
        assert_eq!(status, 200);
        let reply: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(reply["running"], false);
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            EngineCommand::Stop
        ));

        // Once stopped, End is idempotent and sends no redundant Stop (which
        // would suppress Hands-off auto-start).
        server.update_from_snapshot(&partial);
        let (status, _, body) = http(
            addr,
            "POST",
            &format!("/api/{token_a}/session"),
            Some("application/json"),
            br#"{"running":false}"#,
        );
        assert_eq!(status, 200);
        let reply: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(reply["running"], false);
        assert!(rx.try_recv().is_err());

        // Rejected session requests never reach the engine.
        let overlong_token = "a".repeat(MAX_TOKEN_LEN + 1);
        let (status, _, _) = http(
            addr,
            "POST",
            &format!("/api/{overlong_token}/session"),
            Some("application/json"),
            br#"{"running":true}"#,
        );
        assert_eq!(status, 404);
        for (expected, method, path, content_type, body) in [
            (
                404,
                "POST",
                "/api/nope/session".to_string(),
                Some("application/json"),
                &br#"{"running":true}"#[..],
            ),
            (405, "GET", format!("/api/{token_a}/session"), None, b"{}"),
            (
                415,
                "POST",
                format!("/api/{token_a}/session"),
                None,
                &br#"{"running":true}"#[..],
            ),
            (
                415,
                "POST",
                format!("/api/{token_a}/session"),
                Some("application/x-www-form-urlencoded"),
                &br#"{"running":true}"#[..],
            ),
            (
                400,
                "POST",
                format!("/api/{token_a}/session"),
                Some("application/json"),
                b"not json",
            ),
            (
                400,
                "POST",
                format!("/api/{token_a}/session"),
                Some("application/json"),
                br#"{"running":"yes"}"#,
            ),
            (
                400,
                "POST",
                format!("/api/{token_a}/session"),
                Some("application/json"),
                b"{}",
            ),
        ] {
            let (status, _, _) = http(addr, method, &path, content_type, body);
            assert_eq!(status, expected, "{method} {path}");
        }
        assert!(rx.try_recv().is_err());

        // A closed engine command channel is reported as unavailable.
        drop(rx);
        server.update_from_snapshot(&partial);
        let (status, _, _) = http(
            addr,
            "POST",
            &format!("/api/{token_a}/session"),
            Some("application/json"),
            br#"{"running":true}"#,
        );
        assert_eq!(status, 503);
    }

    #[test]
    fn pause_endpoint_toggles_the_shared_player_for_any_valid_listener_token() {
        let media = Arc::new(FakeMedia::playing("VLC media player"));
        let (server, rx) = test_server_with(true, media.clone());
        let links = server.links();
        let addr = server_addr(&links);
        let token_a = links[0].url.rsplit('/').next().unwrap().to_string();
        let token_b = links[1].url.rsplit('/').next().unwrap().to_string();

        let (status, _, body) = http(addr, "GET", &format!("/api/{token_a}/state"), None, b"");
        assert_eq!(status, 200);
        let state: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(state["can_pause"], true);
        assert_eq!(state["paused"], false);
        assert_eq!(state["player"], "VLC media player");

        // Listener A pauses...
        let (status, head, body) = http(
            addr,
            "POST",
            &format!("/api/{token_a}/pause"),
            Some("application/json"),
            b"{}",
        );
        assert_eq!(status, 200);
        assert!(head.contains("application/json"));
        let reply: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["paused"], true);
        assert_eq!(reply["player"], "VLC media player");
        assert_eq!(media.attempts(), 1);

        let (_, _, body) = http(addr, "GET", &format!("/api/{token_b}/state"), None, b"");
        let state: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(state["paused"], true);

        // ...and listener B resumes the same shared playback.
        let (status, _, body) = http(
            addr,
            "POST",
            &format!("/api/{token_b}/pause"),
            Some("application/json; charset=utf-8"),
            b"{}",
        );
        assert_eq!(status, 200);
        let reply: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(reply["paused"], false);
        assert_eq!(media.attempts(), 2);

        // Pause never reaches the audio engine's command queue.
        assert!(rx.try_recv().is_err());

        // Rejected requests do not touch the player.
        for (expected, method, path, content_type) in [
            (
                404,
                "POST",
                "/api/nope/pause".to_string(),
                Some("application/json"),
            ),
            (405, "GET", format!("/api/{token_a}/pause"), None),
            (415, "POST", format!("/api/{token_a}/pause"), None),
            (
                415,
                "POST",
                format!("/api/{token_a}/pause"),
                Some("application/x-www-form-urlencoded"),
            ),
        ] {
            let (status, _, _) = http(addr, method, &path, content_type, b"{}");
            assert_eq!(status, expected, "{method} {path}");
        }
        assert_eq!(media.attempts(), 2);

        // A player that refuses or vanished yields 409 and leaves state alone.
        media.fail.store(true, Ordering::SeqCst);
        let (status, _, body) = http(
            addr,
            "POST",
            &format!("/api/{token_a}/pause"),
            Some("application/json"),
            b"{}",
        );
        assert_eq!(status, 409);
        let reply: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(reply["error"], "no controllable media player");
        assert_eq!(media.attempts(), 3);
        let (_, _, body) = http(addr, "GET", &format!("/api/{token_a}/state"), None, b"");
        let state: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(state["paused"], false);
    }

    #[test]
    fn state_reports_no_pause_control_when_no_player_is_available() {
        let media = Arc::new(FakeMedia {
            status: Mutex::new(MediaStatus::default()),
            attempts: AtomicUsize::new(0),
            fail: AtomicBool::new(false),
        });
        let (server, _rx) = test_server_with(false, media.clone());
        let links = server.links();
        let addr = server_addr(&links);
        let token = links[0].url.rsplit('/').next().unwrap().to_string();

        let (status, _, body) = http(addr, "GET", &format!("/api/{token}/state"), None, b"");
        assert_eq!(status, 200);
        let state: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(state["can_pause"], false);
        assert_eq!(state["paused"], false);
        assert!(state["player"].is_null());

        let (status, _, _) = http(
            addr,
            "POST",
            &format!("/api/{token}/pause"),
            Some("application/json"),
            b"{}",
        );
        assert_eq!(status, 409);
        assert_eq!(media.attempts(), 1);
    }

    #[test]
    fn four_listeners_each_get_a_unique_token_and_their_own_state() {
        let mut snapshot = test_snapshot(true, 70, 140);
        for (id, name, volume, delay) in [("c", "Carol", 60u8, 20u32), ("d", "Drew", 50, 30)] {
            let mut listener = Listener::new(id, name);
            listener.volume = volume;
            listener.delay_ms = delay;
            snapshot.profile.listeners.push(listener);
            snapshot.config.profiles[0]
                .listeners
                .push(Listener::new(id, name));
            snapshot.session.listeners.push(ListenerView {
                id: id.to_string(),
                name: name.to_string(),
                device: None,
                volume,
                muted: false,
                delay_ms: delay,
                status: ListenerStatus::Stopped,
            });
        }
        let (tx, _rx) = mpsc::channel();
        let server = RemoteServer::start_on(
            tx,
            &snapshot,
            "127.0.0.1:0",
            "127.0.0.1",
            Arc::new(FakeMedia::playing("mpv")),
        )
        .unwrap();
        let links = server.links();
        assert_eq!(links.len(), 4);
        let tokens: Vec<&str> = links
            .iter()
            .map(|link| link.url.rsplit('/').next().unwrap())
            .collect();
        let mut unique = tokens.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), 4, "every listener needs its own token");
        assert_eq!(
            links
                .iter()
                .map(|link| link.listener_name.as_str())
                .collect::<Vec<_>>(),
            vec!["Milad", "Sara", "Carol", "Drew"]
        );

        let addr = server_addr(&links);
        for (index, link) in links.iter().enumerate() {
            let token = tokens[index];
            let (status, _, body) = http(addr, "GET", &format!("/api/{token}/state"), None, b"");
            assert_eq!(status, 200);
            let state: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(state["name"], link.listener_name);
        }
        // The fourth listener's state reports its own saved values.
        let (_, _, body) = http(addr, "GET", &format!("/api/{}/state", tokens[3]), None, b"");
        let state: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(state["volume"], 50);
        assert_eq!(state["delay_ms"], 30);
        assert_eq!(state["status"], "Stopped");
    }

    #[test]
    fn lan_ipv4_prefers_the_physical_lan_adapter_over_vpn_and_bridges() {
        let addresses = "\
2: enp2s0    inet 192.168.70.106/24 brd 192.168.70.255 scope global dynamic noprefixroute enp2s0
4: br-665e1ad17990    inet 172.22.0.1/16 brd 172.22.255.255 scope global noprefixroute br-665e1ad17990
12: docker0    inet 172.17.0.1/16 brd 172.17.255.255 scope global noprefixroute docker0
36: tun420    inet 10.135.180.10/22 brd 10.135.183.255 scope global tun420
";
        let routes =
            "default via 192.168.70.1 dev enp2s0 proto dhcp src 192.168.70.106 metric 100\n";
        assert_eq!(
            parse_lan_ipv4(addresses, routes),
            Some(Ipv4Addr::new(192, 168, 70, 106))
        );

        // Interface order does not matter; the physical adapter still wins.
        let reordered = "\
36: tun420    inet 10.135.180.10/22 scope global tun420
7: wlp0s20f3    inet 192.168.1.50/24 scope global dynamic noprefixroute wlp0s20f3
";
        assert_eq!(
            parse_lan_ipv4(
                reordered,
                "default via 192.168.1.1 dev wlp0s20f3 metric 600\n"
            ),
            Some(Ipv4Addr::new(192, 168, 1, 50))
        );
        // Default route via a VPN is ignored in favour of the physical LAN IP.
        assert_eq!(
            parse_lan_ipv4(addresses, "default dev tun420 scope link\n"),
            Some(Ipv4Addr::new(192, 168, 70, 106))
        );
        // If only a tunnel exists we still return its address rather than fail.
        let vpn_only = "36: tun420    inet 10.135.180.10/22 scope global tun420\n";
        assert_eq!(
            parse_lan_ipv4(vpn_only, ""),
            Some(Ipv4Addr::new(10, 135, 180, 10))
        );
        assert_eq!(
            parse_lan_ipv4("1: lo inet 127.0.0.1/8 scope host lo\n", ""),
            None
        );
    }

    #[test]
    fn dropping_the_server_closes_the_port() {
        let (server, _rx) = test_server(true);
        let links = server.links();
        let addr = server_addr(&links);
        // Reachable while running.
        let (status, _, _) = http(addr, "GET", "/", None, b"");
        assert_eq!(status, 200);
        drop(server);
        let mut closed = false;
        for _ in 0..20 {
            if TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_err() {
                closed = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            closed,
            "the listening socket must close when the remote is disabled"
        );
    }

    #[test]
    fn listeners_added_while_running_get_tokens_and_removed_ones_lose_access() {
        let (server, _rx) = test_server(true);
        let original = server.links();
        let token_a = original[0].url.rsplit('/').next().unwrap().to_string();

        // Rename listener B and add a third listener in the snapshot.
        let mut changed = test_snapshot(true, 70, 140);
        changed.profile.listeners[1].name = "Sara B".to_string();
        changed.profile.listeners.push(Listener::new("c", "Guest"));
        changed.config.profiles[0].listeners = changed.profile.listeners.clone();
        changed.session.listeners.push(ListenerView {
            id: "c".to_string(),
            name: "Guest".to_string(),
            device: None,
            volume: 50,
            muted: false,
            delay_ms: 0,
            status: ListenerStatus::Stopped,
        });
        server.update_from_snapshot(&changed);
        let links = server.links();
        assert_eq!(links.len(), 3);
        assert_eq!(links[0].url, original[0].url);
        assert_eq!(links[1].listener_name, "Sara B");
        assert_eq!(links[1].url, original[1].url);
        assert_eq!(links[2].listener_name, "Guest");
        let addr = server_addr(&links);
        let (status, _, _) = http(addr, "GET", &format!("/api/{token_a}/state"), None, b"");
        assert_eq!(status, 200);

        // Removing listener A invalidates its token immediately.
        let mut removed = changed.clone();
        removed.profile.listeners.remove(0);
        removed.config.profiles[0].listeners = removed.profile.listeners.clone();
        removed.session.listeners.remove(0);
        server.update_from_snapshot(&removed);
        let (status, _, _) = http(addr, "GET", &format!("/api/{token_a}/state"), None, b"");
        assert_eq!(status, 404);
        let (status, _, _) = http(addr, "GET", &format!("/r/{token_a}"), None, b"");
        assert_eq!(status, 404);
        let (status, _, _) = http(
            addr,
            "POST",
            &format!("/api/{token_a}/session"),
            Some("application/json"),
            br#"{"running":false}"#,
        );
        assert_eq!(status, 404, "a removed listener loses shared controls too");
        assert_eq!(server.links().len(), 2);
    }
}
