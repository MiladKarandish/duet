//! Core data model shared by the engine, CLI and UI.

use serde::{Deserialize, Serialize};

/// Maximum delay we allow a listener path to add (milliseconds).
pub const MAX_DELAY_MS: u32 = 600;
/// Most listeners the app offers to add to one profile. The engine itself
/// handles any number; this is the UI/comfort limit (e.g. Bluetooth airtime).
pub const MAX_LISTENERS: usize = 4;

/// What kind of output device this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceKind {
    Bluetooth,
    Wired,
    Other,
}

/// A real output device as reported by PipeWire/PulseAudio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// PulseAudio/PipeWire sink name (`bluez_output.…`, `alsa_output.…`).
    pub sink_name: String,
    /// Human readable name shown in the UI.
    pub description: String,
    pub state: String,
    pub kind: DeviceKind,
    /// Active A2DP codec, if this is a Bluetooth sink (`ldac`, `sbc`, `aac`, …).
    pub codec: Option<String>,
    /// `api.bluez5.profile` reported on the sink (e.g. `a2dp-sink`).
    pub profile: Option<String>,
    /// Active profile of the card this sink belongs to (e.g. `a2dp-sink`,
    /// `headset-head-unit`). Filled in when card information is available.
    pub card_profile: Option<String>,
    /// Sample rate of the sink in Hz.
    pub rate_hz: u32,
    /// Bluetooth address (if Bluetooth).
    pub address: Option<String>,
    /// Card name (e.g. `bluez_card.AA_BB_CC_DD_EE_01`).
    pub card_name: Option<String>,
    /// True when this sink is the current default output.
    pub is_default: bool,
    /// Latency in milliseconds reported by the Bluetooth transport (BlueZ
    /// AVDTP `Delay`). `None` for wired outputs or when BlueZ has no value.
    pub transport_delay_ms: Option<u32>,
}

impl DeviceInfo {
    pub fn is_bluetooth(&self) -> bool {
        self.kind == DeviceKind::Bluetooth
    }

    /// True when the headset is running in HSP/HFP "phone call" mode, where
    /// playback quality collapses to narrow-band speech.
    pub fn is_headset_mode(&self) -> bool {
        let profile_hfp = self
            .profile
            .as_deref()
            .map(|p| p.starts_with("headset") || p == "hfp")
            .unwrap_or(false);
        let card_hfp = self
            .card_profile
            .as_deref()
            .map(|p| p.starts_with("headset"))
            .unwrap_or(false);
        self.is_bluetooth() && (profile_hfp || card_hfp)
    }

    /// Short uppercase codec label (`LDAC`, `SBC`, `AAC`, …).
    pub fn codec_label(&self) -> Option<String> {
        self.codec.as_deref().map(codec_label)
    }

    /// One-line description of the audio path, e.g. `Bluetooth · LDAC · 48 kHz`.
    pub fn path_summary(&self) -> String {
        let mut parts = Vec::new();
        match self.kind {
            DeviceKind::Bluetooth => parts.push("Bluetooth".to_string()),
            DeviceKind::Wired => parts.push("Wired".to_string()),
            DeviceKind::Other => {}
        }
        if let Some(codec) = self.codec_label() {
            parts.push(codec);
        }
        if let Some(rate) = rate_label(self.rate_hz) {
            parts.push(rate);
        }
        parts.join(" · ")
    }

    /// Quality problems worth surfacing for this device.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.is_headset_mode() {
            let mode = self
                .card_profile
                .as_deref()
                .or(self.profile.as_deref())
                .unwrap_or("headset mode");
            out.push(format!(
                "{} is in headset mode ({mode}) — playback sounds like a phone call. Reconnect it in A2DP / high-fidelity mode.",
                self.description
            ));
        }
        if self.rate_hz != 0 && self.rate_hz != 48_000 {
            out.push(format!(
                "{} runs at {} instead of 48 kHz; movie audio will be resampled.",
                self.description,
                rate_label(self.rate_hz).unwrap_or_else(|| format!("{} Hz", self.rate_hz))
            ));
        }
        out
    }
}

