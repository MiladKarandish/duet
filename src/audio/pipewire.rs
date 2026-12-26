//! Real audio backend built on PipeWire / PulseAudio command-line tools.
//!
//! Tools used: `pactl`, `pw-cli`, `pw-dump`, `pw-loopback`, `pw-play`.
//! Nothing here edits configuration files or restarts services.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use super::{parse, AudioBackend, LoopbackSpec, StreamInfo, DUET_PREFIX, MIX_SINK_NAME};
use crate::model::{DeviceInfo, DeviceKind};

pub struct PipeWireBackend {
    loopbacks: HashMap<String, Child>,
    tone_children: Vec<Child>,
    calibration_child: Option<Child>,
}

impl Default for PipeWireBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl PipeWireBackend {
    pub fn new() -> Self {
        Self {
            loopbacks: HashMap::new(),
            tone_children: Vec::new(),
            calibration_child: None,
        }
    }

    fn reap_tones(&mut self) {
        self.tone_children
            .retain_mut(|child| matches!(child.try_wait(), Ok(None)));
    }
}

impl Drop for PipeWireBackend {
    fn drop(&mut self) {
        for (_, mut child) in self.loopbacks.drain() {
            let _ = child.kill();
            let _ = child.wait();
        }
        for mut child in self.tone_children.drain(..) {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(mut child) = self.calibration_child.take() {
            terminate_pid(child.id());
            let _ = child.wait();
        }
    }
}

/// Upper bound for the short PipeWire helper commands (`pactl`, `pw-cli`,
/// `pw-dump`). Without this a wedged audio server would freeze the engine.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(8);

/// Run a command and return its stdout. `LC_ALL=C` keeps the parsed text in
/// English regardless of the user's locale. The command is killed if it does
/// not finish within [`COMMAND_TIMEOUT`].
fn run(cmd: &mut Command, what: &str) -> Result<String> {
    run_with_timeout(cmd, what, COMMAND_TIMEOUT)
}

pub(crate) fn run_with_timeout(cmd: &mut Command, what: &str, timeout: Duration) -> Result<String> {
    use std::io::Read;

    cmd.env("LC_ALL", "C")
        .env("LANG", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("could not run `{what}`"))?;

    // Drain both pipes on reader threads so a large output (e.g. `pw-dump`)
    // can never fill a pipe buffer and deadlock the child.
    let mut stdout_pipe = child
        .stdout
        .take()
        .context("captured stdout pipe is missing")?;
    let mut stderr_pipe = child
        .stderr
        .take()
        .context("captured stderr pipe is missing")?;
    let stdout_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        buf
    });
    let stderr_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child
            .try_wait()
            .with_context(|| format!("could not wait for `{what}`"))?
        {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                bail!("`{what}` did not finish within {} s", timeout.as_secs());
            }
            None => thread::sleep(Duration::from_millis(15)),
        }
    };

    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr);
        bail!(
            "`{what}` failed ({status}): {}",
            stderr.trim().lines().next().unwrap_or("no error output")
        );
    }
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

fn pactl(args: &[&str], what: &str) -> Result<String> {
    run(Command::new("pactl").args(args), what)
}

/// Returns true when a process with this command line is a leftover Duet
/// loopback (`pw-loopback --name duet_…`).
pub fn is_stale_loopback_cmdline(args: &[String]) -> bool {
    let Some(argv0) = args.first() else {
        return false;
    };
    if !(argv0 == "pw-loopback" || argv0.ends_with("/pw-loopback")) {
        return false;
    }
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--name" || args[i] == "-n" {
            if let Some(value) = args.get(i + 1) {
                return value.starts_with(DUET_PREFIX);
            }
            return false;
        }
        if let Some(value) = args[i].strip_prefix("--name=") {
            return value.starts_with(DUET_PREFIX);
        }
        i += 1;
    }
    false
}

fn read_cmdline(pid: u32) -> Option<Vec<String>> {
    let bytes = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let args: Vec<String> = bytes
        .split(|b| *b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect();
    if args.is_empty() {
        None
    } else {
        Some(args)
    }
}

/// Pids of all running `pw-loopback --name duet_*` processes (ours or stale).
pub fn duet_loopback_pids() -> Vec<u32> {
    let mut pids = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return pids;
    };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if let Some(args) = read_cmdline(pid) {
            if is_stale_loopback_cmdline(&args) {
                pids.push(pid);
            }
        }
    }
    pids.sort_unstable();
    pids
}

