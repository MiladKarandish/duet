# Duet — design & plan

> Movie nights for two — or up to four — on Linux. One PC, one pair of
> headphones per person, separate volume, properly in sync, and a UI that feels
> at home on the desktop.

This document is the working plan for **Duet**. It describes the problem, the
audio architecture we verified on real hardware, the UX we are aiming for, and
how the work is staged.

---

## 1. What we are solving

Watching a movie with someone on one PC usually means one of:

- one pair of headphones / a splitter cable (one shared volume, tangled wires),
- speakers (wakes the house, poor quality),
- a Windows-only app like PairPlay.

The previous home-grown setup was a static PipeWire `combine-stream` sink
(`both_headphones`) with two Bluetooth headphones behind it. It worked, but:

- one volume for both listeners,
- no delay compensation between the two headphones,
- no help with A/V lip-sync (both Bluetooth paths are late vs. the video),
- no visibility into which codec/profile each headset is using,
- hard-coded device MACs in a config file, manual reconnects/relinking after
  every WirePlumber restart,
- no UI, no profiles, no test signal, no way to see what is going on.

Duet replaces that with a live, self-healing session managed by a proper app.

### Target hardware (what we verify against)

- Ubuntu 26.04, GNOME (Wayland), PipeWire 1.6.x, WirePlumber 0.5.x
- TP-Link UB500 Bluetooth adapter, two Soundcore headphones
  (Space One: LDAC; Life Note 3i: SBC) — a shared adapter with mixed codecs
- Any other PipeWire output (wired/USB DAC, built-in analog, HDMI) also works.

### Bluetooth reality check (measured/known for this setup)

- Two A2DP links on one adapter share airtime. Stable combination here:
  **Space One = LDAC (auto, 48 kHz), Life Note 3i = plain SBC (48 kHz)**.
- Forcing LDAC HQ/96 kHz or SBC-XQ on the second headset causes dropouts.
- Both headsets cannot use SBC/SBC-XQ simultaneously on BlueZ
  (`endpoint .../A2DPSource/sbc in use`).
- WirePlumber may bring a headset up in HFP (`headset-head-unit`); playback
  quality collapses to phone-call quality. Duet must surface this loudly.
- Never autoswitch to HFP when an app opens the mic
  (`bluetooth.autoswitch-to-headset-profile = false`).

These facts inform the **quality diagnostics** in the app; the app itself
stays device-agnostic.

---

## 2. Design principles

1. **Native PipeWire, no config-file surgery.** A session is created at runtime
   and torn down cleanly. We never edit `~/.config/pipewire` or ask the user to
   restart services.
2. **Own the mix only while it is active.** On start, Duet becomes the default
   sink and adopts playing streams. On stop, it puts things back the way they
   were.
3. **Never lose system audio.** A crash or `SIGKILL` of the UI must be
   recoverable (`duet stop` / next launch cleans up stale Duet objects).
4. **The engine is headless and testable.** UI and CLI are thin clients of the
   same core. Audio operations are abstracted behind a trait so the engine can
   be tested without touching real devices.
5. **Measure, don't guess.** Every runtime decision (which stream belongs to
   listener A, is the loopback alive, is the device back) is verified against
   PipeWire state, not assumed.
6. **Quietly excellent defaults, depth on demand.** A good default session in
   one click; delay, lip-sync, codecs and diagnostics one level down.

---

## 3. Session audio graph

```
  movie player / browser / anything
                 │
                 ▼
      ┌───────────────────────┐         virtual null sink: "Duet Movie Night"
      │  duet_mix (.monitor)  │         (owned by the session, not a config file)
      └───────────┬───────────┘
                  │
        ┌─────────┴──────────┐
        ▼                    ▼
  pw-loopback A        pw-loopback B            per-listener delay applied here
  (delay 0 ms)         (delay 150 ms)           (pw-loopback --delay, seconds)
        │                    │
        ▼                    ▼
  Space One (LDAC)     Life Note 3i (SBC)        hardware sinks
```