/// `48000` → `48 kHz`.
pub fn rate_label(rate_hz: u32) -> Option<String> {
    if rate_hz == 0 {
        return None;
    }
    if rate_hz % 1000 == 0 {
        Some(format!("{} kHz", rate_hz / 1000))
    } else {
        Some(format!("{:.1} kHz", rate_hz as f32 / 1000.0))
    }
}

/// Nicely capitalized codec name (`sbc_xq` → `SBC-XQ`).
pub fn codec_label(codec: &str) -> String {
    match codec.to_ascii_lowercase().as_str() {
        "ldac" => "LDAC".to_string(),
        "sbc" => "SBC".to_string(),
        "sbc_xq" | "sbc-xq" => "SBC-XQ".to_string(),
        "aac" => "AAC".to_string(),
        "aptx" => "aptX".to_string(),
        "aptx_hd" | "aptx-hd" => "aptX HD".to_string(),
        "aptx_ll" | "aptx-ll" => "aptX LL".to_string(),
        "aptx_ll_duplex" => "aptX LL Duplex".to_string(),
        "faststream" => "FastStream".to_string(),
        "opus" => "Opus".to_string(),
        "lc3" => "LC3".to_string(),
        other => other.to_ascii_uppercase(),
    }
}

/// One person listening to the movie.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listener {
    /// Stable, short identifier (used in loopback names, e.g. `duet_a`).
    pub id: String,
    pub name: String,
    /// Output sink name (PipeWire sink `node.name`), if assigned.
    #[serde(default)]
    pub device: Option<String>,
    /// Software volume applied to this listener's stream, 0–100.
    #[serde(default = "default_volume")]
    pub volume: u8,
    #[serde(default)]
    pub muted: bool,
    /// Extra delay added to this listener's path, in milliseconds.
    #[serde(default)]
    pub delay_ms: u32,
}

fn default_volume() -> u8 {
    70
}

impl Listener {
    pub fn new(id: &str, name: &str) -> Self {
        Self {
            id: id.to_string(),
            name: name.to_string(),
            device: None,
            volume: 70,
            muted: false,
            delay_ms: 0,
        }
    }

    /// Name of the loopback stream that feeds this listener.
    pub fn loopback_name(&self) -> String {
        format!("duet_{}", self.id)
    }

    pub fn clamp_values(&mut self) {
        self.volume = self.volume.min(100);
        self.delay_ms = self.delay_ms.min(MAX_DELAY_MS);
    }
}

/// A saved setup (devices, volumes, delays).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub id: String,
    pub name: String,
    #[serde(default = "default_listeners")]
    pub listeners: Vec<Listener>,
    /// Take over the system default output while the session runs.
    #[serde(default = "default_true")]
    pub use_as_default_sink: bool,
    /// Volume of the shared mix sink (the "master" volume), 0–100.
    #[serde(default = "default_master_volume")]
    pub master_volume: u8,
    /// Extra lip-sync fine tuning in milliseconds added to the recommended
    /// player advance. Positive advances audio further (earlier); negative
    /// delays it. Clamped to ±[`MAX_LIP_SYNC_TRIM_MS`].
    #[serde(default)]
    pub lip_sync_trim_ms: i32,
    /// Applications kept out of the Duet mix while a session runs (matched by
    /// PipeWire application name, case-insensitively).
    #[serde(default)]
    pub excluded_apps: Vec<String>,
}

fn default_true() -> bool {
    true
}
fn default_master_volume() -> u8 {
    100
}
fn default_listeners() -> Vec<Listener> {
    vec![
        Listener::new("a", "Listener A"),
        Listener::new("b", "Listener B"),
    ]
}

impl Profile {
    pub fn new(id: &str, name: &str) -> Self {
        Self {
            id: id.to_string(),
            name: name.to_string(),
            listeners: default_listeners(),
            use_as_default_sink: true,
            master_volume: 100,
            lip_sync_trim_ms: 0,
            excluded_apps: Vec::new(),
        }
    }

