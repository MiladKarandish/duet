# Duet

[![CI](https://github.com/MiladKarandish/duet/actions/workflows/ci.yml/badge.svg)](https://github.com/MiladKarandish/duet/actions/workflows/ci.yml)

**Movie nights for two — or up to four — on Linux.** One PC, one pair of
headphones per person, separate volume for everyone, and in-sync playback —
built natively on PipeWire with a calm GTK4 / libadwaita interface.

<p align="center">
  <img src="screenshots/main.png" alt="Duet while a Movie Night session is running" width="820">
</p>

## Features

- **One click to share audio** — a live "Duet Movie Night" virtual output that
  every app (browser, mpv, VLC, games) plays into. It becomes the default output
  while the session runs and disappears cleanly afterwards.
- **Up to four listeners** — add or remove listener cards in the **Listeners**
  header (A–D, arranged in a responsive 2×2 grid). Each card has its own
  headphone, volume, mute, sync delay and phone-remote link; changes apply live
  to a running session, and adding a listener auto-picks a spare connected
  Bluetooth headphone when there is one.
- **Separate volume & mute per listener** — each headset keeps its own level,
  independent of everyone else and of the device volume. A master volume (the
  virtual output) stays on your media keys, and the app follows changes made
  with them.
- **Per-listener sync delay** — compensate for one path running ahead (wired +
  Bluetooth, LDAC + SBC, …) with millisecond control and ±5 ms steppers.
- **Test tone** — four identical ticks through every headphone path; raise the
  delay on whichever headset sounds early until they land together.
- **Quality at a glance** — active codec, Bluetooth profile, sample rate and
  connection state for each headset, with loud warnings for the things that
  quietly ruin movie nights: headset mode (HFP), a non-48 kHz rate, missing
  headphones, or multiple listeners on the same device. Reported Bluetooth link
  latency is shown on each card when the headset provides it.
- **Lip-sync assistant** — reads the link latency Bluetooth headsets report to
  BlueZ (AVDTP `Delay`), recommends the exact player offset for the slowest
  path, copies the ready-made mpv command, and can launch a movie in mpv with
  `--audio-delay` already applied.
- **Flash-&-click sync calibration** — **Calibrate Sync…** plays a steady click
  track while a big stage flashes; each listener moves their own delay slider
  until their click lands on the flash. Delays save straight to the profile and
  the player offset updates automatically. Works for 1–4 listeners and starts
  Movie Night temporarily if needed.
- **Measured latency calibration** — **Measure Latency…** plays a short chirp
  through each headphone in turn and records it with a microphone, line input
  or physical loopback. It measures the relative arrival gaps automatically and
  recommends per-listener Sync delays (5 ms steps, max 600 ms) that you can
  apply in one click. Absolute audio-vs-picture offset stays with Lip Sync and
  the by-ear calibration.
- **Play Movie on All Headphones** — **Play Movie on All Headphones…** in the
  menu asks for a movie file, starts Movie Night if needed, and opens mpv with
  `--audio-delay` already derived from the slowest headphone path (plus your
  profile's lip-sync trim) and Duet's private IPC socket, so Lip Sync and the
  phone remote can control it. Choosing another movie reuses the same player.
  Video files can also be opened from the file manager with **Open With → Duet**.
- **Hands-off Movie Night** — **Hands-off Movie Night…** in the menu can start
  Duet quietly at login, keep it running in the background when the window is
  closed, and start or end Movie Night automatically as your assigned
  headphones connect and disconnect. Everything is saved in the config file.
- **Optional tray icon & global shortcuts (best-effort)** — opt in from the
  Hands-off dialog: a StatusNotifier/AppIndicator tray icon (Show Duet /
  Start-End Movie Night / Quit) appears when the desktop provides a tray host,
  and XDG-portal global shortcuts (`Ctrl+Alt+M` Start/End Movie Night,
  `Ctrl+Alt+Shift+T` test tone) work on desktops with GlobalShortcuts support.
  Stock GNOME has no tray without the AppIndicator extension; unavailable
  options report an error and switch back off.
- **Per-app routing** — **Playing Apps…** in the menu lists apps currently
  producing audio and lets you keep chosen ones out of Duet (they play directly
  to your usual output) or send them back through all headphones. Rules are
  saved in the profile and apply to new streams automatically.
- **Phone remote** — **Phone Remote…** in the menu shows a private QR code for
  each listener. They scan it with a phone on the same Wi‑Fi (no app to
  install) to see live headphone readiness, start or end Movie Night from the
  couch, control their own volume, mute and sync delay, and pause or resume
  the movie together. Off by default; fresh links are generated every time it
  is switched on.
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
- **Headless & scriptable command line** — `status`, `devices`, `doctor`,
  `tone`, `play`, `start --headless`, `stop`.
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
| Command-line tools | `pactl`, `pacat`, `parec`, `pw-cli`, `pw-dump`, `pw-loopback`, `pw-play` (`pulseaudio-utils` + PipeWire tools) |
| `mpv` (for movie playback) | **Play Movie on All Headphones…** launches mpv with the computed lip-sync offset; without mpv Duet explains how to install it |
| Optional tray host | A StatusNotifier/AppIndicator host (on GNOME, the AppIndicator extension) for the optional tray icon; without one the tray option reports unavailable |
| Optional global shortcuts | XDG Desktop Portal `GlobalShortcuts` support; GNOME shows an **Add Keyboard Shortcuts** permission dialog |
| BlueZ D-Bus (`busctl`, optional) | Reads the Bluetooth transport delay used by the Lip Sync dialog; without it Duet assumes 150 ms for Bluetooth |
| Build only | Rust **1.92+**, GTK 4.12+, libadwaita 1.5+ development packages |

```bash
# Ubuntu 24.04+ / Debian 13+
sudo apt install libgtk-4-dev libadwaita-1-dev \
     pipewire pipewire-pulse wireplumber pulseaudio-utils mpv
# Fedora
sudo dnf install gtk4-devel libadwaita-devel pipewire-utils mpv
# Arch
sudo pacman -S gtk4 libadwaita pipewire pipewire-pulse libpulse mpv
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

Build distributable artifacts into `dist/` (a `.deb` for Debian/Ubuntu and a
relocatable `.tar.gz`):

```bash
./scripts/package.sh
```

The `.deb` uses an absolute launcher path. When extracting the relocatable
tarball yourself (for example into `~/.local`), make sure its `bin` directory
is in the desktop `PATH` so the bundled `Exec=duet %f` launcher resolves;
`scripts/install.sh` writes an absolute `Exec=` line for you instead.

Pushing a `v*` tag runs the release workflow and attaches both artifacts to a
GitHub Release.

## Using Duet

1. Connect your headphones (Bluetooth or wired). On a fresh profile Duet picks
   the connected Bluetooth outputs for you on the first start; you can change
   each listener's headphone, name, volume, mute and delay at any time. Use
   press **Add listener** above the cards for a third or fourth person (up to
   four). The trash icon on a card removes that listener; the last listener
   cannot be removed, and the icon is hidden when only one is left.
2. Press **Start Movie Night**. Duet creates the “Duet Movie Night” output,
   makes it the default sink, moves audio that is already playing to it, and
   starts one loopback per listener. If no assigned headphone is connected,
   Duet says so and leaves your current output untouched instead of silently
   swallowing the audio.
3. Hit **Test tone** and tune each listener's **Sync delay** until the ticks
   land together. Bluetooth usually lags a little; wiring one listener makes
   syncing easy (delay the wired side). For a guided by-ear check against a
   visual flash, use **Calibrate Sync…**, or for an automatic relative
   measurement with a microphone/loopback, use **Measure Latency…** (see below).
4. Play your movie — click **Play Movie on All Headphones…** in the menu (or
   open a video file with **Open With → Duet**) and Duet starts Movie Night if
   needed, then launches mpv with the right lip-sync offset. Each person sets
   their own volume on their card; the master slider (and your media keys)
   control the whole mix.
5. Press **End Movie Night** — or close the window (when **Keep running in the
   background** is off). Audio returns to the previous output, playing apps
   are handed back, the temporary devices are removed, and any movie Duet
   launched is closed.

The header-bar menu holds **New / Rename / Delete Profile**, **Play Movie on
All Headphones…**, **Playing Apps…**, **Phone Remote…**, **Re-sync Audio**,
**Lip Sync…**, **Calibrate Sync…**, **Measure Latency…**, **Hands-off Movie
Night…**, **About** and **Quit Duet**.
Closing the window ends the session cleanly unless **Keep running in the
background** is on (then it hides); `Ctrl+C` / `SIGTERM` in a terminal always
ends the session and exits.

### Hands-off Movie Night

Open **Hands-off Movie Night…** from the menu for saved switches:

- **Start Duet at login** writes a standard XDG autostart entry to
  `$XDG_CONFIG_HOME/autostart/io.github.miladkarandish.Duet.desktop` (usually
  `~/.config/autostart/…`) that launches `duet --background` quietly when you
  log in. Turning the switch off removes the entry.
- **Keep running in the background** makes the window's close button hide Duet
  instead of quitting. The session, phone remote and movie keep running; click
  Duet in the app grid or run `duet` again to bring the window back. **Quit
  Duet** from the menu exits completely. Enable a tray icon below for a
  convenient Show / Start-End / Quit menu when your desktop supports one.
- **Auto-start with headphones** watches the active profile's headphone
  assignments. Movie Night starts automatically once every listener has an
  assigned headphone connected, and ends after about five seconds if one
  disconnects (closing any movie Duet launched with it). If you press **End
  Movie Night** yourself, auto-start waits until the headphones reconnect (or
  you press **Start Movie Night**). A manual session started while some
  headphones are missing is left alone; it becomes auto-managed once all
  assigned headphones are ready. Turning auto-start off never ends a running
  session.
- **Show a tray icon when supported** registers a best-effort
  StatusNotifierItem + menu (Show Duet, Start / End Movie Night, Quit Duet)
  with the desktop tray host. On stock GNOME there is no tray unless the
  AppIndicator extension is installed; if no host is present, Duet reports
  that and turns the switch back off.
- **Global keyboard shortcuts (experimental)** asks the XDG Desktop Portal for
  global keys: `Ctrl+Alt+M` starts or ends Movie Night and `Ctrl+Alt+Shift+T`
  plays the test tone. GNOME shows an **Add Keyboard Shortcuts** dialog the
  first time; the shortcuts can be changed in GNOME Settings → Keyboard →
  View and Customize Shortcuts → Global Shortcuts. If the portal or backend
  does not support GlobalShortcuts, Duet reports it and turns the switch off.
  Shortcuts are only registered while Duet is running.

<p align="center">
  <img src="screenshots/hands-off.png" alt="Duet Hands-off Movie Night settings with desktop integration switches" width="520">
</p>

Duet is single-instance: launching it or opening a movie while it is already
running (including while hidden in the background) reopens the existing window
and hands the file to the running app.

### Three or four listeners

- Press **+ Add listener** beside **Listeners** (up to four listeners per
  profile). A new card gets the next letter/color; if an unused Bluetooth
  headphone is already connected it is selected automatically, otherwise pick
  one from the card's **Headphone** menu. New phones connect on the next start,
  or right away if the session is already running.
- Each card is independent: its own headphone, volume, mute, sync delay and
  phone-remote link. Lip Sync and `duet status` include every listener and
  pick the slowest path.
- The trash icon on a card removes that listener from the profile (and stops
  only its loopback if a session is running). The last listener cannot be
  removed. All limits and rules are saved in the profile.
- **Hardware reality check:** one Bluetooth adapter shares its radio airtime
  between headsets. Two A2DP headsets are already a careful balance; **three or
  four simultaneous Bluetooth headsets on a single adapter are usually not
  stable** (dropouts/stutter), regardless of the app. For 3–4 listeners use
  wired outputs (built-in analog, USB-C/USB DACs, HDMI) for some listeners, or
  add a second Bluetooth adapter. Duet runs every path and tells you which one
  is waiting or unhealthy; it cannot manufacture Bluetooth bandwidth.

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

### Lip sync

Bluetooth audio arrives *after* the video, and PipeWire can only add delay —
it cannot make a Bluetooth headset play earlier. Duet therefore handles the
two halves separately:

- **Headphone vs. headphone:** use **Test tone** and each listener's **Sync
  delay** slider. Duet's delay is purely additive, so the faster headset gets
  a few milliseconds (or tens of milliseconds) until the clicks land together.
- **Headphones vs. picture:** open the **Lip Sync…** dialog from the menu. It
  reads the link latency the headsets report to BlueZ (150 ms for Space One
  LDAC and Life Note 3i SBC on the test machine), adds each listener's Sync
  delay, shows the totals, and recommends the player offset for the slowest
  path:

  - **Open movie in mpv…** chooses a file and starts mpv with the computed
    `--audio-delay` (for example `-0.150`) already applied, plus a private IPC
    socket so Duet can fine-tune it live.
  - **Audio earlier / Audio later** nudge the player offset by 20 ms. The trim
    is saved in the active profile and, if Duet launched mpv, applied to the
    running movie immediately over mpv’s IPC socket.
  - **Copy mpv command** puts the equivalent `mpv --audio-delay=… "movie.mkv"`
    on the clipboard.
  - For **VLC**: Tools → Track Synchronization → Audio track synchronization.
  - Browsers generally cannot be adjusted.

  When a Bluetooth headset does not report a latency, Duet falls back to a
  typical 150 ms and says so. If audio ever drifts or gets stuck, **Re-sync
  Audio** in the menu restarts every headphone path without ending the session.

<img src="screenshots/lip-sync.png" alt="Duet Lip Sync dialog" width="560">

### Flash-&-click calibration

For a by-ear check against the picture itself, open **Calibrate Sync…** from
the menu (or press `Ctrl+Shift+C`). Duet starts Movie Night automatically if it
is not already running; closing the wizard restores the previous output.

1. Make sure everyone can see the Duet window and is wearing their headphones.
   Press **Start flash & click**. A click plays through the Duet mix every
   1.2 s and a large stage flashes shortly after each click (the flash is
   scheduled using the reported link latencies so every listener has room to
   align within the 0–600 ms delay range).
2. Each listener adjusts **their own row** — drag the slider for big steps or
   use `−`/`+` for 5 ms steps. If the click sounds **before** the flash, add
   delay; if it sounds **after** the flash, reduce delay. The delay is saved in
   the active profile immediately and the offset line above the rows updates
   live (e.g. `mpv --audio-delay=-0.400`).
3. Stop when everyone is aligned (the 45-click/≈55 s track also stops by
   itself; press Start again to repeat). Copy the new player offset from
   **Lip Sync…** or launch mpv from there.

This is a human by-ear calibration, not a microphone measurement: it starts
from the link latency the headset reports to BlueZ and refines each listener's
own delay against a shared visual reference. Using the same reported-latency
target each time means re-running calibration stays stable instead of creeping.

<p align="center">
  <img src="screenshots/calibrate.png" alt="Duet Calibrate Sync dialog with flash stage and per-listener delay sliders" width="560">
</p>

### Measured latency

**Measure Latency…** in the menu measures how much earlier or later each
headphone actually arrives, using a microphone or loopback input instead of
your ears.

1. Connect and assign every listener's headphone. Choose an input under
   **Listen with**: a microphone or line input (including a physical loopback
   cable) is best; a PipeWire/PulseAudio monitor source measures only the
   software path, not Bluetooth transport latency.
2. Place the microphone where it can hear all the headphones, keep the room
   quiet, set each headphone to a comfortable level and press **Measure**.
   Duet plays a gentle warm-up chirp and then three short measured chirps
   directly to each headphone in turn and records them. (Test clicks play at a
   fixed moderate level and require Movie Night to be stopped.)
3. Results show how many milliseconds earlier each headphone arrives than the
   slowest one and a suggested **Sync delay** (rounded to 5 ms, capped at
   600 ms). Press **Apply delays** to replace the current profile's
   per-listener Sync delays; changes are saved immediately.
4. This is a *relative* measurement: microphone, capture and playback
   buffering are common to every click and cancel out. It cannot see the
   video, so absolute audio-vs-picture offset still comes from reported
   Bluetooth latency plus Lip Sync trim or the by-ear flash-&-click
   calibration.

<p align="center">
  <img src="screenshots/measure.png" alt="Duet Measure Latency dialog with input source selector" width="540">
</p>

### Phone remote

Each listener can use their own phone as a remote control — useful when one
person is across the room and the laptop is not within reach. No app or account
is needed.

1. Open **Phone Remote…** from the menu and switch **Phone remote** on.
2. Duet shows one card per listener with a QR code and link. Each listener
   scans their own code with the phone camera, or opens the copied link.
3. A **Movie Night** card at the top shows live readiness (**All headphones
   ready** or **Waiting for: …**), the current state, and a **Start / End Movie
   Night** button. Start is shared just like pause: any listener's phone can
   start or end the same session for everyone. End is a manual stop (so
   Hands-off auto-start waits for a reconnect or a manual Start). When
   auto-start is on and headphones are missing, the card explains that Movie
   Night will begin once they connect.
4. Below it, the page shows that listener's name and live status, with big
   touch controls for **Volume**, **Mute** and **Sync delay** (slider plus
   ±5 ms buttons). Changes apply immediately; if Movie Night is not running,
   they are saved in the profile for the next start.
5. A **Playback** card has a **Pause / Resume** button and shows which player
   it found. Pause is shared: any listener's phone pauses or resumes the same
   movie for everyone. Duet controls a movie launched from its **Lip Sync… →
   Open movie in mpv…** directly over mpv's private IPC socket; for other
   players it uses MPRIS (VLC, Firefox, Chrome/Chromium, Spotify, …). If no
   controllable player is playing or paused, the button is disabled and says
   so.
6. Turn the switch off, or quit Duet, to stop the server and revoke every link.

How it works: the remote is a small HTTP server inside Duet that only starts
when you switch it on. It binds an ephemeral port on this computer, serves an
embedded mobile page (no external assets), talks to the engine's command queue
for per-listener volume/mute/delay and shared session start/end, and to the
active media player for shared pause/resume. Each listener's link carries a
fresh random 128-bit token made when you enable the remote; tokens are
replaced on every enable and never written to disk. Because the port and
tokens are new each time, phone links change every time you switch the remote
off and on again — just re-scan. The phone must be on the same Wi‑Fi/Ethernet
network and the router must allow devices to talk to each other (guest networks
/ AP isolation can block this). Links use plain HTTP on your local network, so
treat them as private to that network and only enable the remote on networks
you trust.

<p align="center">
  <img src="screenshots/remote.png" alt="Duet Phone Remote dialog with a QR code per listener" width="540">
  <br>
  <img src="screenshots/remote-phone.png" alt="Phone page with Movie Night readiness/start/end, Playback pause, Volume and Sync delay controls" width="250">
</p>

## Keyboard shortcuts

| Shortcut | Action |
|---|---|
| `Ctrl+Return` | Start / End Movie Night |
| `Ctrl+T` | Play the test tone |
| `Ctrl+L` | Open the Lip Sync dialog |
| `Ctrl+Shift+C` | Open the Calibrate Sync wizard |
| `Ctrl+R` | Re-sync the headphone audio paths |
| `Ctrl+Alt+M` | Start / End Movie Night (optional global shortcut) |
| `Ctrl+Alt+Shift+T` | Play the test tone (optional global shortcut) |

Per-app routing lives in **Duet menu → Playing Apps…**: switch an app off to
keep it out of the Duet mix (it plays directly to the output Duet took over);
switch it on to send it through all headphones. The exclusions are stored in
`excluded_apps` in the active profile.

## CLI

```text
duet                     Launch the GUI
duet --demo              Launch the GUI with two simulated headphones (no audio touched)
duet --background        Launch hidden in the background (used by login autostart)
duet FILE                Start Movie Night if needed and play FILE in mpv
duet play FILE           Same as `duet FILE` (subcommand form)
duet start               Launch the GUI and start a session immediately
duet start --headless    Run a session in the foreground until Ctrl+C
duet start --demo        Launch the GUI in demo mode and start a demo session
duet devices             List outputs with codec / profile / rate / state
duet status              Session state, listeners, streams and warnings
duet stop                End a running session, or clean up after a crash
duet doctor              Environment, devices and Bluetooth quality checks
duet tone                Play the sync test tone through a running session
duet lip-sync            Show reported link latencies and the recommended player offset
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
  ],
  "hands_off": {
    "start_at_login": false,
    "close_to_background": true,
    "auto_session": true,
    "tray_icon": false,
    "global_shortcuts": false
  }
}
```

The optional `hands_off` block stores the Hands-off Movie Night and desktop
integration switches (all default to `false` when missing). A corrupt config
is never overwritten; Duet reports the parse error instead. A config from a
newer version is refused. Runtime session state lives separately in
`$XDG_RUNTIME_DIR/duet/session.json` and is removed when the session ends.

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
src/bluez.rs          reads reported Bluetooth transport latency via busctl
src/qr.rs             self-contained QR encoder for phone-remote links
src/media.rs          shared pause/resume: Duet-launched mpv IPC + MPRIS
src/remote.rs         opt-in LAN phone remote: token HTTP server + JSON API
src/remote/app.html   embedded mobile control page (no external assets)
src/audio/parse.rs    pure parsers for pactl output (fixtures in tests)
src/audio/pipewire.rs real backend (pactl, pw-cli, pw-dump, pw-loopback, pw-play)
src/audio/mock.rs     in-memory backend for engine tests and --demo
src/engine.rs         session state machine (start/stop/reconcile/health)
src/hands_off.rs      autostart entry + automatic headphone session lifecycle
src/measure.rs        microphone/loopback chirp measurement + delay recommendations
src/tone.rs           generated sync test tone + calibration click track (WAV)
src/worker.rs         engine worker thread bridging UI ↔ engine
src/ui/               GTK4/libadwaita window, listener cards, dialogs, CSS
src/ui/calibrate.rs   flash-&-click sync calibration wizard
src/ui/measure_ui.rs  microphone/loopback latency measurement dialog
src/ui/hands_off_ui.rs  Hands-off Movie Night settings dialog
src/ui/tray.rs        best-effort StatusNotifierItem + DBusMenu tray icon
src/ui/shortcuts.rs   best-effort XDG portal GlobalShortcuts service
src/demo.rs           simulated headphones for `duet --demo`
data/                 desktop entry, icon, AppStream metainfo
```

## Limitations & roadmap

- Bluetooth audio adds ~100–300 ms of latency; relative sync is solved here,
  absolute A/V lip-sync still needs the player-side offset described above.
- The **phone remote** is local-network HTTP without TLS: a listener's link is
  a bearer token for that listener's volume, mute and delay plus the shared
  session actions (start/end Movie Night, pause/resume) and read-only
  readiness/status. Keep it private to your network. It is off by default and
  links die when you turn it off or quit Duet.
- **Measure Latency…** provides a relative microphone/loopback measurement;
  because the microphone cannot see the video, absolute audio-vs-picture
  offset still relies on reported Bluetooth latency, Lip Sync trim and the
  by-ear flash-&-click wizard.
- The optional **tray icon** and **global shortcuts** are best-effort: the tray
  needs a StatusNotifier/AppIndicator host (stock GNOME needs the AppIndicator
  extension), and shortcuts depend on the desktop implementing the
  GlobalShortcuts portal. A cross-PC bridge remains planned (see
  [PLAN.md](PLAN.md)); voice effects are out of scope for now. Login autostart
  and background running are available via **Hands-off Movie Night**; reopen a
  hidden window from the app grid or by running `duet`.
- The lip-sync recommendation is only as good as the latency the headset
  reports and the by-ear calibration; wired outputs need no correction and
  Bluetooth headsets without a report fall back to 150 ms.

## License

MIT — see [LICENSE](LICENSE).