| Piece | Mechanism | Notes |
|---|---|---|
| Mix sink | `pw-cli create-node adapter` → `support.null-audio-sink`, `object.linger=true`, 48 kHz stereo, description `Duet Movie Night`, name `duet_mix` | Created at session start, destroyed with `pw-cli destroy <id>` on stop. |
| Per-listener path | `pw-loopback --name=duet_<id> --capture=duet_mix --capture-props={"stream.capture.sink":true} --playback=<device-sink> --delay <sec>` | One child process per listener. `stream.capture.sink=true` makes the mix sink capture as a sink monitor. Playback stream appears as `output.duet_<id>`. |
| Per-listener volume / mute | Loopback playback stream volume via `pactl set-sink-input-volume` / `set-sink-input-mute` (looked up by `node.name = output.duet_<id>`) | Independent of device volume; device volume/hardware buttons stay untouched. |
| Master volume | `duet_mix` sink volume | Media keys while Duet is default sink scale the whole session. |
| Default sink | `pactl set-default-sink duet_mix`; remember previous default; restore on stop only if we still own it | |
| Stream adoption | `pactl move-sink-input` for streams currently playing → `duet_mix`; on stop move streams still on `duet_mix` back to the restored default | |
| Per-listener delay | `pw-loopback --delay` (float seconds), 0–600 ms in UI | Changing delay restarts only that listener's loopback (~100 ms gap). |
| Health | Worker tick (~1.5 s) verifies devices, loopback process alive, playback stream present on the right sink | Auto-respawn when a headphone reconnects; UI shows "waiting for …". |
| Test tone | Generated WAV played with `pw-play --target duet_mix` | Identical clicks through every path — tune relative delay by ear. |
| Stale cleanup | Find loopback processes by `--name duet_*`, destroy `duet_mix`, move orphaned streams | `duet stop`, or automatically on next start. |

### Why not `module-combine-sink` / `combine-stream` for the core?

- Shared volume, no per-listener delay control, and Bluetooth latency
  compensation is poor. That is exactly the old setup's limitation.
- A null sink + per-listener loopbacks gives independent gain, delay, and the
  freedom to add per-listener EQ later in the same chain.

### Sync model

- **Relative sync (headphone vs. headphone):** the faster path gets a delay so
  every listener hears the same sample at the same time. Test tone +
  per-listener Delay slider. Calibration persists per profile.
- **Absolute A/V sync (Bluetooth paths are late vs. video):** PipeWire can only
  add delay, not remove it. Duet reads the transport latency headsets report
  over BlueZ (AVDTP `Delay`, via `busctl`), adds each listener's sync delay,
  and takes the slowest path as the player offset. The **Lip Sync…** dialog
  shows the per-listener totals, copies the mpv `--audio-delay=-<seconds>`
  command, and can launch a movie in mpv with that offset applied; it also
  gives the VLC Track Synchronization value. When no latency is reported for a
  Bluetooth output, Duet assumes 150 ms and says so. The **Calibrate Sync…**
  wizard adds a by-ear flash-&-click calibration against each listener's own
  delay slider. **Measure Latency…** adds a relative microphone/loopback
  measurement: a persistent playback stream is moved across each assigned
  headphone sink while short linear-chirp clicks are recorded from a chosen
  input source; normalized matched filtering locates each chirp, and median
  arrival gaps produce recommended per-listener delays (5 ms steps, capped at
  600 ms). Microphone/capture/playback constants cancel out, so this improves
  relative sync; absolute audio-vs-picture offset still comes from reported
  link latency, Lip Sync trim and the by-ear wizard.
- **Drift:** PipeWire resamples non-clock-driving sinks to the graph clock;
  loopback delay stays constant. A "re-sync" action restarts the loopbacks if
  drift is ever audible.

---

## 4. Configuration & profiles

`~/.config/duet/config.json` (XDG respected), human-readable and hand-editable:

```json
{
  "version": 1,
  "active_profile": "movie-night",
  "profiles": [
    {
      "id": "movie-night",
      "name": "Movie Night",
      "listeners": [
        { "id": "a", "name": "Listener A", "device": "bluez_output...", "volume": 70, "delay_ms": 0, "muted": false },
        { "id": "b", "name": "Listener B", "device": "bluez_output...", "volume": 60, "delay_ms": 140, "muted": false }
      ],
      "use_as_default_sink": true
    }
  ],
  "hands_off": {
    "start_at_login": false,
    "close_to_background": false,
    "auto_session": false,
    "tray_icon": false,
    "global_shortcuts": false
  }
}
```

- The engine supports N listeners; the UI supports up to four listeners per
  profile, in a responsive 2×2 grid with **Add listener** and a per-card remove
  button (auto-picks a spare connected Bluetooth headphone; changes apply live
  and persist in the profile).
- Profiles are copy-on-write: edits are saved immediately (debounced), switching
  profiles while running reconciles devices/volumes/delays live.
- A listener's device is stored by PipeWire sink name; if disconnected the
  profile is kept and the engine waits for it to come back (no MAC hard-coding
  in code; the device picker shows all real outputs).

---

## 5. UI/UX (GTK4 + libadwaita)

A single calm window, native GNOME look:

