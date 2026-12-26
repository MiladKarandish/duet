# Duet

[![CI](https://github.com/MiladKarandish/duet/actions/workflows/ci.yml/badge.svg)](https://github.com/MiladKarandish/duet/actions/workflows/ci.yml)

**Movie nights for two on Linux.** One PC, two pairs of headphones, separate
volume for each person, and in-sync playback — built natively on PipeWire with
a calm GTK4 / libadwaita interface.

<p align="center">
  <img src="screenshots/main.png" alt="Duet while a Movie Night session is running" width="820">
</p>

## Features

- **One click to share audio** — a live "Duet Movie Night" virtual output that
  every app (browser, mpv, VLC, games) plays into. It becomes the default output
  while the session runs and disappears cleanly afterwards.
- **Separate volume & mute per listener** — each headset keeps its own level,
  independent of the other listener and of the device volume. A master volume
  (the virtual output) stays on your media keys, and the app follows changes made
  with them.
- **Per-listener sync delay** — compensate for one path running ahead (wired +
  Bluetooth, LDAC + SBC, …) with millisecond control and ±5 ms steppers.
- **Test tone** — four identical ticks through both paths; raise the delay on
  whichever headset sounds early until they land together.
- **Quality at a glance** — active codec, Bluetooth profile, sample rate and
  connection state for each headset, with loud warnings for the things that
  quietly ruin movie nights: headset mode (HFP), a non-48 kHz rate, missing
  headphones, or both listeners on the same device.
- **Auto-reconnect** — if a headset drops and comes back, its path is restored
  with the saved volume and delay. If the Duet output vanishes (PipeWire
  restart), the session rebuilds itself.
- **Profiles** — save headphone assignments, volumes and delays under a name
  (`Movie Night`, `Late Night`, …); edits are saved continuously.
- **Non-destructive** — remembers the previous default output, adopts streams
  that are already playing, moves them back on stop. No PipeWire or WirePlumber
  config files are edited, no services restarted.
- **Crash-safe** — every session writes a small runtime record; `duet stop`
  ends a live session gracefully or cleans up after a crash (stale loopbacks,
  orphaned sink, default output restored).
- **Headless command line** — `status`, `devices`, `doctor`, `tone`,
  `start --headless`, `stop`.
- **Demo mode** — `duet --demo` previews the full interface with two simulated
  headphones without touching audio or config.

<p align="center">
  <img src="screenshots/idle.png" alt="Duet ready to start a session" width="700">
</p>

## Requirements

| Component | Version / notes |
|---|---|
| PipeWire (`pipewire`, `pipewire-pulse`) | 1.2+ — tested on 1.6.2 |
| WirePlumber | 0.5+ |
| Command-line tools | `pactl`, `pw-cli`, `pw-dump`, `pw-loopback`, `pw-play` (`pulseaudio-utils` + PipeWire tools) |
| Build only | Rust **1.92+**, GTK 4.12+, libadwaita 1.5+ development packages |

```bash
# Ubuntu 24.04+ / Debian 13+
sudo apt install libgtk-4-dev libadwaita-1-dev \
     pipewire pipewire-pulse wireplumber pulseaudio-utils
# Fedora
sudo dnf install gtk4-devel libadwaita-devel pipewire-utils
# Arch
sudo pacman -S gtk4 libadwaita pipewire pipewire-pulse libpulse
```

Install Rust with [rustup](https://rustup.rs) if you do not have it yet.

## Build & run

```bash
cargo build --release
./target/release/duet            # GUI
./target/release/duet --demo     # GUI with two simulated headphones
./target/release/duet doctor     # check the environment and audio quality
./target/release/duet status     # what is playing where
```

Install the binary, desktop entry and icon for the current user
(`~/.local`, no root needed):

```bash
./scripts/install.sh
```

## Using Duet

1. Connect both headphones (Bluetooth or wired). On a fresh profile Duet picks
   the connected Bluetooth outputs for you on the first start; you can change
   each listener's headphone, name, volume, mute and delay at any time.
2. Press **Start Movie Night**. Duet creates the “Duet Movie Night” output,
   makes it the default sink, moves audio that is already playing to it, and
   starts one loopback per listener. If no assigned headphone is connected,
   Duet says so and leaves your current output untouched instead of silently
   swallowing the audio.
3. Hit **Test tone** and tune each listener's **Sync delay** until the ticks
   land together. Bluetooth usually lags a little; wiring one listener makes
   syncing easy (delay the wired side).
4. Play your movie. Each person sets their own volume on their card; the master
   slider (and your media keys) control the whole mix.
5. Press **End Movie Night** — or just close the window. Audio returns to the
   previous output, playing apps are handed back, and the temporary devices
   are removed.

Useful menus: **New / Rename / Delete Profile** and **Sync Guide** live behind
the menu button in the header bar — plus **About** and **Quit**. Closing the
window (or `Ctrl+C` / `SIGTERM` in a terminal) always ends the session cleanly.

### Bluetooth tips for a shared adapter

- **Stay in A2DP.** If any app opens a headset's microphone, WirePlumber can
  switch that headset to HSP/HFP "phone call" quality. Duet flags this on the
  listener card. Prevent it system-wide with
  `~/.config/wireplumber/wireplumber.conf.d/51-bt-no-autoswitch.conf`:

  ```text
  wireplumber.settings = {
    bluetooth.autoswitch-to-headset-profile = false
  }
  ```

- **Keep the combination modest on one adapter.** A Soundcore Space One on
  LDAC (auto, 48 kHz) plus a Soundcore Life Note 3i on plain SBC (48 kHz) is
  stable. Forcing LDAC HQ/96 kHz or SBC-XQ alongside a second headset causes
  dropouts, and BlueZ cannot give two headsets SBC-XQ at the same time
  (`endpoint .../A2DPSource/sbc in use`).
- `duet doctor` reports codecs, profiles, rates and whether headset
  auto-switching is disabled, and prints the snippet above if it is missing.
- Wired USB-C DACs have no latency, codec or battery concerns — the highest
  quality path; use the delay slider on the wired listener to match Bluetooth.

### Lip-sync note

Bluetooth audio arrives a little *after* the video. Duet can only add delay, so
relative sync between the two headphones is handled in the app, while the
overall audio-vs-video offset belongs in the player:

- **mpv:** `mpv --audio-delay=-0.150 movie.mkv` (make it less negative/more
  positive until lips match — start around −0.15 s for Bluetooth)
- **VLC:** Tools → Track Synchronization → Audio track synchronization
- **Browsers** generally cannot be adjusted.

A guided “flash & click” calibration assistant that measures the delay and
hands the right value to mpv is planned for v0.2 — see [PLAN.md](PLAN.md).

## CLI

```text
duet                     Launch the GUI
duet --demo              Launch the GUI with two simulated headphones (no audio touched)
duet start               Launch the GUI and start a session immediately
duet start --headless    Run a session in the foreground until Ctrl+C
duet start --demo        Launch the GUI in demo mode and start a demo session
duet devices             List outputs with codec / profile / rate / state
duet status              Session state, listeners, streams and warnings
duet stop                End a running session, or clean up after a crash
duet doctor              Environment, devices and Bluetooth quality checks
duet tone                Play the sync test tone through a running session
```

`duet stop` asks a live session's owning process to finish (SIGTERM, which Duet
handles gracefully), waits for it, then removes anything left behind: leftover
`pw-loopback`s, the `duet_mix` output, orphaned streams and a stale runtime
record.

## Configuration

Profiles live in `~/.config/duet/config.json` (XDG paths respected). The app
writes them atomically and debounced; you can also edit the file while Duet is
closed.

```json
{
  "version": 1,
  "active_profile": "movie-night",
  "profiles": [
    {
      "id": "movie-night",
      "name": "Movie Night",
      "use_as_default_sink": true,
      "master_volume": 85,
      "listeners": [
        { "id": "a", "name": "Milad", "device": "bluez_output.…1", "volume": 72, "muted": false, "delay_ms": 0 },
        { "id": "b", "name": "Guest", "device": "bluez_output.…2", "volume": 58, "muted": false, "delay_ms": 140 }
      ]
    }
  ]
}
```

A corrupt config is never overwritten; Duet reports the parse error instead. A
config from a newer version is refused. Runtime session state lives separately
in `$XDG_RUNTIME_DIR/duet/session.json` and is removed when the session ends.

## How it works

```
apps → "Duet Movie Night" (null sink) → pw-loopback + delay → headphone A
                                      → pw-loopback + delay → headphone B
```

- The mix sink is a live PipeWire node (`support.null-audio-sink`, created via
  `pw-cli create-node … object.linger=true`), not a config file. It runs at
  48 kHz stereo so movie audio is not resampled, and is removed with
  `pw-cli destroy` on stop.
- Each listener is a `pw-loopback --name duet_<id> --capture duet_mix.monitor
  --playback <sink> --delay <seconds>`; its playback stream shows up as
  `output.duet_<id>`.
- Volume and mute are applied to that stream (`pactl set-sink-input-volume` /
  `set-sink-input-mute`), so they are truly per listener.
- The engine is a synchronous state machine reconciled by a background worker
  (every 250 ms while paths are still connecting, 1.5 s otherwise). Every
  decision is verified against real PipeWire state; a vanished loopback,
  stream or device is detected and repaired.
- The UI is a thin GTK4/libadwaita front-end over snapshots from the worker;
  audio work never runs on the GTK main loop.

More design notes, status and roadmap: [PLAN.md](PLAN.md).

## Development

```bash
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test
./scripts/smoke-test.sh      # real PipeWire end-to-end check (uses your output devices)
./scripts/install.sh         # install to ~/.local
```

`scripts/smoke-test.sh` runs a headless session against real PipeWire, waits
until every configured headphone is active, plays the test tone, stops the
session and verifies that the loopbacks, mix sink and runtime record are gone.

Project layout:

```
src/model.rs          listeners, profiles, devices, quality checks
src/config.rs         load/save + paths
src/runtime.rs        session record for crash recovery / `duet stop`
src/audio/parse.rs    pure parsers for pactl output (fixtures in tests)
src/audio/pipewire.rs real backend (pactl, pw-cli, pw-dump, pw-loopback, pw-play)
src/audio/mock.rs     in-memory backend for engine tests and --demo
src/engine.rs         session state machine (start/stop/reconcile/health)
src/tone.rs           generated sync test tone (WAV)
src/worker.rs         engine worker thread bridging UI ↔ engine
src/ui/               GTK4/libadwaita window, listener cards, dialogs, CSS
src/demo.rs           simulated headphones for `duet --demo`
data/                 desktop entry, icon, AppStream metainfo
```

## Limitations & roadmap

- Bluetooth audio adds ~100–300 ms of latency; relative sync is solved here,
  absolute A/V lip-sync still needs the player-side offset described above.
- Lip-sync calibration assistant, per-listener parametric EQ, per-app routing,
  global hotkeys/tray and a cross-PC bridge are planned (see
  [PLAN.md](PLAN.md)); voice effects are out of scope for now.

## License

MIT — see [LICENSE](LICENSE).