fn pid_alive(pid: u32) -> bool {
    // `/proc/<pid>` stays around for zombies; treat them as gone.
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => {
            let state = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next());
            state != Some("Z")
        }
        Err(_) => false,
    }
}

fn terminate_pid(pid: u32) {
    unsafe {
        libc::kill(pid as i32, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_millis(400);
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    unsafe {
        libc::kill(pid as i32, libc::SIGKILL);
    }
}

impl PipeWireBackend {
    fn find_mix_node_id(&self, name: &str) -> Result<Option<u64>> {
        let dump = run(&mut Command::new("pw-dump"), "pw-dump")?;
        let json: serde_json::Value =
            serde_json::from_str(&dump).context("could not parse pw-dump output")?;
        let Some(objects) = json.as_array() else {
            return Ok(None);
        };
        for object in objects {
            if object.get("type").and_then(|v| v.as_str()) != Some("PipeWire:Interface:Node") {
                continue;
            }
            let props = &object["info"]["props"];
            let is_match = props.get("node.name").and_then(|v| v.as_str()) == Some(name)
                && props.get("media.class").and_then(|v| v.as_str()) == Some("Audio/Sink");
            if is_match {
                if let Some(id) = object.get("id").and_then(|v| v.as_u64()) {
                    return Ok(Some(id));
                }
            }
        }
        Ok(None)
    }
}

impl AudioBackend for PipeWireBackend {
    fn list_devices(&mut self) -> Result<Vec<DeviceInfo>> {
        let sinks = pactl(&["list", "sinks"], "pactl list sinks")?;
        let cards = pactl(&["list", "cards"], "pactl list cards").unwrap_or_default();
        let mut devices = parse::parse_devices(&sinks, &cards);
        crate::bluez::apply_to_devices(&mut devices, &crate::bluez::delay_map());
        let default = self.default_sink().unwrap_or(None);
        for device in &mut devices {
            device.is_default = default.as_deref() == Some(device.sink_name.as_str());
        }
        Ok(devices)
    }

    fn default_sink(&mut self) -> Result<Option<String>> {
        let name = pactl(&["get-default-sink"], "pactl get-default-sink")?;
        let name = name.trim();
        if name.is_empty() || name.starts_with('@') {
            Ok(None)
        } else {
            Ok(Some(name.to_string()))
        }
    }

    fn set_default_sink(&mut self, sink: &str) -> Result<()> {
        pactl(&["set-default-sink", sink], "pactl set-default-sink")?;
        Ok(())
    }

    fn list_streams(&mut self) -> Result<Vec<StreamInfo>> {
        let sinks = pactl(&["list", "sinks"], "pactl list sinks")?;
        let id_to_name: HashMap<u32, String> = parse::parse_sinks(&sinks)
            .into_iter()
            .map(|sink| (sink.id, sink.name))
            .collect();
        let inputs = pactl(&["list", "sink-inputs"], "pactl list sink-inputs")?;
        Ok(parse::parse_sink_inputs(&inputs)
            .into_iter()
            .map(|input| {
                let node_name = input.node_name().map(str::to_string);
                let is_duet = node_name
                    .as_deref()
                    .map(|n| n.starts_with(&format!("output.{DUET_PREFIX}")))
                    .unwrap_or(false);
                StreamInfo {
                    index: input.index,
                    sink_name: input.sink_id.and_then(|id| id_to_name.get(&id).cloned()),
                    app_name: input.app_name().unwrap_or("Unknown").to_string(),
                    node_name,
                    is_duet,
                }
            })
            .collect())
    }

    fn mix_sink_present(&mut self, name: &str) -> Result<bool> {
        let sinks = pactl(&["list", "sinks"], "pactl list sinks")?;
        Ok(parse::parse_sinks(&sinks).iter().any(|s| s.name == name))
    }

    fn create_mix_sink(&mut self, name: &str, description: &str) -> Result<()> {
        if self.mix_sink_present(name)? {
            return Ok(());
        }
        let node = format!(
            "{{ factory.name=support.null-audio-sink node.name={name} node.description=\"{description}\" media.class=Audio/Sink audio.position=[FL FR] object.linger=true }}"
        );
        run(
            Command::new("pw-cli").args(["create-node", "adapter", &node]),
            "pw-cli create-node",
        )?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if self.mix_sink_present(name)? {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(50));
        }
        bail!("PipeWire did not create the `{name}` sink in time");
    }

    fn destroy_mix_sink(&mut self, name: &str) -> Result<()> {
        if !self.mix_sink_present(name)? {
            return Ok(());
        }
        if let Some(id) = self.find_mix_node_id(name)? {
            // The node lingers in the graph; `pw-cli destroy` removes it.
            let _ = run(
                Command::new("pw-cli").args(["destroy", &id.to_string()]),
                "pw-cli destroy",
            );
        }
        let deadline = Instant::now() + Duration::from_millis(1200);
        while Instant::now() < deadline {
            if !self.mix_sink_present(name)? {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(50));
        }
        bail!("could not remove the `{name}` sink; is PipeWire running?");
    }

    fn set_master_volume(&mut self, sink: &str, volume: u8) -> Result<()> {
        pactl(
            &["set-sink-volume", sink, &format!("{}%", volume.min(100))],
            "pactl set-sink-volume",
        )?;
        Ok(())
    }

    fn mix_volume(&mut self, sink: &str) -> Result<Option<u8>> {
        let sinks = pactl(&["list", "sinks"], "pactl list sinks")?;
        Ok(parse::sink_volume_percent(&sinks, sink))
    }

    fn start_loopback(&mut self, spec: &LoopbackSpec) -> Result<()> {
        self.stop_loopback(&spec.name)?;
        // `--option=value` forms keep values that begin with `-` from being
        // mistaken for another option. `stream.capture.sink=true` is essential:
        // without it PipeWire does not treat the target as a sink monitor and
        // silently links the capture stream to the default source instead.
        let mut cmd = Command::new("pw-loopback");
        cmd.arg(format!("--name={}", spec.name))
            .arg(format!("--capture={}", spec.source_sink))
            .arg("--capture-props={\"stream.capture.sink\":true}")
            .arg(format!("--playback={}", spec.target_sink));
        if spec.delay_ms > 0 {
            cmd.arg(format!("--delay={:.3}", spec.delay_ms as f64 / 1000.0));
        }
        cmd.env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = cmd
            .spawn()
            .context("could not start `pw-loopback` (is PipeWire installed?)")?;
        self.loopbacks.insert(spec.name.clone(), child);
        Ok(())
    }

    fn loopback_capture_linked(&mut self, loopback_name: &str, mix_sink: &str) -> Result<bool> {
        let listing = run(Command::new("pw-link").arg("-l"), "pw-link -l")?;
        let edges = parse::parse_pw_link_list(&listing);
        let input = format!("input.{loopback_name}");
        Ok(parse::has_link(
            &edges,
            &format!("{mix_sink}:monitor_FL"),
            &format!("{input}:input_FL"),
        ) && parse::has_link(
            &edges,
            &format!("{mix_sink}:monitor_FR"),
            &format!("{input}:input_FR"),
        ))
    }

    fn stop_loopback(&mut self, name: &str) -> Result<()> {
        if let Some(mut child) = self.loopbacks.remove(name) {
            terminate_pid(child.id());
            // Reap the child; if it already exited this returns its status.
            let _ = child.wait();
        }
        Ok(())
    }

    fn loopback_process_alive(&mut self, name: &str) -> bool {
        let Some(child) = self.loopbacks.get_mut(name) else {
            return false;
        };
        match child.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) | Err(_) => {
                self.loopbacks.remove(name);
                false
            }
        }
    }

    fn set_stream_volume(&mut self, stream_index: u32, volume: u8) -> Result<()> {
        pactl(
            &[
                "set-sink-input-volume",
                &stream_index.to_string(),
                &format!("{}%", volume.min(100)),
            ],
            "pactl set-sink-input-volume",
        )?;
        Ok(())
    }

    fn set_stream_mute(&mut self, stream_index: u32, muted: bool) -> Result<()> {
        pactl(
            &[
                "set-sink-input-mute",
                &stream_index.to_string(),
                if muted { "1" } else { "0" },
            ],
            "pactl set-sink-input-mute",
        )?;
        Ok(())
    }

    fn move_stream(&mut self, stream_index: u32, sink: &str) -> Result<()> {
        pactl(
            &["move-sink-input", &stream_index.to_string(), sink],
            "pactl move-sink-input",
        )?;
        Ok(())
    }

    fn play_file(&mut self, target_sink: &str, path: &Path) -> Result<()> {
        self.reap_tones();
        let child = Command::new("pw-play")
            .args(["--target", target_sink])
            .arg(path)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("could not start `pw-play` (is PipeWire installed?)")?;
        self.tone_children.push(child);
        Ok(())
    }

    fn start_calibration_track(&mut self, target_sink: &str, path: &Path) -> Result<()> {
        self.stop_calibration_track();
        let child = Command::new("pw-play")
            .args(["--latency", "20ms", "--target", target_sink])
            .arg(path)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("could not start `pw-play` for calibration (is PipeWire installed?)")?;
        self.calibration_child = Some(child);
        Ok(())
    }

    fn stop_calibration_track(&mut self) {
        if let Some(mut child) = self.calibration_child.take() {
            terminate_pid(child.id());
            let _ = child.wait();
        }
    }

    fn cleanup_stale(&mut self) -> Result<Vec<String>> {
        let mut notes = Vec::new();
        // First stop children we still hold handles for.
        for (name, mut child) in self.loopbacks.drain() {
            terminate_pid(child.id());
            let _ = child.wait();
            notes.push(format!("stopped loopback {name}"));
        }
        // Then any leftovers from a previous crashed process.
        for pid in duet_loopback_pids() {
            terminate_pid(pid);
            notes.push(format!("stopped stale pw-loopback (pid {pid})"));
        }
        if self.mix_sink_present(MIX_SINK_NAME).unwrap_or(false) {
            self.destroy_mix_sink(MIX_SINK_NAME)?;
            notes.push(format!("removed stale `{MIX_SINK_NAME}` sink"));
        }
        Ok(notes)
    }
}

