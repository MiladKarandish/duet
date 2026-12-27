//! Hands-off Movie Night helpers: login autostart management and the
//! automatic session lifecycle driven by headphone readiness.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};

use crate::config;
use crate::engine::Engine;
use crate::model::{DeviceInfo, Profile};

/// Name of the XDG autostart entry for Duet.
pub const AUTOSTART_FILE: &str = "io.github.miladkarandish.Duet.desktop";
/// How long a headphone may stay disconnected before an auto-managed session
/// is ended.
pub const AUTO_STOP_GRACE: Duration = Duration::from_secs(5);
/// How long to wait before retrying an automatic start that failed (for
/// example while PipeWire is still coming up right after login).
pub const AUTO_START_RETRY: Duration = Duration::from_secs(10);

/// True when every listener in the profile has an assigned headphone and every
/// one of those headphones is currently present in `devices`.
pub fn headphones_ready(profile: &Profile, devices: &[DeviceInfo]) -> bool {
    !profile.listeners.is_empty()
        && profile.listeners.iter().all(|listener| {
            listener
                .device
                .as_deref()
                .map(|device| {
                    devices
                        .iter()
                        .any(|candidate| candidate.sink_name == device)
                })
                .unwrap_or(false)
        })
}

/// Human-readable names/reasons for listeners blocking auto-start.
pub fn unready_reasons(profile: &Profile, devices: &[DeviceInfo]) -> Vec<String> {
    profile
        .listeners
        .iter()
        .filter_map(|listener| match listener.device.as_deref() {
            None => Some(format!("{} (no headphone assigned)", listener.name)),
            Some(device)
                if !devices
                    .iter()
                    .any(|candidate| candidate.sink_name == device) =>
            {
                Some(format!("{}'s headphone", listener.name))
            }
            Some(_) => None,
        })
        .collect()
}

/// Automatic session state machine run by the worker loop.
///
/// Rules:
/// - when `auto_session` is enabled and every assigned headphone is connected,
///   start a session (unless the user just ended one manually);
/// - a session that was started (or observed running) while all headphones
///   were ready is ended after a disconnect has lasted `grace`;
/// - a manually started session made while some headphones are missing is not
///   auto-ended; once all headphones become ready it becomes managed;
/// - a manual **End Movie Night** while ready suppresses auto-start until the
///   headphones disconnect and reconnect (or the user presses Start again);
/// - switching `auto_session` off only stops managing; it leaves any running
///   session alone;
/// - if an automatic start fails, it is retried after a quiet delay instead
///   of staying idle until the headphones reconnect.
pub struct AutoSession {
    grace: Duration,
    retry_delay: Duration,
    profile_id: Option<String>,
    suppressed: bool,
    tracked: bool,
    unready_since: Option<Instant>,
    retry_at: Option<Instant>,
}

impl Default for AutoSession {
    fn default() -> Self {
        Self::new()
    }
}

impl AutoSession {
    pub fn new() -> Self {
        Self::with_timings(AUTO_STOP_GRACE, AUTO_START_RETRY)
    }

    pub fn with_grace(grace: Duration) -> Self {
        Self::with_timings(grace, AUTO_START_RETRY)
    }

    fn with_timings(grace: Duration, retry_delay: Duration) -> Self {
        Self {
            grace,
            retry_delay,
            profile_id: None,
            suppressed: false,
            tracked: false,
            unready_since: None,
            retry_at: None,
        }
    }

    /// Record an explicit user "End Movie Night" so it is not immediately
    /// restarted while the same headphones stay connected.
    pub fn note_manual_stop(&mut self) {
        self.suppressed = true;
        self.unready_since = None;
        self.retry_at = None;
    }

    /// Record an explicit user "Start Movie Night" (re-arms auto management).
    pub fn note_manual_start(&mut self) {
        self.suppressed = false;
        self.unready_since = None;
        self.retry_at = None;
    }