- **Header / hero:** app name, profile picker, and one big primary action:
  `Start Movie Night` ↔ `End Movie Night` (suggested-action / destructive
  style) with a live status line ("All headphones ready" / "Waiting for
  Life Note 3i…").
- **Listener cards** (up to four, two columns per row, responsive):
  - identity dot + editable name,
  - device dropdown (all real outputs; Bluetooth devices labelled with icon
    and codec badge),
  - big volume slider + mute button,
  - delay control (slider + numeric ms, fine ±5 ms steppers),
  - live status: `Connected · LDAC · 48 kHz · a2dp-sink` or warning pill
    (`Headset mode (HFP) — playback quality is reduced`, `Disconnected`).
- **Sound check:** `Play test tone` (shared ticks through both headsets) and
  the menu's **Lip Sync…** dialog (per-listener link + sync totals,
  recommended player offset, copy mpv command, open movie in mpv).
- **Latency hint:** each Bluetooth card shows the reported link latency
  (`Reported Bluetooth latency: ~150 ms`) when the headset provides it.
- **Quality tips:** contextual `AdwBanner`/toast for HFP, missing device,
  non-48 kHz rate, or shared-adapter mismatch.
- **Menu:** New / Rename / Delete Profile, Play Movie on All Headphones…,
  Playing Apps…, Phone Remote…, Re-sync Audio, Lip Sync…, Calibrate Sync…,
  Measure Latency…, Hands-off Movie Night…, About, Quit Duet. Closing the
  window ends an active session cleanly, or hides Duet when background mode is
  enabled.
- **Hands-off Movie Night…** dialog: saved switches for **Start Duet at
  login** (XDG autostart entry launching `duet --background`), **Keep running
  in the background** (window close hides; Quit Duet exits), and **Auto-start
  with headphones** (start when every assigned headphone is connected, end an
  auto-managed session after a five-second disconnect grace, start from a
  headphone-disconnect/reconnect or manual re-arm after a manual End Movie
  Night). Shows live readiness reasons and any autostart write error. Optional
  desktop-integration switches add a best-effort StatusNotifier tray icon and
  XDG-portal global shortcuts (`tray_icon`, `global_shortcuts`).
- **Icons/art:** custom app icon (two overlapping headphone arcs forming a
  duet mark), monochrome symbolic icon used for the tray indicator.
- Dark/light follow the system Adwaita theme; no custom chrome. Keyboard
  accessible, sensible labels, no tiny hit targets.

Visual verification: screenshots live in `screenshots/`.

---

## 6. CLI

The same binary exposes headless commands (great for scripts and debugging):

```
duet                     # launch the GUI
duet --demo              # GUI with two simulated headphones (no audio touched)
duet --background        # launch hidden (login autostart)
duet FILE                # start Movie Night if needed and play FILE in mpv
duet play FILE           # same, as a subcommand
duet start [--headless]  # GUI that starts immediately, or foreground daemon
duet devices             # list outputs (codec/profile/rate/state)
duet status              # what is playing where; listeners; delays; health
duet stop                # stop a running session / clean stale Duet state
duet doctor              # environment & quality checks
duet tone                # play the sync test tone once
duet lip-sync            # reported link latencies + recommended player offset
```

---

## 7. Code layout

```
src/
  main.rs            entry point: GUI by default, CLI subcommands otherwise
  lib.rs             re-exports
  model.rs           Listener, Profile, AppConfig, DeviceInfo, quality warnings
  config.rs          load/save (atomic), XDG paths
  runtime.rs         session record for crash recovery and `duet stop`
  bluez.rs           BlueZ transport latency reader (busctl JSON) + fallbacks
  qr.rs              dependency-free QR encoder (version 5-M) for remote links
  media.rs           shared pause/resume: Duet-launched mpv IPC + MPRIS (busctl)
  remote.rs          opt-in LAN phone remote: token HTTP server, JSON API
  remote/app.html    embedded mobile control page (no external assets)
  demo.rs            two simulated headphones for `duet --demo`
  audio/
    mod.rs           AudioBackend trait + shared types
    parse.rs         pure parsers for pactl output (fixture-based tests)
    pipewire.rs      real backend: pactl, pw-cli, pw-dump, pw-loopback, pw-play, /proc
    mock.rs          in-memory backend for engine tests and demo mode
  engine.rs          session state machine: start/stop/reconcile/health
  hands_off.rs       XDG autostart entry + AutoSession headphone lifecycle
  measure.rs         chirp measurement (pacat/parec), matched filter, delays
  tone.rs            WAV generator (sync ticks)
  worker.rs          engine worker thread; command channel + snapshot channel
  ui/                GTK4/libadwaita front-end (window, listener cards, dialogs, CSS)
  ui/calibrate.rs    flash-&-click sync calibration wizard
  ui/measure_ui.rs   microphone/loopback latency measurement dialog
  ui/hands_off_ui.rs Hands-off Movie Night settings dialog
  ui/style.css       small custom CSS layer on top of Adwaita
  ui/tray.rs         best-effort StatusNotifierItem + DBusMenu tray icon
  ui/shortcuts.rs    best-effort XDG GlobalShortcuts portal client
  cli.rs             CLI rendering + command handlers
data/                .desktop, app icon, AppStream metainfo
scripts/             install.sh, package.sh, smoke-test.sh
```