    pub fn clamp_values(&mut self) {
        self.master_volume = self.master_volume.min(100);
        self.lip_sync_trim_ms = self
            .lip_sync_trim_ms
            .clamp(-MAX_LIP_SYNC_TRIM_MS, MAX_LIP_SYNC_TRIM_MS);
        let mut excluded: Vec<String> = Vec::new();
        for app in &self.excluded_apps {
            let name = clean_name(app, "");
            if !name.is_empty() && !excluded.iter().any(|e| e.eq_ignore_ascii_case(&name)) {
                excluded.push(name);
            }
        }
        self.excluded_apps = excluded;
        for listener in &mut self.listeners {
            listener.clamp_values();
        }
    }
}

impl Default for Profile {
    fn default() -> Self {
        Self::new("movie-night", "Movie Night")
    }
}

/// App-level hands-off and optional desktop-integration preferences.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct HandsOffSettings {
    /// Launch Duet quietly at login (XDG autostart entry).
    pub start_at_login: bool,
    /// Closing the window hides Duet instead of ending the session.
    pub close_to_background: bool,
    /// Start when every assigned headphone is connected and end a few
    /// seconds after one disconnects.
    pub auto_session: bool,
    /// Best-effort StatusNotifier tray icon (when a desktop host exists).
    pub tray_icon: bool,
    /// Best-effort global shortcuts through the XDG portal.
    pub global_shortcuts: bool,
}

/// Everything persisted to `~/.config/duet/config.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppConfig {
    pub version: u32,
    pub active_profile: String,
    pub profiles: Vec<Profile>,
    /// Hands-off Movie Night and optional desktop-integration options.
    #[serde(default)]
    pub hands_off: HandsOffSettings,
}

pub const CONFIG_VERSION: u32 = 1;

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            active_profile: "movie-night".to_string(),
            profiles: vec![Profile::default()],
            hands_off: HandsOffSettings::default(),
        }
    }
}

impl AppConfig {
    pub fn active_profile(&self) -> &Profile {
        self.profiles
            .iter()
            .find(|p| p.id == self.active_profile)
            .or_else(|| self.profiles.first())
            .expect("config always has at least one profile")
    }

    pub fn active_profile_mut(&mut self) -> &mut Profile {
        let index = self
            .profiles
            .iter()
            .position(|p| p.id == self.active_profile)
            .unwrap_or(0);
        self.active_profile = self.profiles[index].id.clone();
        &mut self.profiles[index]
    }

    /// Bring a freshly loaded config into a sane state.
    pub fn normalize(&mut self) {
        if self.profiles.is_empty() {
            *self = AppConfig::default();
        }
        self.version = CONFIG_VERSION;

        // Profiles: non-empty names, unique and filename/node-safe ids.
        let mut seen_profile_ids: Vec<String> = Vec::new();
        for (index, profile) in self.profiles.iter_mut().enumerate() {
            profile.name = clean_name(&profile.name, &format!("Profile {}", index + 1));
            let valid_id = !profile.id.is_empty()
                && profile
                    .id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
            if !valid_id || seen_profile_ids.contains(&profile.id) {
                let base = if profile.id.is_empty() {
                    format!("profile-{}", index + 1)
                } else {
                    let sanitized = sanitize_id(&profile.id);
                    if sanitized.is_empty() {
                        format!("profile-{}", index + 1)
                    } else {
                        sanitized
                    }
                };
                let mut candidate = base.clone();
                let mut suffix = 2;
                while seen_profile_ids.contains(&candidate) {
                    candidate = format!("{base}-{suffix}");
                    suffix += 1;
                }
                profile.id = candidate;
            }
            seen_profile_ids.push(profile.id.clone());

            profile.clamp_values();
            if profile.listeners.is_empty() {
                profile.listeners = default_listeners();
            }

            // Listener ids must be unique and usable in a PipeWire node name.
            let mut seen_listener_ids: Vec<String> = Vec::new();
            for (i, listener) in profile.listeners.iter_mut().enumerate() {
                let valid = !listener.id.is_empty()
                    && listener
                        .id
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
                if !valid || seen_listener_ids.contains(&listener.id) {
                    let mut candidate = format!("l{}", i + 1);
                    let mut suffix = 2;
                    while seen_listener_ids.contains(&candidate) {
                        candidate = format!("l{}-{suffix}", i + 1);
                        suffix += 1;
                    }
                    listener.id = candidate;
                }
                seen_listener_ids.push(listener.id.clone());
                let fallback = format!("Listener {}", (b'A' + i as u8) as char);
                listener.name = clean_name(&listener.name, &fallback);
            }
        }

        if !self
            .profiles
            .iter()
            .any(|profile| profile.id == self.active_profile)
        {
            self.active_profile = self.profiles[0].id.clone();
        }
    }
}

