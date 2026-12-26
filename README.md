# Duet

**Movie nights for two on Linux.** One PC, two pairs of headphones, separate
volume for each person, and in-sync playback — built natively on PipeWire with
a clean GTK4 / libadwaita interface.

> Formerly: a hand-written `combine-stream` config, a lot of `pactl` and hope.
> Now: an app that starts a session, keeps it alive, and puts everything back
> when the movie ends.

<p align="center">
  <img src="screenshots/main.png" alt="Duet main window" width="820">
</p>

## Features

- **One click to share audio** — a live "Duet Movie Night" virtual sink that
  every app (browser, mpv, VLC, games) plays into; it becomes the default
  output while the session runs and is cleanly removed afterwards.
- **Separate volume & mute per listener** — each headset keeps its own level,
  independent of the device volume and of the other listener. A master volume
  (the virtual sink) stays on your media keys.
- **Per-listener delay** — compensate for Bluetooth paths that run ahead of
  others (wired + Bluetooth, LDAC + SBC, …) with millisecond control.
- **Test tone** — identical ticks through both paths; raise the delay on
  whichever headset sounds early until they land together.
- **Quality at a glance** — codec, Bluetooth profile, sample rate and
  connection state for every headset, with loud warnings for the things that
  silently ruin movie nights (HFP headset mode, missing device, non-48 kHz rate).
- **Auto-reconnect** — if a headset drops and comes back, the session restores
  its path (and reapplies volume/delay) automatically.
- **Profiles** — save device assignments, volumes and delays under a name
  (`Movie Night`, `Late Night`, …); edits are saved continuously.
- **Non-destructive** — remembers the previous default output, adopts streams
  that are already playing, moves them back on stop. No PipeWire config edits,
  no service restarts.
- **CLI included** — `duet status`, `duet devices`, `duet doctor`,
  `duet start --headless`, `duet stop`.

## Requirements

| Component | Version / notes |
|---|---|
| Linux with PipeWire (`pipewire-pulse`) | 1.2+ tested on 1.6.2 |
| WirePlumber | 0.5+ |
| Command-line tools | `pactl`, `pw-cli`, `pw-dump`, `pw-loopback`, `pw-play` (PipeWire tools) |
| Build | Rust 1.80+, GTK 4.12+, libadwaita 1.5+ development packages |

```bash
# Ubuntu 24.04+ / Debian 13+
sudo apt install libgtk-4-dev libadwaita-1-dev \
     pipewire pipewire-pulse wireplumber pulseaudio-utils
# Fedora
sudo dnf install gtk4-devel libadwaita-devel pipewire-utils
# Arch
sudo pacman -S gtk4 libadwaita pipewire pipewire-pulse libpulse
```

## Build & run

```bash
cargo build --release
./target/release/duet          # GUI
./target/release/duet doctor   # check the environment
./target/release/duet status   # what is playing where
```

Install the binary, desktop entry and icon for the current user:

```bash
./scripts/install.sh
```

## Using Duet

1. Connect both headphones (Bluetooth or wired) and pick them in the two
   **listener cards**. Volume, mute and delay live on each card.
2. Press **Start Movie Night**. Duet creates the virtual output, takes over as
   default sink and starts playing everything through both headphones.
3. Hit **Test tone** and tune the **Delay** on whichever headset plays early.
   Bluetooth headsets usually lag a little behind wired ones; two Bluetooth
   headsets on different codecs (e.g. LDAC vs SBC) can also differ.
4. Play your movie. Each person sets their own volume on their card.
5. Press **End Movie Night** (or just close the window) — audio returns to the
   previous output and the virtual devices are removed.

### Bluetooth tips (shared adapter)

- A2DP only: never let an app open the headset mic, or the headset switches to
  HFP telephone quality. Duet flags this on the listener card; setting
  `bluetooth.autoswitch-to-headset-profile = false` in WirePlumber prevents it.
- On one adapter, keep the combination modest. With a **Soundcore Space One**
  (LDAC, auto/48 kHz) and **Soundcore Life Note 3i** (plain SBC, 48 kHz) the
  pair is stable; forcing LDAC HQ/96 kHz or SBC-XQ on the second headset causes
  dropouts. BlueZ also refuses SBC-XQ on two headsets at once.
- Wired USB-C DACs have no latency or battery to worry about — if one listener
  can go wired, that is the highest-quality path and Duet delays the wired side
  to match Bluetooth.

### Lip-sync note

Bluetooth audio arrives late relative to the picture. Duet can only *add*
delay, so the relative sync between two headphones is handled in the app while
the overall audio-vs-video offset has to be corrected in the player
(mpv: `--audio-delay=-0.xxx`, VLC: Track Synchronization). Browsers cannot be
adjusted. A dedicated lip-sync calibration assistant is planned for v0.2 — see
[PLAN.md](PLAN.md).

## CLI

```text
duet                     Launch the GUI
duet devices             List outputs with codec / profile / rate / state
duet status              Session state, listeners and health
duet start [--headless]  Start a session (GUI or foreground daemon until Ctrl+C)
duet stop                Stop a running session / clean up stale Duet objects
duet doctor              Environment and quality diagnostics
duet tone                Play the sync test tone once (session should be running)
```

`duet stop` also cleans up after a crashed session: orphaned loopbacks, the
`duet_mix` sink and stray streams.

## Configuration

Profiles live in `~/.config/duet/config.json` and are written by the app
(debounced) — you can also edit them by hand while Duet is closed.

## How it works

```
apps → "Duet Movie Night" (null sink) → pw-loopback + delay → headphone A
                                      → pw-loopback + delay → headphone B
```

- The mix sink is a live PipeWire node (`support.null-audio-sink`), created and
  destroyed at session boundaries.
- Each listener is a `pw-loopback` playback stream; volume/mute are applied to
  that stream, delay via `pw-loopback --delay` (seconds).
- A background worker polls the real PipeWire state, keeps loopbacks and links
  healthy, and pushes snapshots to the UI.
- No PipeWire or WirePlumber configuration files are touched.

More detail in [PLAN.md](PLAN.md).

## Development

```bash
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test
./scripts/smoke-test.sh      # real PipeWire smoke test (needs sound devices)
```

Layout:

```
src/audio/    parsers, PipeWire command backend, mock backend
src/engine.rs session state machine (start/stop/reconcile/health)
src/ui/       GTK4/libadwaita front-end
src/cli.rs    headless commands
data/         desktop entry, app icon, metainfo
```

## License

MIT — see [LICENSE](LICENSE).
