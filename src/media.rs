//! Media playback control for the phone remote.
//!
//! Pause/resume is a shared action for the whole movie night. Two backends are
//! supported, with no extra dependencies:
//!
//! 1. **Duet-launched mpv** — controlled directly over the private IPC socket
//!    passed by the Lip Sync dialog (`<runtime>/mpv.sock`), so it works even
//!    when mpv has no MPRIS plugin.
//! 2. **MPRIS players** — VLC, Firefox, Chrome/Chromium, Spotify, etc., via
//!    `busctl --user` (`org.mpris.MediaPlayer2.Player`). The first `Playing`
//!    controllable player wins; otherwise the first `Paused` one.
//!
//! The result is cached briefly so frequent phone polling does not spawn
//! `busctl` on every request.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};

use crate::config;

const MPV_SOCKET_NAME: &str = "mpv.sock";
const CACHE_TTL: Duration = Duration::from_millis(700);
const IO_TIMEOUT: Duration = Duration::from_millis(350);
const COMMAND_TIMEOUT: Duration = Duration::from_millis(900);
const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";
const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
const MPRIS_PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";
const MPRIS_ROOT_IFACE: &str = "org.mpris.MediaPlayer2";
const REQUEST_ID: u64 = 1;

/// What the phone remote needs to render and operate the pause button.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MediaStatus {
    /// True when a controllable player is currently playing or paused.
    pub can_pause: bool,
    /// True when that player is paused.
    pub paused: bool,
    /// Human-readable player name, e.g. `mpv`, `VLC media player`, `Firefox`.
    pub player: Option<String>,
}

/// Abstraction over media control so the remote server can be tested without
/// touching the session's real players.
pub trait MediaControl: Send + Sync {
    fn status(&self) -> MediaStatus;
    /// Pause a playing player or resume a paused one.
    fn toggle(&self) -> Result<MediaStatus>;
}

/// Real media control backed by mpv IPC and MPRIS.
#[derive(Default)]
pub struct SystemMediaControl {
    cache: Mutex<Option<(Instant, MediaStatus)>>,
    action: Mutex<()>,
}

impl SystemMediaControl {
    pub fn new() -> Self {
        Self::default()
    }
}

impl MediaControl for SystemMediaControl {
    fn status(&self) -> MediaStatus {
        system_status(self)
    }

    fn toggle(&self) -> Result<MediaStatus> {
        system_toggle(self)
    }
}

fn system_status(control: &SystemMediaControl) -> MediaStatus {
    {
        let cache = control
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((at, status)) = cache.as_ref() {
            if at.elapsed() < CACHE_TTL {
                return status.clone();
            }
        }
    }
    let status = detect_status().unwrap_or_default();
    store_cache(control, status.clone());
    status
}

fn system_toggle(control: &SystemMediaControl) -> Result<MediaStatus> {
    let _guard = control
        .action
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let target = detect_target().ok_or_else(|| anyhow!("no controllable media player"))?;
    let status = target.toggle()?;
    store_cache(control, status.clone());
    Ok(status)
}

fn store_cache(control: &SystemMediaControl, status: MediaStatus) {
    let mut cache = control
        .cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *cache = Some((Instant::now(), status));
}

#[derive(Debug, Clone)]
enum Target {
    Mpv {
        socket: PathBuf,
        paused: bool,
    },
    Mpris {
        bus_name: String,
        player: String,
        paused: bool,
    },
}

impl Target {
    fn toggle(&self) -> Result<MediaStatus> {
        match self {
            Target::Mpv { socket, paused } => {
                let next = !*paused;
                mpv_set_paused(socket, next)
                    .with_context(|| "mpv did not accept the pause command")?;
                Ok(MediaStatus {
                    can_pause: true,
                    paused: next,
                    player: Some("mpv".to_string()),
                })
            }
            Target::Mpris {
                bus_name,
                player,
                paused,
            } => {
                let method = if *paused { "Play" } else { "Pause" };
                let args = [
                    "--user",
                    "call",
                    bus_name.as_str(),
                    MPRIS_PATH,
                    MPRIS_PLAYER_IFACE,
                    method,
                ];
                let output = run_timeout("busctl", &args, COMMAND_TIMEOUT)
                    .ok_or_else(|| anyhow!("could not run busctl"))?;
                if !output.status.success() {
                    bail!("{player} did not accept the {method} command");
                }
                Ok(MediaStatus {
                    can_pause: true,
                    paused: !*paused,
                    player: Some(player.clone()),
                })
            }
        }
    }
}

