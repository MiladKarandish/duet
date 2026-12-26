//! Small runtime record describing the active session.
//!
//! It lets a fresh process (`duet stop`, `duet status`, or the next launch
//! after a crash) know which default sink to restore and which loopbacks
//! belonged to Duet.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config;
use crate::model::Listener;

pub const RECORD_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionListenerRecord {
    pub id: String,
    pub name: String,
    pub loopback_name: String,
    #[serde(default)]
    pub device: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub version: u32,
    pub mix_sink: String,
    #[serde(default)]
    pub previous_default: Option<String>,
    #[serde(default)]
    pub use_as_default_sink: bool,
    #[serde(default)]
    pub master_volume: u8,
    /// Process id of the engine that owns this session; used to tell a live
    /// session from the leftovers of a crashed one.
    #[serde(default)]
    pub owner_pid: u32,
    #[serde(default)]
    pub listeners: Vec<SessionListenerRecord>,
}

impl SessionRecord {
    pub fn build(
        mix_sink: &str,
        previous_default: Option<String>,
        use_as_default_sink: bool,
        master_volume: u8,
        listeners: &[Listener],
    ) -> Self {
        Self {
            version: RECORD_VERSION,
            mix_sink: mix_sink.to_string(),
            previous_default,
            use_as_default_sink,
            master_volume,
            owner_pid: std::process::id(),
            listeners: listeners
                .iter()
                .map(|l| SessionListenerRecord {
                    id: l.id.clone(),
                    name: l.name.clone(),
                    loopback_name: l.loopback_name(),
                    device: l.device.clone(),
                })
                .collect(),
        }
    }
}

pub fn record_path() -> PathBuf {
    config::runtime_dir().join("session.json")
}

pub fn save_record_to(path: &Path, record: &SessionRecord) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(record).context("cannot serialize session record")?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, format!("{json}\n"))
        .with_context(|| format!("cannot write {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("cannot replace {}", path.display()))?;
    Ok(())
}

/// Load the runtime record, returning `None` when it is missing or unreadable.
pub fn load_record_from(path: &Path) -> Option<SessionRecord> {
    let text = fs::read_to_string(path).ok()?;
    let record: SessionRecord = serde_json::from_str(&text).ok()?;
    if record.version > RECORD_VERSION {
        return None;
    }
    Some(record)
}

pub fn clear_record_at(path: &Path) {
    let _ = fs::remove_file(path);
}

/// True when `pid` belongs to a running `duet` binary (guards against pid
/// reuse when checking a session record's owner).
pub fn pid_is_duet(pid: u32) -> bool {
    let Ok(bytes) = fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let Some(first) = bytes.split(|byte| *byte == 0).next() else {
        return false;
    };
    let first = String::from_utf8_lossy(first);
    std::path::Path::new(first.as_ref())
        .file_name()
        .map(|name| name == std::ffi::OsStr::new("duet"))
        .unwrap_or(false)
}

/// True when `pid` refers to a live (non-zombie) process.
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => {
            let state = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next());
            state.is_some() && state != Some("Z")
        }
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Listener;

    fn temp_path(tag: &str) -> PathBuf {
        let mut dir = std::env::temp_dir();
        dir.push(format!(
            "duet-runtime-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        dir.join("session.json")
    }

    #[test]
    fn round_trip_and_clear() {
        let path = temp_path("roundtrip");
        let mut a = Listener::new("a", "Milad");
        a.device = Some("bluez_output.AA.1".into());
        a.delay_ms = 140;
        let record = SessionRecord::build(
            "duet_mix",
            Some("bluez_output.AA.1".into()),
            true,
            90,
            &[a, Listener::new("b", "Guest")],
        );
        save_record_to(&path, &record).unwrap();
        let loaded = load_record_from(&path).unwrap();
        assert_eq!(loaded, record);
        assert_eq!(loaded.listeners[0].loopback_name, "duet_a");
        clear_record_at(&path);
        assert!(load_record_from(&path).is_none());
        fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn recognises_duet_processes_by_cmdline() {
        assert!(!pid_is_duet(0));
        assert!(!pid_is_duet(u32::MAX));
        // A live process whose argv[0] basename is `duet`.
        let mut child = std::process::Command::new("bash")
            .args(["-c", "exec -a duet sleep 5"])
            .spawn()
            .unwrap();
        // Wait for bash to exec into the renamed process.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !pid_is_duet(child.id()) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(pid_is_duet(child.id()));
        let _ = child.kill();
        let _ = child.wait();
        // The test binary itself is named `duet-<hash>`, which must not match.
        assert!(!pid_is_duet(std::process::id()));
    }

    #[test]
    fn garbage_record_is_ignored() {
        let path = temp_path("garbage");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "not json").unwrap();
        assert!(load_record_from(&path).is_none());
        fs::remove_dir_all(path.parent().unwrap()).ok();
    }
}