/// Maximum length (in characters) kept for profile and listener names.
const MAX_NAME_CHARS: usize = 64;

/// Trim a user-provided name, fall back when it is empty, and cap its length.
pub(crate) fn clean_name(name: &str, fallback: &str) -> String {
    let trimmed = name.trim();
    let base = if trimmed.is_empty() {
        fallback
    } else {
        trimmed
    };
    if base.chars().count() > MAX_NAME_CHARS {
        base.chars()
            .take(MAX_NAME_CHARS)
            .collect::<String>()
            .trim_end()
            .to_string()
    } else {
        base.to_string()
    }
}

/// Keep only characters that are safe in ids / PipeWire node names.
fn sanitize_id(id: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in id.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !out.is_empty() && !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Typical Bluetooth headphone latency, used only when BlueZ has no reported
/// transport delay for a connected Bluetooth output.
pub const ASSUMED_BLUETOOTH_DELAY_MS: u32 = 150;

/// Largest extra lip-sync fine tuning a profile can store (milliseconds).
pub const MAX_LIP_SYNC_TRIM_MS: i32 = 1000;

/// Link latency to use for lip-sync math: reported value when known, 150 ms
/// for Bluetooth devices without a report, 0 ms for wired outputs.
pub fn listener_link_delay_ms(device: &DeviceInfo) -> u32 {
    device
        .transport_delay_ms
        .unwrap_or(if device.is_bluetooth() {
            ASSUMED_BLUETOOTH_DELAY_MS
        } else {
            0
        })
}

/// Recommended player-side audio advance in milliseconds: the slowest
/// listener path once both the per-listener Duet sync delay and the link
/// latency (reported or assumed) are included. Returns `None` when none of
/// the profile's listeners currently has a matching device in `devices`.
pub fn recommended_audio_delay_ms(profile: &Profile, devices: &[DeviceInfo]) -> Option<u32> {
    let mut slowest: Option<u32> = None;
    for listener in &profile.listeners {
        let Some(name) = listener.device.as_deref() else {
            continue;
        };
        let Some(device) = devices.iter().find(|device| device.sink_name == name) else {
            continue;
        };
        let total = listener
            .delay_ms
            .saturating_add(listener_link_delay_ms(device));
        slowest = Some(slowest.map_or(total, |current| current.max(total)));
    }
    slowest
}

/// Extra target headroom used by the flash-&-click calibration wizard so every
/// listener can align by adding delay within the 0–[`MAX_DELAY_MS`] range.
pub const CALIBRATION_HEADROOM_MS: u32 = 250;
/// Keep this much of each listener's delay range free for real-world timing
/// slack (display/scanout, audio stream startup) at the top of the range.
const CALIBRATION_DELAY_MARGIN_MS: u32 = 40;
/// Smallest workable gap above the slowest reported link latency.
const CALIBRATION_MIN_GAP_MS: u32 = 80;

/// Delay (in milliseconds) between the scheduled click and the visual flash
/// for the calibration wizard. The target is derived from reported link
/// latencies, never from current delay values, so running calibration again
/// lands on the same target instead of creeping upward.
///
/// Returns `None` when no listener has a connected headphone, or when the
/// reported link latencies cannot fit inside the per-listener 0–600 ms delay
/// range (e.g. a very slow wired path paired with a very slow Bluetooth path).
pub fn calibration_schedule_offset_ms(profile: &Profile, devices: &[DeviceInfo]) -> Option<u32> {
    let mut max_link: Option<u32> = None;
    let mut min_feasible_path: Option<u32> = None;
    for listener in &profile.listeners {
        let Some(device) = listener
            .device
            .as_deref()
            .and_then(|name| devices.iter().find(|device| device.sink_name == name))
        else {
            continue;
        };
        let link = listener_link_delay_ms(device);
        max_link = Some(max_link.map_or(link, |current| current.max(link)));
        let feasible = link.saturating_add(MAX_DELAY_MS);
        min_feasible_path =
            Some(min_feasible_path.map_or(feasible, |current| current.min(feasible)));
    }
    let max_link = max_link?;
    let min_feasible = min_feasible_path?;
    let ceiling = min_feasible.saturating_sub(CALIBRATION_DELAY_MARGIN_MS);
    if ceiling.saturating_sub(max_link) < CALIBRATION_MIN_GAP_MS {
        return None;
    }
    Some(
        max_link
            .saturating_add(CALIBRATION_HEADROOM_MS)
            .min(ceiling),
    )
}

/// Effective player-side audio advance in milliseconds: the slowest path's
/// recommended latency plus the profile's stored fine tuning. May be negative
/// when the user chose to delay audio relative to the picture.
pub fn player_advance_ms(profile: &Profile, devices: &[DeviceInfo]) -> Option<i64> {
    recommended_audio_delay_ms(profile, devices)
        .map(|recommended| recommended as i64 + profile.lip_sync_trim_ms as i64)
}

/// mpv `--audio-delay=<seconds>` argument for an audio advance in
/// milliseconds. mpv uses negative values to advance audio.
pub fn mpv_audio_delay_arg(advance_ms: i64) -> String {
    let seconds = -(advance_ms as f64) / 1000.0;
    if seconds == 0.0 {
        "--audio-delay=0.000".to_string()
    } else {
        format!("--audio-delay={seconds:.3}")
    }
}

/// JSON command for mpv's IPC socket that nudges the running player's
/// `audio-delay` by `delta_ms` of audio advance (positive = audio earlier).
pub fn mpv_ipc_add_delay(delta_ms: i32) -> String {
    let seconds = -(delta_ms as f64) / 1000.0;
    // Avoid formatting negative zero ("-0.000").
    let seconds = if seconds == 0.0 { 0.0 } else { seconds };
    format!("{{\"command\":[\"add\",\"audio-delay\",{seconds:.3}]}}\n")
}

/// JSON command for mpv's IPC socket that sets the running player's
/// `audio-delay` for `advance_ms` of audio advance (positive = audio earlier).
pub fn mpv_ipc_set_delay(advance_ms: i64) -> String {
    let seconds = -(advance_ms as f64) / 1000.0;
    let seconds = if seconds == 0.0 { 0.0 } else { seconds };
    format!("{{\"command\":[\"set_property\",\"audio-delay\",{seconds:.3}]}}\n")
}

/// JSON command for mpv's IPC socket that replaces what is playing with
/// `path` (properly JSON-escaped).
pub fn mpv_ipc_loadfile(path: &str) -> String {
    let quoted = serde_json::to_string(path).unwrap_or_else(|_| "\"\"".to_string());
    format!("{{\"command\":[\"loadfile\",{quoted},\"replace\"]}}\n")
}

/// JSON command for mpv's IPC socket that clears the pause flag so a newly
/// loaded movie and a fresh Duet-launched player behave the same way.
pub fn mpv_ipc_unpause() -> &'static str {
    "{\"command\":[\"set_property\",\"pause\",false]}\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_device(
        sink_name: &str,
        kind: DeviceKind,
        transport_delay_ms: Option<u32>,
    ) -> DeviceInfo {
        DeviceInfo {
            sink_name: sink_name.into(),
            description: sink_name.into(),
            state: "SUSPENDED".into(),
            kind,
            codec: None,
            profile: None,
            card_profile: None,
            rate_hz: 48_000,
            address: None,
            card_name: None,
            is_default: false,
            transport_delay_ms,
        }
    }

    #[test]
    fn calibration_target_is_stable_and_fits_the_delay_range() {
        let mut profile = Profile::default();
        profile.listeners[0].device = Some("bluez_output.AA.1".into());
        profile.listeners[1].device = Some("bluez_output.BB.1".into());
        profile.listeners.push(Listener::new("c", "Wired"));
        profile.listeners[2].device = Some("alsa_output.analog".into());
        let devices = vec![
            test_device("bluez_output.AA.1", DeviceKind::Bluetooth, Some(150)),
            test_device("bluez_output.BB.1", DeviceKind::Bluetooth, Some(150)),
            test_device("alsa_output.analog", DeviceKind::Wired, None),
        ];
        // max link 150 + 250 ms headroom = 400 ms, independent of current delays.
        assert_eq!(
            calibration_schedule_offset_ms(&profile, &devices),
            Some(400)
        );
        for (listener, delay) in profile.listeners.iter_mut().zip([0, 150, 600]) {
            listener.delay_ms = delay;
        }
        assert_eq!(
            calibration_schedule_offset_ms(&profile, &devices),
            Some(400)
        );

        // Wired only: no link latency, still gets a positive flash delay.
        let mut wired = Profile::default();
        wired.listeners[0].device = Some("alsa_output.analog".into());
        wired.listeners[1].device = None;
        assert_eq!(
            calibration_schedule_offset_ms(
                &wired,
                &[test_device("alsa_output.analog", DeviceKind::Wired, None)]
            ),
            Some(250)
        );

        // A very slow reported Bluetooth link beside wired (cap 600 ms) leaves
        // too little room above the slowest link.
        let mut mismatched = Profile::default();
        mismatched.listeners[0].device = Some("bluez_output.SLOW.1".into());
        mismatched.listeners[1].device = Some("alsa_output.analog".into());
        assert_eq!(
            calibration_schedule_offset_ms(
                &mismatched,
                &[
                    test_device("bluez_output.SLOW.1", DeviceKind::Bluetooth, Some(560)),
                    test_device("alsa_output.analog", DeviceKind::Wired, None),
                ]
            ),
            None
        );

        // No connected headphone at all.
        let mut empty = Profile::default();
        empty.listeners[0].device = Some("bluez_output.GONE.1".into());
        assert_eq!(calibration_schedule_offset_ms(&empty, &devices), None);
    }

    #[test]
    fn recommended_delay_uses_slowest_path() {
        let mut profile = Profile::default();
        profile.listeners[0].device = Some("bluez_output.AA.1".into());
        profile.listeners[0].delay_ms = 0;
        profile.listeners[1].device = Some("bluez_output.BB.1".into());
        profile.listeners[1].delay_ms = 40;
        let devices = vec![
            test_device("bluez_output.AA.1", DeviceKind::Bluetooth, Some(150)),
            test_device("bluez_output.BB.1", DeviceKind::Bluetooth, Some(150)),
        ];
        assert_eq!(recommended_audio_delay_ms(&profile, &devices), Some(190));

        // A slower wired path with an added Duet delay wins.
        profile.listeners[0].device = Some("alsa_output.analog".into());
        profile.listeners[0].delay_ms = 250;
        let mut devices = devices;
        devices.push(test_device("alsa_output.analog", DeviceKind::Wired, None));
        assert_eq!(recommended_audio_delay_ms(&profile, &devices), Some(250));
    }

    #[test]
    fn recommended_delay_uses_the_slowest_of_up_to_four_listeners() {
        let mut profile = Profile::default();
        profile.listeners.push(Listener::new("c", "Listener C"));
        profile.listeners.push(Listener::new("d", "Listener D"));
        let setups = [
            ("bluez_output.AA.1", DeviceKind::Bluetooth, Some(150), 0u32),
            ("bluez_output.BB.1", DeviceKind::Bluetooth, Some(150), 30),
            ("alsa_output.usb-dac", DeviceKind::Wired, None, 20),
            ("bluez_output.DD.1", DeviceKind::Bluetooth, Some(220), 45),
        ];
        let mut devices = Vec::new();
        for (index, (sink, kind, link, delay)) in setups.iter().enumerate() {
            profile.listeners[index].device = Some((*sink).to_string());
            profile.listeners[index].delay_ms = *delay;
            devices.push(test_device(sink, *kind, *link));
        }
        // Slowest path: 220 ms Bluetooth link + 45 ms Duet sync delay.
        assert_eq!(recommended_audio_delay_ms(&profile, &devices), Some(265));
    }

    #[test]
    fn recommended_delay_is_none_without_connected_devices() {
        let mut profile = Profile::default();
        profile.listeners[0].device = Some("bluez_output.GONE.1".into());
        let devices = vec![test_device(
            "bluez_output.AA.1",
            DeviceKind::Bluetooth,
            Some(150),
        )];
        assert_eq!(recommended_audio_delay_ms(&profile, &devices), None);

        let mut wired = Profile::default();
        wired.listeners[0].device = Some("alsa_output.analog".into());
        let devices = vec![test_device("alsa_output.analog", DeviceKind::Wired, None)];
        assert_eq!(recommended_audio_delay_ms(&wired, &devices), Some(0));

        // Bluetooth without a BlueZ report falls back to the typical 150 ms.
        let mut bt_unknown = Profile::default();
        bt_unknown.listeners[0].device = Some("bluez_output.AA.1".into());
        bt_unknown.listeners[1].device = None;
        let devices = vec![test_device(
            "bluez_output.AA.1",
            DeviceKind::Bluetooth,
            None,
        )];
        assert_eq!(
            recommended_audio_delay_ms(&bt_unknown, &devices),
            Some(ASSUMED_BLUETOOTH_DELAY_MS)
        );
    }

    #[test]
    fn lip_sync_trim_and_mpv_arguments() {
        let mut profile = Profile::default();
        profile.listeners[0].device = Some("bluez_output.AA.1".into());
        profile.listeners[1].device = None;
        let devices = vec![test_device(
            "bluez_output.AA.1",
            DeviceKind::Bluetooth,
            Some(150),
        )];
        assert_eq!(player_advance_ms(&profile, &devices), Some(150));
        assert_eq!(mpv_audio_delay_arg(150), "--audio-delay=-0.150");
        assert_eq!(mpv_audio_delay_arg(0), "--audio-delay=0.000");
        assert_eq!(mpv_audio_delay_arg(-40), "--audio-delay=0.040");

        profile.lip_sync_trim_ms = 40;
        assert_eq!(player_advance_ms(&profile, &devices), Some(190));
        profile.lip_sync_trim_ms = -200;
        assert_eq!(player_advance_ms(&profile, &devices), Some(-50));
        profile.lip_sync_trim_ms = 99_999;
        profile.clamp_values();
        assert_eq!(profile.lip_sync_trim_ms, MAX_LIP_SYNC_TRIM_MS);

        assert_eq!(
            mpv_ipc_add_delay(20),
            "{\"command\":[\"add\",\"audio-delay\",-0.020]}\n"
        );
        assert_eq!(
            mpv_ipc_add_delay(-20),
            "{\"command\":[\"add\",\"audio-delay\",0.020]}\n"
        );
        assert_eq!(
            mpv_ipc_add_delay(0),
            "{\"command\":[\"add\",\"audio-delay\",0.000]}\n"
        );
        assert_eq!(
            mpv_ipc_set_delay(150),
            "{\"command\":[\"set_property\",\"audio-delay\",-0.150]}\n"
        );
        assert_eq!(
            mpv_ipc_set_delay(0),
            "{\"command\":[\"set_property\",\"audio-delay\",0.000]}\n"
        );
        assert_eq!(
            mpv_ipc_loadfile("/movies/My \"Film\".mkv"),
            "{\"command\":[\"loadfile\",\"/movies/My \\\"Film\\\".mkv\",\"replace\"]}\n"
        );
        assert_eq!(
            mpv_ipc_unpause(),
            "{\"command\":[\"set_property\",\"pause\",false]}\n"
        );
    }

    #[test]
    fn excluded_apps_are_trimmed_and_deduplicated() {
        let mut profile = Profile {
            excluded_apps: vec![
                "  Spotify ".into(),
                "".into(),
                "spotify".into(),
                "Google Chrome".into(),
                "   ".into(),
            ],
            ..Profile::default()
        };
        profile.clamp_values();
        assert_eq!(profile.excluded_apps, vec!["Spotify", "Google Chrome"]);
    }

    #[test]
    fn codec_labels() {
        assert_eq!(codec_label("ldac"), "LDAC");
        assert_eq!(codec_label("sbc_xq"), "SBC-XQ");
        assert_eq!(codec_label("aptx_hd"), "aptX HD");
        assert_eq!(codec_label("aac"), "AAC");
    }

    #[test]
    fn rate_labels() {
        assert_eq!(rate_label(48_000).as_deref(), Some("48 kHz"));
        assert_eq!(rate_label(44_100).as_deref(), Some("44.1 kHz"));
        assert_eq!(rate_label(0), None);
    }

    #[test]
    fn device_quality_checks() {
        let mut dev = DeviceInfo {
            sink_name: "bluez_output.AA.1".into(),
            description: "Soundcore Space One".into(),
            state: "SUSPENDED".into(),
            kind: DeviceKind::Bluetooth,
            codec: Some("ldac".into()),
            profile: Some("a2dp-sink".into()),
            card_profile: Some("a2dp-sink".into()),
            rate_hz: 48_000,
            address: Some("AA:BB".into()),
            card_name: Some("bluez_card.AA".into()),
            is_default: false,
            transport_delay_ms: Some(150),
        };
        assert!(!dev.is_headset_mode());
        assert!(dev.warnings().is_empty());
        assert_eq!(dev.path_summary(), "Bluetooth · LDAC · 48 kHz");

        dev.card_profile = Some("headset-head-unit".into());
        assert!(dev.is_headset_mode());
        assert_eq!(dev.warnings().len(), 1);

        dev.card_profile = Some("a2dp-sink".into());
        dev.rate_hz = 44_100;
        assert_eq!(dev.warnings().len(), 1);
    }

    #[test]
    fn normalize_never_leaves_colliding_listener_ids() {
        let mut config = AppConfig::default();
        {
            let p = config.active_profile_mut();
            p.listeners[0].id = "l2".into();
            p.listeners[1].id = "bad id!".into();
            p.listeners.push(Listener::new("l2", "Third"));
        }
        config.normalize();
        let ids: Vec<&str> = config
            .active_profile()
            .listeners
            .iter()
            .map(|l| l.id.as_str())
            .collect();
        assert_eq!(ids.len(), 3);
        let unique: std::collections::HashSet<&&str> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len(), "ids must be unique: {ids:?}");
        for id in &ids {
            assert!(!id.is_empty());
            assert!(id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
        }
    }

    #[test]
    fn normalize_repairs_profile_ids_names_and_lengths() {
        let mut config = AppConfig::default();
        let mut first = Profile::new("my profile!", "  ");
        first.listeners[0].name = "   ".into();
        first.listeners[1].name = "x".repeat(200);
        let second = Profile::new("my profile!", "Second");
        config.profiles = vec![first, second];
        config.active_profile = "my profile!".into();
        config.normalize();

        assert_eq!(config.profiles[0].name, "Profile 1");
        assert_eq!(config.profiles[1].id, "my-profile-2");
        assert_eq!(config.profiles[0].listeners[0].name, "Listener A");
        assert_eq!(
            config.profiles[0].listeners[1].name.chars().count(),
            MAX_NAME_CHARS
        );
        assert_ne!(config.profiles[0].id, config.profiles[1].id);
        assert_eq!(config.active_profile, config.profiles[0].id);
        for profile in &config.profiles {
            assert!(!profile.id.is_empty());
            assert!(profile
                .id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        }
    }

    #[test]
    fn normalize_repairs_config() {
        let mut config = AppConfig {
            active_profile: "missing".into(),
            ..AppConfig::default()
        };
        config.profiles[0].listeners[0].id = "bad id!".into();
        config.profiles[0].listeners[1].id = "bad id!".into();
        config.profiles[0].listeners[0].volume = 250;
        config.profiles[0].listeners[0].delay_ms = 99_999;
        config.normalize();
        assert_eq!(config.active_profile, "movie-night");
        let p = config.active_profile();
        assert_eq!(p.listeners[0].volume, 100);
        assert_eq!(p.listeners[0].delay_ms, MAX_DELAY_MS);
        assert_ne!(p.listeners[0].id, p.listeners[1].id);
        assert!(p.listeners.iter().all(|l| l
            .id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')));
    }
}