fn detect_target() -> Option<Target> {
    // A player launched by Duet owns <runtime>/mpv.sock; prefer it over MPRIS.
    let socket = config::runtime_dir().join(MPV_SOCKET_NAME);
    if let Some(paused) = mpv_paused(&socket) {
        return Some(Target::Mpv { socket, paused });
    }
    mpris_target()
}

fn detect_status() -> Option<MediaStatus> {
    Some(match detect_target()? {
        Target::Mpv { paused, .. } => MediaStatus {
            can_pause: true,
            paused,
            player: Some("mpv".to_string()),
        },
        Target::Mpris { player, paused, .. } => MediaStatus {
            can_pause: true,
            paused,
            player: Some(player),
        },
    })
}

// --- Duet-launched mpv (JSON IPC over a Unix socket) -----------------------

fn mpv_call(socket: &Path, command: Value) -> Option<Value> {
    let mut stream = UnixStream::connect(socket).ok()?;
    stream.set_read_timeout(Some(IO_TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(IO_TIMEOUT)).ok()?;
    let request = json!({ "command": command, "request_id": REQUEST_ID });
    stream.write_all(format!("{request}\n").as_bytes()).ok()?;

    let mut reader = BufReader::new(stream);
    for _ in 0..8 {
        let mut line = String::new();
        let read = reader.read_line(&mut line).ok()?;
        if read == 0 {
            break;
        }
        let Ok(response) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if response.get("request_id").and_then(Value::as_u64) != Some(REQUEST_ID) {
            continue;
        }
        if response.get("error").and_then(Value::as_str) == Some("success") {
            return Some(response.get("data").cloned().unwrap_or(Value::Null));
        }
        return None;
    }
    None
}

fn mpv_paused(socket: &Path) -> Option<bool> {
    mpv_call(socket, json!(["get_property", "pause"]))?.as_bool()
}

fn mpv_set_paused(socket: &Path, paused: bool) -> Result<()> {
    mpv_call(socket, json!(["set_property", "pause", paused]))
        .map(|_| ())
        .ok_or_else(|| anyhow!("mpv IPC command failed"))
}

// --- MPRIS via busctl -------------------------------------------------------

fn run_timeout(program: &str, args: &[&str], timeout: Duration) -> Option<Output> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().ok(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(8));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn busctl_json(args: &[&str]) -> Option<Value> {
    let mut full = vec!["--user", "--json=short"];
    full.extend_from_slice(args);
    let output = run_timeout("busctl", &full, COMMAND_TIMEOUT)?;
    if !output.status.success() {
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
}

fn mpris_bus_names() -> Vec<String> {
    let Some(output) = run_timeout(
        "busctl",
        &["--user", "--no-legend", "--no-pager", "list"],
        COMMAND_TIMEOUT,
    ) else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut names: Vec<String> = Vec::new();
    for line in text.lines() {
        let Some(name) = line.split_whitespace().next() else {
            continue;
        };
        if name.starts_with(MPRIS_PREFIX) && !names.iter().any(|existing| existing == name) {
            names.push(name.to_string());
        }
    }
    names
}

/// Parse the JSON returned by
/// `busctl --json=short call <player> … Properties.GetAll s org.mpris.MediaPlayer2.Player`.
fn parse_player_info(value: &Value) -> Option<(String, bool)> {
    let props = value.get("data")?.get(0)?;
    let status = props
        .get("PlaybackStatus")?
        .get("data")?
        .as_str()?
        .to_string();
    let can_control = props
        .get("CanControl")
        .and_then(|property| property.get("data"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some((status, can_control))
}

/// Parse the JSON returned by
/// `busctl --json=short call <player> … Properties.Get ss org.mpris.MediaPlayer2 Identity`.
fn parse_property_string(value: &Value) -> Option<String> {
    value
        .get("data")?
        .get(0)?
        .get("data")?
        .as_str()
        .map(str::to_string)
}

fn mpris_player_info(bus_name: &str) -> Option<(String, bool)> {
    let value = busctl_json(&[
        "call",
        bus_name,
        MPRIS_PATH,
        "org.freedesktop.DBus.Properties",
        "GetAll",
        "s",
        MPRIS_PLAYER_IFACE,
    ])?;
    parse_player_info(&value)
}

fn mpris_identity(bus_name: &str) -> String {
    let value = busctl_json(&[
        "call",
        bus_name,
        MPRIS_PATH,
        "org.freedesktop.DBus.Properties",
        "Get",
        "ss",
        MPRIS_ROOT_IFACE,
        "Identity",
    ]);
    value
        .as_ref()
        .and_then(parse_property_string)
        .map(|identity| clean_player_name(&identity))
        .filter(|identity| !identity.is_empty())
        .unwrap_or_else(|| short_bus_name(bus_name))
}

fn short_bus_name(bus_name: &str) -> String {
    let rest = bus_name.strip_prefix(MPRIS_PREFIX).unwrap_or(bus_name);
    let base = rest.split(".instance").next().unwrap_or(rest);
    if base.is_empty() {
        "Media player".to_string()
    } else {
        base.to_string()
    }
}

fn clean_player_name(name: &str) -> String {
    let collapsed = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut result: String = collapsed.chars().take(48).collect();
    if collapsed.chars().count() > 48 {
        result.push('…');
    }
    result
}

fn mpris_target() -> Option<Target> {
    let mut paused_candidate: Option<String> = None;
    for name in mpris_bus_names() {
        let Some((status, can_control)) = mpris_player_info(&name) else {
            continue;
        };
        if !can_control {
            continue;
        }
        match status.as_str() {
            "Playing" => {
                return Some(Target::Mpris {
                    player: mpris_identity(&name),
                    bus_name: name,
                    paused: false,
                });
            }
            "Paused" if paused_candidate.is_none() => paused_candidate = Some(name),
            _ => {}
        }
    }
    paused_candidate.map(|name| Target::Mpris {
        player: mpris_identity(&name),
        bus_name: name,
        paused: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn parses_mpris_getall_and_identity_fixtures() {
        // Captured shape of `busctl --json=short call … Properties.GetAll`.
        let playing: Value = serde_json::from_str(
            r#"{"type":"a{sv}","data":[{"CanControl":{"type":"b","data":true},"CanPause":{"type":"b","data":true},"PlaybackStatus":{"type":"s","data":"Playing"}}]}"#,
        )
        .unwrap();
        assert_eq!(
            parse_player_info(&playing),
            Some(("Playing".to_string(), true))
        );

        let paused_uncontrollable: Value = serde_json::from_str(
            r#"{"type":"a{sv}","data":[{"CanControl":{"type":"b","data":false},"PlaybackStatus":{"type":"s","data":"Paused"}}]}"#,
        )
        .unwrap();
        assert_eq!(
            parse_player_info(&paused_uncontrollable),
            Some(("Paused".to_string(), false))
        );

        let identity: Value =
            serde_json::from_str(r#"{"type":"v","data":[{"type":"s","data":"VLC media player"}]}"#)
                .unwrap();
        assert_eq!(
            parse_property_string(&identity),
            Some("VLC media player".to_string())
        );
        assert_eq!(
            parse_property_string(&serde_json::json!({"type": "v"})),
            None
        );
        assert_eq!(parse_player_info(&serde_json::json!({"type": "x"})), None);
    }

    #[test]
    fn player_names_are_cleaned_and_fall_back_to_the_bus_name() {
        assert_eq!(
            short_bus_name("org.mpris.MediaPlayer2.firefox.instance42"),
            "firefox"
        );
        assert_eq!(short_bus_name("org.mpris.MediaPlayer2.vlc"), "vlc");
        assert_eq!(short_bus_name("org.mpris.MediaPlayer2."), "Media player");
        assert_eq!(
            clean_player_name("  VLC \n media\tplayer  "),
            "VLC media player"
        );
        let long = "x".repeat(80);
        let cleaned = clean_player_name(&long);
        assert_eq!(cleaned.chars().count(), 49);
        assert!(cleaned.ends_with('…'));
    }

    #[test]
    fn mpv_ipc_gets_and_sets_pause_over_a_unix_socket() {
        let dir = std::env::temp_dir().join(format!(
            "duet-media-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("mpv.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            for step in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let request: Value = serde_json::from_str(line.trim()).unwrap();
                assert_eq!(request["request_id"], 1);
                let command = request["command"].as_array().unwrap();
                let data = if step == 0 {
                    assert_eq!(command[0], "get_property");
                    assert_eq!(command[1], "pause");
                    json!(false)
                } else {
                    assert_eq!(command[0], "set_property");
                    assert_eq!(command[1], "pause");
                    assert_eq!(command[2], true);
                    Value::Null
                };
                let response = json!({
                    "data": data,
                    "error": "success",
                    "request_id": request["request_id"],
                });
                writeln!(stream, "{response}").unwrap();
                stream.flush().unwrap();
            }
        });

        assert_eq!(mpv_paused(&socket), Some(false));
        mpv_set_paused(&socket, true).unwrap();
        server.join().unwrap();

        // A missing/stale socket is simply "no mpv", never an error.
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(mpv_paused(&socket), None);
        assert!(mpv_set_paused(&socket, true).is_err());
    }
}
