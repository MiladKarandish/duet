//! Headless commands: `devices`, `status`, `start --headless`, `stop`,
//! `doctor`, `tone`.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use crate::audio::pipewire::{self, PipeWireBackend};
use crate::audio::{AudioBackend, MIX_SINK_NAME};
use crate::config;
use crate::engine::{stop_external, Engine, Snapshot};
use crate::model::{DeviceInfo, DeviceKind};
use crate::runtime;
use crate::tone;

// ---------------------------------------------------------------------------
// duet devices
// ---------------------------------------------------------------------------

pub fn cmd_devices() -> Result<()> {
    let mut backend = PipeWireBackend::new();
    let devices = backend.list_devices()?;
    if devices.is_empty() {
        println!("No output devices found. Is PipeWire running?");
        return Ok(());
    }
    println!("Output devices");
    let width = devices
        .iter()
        .map(|d| d.description.chars().count())
        .max()
        .unwrap_or(16)
        .max(16)
        + 2;
    for device in &devices {
        let mark = if device.is_default { "●" } else { "○" };
        let profile = device
            .card_profile
            .as_deref()
            .or(device.profile.as_deref())
            .map(|p| format!(" · {p}"))
            .unwrap_or_default();
        let latency = device
            .transport_delay_ms
            .filter(|ms| *ms > 0)
            .map(|ms| format!(" · {ms} ms link"))
            .unwrap_or_default();
        println!(
            "  {mark} {:<width$} {}{}{}{}",
            device.description,
            device.path_summary(),
            profile,
            latency,
            if device.is_default { "  [default]" } else { "" },
            width = width
        );
        for warning in device.warnings() {
            println!("      ! {warning}");
        }
    }
    println!();
    println!("Choose headphones for each listener in `duet` (or edit the config).");
    Ok(())
}

// ---------------------------------------------------------------------------
// duet status
// ---------------------------------------------------------------------------

fn device_label<'a>(devices: &'a [DeviceInfo], sink_name: &'a str) -> &'a str {
    devices
        .iter()
        .find(|d| d.sink_name == sink_name)
        .map(|d| d.description.as_str())
        .unwrap_or(sink_name)
}

