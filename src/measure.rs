//! Microphone/loopback latency measurement.
//!
//! Plays a short chirp directly to each connected headphone sink in turn and
//! records the room (or a physical loopback input) with `parec`. The captured
//! clicks are located by normalized matched filtering, and their relative
//! arrival times produce recommended per-listener sync delays.
//!
//! Only relative headphone timing is measured: microphone/software/capture
//! latency is common to every click and cancels out. Absolute audio-vs-picture
//! offset still uses the reported Bluetooth latency and lip-sync trim.

use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};

use crate::audio::parse::{parse_sink_inputs, parse_sinks, parse_sources};
use crate::audio::pipewire::run_with_timeout;
use crate::model::MAX_DELAY_MS;

/// Sample rate used for playback, capture and analysis.
pub const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: usize = 2;
const CLICK_DURATION_MS: usize = 15;
const CLICK_START_HZ: f64 = 1_200.0;
const CLICK_END_HZ: f64 = 3_600.0;
const CLICK_AMPLITUDE: f64 = 0.55;
const PACKET_TAIL_MS: usize = 25;
const CLICKS_PER_TARGET: usize = 3;
const CLICK_SPACING: Duration = Duration::from_millis(450);
const SINK_SETTLE: Duration = Duration::from_millis(250);
const TARGET_EXTRA_GAP: Duration = Duration::from_millis(250);
const WARMUP_SETTLE: Duration = Duration::from_millis(450);
const RECORD_SETTLE: Duration = Duration::from_millis(300);
const TAIL_WAIT: Duration = Duration::from_millis(500);
const CANCEL_POLL: Duration = Duration::from_millis(25);
const STREAM_TIMEOUT: Duration = Duration::from_secs(4);
const DETECT_STRIDE: usize = 8;
const DETECT_REFINE_RADIUS: usize = 24;
/// Minimum absolute normalized correlation accepted as a played click.
const MIN_CLICK_SCORE: f64 = 0.25;
const MIN_PEAK_SEPARATION_S: f64 = 0.12;
/// Reject a run when repeated clicks for one listener disagree more than
/// this. The recommendation is rounded to 5 ms, so a wide spread means the
/// median cannot be trusted even if only one click is an outlier.
const MAX_TARGET_JITTER_MS: f64 = 50.0;
/// Sync-delay slider step and profile limit.
const DELAY_STEP_MS: u32 = 5;

const MEASURE_CLIENT_PREFIX: &str = "duet_measure";
const MEASURE_PLAY_STREAM: &str = "duet_measure_play";

/// One input source offered for measurement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureSource {
    pub name: String,
    pub description: String,
    pub is_monitor: bool,
}

impl CaptureSource {
    pub fn label(&self) -> String {
        if self.is_monitor {
            format!("{} (monitor / loopback)", self.description)
        } else {
            format!("{} (microphone / input)", self.description)
        }
    }
}

/// Human labels for the input picker, disambiguated with the underlying
/// source name when two sources share the same description/type.
pub fn source_labels(sources: &[CaptureSource]) -> Vec<String> {
    let base: Vec<String> = sources.iter().map(CaptureSource::label).collect();
    sources
        .iter()
        .enumerate()
        .map(|(index, source)| {
            let label = &base[index];
            if base.iter().filter(|other| *other == label).count() > 1 {
                format!("{label} — {}", source.name)
            } else {
                label.clone()
            }
        })
        .collect()
}

/// One headphone path to measure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeasureTarget {
    pub id: String,
    pub name: String,
    pub sink: String,
}

/// Recommendation for one listener.
#[derive(Debug, Clone, PartialEq)]
pub struct MeasuredTarget {
    pub id: String,
    pub name: String,
    /// How much earlier than the slowest headphone this one arrived.
    pub gap_ms: f64,
    /// Suggested profile Sync delay (rounded to 5 ms, capped at 600 ms).
    pub suggested_delay_ms: u32,
    /// True when the raw gap exceeds the 600 ms delay limit.
    pub clipped: bool,
}