Dependencies kept lean and deliberate: `serde`, `serde_json`, `clap`,
`anyhow`, `libc`, `ctrlc`, `gtk4`, `libadwaita`, `async-channel`.

---

## 8. Roadmap & status (as of 2026-12-28)

### Phase 0 — Foundation ✅
- [x] Repo, design doc, license, workspace
- [x] CI workflow (fmt, clippy -D warnings, tests, release build on Ubuntu with GTK dev packages)

### Phase 1 — Engine + CLI ✅ (v0.1)
- [x] `model`, `config` (profiles, sane defaults, atomic save, normalize)
- [x] `pactl` parsers with realistic fixtures
- [x] `PipeWireBackend`: devices/cards, streams, null mix sink via `pw-cli`,
      loopbacks with `--delay`, per-stream volume/mute, default sink, adoption
      and hand-back of playing streams, stale cleanup, owner-aware `duet stop`
- [x] `SessionEngine`: start/stop, per-listener reconcile, delay updates,
      health/reconnect, PipeWire-restart recovery, profile switching while live,
      follows external master-volume changes (media keys) without fighting them
- [x] Auto-assign connected Bluetooth outputs on a fresh profile at first start
      (wired outputs are never auto-picked, to avoid starting on speakers)
- [x] Refuse to start when no assigned headphone is connected (the default
      output is left untouched instead of swallowing audio into an empty mix)
- [x] Inspect/fix pass: command timeouts, unique ids in normalized configs,
      owner-pid verification against pid reuse, single-instance auto-start,
      duplicate device-name disambiguation, name length caps, graceful SIGKILL
      escalation in `duet stop`, respect an externally chosen default output
- [x] Test tone generator + `pw-play`
- [x] `doctor`, `devices`, `status`, `tone`, `start --headless`, `stop`
- [x] Real-PipeWire smoke script (`scripts/smoke-test.sh`) — passing

### Phase 2 — GUI ✅ (v0.1)
- [x] GTK4/libadwaita window: hero action, master volume, profile picker,
      listener cards with device picker, quality pills, volume/mute, delay
      slider + steppers, live status, notices/warnings
- [x] Worker-thread engine bridge with adaptive polling (250 ms while
      connecting, 1.5 s otherwise)
- [x] Profile dialogs (new / rename / delete), Sync Guide, About, clean close
- [x] Local value pending-guards + trailing-edge debouncers so sliders never
      fight engine snapshots while dragging
- [x] `--demo` mode with two simulated Soundcore headphones
- [x] App icon, desktop entry, AppStream metainfo, `scripts/install.sh`
- [x] GTK-rendered screenshots (`DUET_SCREENSHOT=<path>` dev hook) → `screenshots/`
- [x] README with screenshots, Bluetooth notes and CLI reference

**Verification note.** The full session graph, per-stream volumes, delay,
default switch/restore, stream adoption, graceful stop, busy-owner stop, crash
recovery and test-tone playback were exercised against real PipeWire 1.6.2 /
WirePlumber 0.5.13 using wired outputs, and with **both real Soundcore
headphones over Bluetooth at once**:

- fresh profile auto-assigned Space One → listener A and Life Note 3i →
  listener B;
- both loopbacks went live with independent 40% stream volumes, the 3 s test
  tone played through the mix sink, and both headsets stayed connected with
  stable loopback processes over a 10 s session;
- Space One negotiated LDAC / 48 kHz / A2DP and Life Note 3i negotiated
  AAC / 48 kHz / A2DP (re-paired once to replace a stale link key); the UI
  showed both codec pill rows live;
- ending the session restored the default output with no leftover sink,
  streams or processes.

The engine logic for two paths is also covered by the mock suite; wired
outputs, Bluetooth/wired mixes and disconnect/reconnect were verified in
earlier runs.