pub fn cmd_status() -> Result<()> {
    let config = config::load()?;
    let profile = config.active_profile().clone();
    let mut backend = PipeWireBackend::new();
    let devices = backend.list_devices()?;
    let default_sink = backend.default_sink().ok().flatten();
    let mix_present = backend.mix_sink_present(MIX_SINK_NAME)?;
    let streams = backend.list_streams().unwrap_or_default();
    let record = runtime::load_record_from(&runtime::record_path());
    let running = mix_present || streams.iter().any(|s| s.is_duet);

    println!("Duet status");
    println!("  Profile       {}", profile.name);
    println!(
        "  Session       {}",
        if running { "running" } else { "stopped" }
    );
    if running {
        println!(
            "  Mix sink      {} ({})",
            MIX_SINK_NAME,
            if mix_present { "present" } else { "missing!" }
        );
    }
    if let Some(default) = &default_sink {
        let label = if default == MIX_SINK_NAME {
            "Duet Movie Night".to_string()
        } else {
            device_label(&devices, default).to_string()
        };
        println!("  Default out   {label}");
    }
    if let Some(record) = &record {
        if running {
            if let Some(prev) = &record.previous_default {
                println!(
                    "  Restore to    {} (when the session ends)",
                    device_label(&devices, prev)
                );
            }
        } else {
            println!("  Stale state   run `duet stop` to clean it up");
        }
    }

    println!();
    println!("  Listeners");
    let mut warnings: Vec<String> = Vec::new();
    for listener in &profile.listeners {
        let loopback = listener.loopback_name();
        let node = format!("output.{loopback}");
        let stream = streams
            .iter()
            .find(|s| s.node_name.as_deref() == Some(node.as_str()));
        let status = if !running {
            "stopped".to_string()
        } else if listener.device.is_none() {
            "no headphone assigned".to_string()
        } else {
            let device = listener.device.as_deref().unwrap();
            let connected = devices.iter().any(|d| d.sink_name == device);
            if !connected {
                "waiting for headphones".to_string()
            } else {
                match stream {
                    Some(s) if s.sink_name.as_deref() == Some(device) => {
                        format!("active (stream #{})", s.index)
                    }
                    Some(_) => "connecting (not linked yet)".to_string(),
                    None => "connecting (no stream yet)".to_string(),
                }
            }
        };
        let label = match listener.device.as_deref() {
            Some(device) => device_label(&devices, device),
            None => "—",
        };
        let volume = if listener.muted {
            format!("{}% (muted)", listener.volume)
        } else {
            format!("{}%", listener.volume)
        };
        println!(
            "    {}  {:<18} {:<32}  vol {:<10} delay {:>3} ms  {}",
            listener.id.to_uppercase(),
            listener.name,
            label,
            volume,
            listener.delay_ms,
            status
        );

        if running {
            match listener.device.as_deref() {
                None => warnings.push(format!("{} has no headphone assigned.", listener.name)),
                Some(device) => match devices.iter().find(|d| d.sink_name == device) {
                    Some(dev) => warnings.extend(dev.warnings()),
                    None => warnings.push(format!(
                        "Waiting for {}'s headphones to connect.",
                        listener.name
                    )),
                },
            }
        }
    }
    if running {
        let mut seen: HashMap<&str, &str> = HashMap::new();
        for l in &profile.listeners {
            if let Some(dev) = l.device.as_deref() {
                if let Some(prev) = seen.get(dev) {
                    warnings.push(format!(
                        "{prev} and {} are both using {}.",
                        l.name,
                        device_label(&devices, dev)
                    ));
                } else {
                    seen.insert(dev, &l.name);
                }
            }
        }
    }

    let duet_streams: Vec<_> = streams.iter().filter(|s| s.is_duet).collect();
    if !duet_streams.is_empty() {
        println!();
        println!("  Duet streams");
        for stream in duet_streams {
            println!(
                "    #{:<4} {:<22} → {}",
                stream.index,
                stream.node_name.as_deref().unwrap_or("?"),
                stream
                    .sink_name
                    .as_deref()
                    .map(|s| device_label(&devices, s))
                    .unwrap_or("unlinked")
            );
        }
    }

    if let Some(advance) = crate::model::player_advance_ms(&profile, &devices) {
        let slowest = crate::model::recommended_audio_delay_ms(&profile, &devices).unwrap_or(0);
        if slowest > 0 || profile.lip_sync_trim_ms != 0 {
            println!();
            println!(
                "  Lip sync      mpv {}  ({} ms path, trim {:+} ms)",
                crate::model::mpv_audio_delay_arg(advance),
                slowest,
                profile.lip_sync_trim_ms
            );
        }
    }

    if !warnings.is_empty() {
        println!();
        println!("  Warnings");
        for warning in warnings {
            println!("    ! {warning}");
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// duet lip-sync
// ---------------------------------------------------------------------------

pub fn cmd_lip_sync() -> Result<()> {
    let config = config::load()?;
    let profile = config.active_profile().clone();
    let mut backend = PipeWireBackend::new();
    let devices = backend.list_devices()?;

    println!("Lip sync");
    println!();
    let name_width = profile
        .listeners
        .iter()
        .map(|listener| listener.name.chars().count())
        .max()
        .unwrap_or(10)
        .max(10)
        + 2;
    for listener in &profile.listeners {
        let Some(device_name) = listener.device.as_deref() else {
            println!("  {:<name_width$} no headphone assigned", listener.name);
            continue;
        };
        let Some(device) = devices.iter().find(|d| d.sink_name == device_name) else {
            println!(
                "  {:<name_width$} {} (not connected)",
                listener.name, device_name
            );
            continue;
        };
        let link_ms = crate::model::listener_link_delay_ms(device);
        let link_text = match device.transport_delay_ms {
            Some(ms) => format!("{ms} ms link"),
            None if device.is_bluetooth() => format!(
                "{} ms link (assumed)",
                crate::model::ASSUMED_BLUETOOTH_DELAY_MS
            ),
            None => "wired (0 ms)".to_string(),
        };
        println!(
            "  {:<name_width$} {:<26} {link_text} + {} ms sync = {} ms",
            listener.name,
            device.description,
            listener.delay_ms,
            link_ms.saturating_add(listener.delay_ms)
        );
    }

    println!();
    let slowest = crate::model::recommended_audio_delay_ms(&profile, &devices);
    if profile.lip_sync_trim_ms != 0 {
        println!(
            "  Extra lip-sync trim: {:+} ms (saved in this profile)",
            profile.lip_sync_trim_ms
        );
    }
    match crate::model::player_advance_ms(&profile, &devices) {
        Some(advance) if advance != 0 => {
            let seconds = advance.unsigned_abs() as f64 / 1000.0;
            let verb = if advance > 0 {
                "advance audio by"
            } else {
                "delay audio by"
            };
            println!(
                "  Player offset: {verb} {seconds:.3} s ({advance:+} ms effective; {} ms slowest path)",
                slowest.unwrap_or(0)
            );
            println!(
                "    mpv:  mpv {} \"movie.mkv\"",
                crate::model::mpv_audio_delay_arg(advance)
            );
            let vlc_ms = -advance;
            println!(
                "    VLC:  Tools → Track Synchronization → Audio track synchronization: {vlc_ms:+} ms"
            );
        }
        Some(_) => {
            println!("  No player offset is needed for the current outputs (0 ms effective).")
        }
        None => println!("  Assign at least one connected headphone to get a recommendation."),
    }
    println!();
    println!("  Duet can only add delay; the player must advance the audio to match the picture.");
    println!("  Use `duet tone` (or the Test tone button) and the per-listener Sync delay to");
    println!("  line all the headphones up with each other.");
    Ok(())
}

// ---------------------------------------------------------------------------
// duet stop
// ---------------------------------------------------------------------------

/// Ask the process that owns a live session to end it gracefully; escalate to
/// SIGKILL if it does not respond, so it cannot resurrect the session while we
/// clean up after it.
fn stop_owning_process(pid: u32) -> bool {
    if pid == 0
        || pid == std::process::id()
        || !runtime::pid_alive(pid)
        || !runtime::pid_is_duet(pid)
    {
        return false;
    }
    // GUI and headless Duet both handle SIGTERM by stopping the session and
    // exiting; the `duet` process takes its children (loopbacks) with it.
    unsafe {
        libc::kill(pid as i32, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && runtime::pid_alive(pid) {
        thread::sleep(Duration::from_millis(100));
    }
    if runtime::pid_alive(pid) {
        unsafe {
            libc::kill(pid as i32, libc::SIGKILL);
        }
        let kill_deadline = Instant::now() + Duration::from_millis(800);
        while Instant::now() < kill_deadline && runtime::pid_alive(pid) {
            thread::sleep(Duration::from_millis(50));
        }
    }
    !runtime::pid_alive(pid)
}

pub fn cmd_stop() -> Result<()> {
    let record_path = runtime::record_path();
    let initial_record = runtime::load_record_from(&record_path);

    let mut ended_owner = false;
    if let Some(record) = &initial_record {
        ended_owner = stop_owning_process(record.owner_pid);
    }

    // The owner removes its record on a clean exit; re-read it, falling back
    // to the original one when the process had to be cleaned up after a crash.
    let record = runtime::load_record_from(&record_path).or(initial_record);

    let mut backend = PipeWireBackend::new();
    let mix_present = backend.mix_sink_present(MIX_SINK_NAME).unwrap_or(false);
    let has_duet_streams = backend
        .list_streams()
        .map(|streams| streams.iter().any(|stream| stream.is_duet))
        .unwrap_or(false);
    let leftover_loopbacks = pipewire::duet_loopback_pids();

    if record.is_none() && !mix_present && !has_duet_streams && leftover_loopbacks.is_empty() {
        if ended_owner {
            println!("Stopped Duet session.");
        } else {
            println!("No Duet session is running.");
        }
        return Ok(());
    }

    let notes = stop_external(&mut backend, record)?;
    runtime::clear_record_at(&record_path);

    println!("Stopped Duet session.");
    if ended_owner {
        println!("  • ended the running Duet process");
    }
    for note in notes {
        println!("  • {note}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// duet tone
// ---------------------------------------------------------------------------

pub fn cmd_tone() -> Result<()> {
    let mut backend = PipeWireBackend::new();
    if !backend.mix_sink_present(MIX_SINK_NAME)? {
        bail!("no Duet session is running — start one first (`duet` or `duet start --headless`)");
    }
    let path = config::cache_dir().join("test-tone.wav");
    tone::write_test_tone(&path)?;
    println!("Playing test tone through {MIX_SINK_NAME}…");
    let status = Command::new("pw-play")
        .args(["--target", MIX_SINK_NAME])
        .arg(&path)
        .status()
        .context("could not run `pw-play`")?;
    if !status.success() {
        bail!("`pw-play` exited with {status}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// duet start --headless
// ---------------------------------------------------------------------------

fn snapshot_signature(snapshot: &Snapshot) -> String {
    let mut out = String::new();
    out.push_str(if snapshot.session.running {
        "running|"
    } else {
        "stopped|"
    });
    for listener in &snapshot.session.listeners {
        out.push_str(&format!("{}:{:?};", listener.id, listener.status));
    }
    for warning in &snapshot.warnings {
        out.push_str(warning);
        out.push(';');
    }
    if let Some(notice) = &snapshot.notice {
        out.push_str(notice);
    }
    out
}

fn print_headless_snapshot(snapshot: &Snapshot) {
    let live = snapshot
        .session
        .listeners
        .iter()
        .filter(|l| l.status.is_active())
        .count();
    let total = snapshot.session.listeners.len();
    if snapshot.session.running {
        println!("── {} of {} listeners live ──", live, total);
    }
    for listener in &snapshot.session.listeners {
        let delay = if listener.delay_ms > 0 {
            format!(" · {} ms delay", listener.delay_ms)
        } else {
            String::new()
        };
        let volume = if listener.muted {
            format!("{}% muted", listener.volume)
        } else {
            format!("{}%", listener.volume)
        };
        println!(
            "  {} → {}  [{} · {}{}]  {}",
            listener.name,
            listener.device.as_deref().unwrap_or("no headphone"),
            volume,
            listener.status.label(),
            delay,
            if matches!(
                listener.status,
                crate::engine::ListenerStatus::Active { .. }
            ) {
                "✓"
            } else {
                "…"
            }
        );
    }
    for warning in &snapshot.warnings {
        println!("  ! {warning}");
    }
    if let Some(notice) = &snapshot.notice {
        println!("  ! {notice}");
    }
}

pub fn cmd_start_headless() -> Result<()> {
    let config_path = config::config_path();
    let config = config::load()?;
    let runtime_path = runtime::record_path();
    let backend = PipeWireBackend::new();
    let mut engine = Engine::new(
        Box::new(backend),
        config,
        Some(config_path),
        Some(runtime_path),
    );

    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();
    ctrlc::set_handler(move || {
        stop_flag.store(true, Ordering::SeqCst);
    })
    .context("could not install the Ctrl+C handler")?;

    engine.tick();
    engine.start().context("could not start the Duet session")?;
    println!("Duet session started. Press Ctrl+C to end it.");
    println!();

    let mut last_signature = String::new();
    let mut last_tick = Instant::now();
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        if last_tick.elapsed() >= Duration::from_millis(350) {
            engine.tick();
            last_tick = Instant::now();
        }
        let snapshot = engine.snapshot();
        let signature = snapshot_signature(&snapshot);
        if signature != last_signature {
            print_headless_snapshot(&snapshot);
            last_signature = signature;
        }
        thread::sleep(Duration::from_millis(80));
    }

    println!();
    match engine.stop() {
        Ok(()) => println!("Duet session ended — previous output restored."),
        Err(err) => println!("Duet session ended with cleanup warnings: {err:#}"),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// duet doctor
// ---------------------------------------------------------------------------

fn tool_in_path(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| {
                let candidate = dir.join(name);
                candidate.is_file()
            })
        })
        .unwrap_or(false)
}

fn command_output(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        None
    }
}

fn extract_version(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            let candidate = text[start..i].trim_end_matches('.');
            if candidate.matches('.').count() >= 2 {
                return Some(candidate.to_string());
            }
        } else {
            i += 1;
        }
    }
    None
}

fn field_after<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        (k.trim() == key).then(|| v.trim())
    })
}

/// Look for `bluetooth.autoswitch-to-headset-profile` in the user's WirePlumber
/// drop-in files. Returns `Some(true)` when it is explicitly disabled.
fn autoswitch_disabled_in_user_config() -> Option<bool> {
    let dir = config::config_dir()
        .parent()?
        .join("wireplumber")
        .join("wireplumber.conf.d");
    let entries = std::fs::read_dir(&dir).ok()?;
    let mut found: Option<bool> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("conf") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("");
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            if key
                .trim()
                .ends_with("bluetooth.autoswitch-to-headset-profile")
            {
                let value = value.trim().trim_end_matches(';');
                found = Some(value == "false");
            }
        }
    }
    found
}

pub fn cmd_doctor() -> Result<()> {
    let mut issues = 0usize;
    let mut recommendations = 0usize;
    println!("Duet doctor");
    println!();

    println!("Environment");
    for tool in ["pactl", "pw-cli", "pw-dump", "pw-loopback", "pw-play"] {
        if tool_in_path(tool) {
            println!("  ✓ {tool}");
        } else {
            println!("  ✗ {tool} is missing (install the PipeWire tools / pulseaudio-utils)");
            issues += 1;
        }
    }
    let pactl_info = command_output("pactl", &["info"]);
    match pactl_info
        .as_deref()
        .and_then(|t| field_after(t, "Server Name"))
    {
        Some(server) => println!("  ✓ Audio server: {server}"),
        None => {
            println!("  ✗ Could not reach PipeWire/PulseAudio — is the session running?");
            issues += 1;
        }
    }
    let pipewire_version = command_output("pipewire", &["--version"])
        .as_deref()
        .and_then(extract_version);
    match pipewire_version {
        Some(version) => println!("  ✓ PipeWire {version}"),
        None => println!("  · PipeWire version unknown"),
    }
    match command_output("wireplumber", &["--version"])
        .as_deref()
        .and_then(extract_version)
    {
        Some(version) => println!("  ✓ WirePlumber {version}"),
        None => println!("  · WirePlumber version unknown"),
    }
    let cfg = config::config_path();
    println!(
        "  · Config: {} {}",
        cfg.display(),
        if cfg.exists() {
            "(exists)"
        } else {
            "(defaults; not written yet)"
        }
    );

    println!();
    println!("Output devices");
    let mut backend = PipeWireBackend::new();
    let devices = backend.list_devices().unwrap_or_default();
    if devices.is_empty() {
        println!("  ! No output devices found.");
        issues += 1;
    }
    for device in &devices {
        let profile = device
            .card_profile
            .as_deref()
            .or(device.profile.as_deref())
            .unwrap_or("no profile info");
        let latency = device
            .transport_delay_ms
            .filter(|ms| *ms > 0)
            .map(|ms| format!(" · {ms} ms reported latency"))
            .unwrap_or_default();
        println!(
            "  • {}: {} · {} · {}{}",
            device.description,
            device.codec_label().unwrap_or_else(|| "wired".into()),
            crate::model::rate_label(device.rate_hz).unwrap_or_else(|| "unknown rate".into()),
            profile,
            latency
        );
        for warning in device.warnings() {
            println!("      ! {warning}");
            issues += 1;
        }
    }
    let bt_adapters: Vec<Option<&str>> = devices
        .iter()
        .filter(|d| d.kind == DeviceKind::Bluetooth)
        .map(|d| d.address.as_deref())
        .collect();
    if bt_adapters.len() >= 2 {
        println!(
            "  · {} Bluetooth outputs share the adapter's airtime. Keep coders modest and avoid forcing the highest bitrates on all of them.",
            bt_adapters.len()
        );
    }

    println!();
    println!("Bluetooth quality");
    match autoswitch_disabled_in_user_config() {
        Some(true) => println!("  ✓ Auto-switch to headset (HFP) profile is disabled."),
        Some(false) => {
            println!("  ✗ Auto-switch to headset (HFP) profile is enabled — a mic-using app will ruin playback quality.");
            issues += 1;
        }
        None => {
            recommendations += 1;
            println!("  ! Auto-switch to headset (HFP) profile is not disabled in ~/.config/wireplumber.");
            println!("    Recommended drop-in (~/.config/wireplumber/wireplumber.conf.d/51-bt-no-autoswitch.conf):");
            println!("      wireplumber.settings = {{");
            println!("        bluetooth.autoswitch-to-headset-profile = false");
            println!("      }}");
        }
    }

    println!();
    if issues == 0 && recommendations == 0 {
        println!("All checks passed.");
    } else if issues == 0 {
        println!("Everything required works; {recommendations} recommendation(s) above.");
    } else {
        println!("{issues} thing(s) worth looking at (see above).");
    }
    Ok(())
}

/// Is `path` located inside the given directory? (Small helper for tests.)
#[allow(dead_code)]
fn path_is_under(path: &Path, dir: &Path) -> bool {
    path.starts_with(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_extraction() {
        assert_eq!(
            extract_version(
                "pipewire\nCompiled with libpipewire 1.6.2\nLinked with libpipewire 1.6.2"
            )
            .as_deref(),
            Some("1.6.2")
        );
        assert_eq!(
            extract_version("wireplumber\nCompiled with libwireplumber 0.5.13").as_deref(),
            Some("0.5.13")
        );
        assert_eq!(extract_version("no version here"), None);
    }

    #[test]
    fn field_parsing() {
        let text = "Server String: /run/user/1000/pulse/native\nServer Name: PulseAudio (on PipeWire 1.6.2)\n";
        assert_eq!(
            field_after(text, "Server Name"),
            Some("PulseAudio (on PipeWire 1.6.2)")
        );
        assert_eq!(field_after(text, "Missing"), None);
    }

    #[test]
    fn helper_paths_are_sane() {
        assert!(path_is_under(Path::new("/a/b/c"), Path::new("/a/b")));
        assert!(!path_is_under(Path::new("/a/bc"), Path::new("/a/b")));
    }
}