    /// One decision step; call after engine ticks and after each command.
    pub fn step(&mut self, engine: &mut Engine) {
        let snapshot = engine.snapshot();

        if self.profile_id.as_deref() != Some(snapshot.config.active_profile.as_str()) {
            self.profile_id = Some(snapshot.config.active_profile.clone());
            self.suppressed = false;
            self.tracked = false;
            self.unready_since = None;
            self.retry_at = None;
        }

        if !snapshot.config.hands_off.auto_session {
            self.suppressed = false;
            self.tracked = false;
            self.unready_since = None;
            self.retry_at = None;
            return;
        }

        let ready = headphones_ready(&snapshot.profile, &snapshot.devices);
        if !ready {
            self.suppressed = false;
            self.retry_at = None;
            if !snapshot.session.running {
                self.tracked = false;
                self.unready_since = None;
                return;
            }
            if !self.tracked {
                self.unready_since = None;
                return;
            }
            let since = *self.unready_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= self.grace {
                if engine.stop().is_ok() {
                    self.tracked = false;
                    self.unready_since = None;
                } else {
                    // Retry after another grace period instead of spinning.
                    self.unready_since = Some(Instant::now());
                }
            }
            return;
        }

        self.unready_since = None;
        if snapshot.session.running {
            // A running session while every headphone is connected is under
            // auto management from now on (even if started manually).
            self.tracked = true;
            self.retry_at = None;
            return;
        }
        self.tracked = false;
        if self.suppressed {
            return;
        }
        if let Some(retry_at) = self.retry_at {
            if Instant::now() < retry_at {
                return;
            }
        }
        match engine.start() {
            Ok(()) => {
                self.tracked = true;
                self.retry_at = None;
            }
            Err(err) => {
                // Surface why hands-off auto-start did not happen, then retry
                // after a quiet delay instead of spamming every worker tick.
                // Readiness changes, manual Start and profile switches also
                // retry immediately.
                engine.report(format!(
                    "Could not start Movie Night automatically: {err:#}"
                ));
                self.retry_at = Some(Instant::now() + self.retry_delay);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// XDG autostart
// ---------------------------------------------------------------------------

/// `$XDG_CONFIG_HOME/autostart` (or `~/.config/autostart`).
pub fn autostart_dir() -> Option<PathBuf> {
    if let Some(dir) = config::xdg_dir("XDG_CONFIG_HOME") {
        return Some(dir.join("autostart"));
    }
    let home = std::env::var_os("HOME").filter(|value| !value.is_empty())?;
    Some(PathBuf::from(home).join(".config").join("autostart"))
}

/// Full path of Duet's XDG autostart desktop entry.
pub fn autostart_path() -> Option<PathBuf> {
    Some(autostart_dir()?.join(AUTOSTART_FILE))
}

/// Quote one argument for a Desktop Entry `Exec=` line.
fn quote_exec_arg(arg: &str) -> String {
    let needs_quotes = arg.is_empty()
        || arg.chars().any(|ch| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    '"' | '\''
                        | '\\'
                        | '>'
                        | '<'
                        | '~'
                        | '|'
                        | '&'
                        | ';'
                        | '$'
                        | '*'
                        | '?'
                        | '#'
                        | '('
                        | ')'
                        | '`'
                )
        });
    // A literal percent sign starts a field code in Exec= lines; `%%` is the
    // Desktop Entry escape for it (it applies outside quotes too).
    let escaped = arg.replace('%', "%%");
    if !needs_quotes {
        return escaped;
    }
    let mut quoted = String::from("\"");
    for ch in escaped.chars() {
        if matches!(ch, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        quoted.push(ch);
    }
    quoted.push('"');
    quoted
}

/// Contents of the autostart entry, launching Duet hidden in the background.
pub fn autostart_entry(executable: &Path) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=Duet\n\
         Comment=Movie nights for two or up to four — shared headphones\n\
         Exec={} --background\n\
         Icon=io.github.miladkarandish.Duet\n\
         Terminal=false\n\
         StartupNotify=false\n\
         X-GNOME-Autostart-enabled=true\n",
        quote_exec_arg(&executable.to_string_lossy())
    )
}

/// Write the autostart entry for `executable` to `path` (atomic replace).
pub fn write_autostart_file(path: &Path, executable: &Path) -> Result<()> {
    let executable_text = executable.to_str().ok_or_else(|| {
        anyhow!(
            "the Duet executable path is not valid UTF-8 and cannot be used in an autostart entry"
        )
    })?;
    if executable_text.chars().any(char::is_control) {
        anyhow::bail!(
            "the Duet executable path contains control characters and cannot be used in an autostart entry"
        );
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let tmp = path.with_extension("desktop.tmp");
    fs::write(&tmp, autostart_entry(executable))
        .with_context(|| format!("cannot write {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("cannot replace {}", path.display()))?;
    Ok(())
}

/// Remove the autostart entry if it exists.
pub fn remove_autostart_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("cannot remove {}", path.display())),
    }
}

/// Enable or disable Duet's login autostart entry for the running executable.
pub fn set_autostart(enabled: bool) -> Result<()> {
    let path = autostart_path()
        .ok_or_else(|| anyhow!("cannot determine the autostart folder (HOME is not set)"))?;
    if enabled {
        let executable =
            std::env::current_exe().context("cannot determine the Duet executable path")?;
        write_autostart_file(&path, &executable)
    } else {
        remove_autostart_file(&path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::mock::MockBackend;
    use crate::model::{AppConfig, DeviceKind, Listener};

    fn bt(sink: &str, description: &str) -> DeviceInfo {
        DeviceInfo {
            sink_name: sink.into(),
            description: description.into(),
            state: "SUSPENDED".into(),
            kind: DeviceKind::Bluetooth,
            codec: Some("sbc".into()),
            profile: Some("a2dp-sink".into()),
            card_profile: Some("a2dp-sink".into()),
            rate_hz: 48_000,
            address: None,
            card_name: None,
            is_default: false,
            transport_delay_ms: Some(150),
        }
    }

    fn device_pair() -> (DeviceInfo, DeviceInfo) {
        (
            bt("bluez_output.AA.1", "Headphone A"),
            bt("bluez_output.BB.1", "Headphone B"),
        )
    }

    fn config(auto_session: bool) -> AppConfig {
        let mut config = AppConfig::default();
        config.hands_off.auto_session = auto_session;
        let profile = config.active_profile_mut();
        profile.listeners[0].device = Some("bluez_output.AA.1".into());
        profile.listeners[1].device = Some("bluez_output.BB.1".into());
        config
    }

    fn engine_with(devices: Vec<DeviceInfo>, auto_session: bool) -> Engine {
        let backend = MockBackend::new(devices);
        let mut engine = Engine::new(Box::new(backend), config(auto_session), None, None);
        engine.tick();
        engine
    }

    #[test]
    fn readiness_requires_every_listener_to_have_a_connected_headphone() {
        let (a, b) = device_pair();
        let mut cfg = config(true);
        let profile = cfg.active_profile_mut();
        let only_a = vec![a.clone()];
        assert!(!headphones_ready(profile, &only_a));
        assert_eq!(
            unready_reasons(profile, &only_a),
            vec!["Listener B's headphone"]
        );
        assert_eq!(
            unready_reasons(profile, &[a.clone(), b.clone()]),
            Vec::<String>::new()
        );
        assert!(headphones_ready(profile, &[a, b]));

        profile.listeners[1].device = None;
        assert!(!headphones_ready(
            profile,
            &[bt("bluez_output.AA.1", "Headphone A")]
        ));
        assert_eq!(
            unready_reasons(profile, &[]),
            vec![
                "Listener A's headphone".to_string(),
                "Listener B (no headphone assigned)".to_string()
            ]
        );
    }

    #[test]
    fn auto_starts_when_all_headphones_are_ready() {
        let (a, b) = device_pair();
        let mut engine = engine_with(vec![a, b], true);
        let mut auto = AutoSession::new();
        assert!(!engine.snapshot().session.running);
        auto.step(&mut engine);
        assert!(engine.snapshot().session.running);
        assert!(engine.snapshot().all_listeners_active());
        engine.stop().unwrap();
    }

    #[test]
    fn auto_start_retries_after_a_transient_failure() {
        let (a, b) = device_pair();
        let backend = MockBackend::new(vec![a, b]);
        let mock = backend.handle();
        mock.fail_next_mix_sink();
        let mut engine = Engine::new(Box::new(backend), config(true), None, None);
        engine.tick();
        let mut auto = AutoSession::with_timings(Duration::ZERO, Duration::from_millis(100));

        auto.step(&mut engine);
        assert!(!engine.snapshot().session.running);
        assert!(engine
            .snapshot()
            .notice
            .as_deref()
            .is_some_and(|notice| notice.starts_with("Could not start Movie Night automatically")));

        // Still inside the retry delay: no repeated start attempt yet.
        auto.step(&mut engine);
        assert!(!engine.snapshot().session.running);

        std::thread::sleep(Duration::from_millis(130));
        auto.step(&mut engine);
        assert!(engine.snapshot().session.running);
        assert!(engine.snapshot().notice.is_none());
        engine.stop().unwrap();
    }

    #[test]
    fn disabled_auto_session_never_starts_or_stops() {
        let (a, b) = device_pair();
        let mut engine = engine_with(vec![a, b], false);
        let mut auto = AutoSession::new();
        auto.step(&mut engine);
        assert!(!engine.snapshot().session.running);

        engine.start().unwrap();
        engine.tick();
        auto.step(&mut engine);
        assert!(engine.snapshot().session.running);
        engine.stop().unwrap();
    }

    #[test]
    fn manual_partial_session_is_left_alone_until_all_headphones_are_ready() {
        let (a, b) = device_pair();
        let backend = MockBackend::new(vec![a]);
        let mock = backend.handle();
        let mut engine = Engine::new(Box::new(backend), config(true), None, None);
        engine.tick();
        let mut auto = AutoSession::with_grace(Duration::ZERO);
        auto.step(&mut engine);
        assert!(
            !engine.snapshot().session.running,
            "not all headphones ready"
        );

        // User starts manually with only A connected; engine allows it.
        engine.start().unwrap();
        engine.tick();
        auto.step(&mut engine);
        assert!(
            engine.snapshot().session.running,
            "manual partial start stays"
        );

        // B appears while the session runs -> it becomes auto-managed.
        mock.add_device(b.clone());
        engine.tick();
        auto.step(&mut engine);
        assert!(engine.snapshot().session.running);

        // Losing B now ends the managed session after the grace period.
        mock.remove_device("bluez_output.BB.1");
        engine.tick();
        auto.step(&mut engine);
        assert!(!engine.snapshot().session.running);
        engine.stop().unwrap();
    }

    #[test]
    fn auto_ends_after_grace_and_restarts_on_reconnect() {
        let (a, b) = device_pair();
        let backend = MockBackend::new(vec![a.clone(), b.clone()]);
        let mock = backend.handle();
        let mut engine = Engine::new(Box::new(backend), config(true), None, None);
        engine.tick();
        let mut auto = AutoSession::with_grace(Duration::from_millis(25));
        auto.step(&mut engine);
        assert!(engine.snapshot().session.running);

        // B disappears: short blip is tolerated, a lasting disconnect ends the session.
        mock.remove_device("bluez_output.BB.1");
        engine.tick();
        auto.step(&mut engine);
        assert!(engine.snapshot().session.running, "still inside grace");
        mock.add_device(b.clone());
        engine.tick();
        auto.step(&mut engine);
        assert!(
            engine.snapshot().session.running,
            "reconnected during grace"
        );

        mock.remove_device("bluez_output.BB.1");
        engine.tick();
        auto.step(&mut engine);
        assert!(engine.snapshot().session.running);
        std::thread::sleep(Duration::from_millis(40));
        auto.step(&mut engine);
        assert!(!engine.snapshot().session.running, "ended after grace");
        assert!(mock.loopbacks().is_empty());

        // Reconnect -> auto-start again (an auto-stop is not a manual stop).
        mock.add_device(b);
        engine.tick();
        auto.step(&mut engine);
        assert!(engine.snapshot().session.running);
        engine.stop().unwrap();
    }

    #[test]
    fn manual_stop_suppresses_restart_until_headphones_reconnect() {
        let (a, b) = device_pair();
        let backend = MockBackend::new(vec![a, b.clone()]);
        let mock = backend.handle();
        let mut engine = Engine::new(Box::new(backend), config(true), None, None);
        engine.tick();
        let mut auto = AutoSession::with_grace(Duration::ZERO);
        auto.step(&mut engine);
        assert!(engine.snapshot().session.running);

        // User presses End Movie Night while both headphones stay connected.
        auto.note_manual_stop();
        engine.stop().unwrap();
        engine.tick();
        auto.step(&mut engine);
        assert!(
            !engine.snapshot().session.running,
            "manual stop is respected"
        );

        // Unplug B, then plug it back in: auto-start is armed again.
        mock.remove_device("bluez_output.BB.1");
        engine.tick();
        auto.step(&mut engine);
        mock.add_device(b);
        engine.tick();
        auto.step(&mut engine);
        assert!(engine.snapshot().session.running);

        // Auto-started; now a manual Start re-arms after a later manual stop.
        auto.note_manual_stop();
        engine.stop().unwrap();
        engine.tick();
        auto.note_manual_start();
        engine.start().unwrap();
        engine.tick();
        auto.step(&mut engine);
        assert!(engine.snapshot().session.running);
        engine.stop().unwrap();
    }

    #[test]
    fn disabling_auto_session_while_running_leaves_the_session_alone() {
        let (a, b) = device_pair();
        let mut engine = engine_with(vec![a, b], true);
        let mut auto = AutoSession::new();
        auto.step(&mut engine);
        assert!(engine.snapshot().session.running);
        engine.set_hands_off(|settings| settings.auto_session = false);
        engine.tick();
        auto.step(&mut engine);
        assert!(engine.snapshot().session.running);
        engine.stop().unwrap();
    }

    #[test]
    fn autostart_entry_is_valid_and_quotes_paths() {
        let entry = autostart_entry(Path::new("/home/dude/.local/bin/duet"));
        assert!(entry.starts_with("[Desktop Entry]\n"));
        assert!(entry.contains("Type=Application\n"));
        assert!(entry.contains("Exec=/home/dude/.local/bin/duet --background\n"));
        assert!(entry.contains("X-GNOME-Autostart-enabled=true\n"));
        assert!(!entry.contains("Hidden=true"));

        let quoted = autostart_entry(Path::new("/home/a b/duet \"x\""));
        assert!(quoted.contains("Exec=\"/home/a b/duet \\\"x\\\"\" --background\n"));

        let percent = autostart_entry(Path::new("/opt/100%/duet"));
        assert!(percent.contains("Exec=/opt/100%%/duet --background\n"));

        let tricky = autostart_entry(Path::new("/opt/a b/duet$`\\"));
        assert!(tricky.contains("Exec=\"/opt/a b/duet\\$\\`\\\\\" --background\n"));

        let dir = std::env::temp_dir().join(format!(
            "duet-autostart-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("autostart").join(AUTOSTART_FILE);
        write_autostart_file(&path, Path::new("/opt/duet/duet")).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("Exec=/opt/duet/duet --background"));
        remove_autostart_file(&path).unwrap();
        assert!(!path.exists());
        // Removing a missing entry is fine (idempotent).
        remove_autostart_file(&path).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn autostart_write_rejects_unsafe_executable_paths() {
        let dir = std::env::temp_dir().join(format!(
            "duet-autostart-bad-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("autostart").join(AUTOSTART_FILE);
        // A newline would break the desktop file syntax.
        assert!(write_autostart_file(&path, Path::new("/opt/bad\nexec")).is_err());
        assert!(!path.exists());
        // Non-UTF-8 paths cannot be represented in a UTF-8 desktop file.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let non_utf8 = Path::new(std::ffi::OsStr::from_bytes(b"/opt/bad\xff"));
            assert!(write_autostart_file(&path, non_utf8).is_err());
            assert!(!path.exists());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_start_falls_back_safely_for_unassigned_profiles() {
        let mut cfg = config(true);
        cfg.active_profile_mut().listeners = vec![Listener::new("a", "A")];
        let backend = MockBackend::new(vec![bt("bluez_output.AA.1", "Headphone A")]);
        let mut engine = Engine::new(Box::new(backend), cfg, None, None);
        engine.tick();
        let mut auto = AutoSession::new();
        auto.step(&mut engine);
        assert!(!engine.snapshot().session.running);
    }
}