**Lip-sync validation.** `duet devices`, `duet doctor`, `duet status` and
`duet lip-sync` were checked live with both Soundcore headsets connected:
BlueZ reported 150 ms for each transport, and the computed recommendation was
`mpv --audio-delay=-0.150`. The Lip Sync dialog was rendered in demo mode and
inspected by screenshot; the mock backend's preset 150 ms link latencies are
used there so the dialog shows the additive link + sync totals. 65 unit tests
cover the BlueZ JSON parser (active/idle/malformed transports), the delay-map
and fallback logic, and the recommendation calculation.

**Live-validation bug fixed (v0.1).** On the first real two-headphone session
there was no sound: `pw-loopback --capture=duet_mix.monitor` silently links the
capture stream to the *default source* (Space One's monitor) unless
`stream.capture.sink=true` is set, so the loopbacks never received the Duet
mix. The backend now passes
`--capture=duet_mix --capture-props={"stream.capture.sink":true}`, and the
engine verifies both capture links (mix monitor → `input.duet_*`) through
`pw-link -l`; a wrong or missing link is treated as unhealthy and the loopback
is recreated instead of being reported Active. The live path was confirmed by
recording both headphone sink monitors while a tone played through
`duet_mix`. On the same machine, the Life Note 3i's AAC profile was silent /
not streaming while the Space One ran LDAC; switching it to A2DP SBC (the
known-stable combination) resolved it, and a 150 ms delay on the faster
Life Note 3i path compensates for the LDAC headset arriving later.

### Phase 3 — Sync assistant ✅ (v0.2, except future refinements)
- [x] Read Bluetooth transport latency from BlueZ (`org.bluez.MediaTransport1`
      `Delay` via `busctl --json`), map it to outputs, show it on listener
      cards, `duet devices`, `duet doctor`, `duet status`
- [x] `recommended_audio_delay_ms`: slowest path of (reported link latency +
      per-listener sync delay), with a 150 ms fallback for unreported Bluetooth
- [x] **Lip Sync…** dialog: per-listener totals, recommended player offset,
      copy mpv command to clipboard, “Open movie in mpv…” with the computed
      `--audio-delay`, VLC instructions, wired/unknown-latency messaging
- [x] `duet lip-sync` CLI command with the same latency table and commands
- [x] Per-profile lip-sync fine tuning (`lip_sync_trim_ms`, ±1000 ms, saved
      with the profile; shown in `duet lip-sync` and `duet status`)
- [x] “Audio earlier / Audio later” 20 ms trim controls in the dialog; live
      trim of the running movie via mpv IPC socket when Duet launched mpv
- [x] “Re-sync Audio” (menu + `Ctrl+R`) restarts both loopback paths
- [x] In-app shortcuts: `Ctrl+Return` toggle session, `Ctrl+T` test tone,
      `Ctrl+L` Lip Sync dialog
- [x] **Measure Latency…** microphone/loopback relative calibration: input
      source picker (microphones first, monitors labeled), requires every
      listener's assigned headphone connected, plays a warm-up chirp and then
      three measured chirps directly to each unique headphone sink via one
      moved persistent, per-run-identified `pacat` stream, captures with
      `parec`, detects chirps by normalized matched filtering (polarity
      independent, noise tolerant) and reports each headphone's gap vs the
      slowest plus a suggested 5 ms-step Sync delay (capped at 600 ms).
      Applying replaces profile delays through the normal engine command
      queue; closing/cancelling kills `pacat`/`parec` cleanly. Pure DSP,
      parsing, recommendation and analysis tests are included.
- [x] Flash-&-click calibration wizard: full **Calibrate Sync…** dialog with
      a high-contrast flash stage and a 45-click low-latency (`pw-play
      --latency 20ms`) click track. Schedule offset derives from reported link
      latencies plus headroom (never current delays, so reruns don’t creep);
      each listener drags a 0–600 ms slider/±5 ms steppers for their own delay,
      debounced and saved through the normal engine; the player offset line
      updates live. Starts Movie Night temporarily when needed and restores it
      on close; stops/reaps the `pw-play` child when finished or closed; test
      tone stops calibration first. The 98-test suite includes track synthesis,
      stable target/feasibility edge cases, and engine start/stop/session
      cleanup.
      Live GUI test drove Start → auto-start → click process → delay save →
      offset update → close cleanup.

### Phase 4 — Depth (v0.3+)
- [x] Distribution basics: `scripts/package.sh` builds `.deb` + `.tar.gz`;
      tag-triggered GitHub release workflow attaches them
- [ ] Per-listener parametric EQ (PipeWire filter-chain + LSP) and presets
- [x] Per-app routing: **Playing Apps…** dialog lists active apps with
      switches; excluded apps are moved straight to the output Duet took over,
      new streams of excluded apps are kept out during start/reconcile, and the
      exclusion list is persisted in `Profile.excluded_apps`
- [x] Phone remote: **Phone Remote…** dialog with opt-in on/off switch and a
      QR code + copyable link per listener. Embedded mobile page controls
      that listener's volume, mute and sync delay, plus shared **Pause /
      Resume** and **Start / End Movie Night** controls. The Movie Night card
      shows live headphone readiness (`All headphones ready` / `Waiting for:
      …`), whether auto-start is enabled, and the stopped/auto-stopped state;
      Start/End is idempotent and a no-op End never sends Stop (so it cannot
      suppress Hands-off auto-start). Pause uses Duet-launched mpv's private
      IPC socket first, then MPRIS players via `busctl --user` (VLC, Firefox,
      Chrome/Chromium, Spotify, …); player state is cached briefly and the
      button disables itself when no controllable player exists.
      Local HTTP server binds an ephemeral port only while enabled; fresh
      128-bit tokens per enable are kept in memory, rotate when re-enabled,
      and are revoked when a listener is removed or the remote is switched
      off / Duet quits. Request limits: 1 KiB body, 8 KiB headers, 5 s total
      receive deadline, JSON-only POSTs, per-connection timeouts, connection
      cap, strict CSP/no-store headers. Works behind VPNs: LAN IPv4 detection
      prefers the physical adapter over tun/bridge/docker interfaces. No new
      crate dependencies (QR encoder is in `src/qr.rs`).
- [ ] Per-listener parametric EQ — considered and intentionally skipped;
      generic EQ apps already cover it. Focus stays on Duet-specific features.
- [x] Up to four listeners: **Add listener** in the Listeners header and a
      remove icon per card (hidden when only one listener remains). Cards use
      the next free A–D letter/color, a responsive 2×2 grid, and persist in
      the profile. Adding while a session runs creates that listener's loopback
      immediately and auto-assigns a spare connected Bluetooth headphone;
      removing stops only that loopback. Start/card/test-tone/remote/lip-sync
      paths are multi-listener aware; copy no longer says "both". Tests cover
      4 independent live paths, live add/remove with persistence and device
      reassignment, the 4-listener limit, last-listener protection, and the
      slowest-of-4 lip-sync recommendation.
- [x] Hands-off Movie Night: **Play Movie on All Headphones…** (file picker
      or `duet FILE` / `duet play FILE` / desktop "Open With Duet") starts
      Movie Night if needed and launches mpv with the computed lip-sync offset
      and Duet's private IPC socket; choosing another movie switches the
      existing mpv via IPC instead of stacking players. Ending Movie Night or
      quitting closes Duet's mpv so no audio leaks to the restored output.
      **Hands-off Movie Night…** persists `AppConfig.hands_off`
      (`start_at_login`, `close_to_background`, `auto_session`): XDG autostart
      entry (`duet --background`), background close hides while session/remote/
      movie keep running (menu **Quit Duet** exits), and AutoSession starts
      when every assigned headphone is connected, ends after a 5 s disconnect
      grace, respects a manual End Movie Night until reconnect/re-arm, leaves
      manual partial sessions alone until all headphones are ready, and never
      stops a running session when switched off. Single-instance GApplication
      `HANDLES_OPEN` forwards files and re-presents a hidden window. Settings
      dialog shows live readiness and autostart errors. Live-verified on a
      temporary config with the built-in analog sink (Bluetooth/BlueZ was
      offline): background launch stayed hidden and auto-started, second
      launch re-presented, close hid and kept the session, End stopped and
      stayed stopped, switching auto-session off left the session running,
      SIGTERM cleaned up session/mpv/record, fresh and forwarded movie opens
      launched mpv with `--audio-delay=-0.120` from the profile trim, reused
      one mpv for a quoted filename, and closed mpv on End Movie Night.
      Worker integration tests cover persisted settings, auto-start, manual
      stop suppression, and the no-autostart-file demo guard. The engine
      worker is spawned only after GApplication activates the primary
      instance, so a secondary `duet` invocation that merely forwards
      activate/open never ticks the engine or auto-starts a session; this was
      also re-verified live by reopening a hidden window after a manual End
      Movie Night (default output and loopbacks stayed untouched) and by
      requesting a movie while a stop was in flight (it played once the new
      session came up). A transient auto-start failure is retried after a
      quiet delay rather than disabling auto-start until the next reconnect,
      and the worker sends its first snapshot before the initial auto-start so
      the window appears immediately.
- [x] Optional desktop integration (best-effort): **Show a tray icon when
      supported** registers a StatusNotifierItem with icon, activation and a
      small DBusMenu (Show Duet / Start-End Movie Night / Quit Duet) only when
      `org.kde.StatusNotifierWatcher` is present; **Global keyboard shortcuts
      (experimental)** creates an XDG portal GlobalShortcuts session and binds
      `toggle-session` (`CTRL+ALT+m`) and `test-tone` (`CTRL+ALT+SHIFT+t`) with
      a GNOME permission prompt. Both are opt-in switches in the Hands-off
      dialog, persisted in `hands_off`; unavailable services report an error
      and turn the switch back off. Live-verified: tray registration/menu and
      Show/Start/End/Quit actions; portal bind + permission dialog; real key
      injection (`Ctrl+Alt+M`, `Ctrl+Alt+Shift+T`) toggled the live session and
      started the test tone; toggles start/stop services and close portal
      sessions cleanly. Test-created GNOME shortcut registration was removed
      after verification.
- [ ] systemd user service (XDG autostart already covers login; optional)
- [ ] Cross-PC "second listener over Wi-Fi" (Snapcast integration)
- [ ] Voice effects for the mic (separate subsystem, later)

**Phone remote validation.** Unit tests cover QR encoding (geometry, RS
divisibility, capacity), token lifecycle, HTTP routing, state updates, request
rejection (bad token, wrong method/content type, malformed/out-of-range JSON,
oversized bodies, missing Content-Length), listener add/remove, and socket
shutdown; the generated QR symbols were also decoded independently with
`zxing-cpp` (including cropped straight from the rendered dialog screenshot).
An end-to-end run against real PipeWire (temporary config, Space One active)
drove volume 70→42, mute on/off and sync delay 0→30 ms through the HTTP API,
confirmed the loopback restarted with `--delay=0.030`, and confirmed the state
round-trip. The mobile page was then exercised in headless Chrome at phone
size (buttons, mute and slider update the live engine; visuals checked).

Multi-listener support was verified with the mock audio backend (4 paths with
independent volumes/mutes/delays, resync, live add/remove, 4-listener cap) and
in an isolated `--demo` window (2- and 4-card 2×2 layouts); a temporary live
session also ran 3 real outputs at once (Space One + HDMI + analog, with
independent volumes, mute and delays); 98 unit tests pass (96 without GUI).
Real 3–4 headset testing is limited by hardware: the test machine has one
Bluetooth adapter, and 3–4 simultaneous A2DP links on one adapter are not a
supported/stable configuration (see README hardware note); wired outputs can
fill those slots.

Pause/resume was verified separately: a temporary MPRIS `Playing` player on
the session bus was discovered as `Fake Cinema Player`, paused and resumed by
both listener tokens, and disappeared cleanly (button disabled, POST → 409)
when killed; a real idle `mpv --input-ipc-server=…` was discovered as `mpv`
and the API toggled its actual `pause` property (`false` ↔ `true`). The phone
page was driven in headless Chrome through Pause → Resume and the player-exit
case. Added 5 unit tests (mpv IPC fake socket, MPRIS JSON fixtures, name
cleanup, pause endpoint scoping/errors, no-player state); 90 tests total.

Phone-remote hands-off controls were added and tested: the state endpoint now
reports `ready`, `waiting_for`, `can_start` and `auto_session`, and
`POST /api/<token>/session` with `{ "running": true|false }` starts or ends
Movie Night for any valid listener token. The endpoint is idempotent; a
redundant Start/End sends no command, End while already stopped never sends
Stop (so it cannot suppress Hands-off auto-start), Start without any connected
assigned headphone returns 409, and a closed command channel returns 503. The
phone page adds a Movie Night card with readiness, live/off state, Start/End
button and auto-start explanation, driven from the same state polling.
Live-verified with both real Bluetooth headphones on a temporary low-volume
profile: readiness showed `All headphones ready`; End from listener B stopped
the session in 0.5 s and it stayed stopped with auto-start armed; Start from
listener A re-started it in 0.7 s; headless Chrome showed the live card and
CDP-driven End/Start clicks updated the real engine and UI; disconnecting Life
Note 3i showed `Waiting for: Life Note 3i's headphone` with the auto-start note
and reconnecting auto-restarted the session. The phone and remote-dialog
screenshots were refreshed; the real config and volumes were untouched.

**Measured latency validation.** Unit tests cover source parsing (mic vs
monitor), chirp synthesis, noise/inverted-polarity chirp detection, median
analysis of repeated clicks, recommendation rounding/capping, stereo PCM
decoding, duplicate source/sink handling, stalled-player cancellation and
rejection of missing/inconsistent clicks. A live end-to-end run used two virtual output
sinks—Fast Path direct and Slow Path routed through a `pw-loopback` with an
artificial **120 ms** delay—and `measure_mix.monitor` as the input. The
dialog measured **123 ms** earlier and recommended **125 ms** (nearest 5 ms)
for Fast Path and 0 ms for Slow Path; Apply delays wrote those values into the
temporary profile. Closing the dialog mid-measurement killed `pacat`/`parec`
and left the app running. Virtual sinks/loopbacks and the temporary config
were removed afterwards; the real profile and audio defaults were untouched.
Relevant `pacat`/`parec` source paths were also verified (microphone sources
sort before monitors; monitors are labeled as software-path-only).

**Desktop integration validation.** Tray service registered with the live
`org.kde.StatusNotifierWatcher`, exposed all SNI properties, returned a valid
DBusMenu layout (`Show Duet`, `Start / End Movie Night`, `Quit Duet`), showed
a hidden background window on Activate, toggled a real Bluetooth session from
the menu, and quit cleanly. Global shortcuts bound through
`org.freedesktop.portal.GlobalShortcuts`; GNOME displayed its **Add Keyboard
Shortcuts** dialog and stored both shortcuts prominently; injected
`Ctrl+Alt+M` toggled the session in ~0.1–0.3 s and `Ctrl+Alt+Shift+T` spawned
the test-tone `pw-play`. Declining the permission dialog reverted
`global_shortcuts` to false and showed the error in the Hands-off dialog;
re-enabling re-bound the keys. Hands-off dialog switches started/stopped both
services, saved `tray_icon`/`global_shortcuts`, and closed the portal session
on disable. The temporary GNOME shortcut registration and temp profiles were
cleaned up afterwards; the real profile/volumes and default audio state were
untouched.

**Hands-off Movie Night validation.** The 128-test suite (122 without the
GUI) includes `hands_off` unit tests for readiness/reasons, auto-start,
transient-failure retry, disconnect grace + reconnect, manual-stop
suppression/re-arm, partial-session hand-off, disabling while running,
autostart content/quoting/atomic write/removal/unsafe-path rejection, config
round-trip and legacy defaults, and two worker integration tests for persisted
settings and the auto-session lifecycle. `desktop-file-validate` passes the
updated desktop entry (`Exec=duet %f`, video MIME types); the autostart entry
was written and validated in an isolated `XDG_CONFIG_HOME` (including a
binary path with a space) and the user's real config was untouched. Live
runs also covered a real fake-sink disconnect/reconnect auto-stop/restart
cycle, launching a movie through the installed desktop entry via `gio
launch`, the menu's Quit Duet path, and relative/hyphenated movie paths.

## 9. Testing & verification

- **Unit:** parsers (recorded real `pactl` output), config round-trip, engine
  decisions with `MockBackend`, WAV header/sample correctness, warning rules.
- **Real-device smoke (manual / scripted):** start session, assert nodes and
  links via `pw-dump`/`pactl`, play a file, change volumes/delays, stop, assert
  complete cleanup and restored default sink.
- **UI:** launch under the session (or Xvfb in CI where feasible), GNOME
  screenshot for visual review, check states via scripted flows.
- **CI:** `cargo fmt --check`, `cargo clippy -D warnings`, `cargo test` (GUI
  and `--no-default-features`), `cargo build --release` on Ubuntu 24.04 with
  `libgtk-4-dev`, `libadwaita-1-dev`.

---

## 10. Known risks

| Risk | Mitigation |
|---|---|
| Bluetooth latency/drift varies per headset/firmware | Manual per-listener delay + test tone; calibration persists; re-sync action; measured lip-sync assistant in v0.2. |
| Shared adapter bandwidth / codec conflicts | Surface active codec/profile per device; docs & `doctor` explain the stable LDAC+SBC combo; never force codecs behind the user's back. |
| WirePlumber restarts / headset reconnect races | Health tick detects and respawns loopbacks; profiles keep intent; `duet stop` cleans stale state. |
| HFP autoswitch ruins quality | Diagnostics flag `headset-head-unit`; `doctor` recommends the WirePlumber setting. |
| DRM streaming (browsers) capped at 720p on Linux | Documented; lip-sync helper prefers mpv/VLC; local files give the best quality. |
| PipeWire version differences across distros | Baseline PipeWire 1.2+/WirePlumber 0.5+; feature-detect `pw-loopback --delay`; clear error messages. |