/// List PipeWire/PulseAudio input sources with microphones first.
pub fn list_sources() -> Result<Vec<CaptureSource>> {
    let mut cmd = Command::new("pactl");
    cmd.args(["list", "sources"]);
    let text = run_with_timeout(&mut cmd, "pactl list sources", Duration::from_secs(5))?;
    let mut sources: Vec<CaptureSource> = parse_sources(&text)
        .into_iter()
        .map(|source| CaptureSource {
            name: source.name,
            description: source.description,
            is_monitor: source.is_monitor,
        })
        .collect();
    sources.sort_by(|a, b| {
        a.is_monitor
            .cmp(&b.is_monitor)
            .then_with(|| {
                a.description
                    .to_lowercase()
                    .cmp(&b.description.to_lowercase())
            })
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(sources)
}

/// Measure relative arrival times for every target and recommend sync delays.
pub fn measure<F: FnMut(&str)>(
    targets: &[MeasureTarget],
    source: &str,
    cancel: &AtomicBool,
    mut progress: F,
) -> Result<Vec<MeasuredTarget>> {
    if targets.is_empty() {
        bail!("no connected headphones to measure");
    }
    if source.is_empty() {
        bail!("no input source selected");
    }
    check_cancel(cancel)?;
    let unique_targets = dedupe_targets(targets);
    progress("Checking outputs…");
    let sinks = parse_sinks(&pactl(&["list", "sinks"])?);
    check_cancel(cancel)?;
    let sink_ids: Vec<u32> = unique_targets
        .iter()
        .map(|target| {
            sinks
                .iter()
                .find(|sink| sink.name == target.sink)
                .map(|sink| sink.id)
                .ok_or_else(|| anyhow::anyhow!("output “{}” is not available", target.sink))
        })
        .collect::<Result<_>>()?;
    let template = click_template(SAMPLE_RATE);
    let packet = click_packet(&template);

    // One persistent playback stream is moved between the headphone sinks so
    // every click shares the same playback pipeline/buffering behaviour. The
    // per-run client name keeps us from latching onto an unrelated or stale
    // stream with the same generic names.
    let client_name = format!("{MEASURE_CLIENT_PREFIX}_{}", unique_measure_run());
    let mut player = Player::spawn(
        Command::new("pacat")
            .arg("--playback")
            .arg("--client-name")
            .arg(&client_name)
            .arg("--stream-name")
            .arg(MEASURE_PLAY_STREAM)
            .arg("--raw")
            .arg("--format=s16le")
            .arg(format!("--rate={SAMPLE_RATE}"))
            .arg(format!("--channels={CHANNELS}"))
            .arg("--latency-msec=25")
            .arg("--process-time-msec=10")
            .arg("--volume=32768")
            .arg("--device")
            .arg(&unique_targets[0].sink)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
        "pacat (install pulseaudio-utils)",
    )?;
    progress("Connecting to the audio server…");
    let stream_index = wait_for_stream(&mut player, &client_name, cancel)?;

    // Wake every Bluetooth/output sink first; this also keeps the stream warm
    // before the recording starts.
    for (index, target) in unique_targets.iter().enumerate() {
        check_cancel(cancel)?;
        progress(&format!("Waking {}…", target.name));
        if index > 0 {
            move_stream(stream_index, sink_ids[index])?;
        }
        sleep_cancel(SINK_SETTLE, cancel)?;
        player.write_packet(&packet, cancel)?;
        sleep_cancel(WARMUP_SETTLE, cancel)?;
    }

    check_cancel(cancel)?;
    let rec_start = Instant::now();
    let mut recorder = Recorder::start(source)?;
    sleep_cancel(RECORD_SETTLE, cancel)?;
    if let Some(status) = recorder.exited()? {
        bail!("the input source stopped unexpectedly ({status})");
    }

    let mut events: Vec<(usize, f64)> = Vec::new();
    let mut current_sink = unique_targets.len() - 1;
    for (index, target) in unique_targets.iter().enumerate() {
        check_cancel(cancel)?;
        if current_sink != index {
            move_stream(stream_index, sink_ids[index])?;
            current_sink = index;
        }
        sleep_cancel(SINK_SETTLE, cancel)?;
        if index > 0 {
            sleep_cancel(TARGET_EXTRA_GAP, cancel)?;
        }
        for click in 0..CLICKS_PER_TARGET {
            check_cancel(cancel)?;
            progress(&format!(
                "Listening to {} ({}/{})…",
                target.name,
                click + 1,
                CLICKS_PER_TARGET
            ));
            let write_instant = player.write_packet(&packet, cancel)?;
            events.push((index, write_instant.duration_since(rec_start).as_secs_f64()));
            sleep_cancel(CLICK_SPACING, cancel)?;
        }
    }
    sleep_cancel(TAIL_WAIT, cancel)?;
    progress("Analyzing clicks…");
    let data = recorder.stop();
    player.stop();
    check_cancel(cancel)?;
    if data.is_empty() {
        bail!("no audio was recorded from the selected input — check that it is connected and not muted");
    }
    let samples = decode_pcm(&data);
    let results = analyze_recording(&samples, SAMPLE_RATE, &unique_targets, &events)?;
    expand_results(targets, &unique_targets, &results)
}

/// Ensure audio helper processes die with Duet even on crash/SIGKILL or when
/// a blocked pipe would otherwise delay cancellation.
fn configure_child(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: `pre_exec` only calls async-signal-safe `prctl(2)` and formats no
    // data; it runs after fork and before exec in the child.
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

type WriteResult = std::result::Result<(), String>;
type WriteJob = (Vec<u8>, mpsc::Sender<WriteResult>);

/// Persistent pacat process with an async stdin writer. All writes are waited
/// on with cancellation polling, so a stalled audio server can never wedge the
/// measurement worker or keep `pacat`/`parec` alive after the dialog is closed.
struct Player {
    child: Option<Child>,
    stdin_tx: Option<mpsc::Sender<WriteJob>>,
    writer: Option<JoinHandle<()>>,
}

impl Player {
    fn spawn(command: &mut Command, what: &str) -> Result<Self> {
        configure_child(command);
        let mut child = command
            .spawn()
            .with_context(|| format!("could not start {what}"))?;
        let stdin = child.stdin.take();
        // Hold the child before fallible setup so a missing pipe or failed
        // writer thread still kills and reaps it.
        let mut player = Self {
            child: Some(child),
            stdin_tx: None,
            writer: None,
        };
        let mut stdin = stdin.context("test player stdin is missing")?;
        let (tx, rx) = mpsc::channel::<WriteJob>();
        let writer = thread::Builder::new()
            .name("duet-measure-writer".to_string())
            .spawn(move || {
                while let Ok((packet, done)) = rx.recv() {
                    let result = stdin
                        .write_all(&packet)
                        .and_then(|_| stdin.flush())
                        .map_err(|err| {
                            format!("could not send the test click to the audio server: {err}")
                        });
                    let failed = result.is_err();
                    if done.send(result).is_err() || failed {
                        break;
                    }
                }
            })
            .context("could not start the test player writer")?;
        player.stdin_tx = Some(tx);
        player.writer = Some(writer);
        Ok(player)
    }

    fn exited(&mut self) -> Result<Option<std::process::ExitStatus>> {
        match self.child.as_mut() {
            Some(child) => Ok(child.try_wait()?),
            None => Ok(None),
        }
    }

    fn write_packet(&self, packet: &[u8], cancel: &AtomicBool) -> Result<Instant> {
        check_cancel(cancel)?;
        let tx = self
            .stdin_tx
            .as_ref()
            .context("the test player is not running")?;
        let (done_tx, done_rx) = mpsc::channel::<WriteResult>();
        tx.send((packet.to_vec(), done_tx))
            .map_err(|_| anyhow::anyhow!("the test player stopped unexpectedly"))?;
        loop {
            check_cancel(cancel)?;
            match done_rx.recv_timeout(CANCEL_POLL) {
                Ok(Ok(())) => return Ok(Instant::now()),
                Ok(Err(message)) => bail!("{message}"),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    bail!("the test player stopped while sending a click")
                }
            }
        }
    }

    fn stop(&mut self) {
        self.stdin_tx.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Recorder {
    child: Option<Child>,
    reader: Option<JoinHandle<Vec<u8>>>,
}

impl Recorder {
    fn start(source: &str) -> Result<Self> {
        let mut command = Command::new("parec");
        command
            .arg("--raw")
            .arg("--format=s16le")
            .arg(format!("--rate={SAMPLE_RATE}"))
            .arg(format!("--channels={CHANNELS}"))
            .arg("--latency-msec=20")
            .arg("--process-time-msec=10")
            .arg("--device")
            .arg(source)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        configure_child(&mut command);
        let mut child = command
            .spawn()
            .context("could not start parec (install pulseaudio-utils)")?;
        let stdout = child.stdout.take();
        // Hold the child in a guard before doing fallible work so a missing
        // pipe or failed reader thread still kills and reaps parec.
        let mut recorder = Self {
            child: Some(child),
            reader: None,
        };
        let mut stdout = stdout.context("capture pipe is missing")?;
        let reader = thread::Builder::new()
            .name("duet-measure-rec".to_string())
            .spawn(move || {
                let mut buffer = Vec::new();
                let _ = stdout.read_to_end(&mut buffer);
                buffer
            })
            .context("could not start the capture reader")?;
        recorder.reader = Some(reader);
        Ok(recorder)
    }

    fn exited(&mut self) -> Result<Option<std::process::ExitStatus>> {
        match self.child.as_mut() {
            Some(child) => Ok(child.try_wait()?),
            None => Ok(None),
        }
    }

    fn stop(&mut self) -> Vec<u8> {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.reader
            .take()
            .and_then(|reader| reader.join().ok())
            .unwrap_or_default()
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        bail!("Measurement cancelled");
    }
    Ok(())
}

fn sleep_cancel(duration: Duration, cancel: &AtomicBool) -> Result<()> {
    let deadline = Instant::now() + duration;
    loop {
        check_cancel(cancel)?;
        let now = Instant::now();
        if now >= deadline {
            return Ok(());
        }
        thread::sleep((deadline - now).min(CANCEL_POLL));
    }
}

fn pactl(args: &[&str]) -> Result<String> {
    let mut command = Command::new("pactl");
    command.args(args);
    run_with_timeout(
        &mut command,
        &format!("pactl {}", args.join(" ")),
        Duration::from_secs(4),
    )
}

fn find_measure_stream(client_name: &str) -> Result<Option<u32>> {
    let inputs = pactl(&["list", "sink-inputs"])?;
    Ok(parse_sink_inputs(&inputs)
        .into_iter()
        .find(|input| {
            input.props.get("application.name").map(String::as_str) == Some(client_name)
                && input.props.get("media.name").map(String::as_str) == Some(MEASURE_PLAY_STREAM)
        })
        .map(|input| input.index))
}

fn wait_for_stream(player: &mut Player, client_name: &str, cancel: &AtomicBool) -> Result<u32> {
    let started = Instant::now();
    loop {
        check_cancel(cancel)?;
        if let Some(index) = find_measure_stream(client_name)? {
            return Ok(index);
        }
        if let Some(status) = player.exited()? {
            bail!("the test player stopped unexpectedly ({status})");
        }
        if started.elapsed() >= STREAM_TIMEOUT {
            bail!("the test player did not connect to the audio server in time");
        }
        sleep_cancel(Duration::from_millis(50), cancel)?;
    }
}

fn move_stream(stream_index: u32, sink_index: u32) -> Result<()> {
    pactl(&[
        "move-sink-input",
        &stream_index.to_string(),
        &sink_index.to_string(),
    ])
    .with_context(|| format!("could not route the test click to output {sink_index}"))
    .map(|_| ())
}

static MEASURE_RUN_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_measure_run() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let seq = MEASURE_RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}_{}_{}", std::process::id(), nanos, seq)
}

/// Linear chirp with a Hann window: 15 ms from 1.2 kHz to 3.6 kHz.
fn click_template(rate: u32) -> Vec<f64> {
    let len = (rate as usize * CLICK_DURATION_MS + 500) / 1000;
    let duration = len as f64 / rate as f64;
    let mut template = Vec::with_capacity(len);
    for index in 0..len {
        let t = index as f64 / rate as f64;
        let phase = 2.0
            * std::f64::consts::PI
            * (CLICK_START_HZ * t + (CLICK_END_HZ - CLICK_START_HZ) * t * t / (2.0 * duration));
        let window =
            0.5 - 0.5 * (2.0 * std::f64::consts::PI * index as f64 / (len - 1) as f64).cos();
        template.push(CLICK_AMPLITUDE * window * phase.sin());
    }
    template
}

/// Stereo s16le packet: the chirp followed by a little silence.
fn click_packet(template: &[f64]) -> Vec<u8> {
    let tail = SAMPLE_RATE as usize * PACKET_TAIL_MS / 1000;
    let mut packet = Vec::with_capacity((template.len() + tail) * CHANNELS * 2);
    for index in 0..template.len() + tail {
        let value = template.get(index).copied().unwrap_or(0.0);
        let sample = (value.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        let bytes = sample.to_le_bytes();
        packet.extend_from_slice(&bytes);
        packet.extend_from_slice(&bytes);
    }
    packet
}

fn decode_pcm(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| {
            let left = i16::from_le_bytes([chunk[0], chunk[1]]) as f32;
            let right = i16::from_le_bytes([chunk[2], chunk[3]]) as f32;
            (left + right) * 0.5 / 32768.0
        })
        .collect()
}

fn score_at(
    signal: &[f64],
    energy_prefix: &[f64],
    start: usize,
    template: &[f64],
    template_energy: f64,
) -> f64 {
    let end = start + template.len();
    let energy = energy_prefix[end] - energy_prefix[start];
    if energy <= 1e-12 || template_energy <= 0.0 {
        return 0.0;
    }
    let mut dot = 0.0;
    for (offset, &value) in template.iter().enumerate() {
        dot += signal[start + offset] * value;
    }
    dot.abs() / (energy * template_energy).sqrt()
}

fn detect_clicks(samples: &[f32], rate: u32, expected: usize) -> Result<Vec<f64>> {
    let template = click_template(rate);
    if expected == 0 {
        bail!("no clicks were scheduled");
    }
    let template_len = template.len();
    if samples.len() < template_len * 2 {
        bail!("the recording was too short to contain clicks");
    }
    let mut signal: Vec<f64> = samples.iter().map(|&sample| sample as f64).collect();
    let mean = signal.iter().sum::<f64>() / signal.len() as f64;
    for value in &mut signal {
        *value -= mean;
    }
    let mut energy_prefix = vec![0.0f64; signal.len() + 1];
    for (index, &value) in signal.iter().enumerate() {
        energy_prefix[index + 1] = energy_prefix[index] + value * value;
    }
    let template_energy: f64 = template.iter().map(|value| value * value).sum();
    let positions = signal.len() - template_len + 1;
    let mut scores = Vec::with_capacity(positions / DETECT_STRIDE + 1);
    for start in (0..positions).step_by(DETECT_STRIDE) {
        scores.push(score_at(
            &signal,
            &energy_prefix,
            start,
            &template,
            template_energy,
        ));
    }
    let mut candidates: Vec<(f64, usize)> = Vec::new();
    for (index, &score) in scores.iter().enumerate() {
        if score < MIN_CLICK_SCORE {
            continue;
        }
        let left = if index == 0 {
            f64::NEG_INFINITY
        } else {
            scores[index - 1]
        };
        let right = scores.get(index + 1).copied().unwrap_or(f64::NEG_INFINITY);
        if score >= left && score > right {
            candidates.push((score, index * DETECT_STRIDE));
        }
    }
    candidates.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let min_sep = (MIN_PEAK_SEPARATION_S * rate as f64) as usize;
    let mut picked: Vec<(f64, usize)> = Vec::new();
    for (score, position) in candidates {
        if picked.len() >= expected {
            break;
        }
        if picked
            .iter()
            .all(|(_, chosen)| chosen.abs_diff(position) >= min_sep)
        {
            picked.push((score, position));
        }
    }
    if picked.len() < expected {
        bail!(
            "only {} of {} clicks were heard clearly — check the input source, raise the headphone or input volume, and keep the room quiet",
            picked.len(),
            expected
        );
    }
    let mut arrivals = Vec::with_capacity(expected);
    for (coarse_score, coarse) in picked {
        let low = coarse.saturating_sub(DETECT_REFINE_RADIUS);
        let high = (coarse + DETECT_REFINE_RADIUS).min(positions - 1);
        let mut best_score = coarse_score;
        let mut best_position = coarse;
        for position in low..=high {
            let score = score_at(
                &signal,
                &energy_prefix,
                position,
                &template,
                template_energy,
            );
            if score > best_score {
                best_score = score;
                best_position = position;
            }
        }
        if best_score < MIN_CLICK_SCORE {
            bail!("a click was too faint to measure reliably — move the microphone closer or raise the volume");
        }
        arrivals.push(best_position as f64 / rate as f64);
    }
    arrivals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    Ok(arrivals)
}

fn dedupe_targets(targets: &[MeasureTarget]) -> Vec<MeasureTarget> {
    let mut unique: Vec<MeasureTarget> = Vec::new();
    for target in targets {
        if !unique.iter().any(|seen| seen.sink == target.sink) {
            unique.push(target.clone());
        }
    }
    unique
}

fn expand_results(
    all: &[MeasureTarget],
    unique: &[MeasureTarget],
    results: &[MeasuredTarget],
) -> Result<Vec<MeasuredTarget>> {
    if results.len() != unique.len() {
        bail!("measurement data is incomplete");
    }
    let mut out = Vec::with_capacity(all.len());
    for target in all {
        let index = unique
            .iter()
            .position(|seen| seen.sink == target.sink)
            .ok_or_else(|| anyhow::anyhow!("internal measurement target was missing"))?;
        let result = &results[index];
        out.push(MeasuredTarget {
            id: target.id.clone(),
            name: target.name.clone(),
            gap_ms: result.gap_ms,
            suggested_delay_ms: result.suggested_delay_ms,
            clipped: result.clipped,
        });
    }
    Ok(out)
}

fn summarize(targets: &[MeasureTarget], metrics_ms: &[f64]) -> Result<Vec<MeasuredTarget>> {
    if targets.is_empty() || metrics_ms.len() != targets.len() {
        bail!("measurement data is incomplete");
    }
    let slowest = metrics_ms.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let mut out = Vec::with_capacity(targets.len());
    for (target, &metric) in targets.iter().zip(metrics_ms.iter()) {
        let gap_ms = (slowest - metric).max(0.0);
        let clipped = gap_ms > MAX_DELAY_MS as f64;
        let capped = gap_ms.min(MAX_DELAY_MS as f64);
        let suggested_delay_ms =
            (((capped / DELAY_STEP_MS as f64).round() as u32) * DELAY_STEP_MS).min(MAX_DELAY_MS);
        out.push(MeasuredTarget {
            id: target.id.clone(),
            name: target.name.clone(),
            gap_ms,
            suggested_delay_ms,
            clipped,
        });
    }
    Ok(out)
}

fn analyze_recording(
    samples: &[f32],
    rate: u32,
    targets: &[MeasureTarget],
    events: &[(usize, f64)],
) -> Result<Vec<MeasuredTarget>> {
    if events.is_empty() {
        bail!("no clicks were played");
    }
    let mut ordered_events = events.to_vec();
    ordered_events.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    let arrivals = detect_clicks(samples, rate, ordered_events.len())?;
    let mut by_target: Vec<Vec<f64>> = vec![Vec::new(); targets.len()];
    for ((target_index, write_offset_s), arrival_s) in ordered_events.iter().zip(arrivals.iter()) {
        if *target_index >= targets.len() {
            bail!("internal measurement index was out of range");
        }
        let offset_ms = (arrival_s - write_offset_s) * 1000.0;
        if offset_ms < -20.0 {
            bail!(
                "the recorded clicks could not be matched to the played schedule — try again in a quieter room"
            );
        }
        by_target[*target_index].push(offset_ms);
    }
    let mut metrics_ms = Vec::with_capacity(targets.len());
    for (index, target) in targets.iter().enumerate() {
        let values = &mut by_target[index];
        if values.is_empty() {
            bail!("no clicks were heard for {}", target.name);
        }
        values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        if values.len() >= 2 {
            let spread = values[values.len() - 1] - values[0];
            if spread > MAX_TARGET_JITTER_MS {
                bail!(
                    "the clicks for {} arrived inconsistently ({:.0} ms spread) — try again in a quieter room or move the microphone closer",
                    target.name,
                    spread
                );
            }
        }
        let median = if values.len() % 2 == 1 {
            values[values.len() / 2]
        } else {
            (values[values.len() / 2 - 1] + values[values.len() / 2]) * 0.5
        };
        metrics_ms.push(median);
    }
    summarize(targets, &metrics_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn targets(names: &[(&str, &str)]) -> Vec<MeasureTarget> {
        names
            .iter()
            .enumerate()
            .map(|(index, (name, sink))| MeasureTarget {
                id: format!("l{}", index + 1),
                name: (*name).to_string(),
                sink: (*sink).to_string(),
            })
            .collect()
    }

    fn synthetic_recording(
        rate: u32,
        template: &[f64],
        clicks: &[(usize, f64)],
        duration_s: f64,
        noise: f32,
    ) -> Vec<f32> {
        let mut samples = vec![0.0f32; (duration_s * rate as f64) as usize];
        // Deterministic pseudo-random noise (no external RNG dependency).
        let mut seed: u32 = 0x1234_5678;
        for sample in &mut samples {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let unit = ((seed >> 8) as f32 / (1u32 << 24) as f32) * 2.0 - 1.0;
            *sample = unit * noise;
        }
        for &(click_index, start_s) in clicks {
            let start = (start_s * rate as f64).round() as usize;
            let invert = click_index % 2 == 1;
            for (offset, &value) in template.iter().enumerate() {
                if let Some(sample) = samples.get_mut(start + offset) {
                    let value = value as f32 * if invert { -1.0 } else { 1.0 };
                    *sample += value;
                }
            }
        }
        samples
    }

    #[test]
    fn chirp_template_is_short_band_limited_and_quiet_at_edges() {
        let template = click_template(SAMPLE_RATE);
        assert_eq!(template.len(), 720);
        assert!(template.first().unwrap().abs() < 1e-9);
        assert!(template.last().unwrap().abs() < 1e-9);
        let peak = template.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        assert!((peak - CLICK_AMPLITUDE).abs() < 0.01);
    }

    #[test]
    fn detects_delayed_clicks_even_with_noise_and_inverted_polarity() {
        let template = click_template(SAMPLE_RATE);
        let expected_times = [0.55, 0.98, 1.41, 1.84, 2.27, 2.70];
        let clicks: Vec<(usize, f64)> = expected_times
            .iter()
            .enumerate()
            .map(|(index, &time)| (index, time))
            .collect();
        let samples = synthetic_recording(SAMPLE_RATE, &template, &clicks, 3.2, 0.005);
        let arrivals = detect_clicks(&samples, SAMPLE_RATE, expected_times.len()).unwrap();
        assert_eq!(arrivals.len(), expected_times.len());
        for (actual, expected) in arrivals.iter().zip(expected_times.iter()) {
            assert!(
                (actual - expected).abs() < 0.003,
                "actual {actual} expected {expected}"
            );
        }
    }

    #[test]
    fn recommends_delays_from_relative_arrival_gaps_and_caps_them() {
        let targets = targets(&[
            ("Fast wired", "alsa_output.a"),
            ("Middle BT", "bluez_output.b"),
            ("Slow BT", "bluez_output.c"),
        ]);
        let result = summarize(&targets, &[100.0, 140.0, 150.0]).unwrap();
        assert_eq!(result[0].suggested_delay_ms, 50);
        assert_eq!(result[1].suggested_delay_ms, 10);
        assert_eq!(result[2].suggested_delay_ms, 0);
        assert!((result[0].gap_ms - 50.0).abs() < 1e-9);
        assert!(!result[0].clipped);

        let capped = summarize(&targets, &[0.0, 300.0, 800.0]).unwrap();
        assert_eq!(capped[0].suggested_delay_ms, MAX_DELAY_MS);
        assert!(capped[0].clipped);
        assert_eq!(capped[1].suggested_delay_ms, 500);
        assert!(!capped[1].clipped);
        assert_eq!(capped[2].suggested_delay_ms, 0);

        // Rounding to the 5 ms UI step.
        let rounded = summarize(&targets, &[100.0, 100.0, 112.0]).unwrap();
        assert_eq!(rounded[0].suggested_delay_ms, 10);
        assert_eq!(rounded[1].suggested_delay_ms, 10);

        // Absurd gaps still cap safely without overflowing the delay math.
        let huge = summarize(&targets, &[0.0, 100.0, 1.0e9]).unwrap();
        assert_eq!(huge[0].suggested_delay_ms, MAX_DELAY_MS);
        assert!(huge[0].clipped);
        assert_eq!(huge[2].suggested_delay_ms, 0);
    }

    #[test]
    fn analyze_recording_uses_median_of_repeated_clicks() {
        let targets = targets(&[("A", "sink.a"), ("B", "sink.b")]);
        let template = click_template(SAMPLE_RATE);
        let write_spacing = 0.45;
        let events = vec![
            (0, 0.10),
            (0, 0.10 + write_spacing),
            (0, 0.10 + 2.0 * write_spacing),
            (1, 0.10 + 3.0 * write_spacing),
            (1, 0.10 + 4.0 * write_spacing),
            (1, 0.10 + 5.0 * write_spacing),
        ];
        // A's clicks arrive +300 ms after write plus small jitter; B arrives
        // +380 ms (80 ms slower). Template index 2/3/4/5 reverses polarity on
        // odd clicks to exercise absolute correlation.
        let metric_a = 0.300;
        let metric_b = 0.380;
        let clicks: Vec<(usize, f64)> = events
            .iter()
            .enumerate()
            .map(|(index, (target, write))| {
                let metric = if *target == 0 { metric_a } else { metric_b };
                // sorted synthetic recording has earlier event order; keep
                // arrival order chronological (they don't overlap here).
                (index, write + metric)
            })
            .collect();
        let samples = synthetic_recording(SAMPLE_RATE, &template, &clicks, 4.0, 0.004);
        let result = analyze_recording(&samples, SAMPLE_RATE, &targets, &events).unwrap();
        assert_eq!(result[0].id, "l1");
        assert_eq!(result[0].suggested_delay_ms, 80);
        assert_eq!(result[1].suggested_delay_ms, 0);
    }

    #[test]
    fn inconsistent_or_missing_clicks_are_rejected() {
        let targets = targets(&[("A", "sink.a"), ("B", "sink.b")]);
        let source = audit_sources();
        assert_eq!(source.len(), 2);
        // Not enough clicks in the recording.
        let silence = vec![0.0f32; SAMPLE_RATE as usize * 2];
        assert!(
            analyze_recording(&silence, SAMPLE_RATE, &targets, &[(0, 0.05), (1, 0.50)]).is_err()
        );

        let bad_metrics = summarize(&targets, &[10.0]);
        assert!(bad_metrics.is_err());
        assert!(summarize(&[], &[]).is_err());
    }

    #[test]
    fn rejects_inconsistent_clicks_for_one_target() {
        let targets = targets(&[("A", "sink.a"), ("B", "sink.b")]);
        let template = click_template(SAMPLE_RATE);
        let spacing = 0.45;
        let events = vec![
            (0, 0.10),
            (0, 0.10 + spacing),
            (0, 0.10 + 2.0 * spacing),
            (1, 0.10 + 3.0 * spacing),
            (1, 0.10 + 4.0 * spacing),
            (1, 0.10 + 5.0 * spacing),
        ];
        // Target A's third click arrives 100 ms late; the spread exceeds the
        // 50 ms jitter limit and must be reported instead of guessed.
        let metrics = [0.300, 0.300, 0.400, 0.380, 0.380, 0.380];
        let clicks: Vec<(usize, f64)> = events
            .iter()
            .zip(metrics.iter())
            .enumerate()
            .map(|(index, ((_, write), metric))| (index, write + metric))
            .collect();
        let samples = synthetic_recording(SAMPLE_RATE, &template, &clicks, 4.2, 0.004);
        let error = analyze_recording(&samples, SAMPLE_RATE, &targets, &events).unwrap_err();
        assert!(
            format!("{error:#}").contains("arrived inconsistently"),
            "unexpected error: {error:#}"
        );
    }

    #[test]
    fn decodes_stereo_pcm_without_i16_overflow() {
        let mut bytes = Vec::new();
        for (left, right) in [(32767i16, 32767i16), (-32768, -32768), (16384, -16384)] {
            bytes.extend_from_slice(&left.to_le_bytes());
            bytes.extend_from_slice(&right.to_le_bytes());
        }
        let decoded = decode_pcm(&bytes);
        assert_eq!(decoded.len(), 3);
        assert!((decoded[0] - 32767.0 / 32768.0).abs() < 1e-6);
        assert!((decoded[1] + 1.0).abs() < 1e-6);
        assert!(decoded[2].abs() < 1e-6);
    }

    #[test]
    fn duplicate_source_descriptions_are_disambiguated() {
        let sources = vec![
            CaptureSource {
                name: "alsa_input.usb-a".to_string(),
                description: "USB Audio".to_string(),
                is_monitor: false,
            },
            CaptureSource {
                name: "alsa_input.usb-b".to_string(),
                description: "USB Audio".to_string(),
                is_monitor: false,
            },
            CaptureSource {
                name: "alsa_output.speaker.monitor".to_string(),
                description: "Built-in Audio".to_string(),
                is_monitor: true,
            },
        ];
        let labels = source_labels(&sources);
        assert!(labels[0].contains("alsa_input.usb-a"));
        assert!(labels[1].contains("alsa_input.usb-b"));
        assert_ne!(labels[0], labels[1]);
        assert_eq!(labels[2], "Built-in Audio (monitor / loopback)");
    }

    #[test]
    fn listeners_sharing_a_sink_get_one_measurement() {
        let targets = vec![
            MeasureTarget {
                id: "a".to_string(),
                name: "Milad".to_string(),
                sink: "bluez_output.one".to_string(),
            },
            MeasureTarget {
                id: "b".to_string(),
                name: "Guest".to_string(),
                sink: "bluez_output.two".to_string(),
            },
            MeasureTarget {
                id: "c".to_string(),
                name: "Extra".to_string(),
                sink: "bluez_output.one".to_string(),
            },
        ];
        let unique = dedupe_targets(&targets);
        assert_eq!(unique.len(), 2);
        let results = vec![
            MeasuredTarget {
                id: "a".to_string(),
                name: "Milad".to_string(),
                gap_ms: 20.0,
                suggested_delay_ms: 20,
                clipped: false,
            },
            MeasuredTarget {
                id: "b".to_string(),
                name: "Guest".to_string(),
                gap_ms: 0.0,
                suggested_delay_ms: 0,
                clipped: false,
            },
        ];
        let expanded = expand_results(&targets, &unique, &results).unwrap();
        assert_eq!(expanded.len(), 3);
        assert_eq!(expanded[0].suggested_delay_ms, 20);
        assert_eq!(expanded[1].suggested_delay_ms, 0);
        assert_eq!(expanded[2].id, "c");
        assert_eq!(expanded[2].suggested_delay_ms, 20);
        assert_eq!(expanded[2].name, "Extra");
    }

    #[test]
    fn stalled_player_write_can_be_cancelled() {
        let mut command = Command::new("sleep");
        command
            .arg("30")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_child(&mut command);
        let player = Player::spawn(&mut command, "test player").unwrap();
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let setter = {
            let cancel = std::sync::Arc::clone(&cancel);
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(150));
                cancel.store(true, Ordering::Relaxed);
            })
        };
        let packet = vec![0u8; 256 * 1024];
        let started = Instant::now();
        let error = player.write_packet(&packet, &cancel).unwrap_err();
        assert!(format!("{error:#}").contains("Measurement cancelled"));
        assert!(started.elapsed() < Duration::from_secs(3));
        setter.join().unwrap();
        drop(player);
    }

    fn audit_sources() -> Vec<CaptureSource> {
        let text = "Source #1\n\tName: mic\n\tDescription: Mic\n\nSource #2\n\tName: loop.monitor\n\tDescription: Loop\n\tMonitor of Sink: loop\n";
        parse_sources(text)
            .into_iter()
            .map(|source| CaptureSource {
                name: source.name,
                description: source.description,
                is_monitor: source.is_monitor,
            })
            .collect()
    }
}