/// Is this a real, selectable output device? (Kept for completeness/tests.)
pub fn is_selectable(device: &DeviceInfo) -> bool {
    device.kind != DeviceKind::Other
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_loopback_detection() {
        let args = |parts: &[&str]| parts.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(is_stale_loopback_cmdline(&args(&[
            "pw-loopback",
            "--name",
            "duet_a",
            "--capture",
            "duet_mix.monitor"
        ])));
        assert!(is_stale_loopback_cmdline(&args(&[
            "/usr/bin/pw-loopback",
            "--name=duet_b"
        ])));
        assert!(is_stale_loopback_cmdline(&args(&[
            "pw-loopback",
            "-n",
            "duet_x"
        ])));
        assert!(!is_stale_loopback_cmdline(&args(&[
            "pw-loopback",
            "--name",
            "pw-loopback-1234"
        ])));
        assert!(!is_stale_loopback_cmdline(&args(&[
            "something-else",
            "--name",
            "duet_a"
        ])));
        assert!(!is_stale_loopback_cmdline(&args(&["pw-loopback"])));
        assert!(!is_stale_loopback_cmdline(&args(&[])));
    }

    #[test]
    fn commands_time_out_and_large_outputs_do_not_deadlock() {
        let started = Instant::now();
        let mut slow = Command::new("sleep");
        slow.arg("3");
        let err = run_with_timeout(&mut slow, "sleep", Duration::from_millis(120)).unwrap_err();
        assert!(err.to_string().contains("did not finish"), "{err:#}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the hung command should be killed promptly"
        );

        // More than a pipe buffer's worth of output must be drained properly.
        let mut big = Command::new("seq");
        big.args(["1", "20000"]);
        let output = run_with_timeout(&mut big, "seq", Duration::from_secs(5)).unwrap();
        assert!(output.len() > 64 * 1024);
        assert!(output.trim_end().ends_with("20000"));

        let mut failing = Command::new("sh");
        failing.args(["-c", "echo boom >&2; exit 3"]);
        let err = run_with_timeout(&mut failing, "failing", Duration::from_secs(5)).unwrap_err();
        assert!(err.to_string().contains("failed"), "{err:#}");
        assert!(err.to_string().contains("boom"), "{err:#}");
    }

    #[test]
    fn loopback_spec_helpers() {
        let spec = LoopbackSpec {
            name: "duet_a".into(),
            source_sink: "duet_mix".into(),
            target_sink: "bluez_output.AA.1".into(),
            delay_ms: 140,
        };
        assert_eq!(spec.capture_target(), "duet_mix.monitor");
        assert_eq!(spec.playback_node_name(), "output.duet_a");
    }
}
