//! GTK4 + libadwaita front-end for Duet.

mod card;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;

use crate::audio::mock::MockBackend;
use crate::audio::pipewire::PipeWireBackend;
use crate::audio::AudioBackend;
use crate::config;
use crate::demo;
use crate::engine::{Engine, ListenerStatus, Snapshot};
use crate::runtime;
use crate::worker::{self, EngineCommand};

use card::ListenerCard;

const APP_ID: &str = "io.github.miladkarandish.Duet";
const PENDING_TIMEOUT: Duration = Duration::from_secs(4);

/// Small trailing-edge debouncer: callers push values, and only the last value
/// within `delay` is emitted (on a helper thread, so UI signals never block).
pub(crate) struct Debounced<T: Send + 'static> {
    tx: std::sync::mpsc::Sender<T>,
}

impl<T: Send + 'static> Debounced<T> {
    pub(crate) fn new(delay: Duration, emit: impl Fn(T) + Send + 'static) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<T>();
        let _ = std::thread::Builder::new()
            .name("duet-debounce".to_string())
            .spawn(move || {
                let mut pending: Option<T> = None;
                loop {
                    use std::sync::mpsc::RecvTimeoutError;
                    let received = if pending.is_some() {
                        rx.recv_timeout(delay)
                    } else {
                        rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
                    };
                    match received {
                        Ok(value) => pending = Some(value),
                        Err(RecvTimeoutError::Timeout) => {
                            if let Some(value) = pending.take() {
                                emit(value);
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => {
                            if let Some(value) = pending.take() {
                                emit(value);
                            }
                            break;
                        }
                    }
                }
            });
        Self { tx }
    }

    pub(crate) fn send(&self, value: T) {
        let _ = self.tx.send(value);
    }
}

struct UiState {
    last: RefCell<Option<Snapshot>>,
    updating: Cell<bool>,
}

struct Widgets {
    hero_title: gtk::Label,
    hero_subtitle: gtk::Label,
    primary_button: gtk::Button,
    primary_icon: gtk::Image,
    primary_label: gtk::Label,
    tone_button: gtk::Button,
    notice_list: gtk::Box,
    notice_sig: RefCell<String>,
    profile_dropdown: gtk::DropDown,
    profile_names: RefCell<Vec<String>>,
    master_scale: gtk::Scale,
    master_value: gtk::Label,
    master_pending: Cell<Option<(u8, Instant)>>,
    master_debounce: Debounced<u8>,
    cards: Vec<Rc<ListenerCard>>,
}

struct App {
    cmd_tx: Sender<EngineCommand>,
    window: adw::ApplicationWindow,
    widgets: Widgets,
    state: UiState,
}

impl App {
    fn send(&self, command: EngineCommand) {
        let _ = self.cmd_tx.send(command);
    }

    fn snapshot(&self) -> Option<Snapshot> {
        self.state.last.borrow().clone()
    }

    /// Apply a new engine snapshot to the whole window.
    fn refresh(&self, snapshot: Snapshot) {
        let w = &self.widgets;

        // Hero texts.
        let (title, subtitle) = hero_text(&snapshot);
        if w.hero_title.text() != title {
            w.hero_title.set_text(&title);
        }
        if w.hero_subtitle.text() != subtitle {
            w.hero_subtitle.set_text(&subtitle);
        }

        // Primary action button.
        let running = snapshot.session.running;
        let (label, icon, css_suggested, css_destructive) = if running {
            (
                "End Movie Night",
                "media-playback-stop-symbolic",
                false,
                true,
            )
        } else {
            (
                "Start Movie Night",
                "media-playback-start-symbolic",
                true,
                false,
            )
        };
        if w.primary_label.text() != label {
            w.primary_label.set_text(label);
        }
        w.primary_icon.set_icon_name(Some(icon));
        if css_suggested {
            w.primary_button.add_css_class("suggested-action");
        } else {
            w.primary_button.remove_css_class("suggested-action");
        }
        if css_destructive {
            w.primary_button.add_css_class("destructive-action");
        } else {
            w.primary_button.remove_css_class("destructive-action");
        }
        w.tone_button
            .set_sensitive(running && snapshot.session.mix_present);

        // Master volume (keep the local value while the user is moving it).
        if let Some((pending, at)) = w.master_pending.get() {
            if pending == snapshot.profile.master_volume || at.elapsed() >= PENDING_TIMEOUT {
                w.master_pending.set(None);
            }
        }
        let pending_master = w.master_pending.get().map(|p| p.0);
        let shown_master = pending_master.unwrap_or(snapshot.profile.master_volume);
        if pending_master.is_none() && (w.master_scale.value().round() as u8) != shown_master {
            self.state.updating.set(true);
            w.master_scale.set_value(shown_master as f64);
            self.state.updating.set(false);
        }
        let master_text = format!("{shown_master}%");
        if w.master_value.text() != master_text {
            w.master_value.set_text(&master_text);
        }
        w.master_scale.set_sensitive(running);

        // Profile picker.
        let names: Vec<String> = snapshot
            .config
            .profiles
            .iter()
            .map(|p| p.name.clone())
            .collect();
        let active_index = snapshot
            .config
            .profiles
            .iter()
            .position(|p| p.id == snapshot.config.active_profile)
            .unwrap_or(0) as u32;
        if *w.profile_names.borrow() != names {
            let refs: Vec<&str> = names.iter().map(String::as_str).collect();
            let list = gtk::StringList::new(&refs);
            self.state.updating.set(true);
            w.profile_dropdown.set_model(Some(&list));
            w.profile_dropdown.set_selected(active_index);
            self.state.updating.set(false);
            *w.profile_names.borrow_mut() = names;
        } else if w.profile_dropdown.selected() != active_index {
            self.state.updating.set(true);
            w.profile_dropdown.set_selected(active_index);
            self.state.updating.set(false);
        }

        // Notices and warnings.
        rebuild_notices(w, &snapshot);

        // Listener cards (matched by stable listener id, not row position).
        for card in &w.cards {
            if let Some(view) = snapshot
                .session
                .listeners
                .iter()
                .find(|view| view.id == card.id())
            {
                card.update(view, &snapshot.devices);
            }
        }

        *self.state.last.borrow_mut() = Some(snapshot);
    }
}

fn hero_text(snapshot: &Snapshot) -> (String, String) {
    let running = snapshot.session.running;
    let total = snapshot.profile.listeners.len();
    let assigned = snapshot
        .profile
        .listeners
        .iter()
        .filter(|l| l.device.is_some())
        .count();

    let mut names: Vec<&str> = Vec::new();
    for listener in &snapshot.profile.listeners {
        if let Some(device) = listener
            .device
            .as_deref()
            .and_then(|name| snapshot.devices.iter().find(|d| d.sink_name == name))
        {
            if !names.contains(&device.description.as_str()) {
                names.push(device.description.as_str());
            }
        }
    }
    let all_connected = total > 0
        && snapshot.profile.listeners.iter().all(|l| {
            l.device
                .as_deref()
                .map(|name| snapshot.devices.iter().any(|d| d.sink_name == name))
                .unwrap_or(false)
        });

    if running {
        if snapshot.all_listeners_active() {
            (
                "Movie night is live".to_string(),
                "Everything is playing through “Duet Movie Night”. Enjoy the movie.".to_string(),
            )
        } else if snapshot
            .session
            .listeners
            .iter()
            .any(|l| matches!(l.status, ListenerStatus::Error { .. }))
        {
            (
                "Something needs attention".to_string(),
                "Look at the notes below — the session keeps running in the background."
                    .to_string(),
            )
        } else if snapshot
            .session
            .listeners
            .iter()
            .any(|l| matches!(l.status, ListenerStatus::Waiting { .. }))
        {
            (
                "Waiting for a headphone…".to_string(),
                "The session is running and will connect it automatically when it is back."
                    .to_string(),
            )
        } else if snapshot
            .session
            .listeners
            .iter()
            .any(|l| matches!(l.status, ListenerStatus::Idle))
        {
            (
                "Waiting for a headphone…".to_string(),
                "Assign the missing headphone on the card below; the session keeps running."
                    .to_string(),
            )
        } else {
            (
                "Setting things up…".to_string(),
                "Connecting your headphones to the Duet mix.".to_string(),
            )
        }
    } else if assigned == 0 {
        (
            "Let’s set up your headphones".to_string(),
            "Pick a headphone for each listener, then press Start Movie Night.".to_string(),
        )
    } else if assigned < total {
        (
            "Almost ready".to_string(),
            "Assign a headphone to every listener, then press Start Movie Night.".to_string(),
        )
    } else if all_connected {
        let names = join_names(&names);
        (
            "Ready when you are".to_string(),
            format!("{names} ready. Start Movie Night to share the audio."),
        )
    } else {
        (
            "Almost ready".to_string(),
            "Connect the missing headphone or pick another device, then start Movie Night."
                .to_string(),
        )
    }
}

fn join_names(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [one] => format!("{one} is"),
        [a, b] => format!("{a} and {b} are"),
        many => {
            let (last, rest) = many.split_last().unwrap();
            format!("{} and {} are", rest.join(", "), last)
        }
    }
}

fn rebuild_notices(widgets: &Widgets, snapshot: &Snapshot) {
    let mut items: Vec<(bool, String)> = Vec::new();
    if let Some(notice) = &snapshot.notice {
        items.push((true, notice.clone()));
    }
    for warning in &snapshot.warnings {
        items.push((false, warning.clone()));
    }
    let signature = items
        .iter()
        .map(|(is_error, text)| format!("{}:{text}", if *is_error { "e" } else { "w" }))
        .collect::<Vec<_>>()
        .join("\n");
    if *widgets.notice_sig.borrow() == signature {
        return;
    }
    *widgets.notice_sig.borrow_mut() = signature;

    while let Some(child) = widgets.notice_list.first_child() {
        widgets.notice_list.remove(&child);
    }
    let visible = !items.is_empty();
    for (is_error, text) in items {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.add_css_class("duet-notice");
        row.add_css_class(if is_error {
            "duet-notice-error"
        } else {
            "duet-notice-warning"
        });
        let icon = gtk::Image::from_icon_name(if is_error {
            "dialog-error-symbolic"
        } else {
            "dialog-warning-symbolic"
        });
        icon.set_valign(gtk::Align::Start);
        icon.set_pixel_size(16);
        let label = gtk::Label::new(Some(&text));
        label.set_wrap(true);
        label.set_xalign(0.0);
        label.set_hexpand(true);
        label.set_max_width_chars(70);
        row.append(&icon);
        row.append(&label);
        widgets.notice_list.append(&row);
    }
    widgets.notice_list.set_visible(visible);
}

// ---------------------------------------------------------------------------
// Dialogs
// ---------------------------------------------------------------------------

fn show_alert(app: &Rc<App>, heading: &str, body: &str) {
    let dialog = adw::AlertDialog::builder()
        .heading(heading)
        .body(body)
        .build();
    dialog.add_response("ok", "Got it");
    dialog.set_default_response(Some("ok"));
    dialog.set_close_response("ok");
    dialog.present(Some(&app.window));
}

fn prompt_text(
    app: &Rc<App>,
    heading: &str,
    body: &str,
    initial: &str,
    accept_label: &str,
    on_accept: impl Fn(&Rc<App>, String) + 'static,
) {
    let entry = gtk::Entry::new();
    entry.set_text(initial);
    entry.set_max_length(64);
    entry.set_activates_default(true);
    entry.set_margin_top(12);
    let dialog = adw::AlertDialog::builder()
        .heading(heading)
        .body(body)
        .build();
    dialog.set_extra_child(Some(&entry));
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("accept", accept_label);
    dialog.set_response_appearance("accept", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("accept"));
    dialog.set_close_response("cancel");
    let app_for_response = Rc::clone(app);
    dialog.connect_response(None, move |_, response| {
        if response == "accept" {
            let text = entry.text().trim().to_string();
            if !text.is_empty() {
                on_accept(&app_for_response, text);
            }
        }
    });
    dialog.present(Some(&app.window));
}

fn confirm(
    app: &Rc<App>,
    heading: &str,
    body: &str,
    accept_label: &str,
    destructive: bool,
    on_accept: impl Fn(&Rc<App>) + 'static,
) {
    let dialog = adw::AlertDialog::builder()
        .heading(heading)
        .body(body)
        .build();
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("accept", accept_label);
    dialog.set_response_appearance(
        "accept",
        if destructive {
            adw::ResponseAppearance::Destructive
        } else {
            adw::ResponseAppearance::Suggested
        },
    );
    dialog.set_default_response(Some("accept"));
    dialog.set_close_response("cancel");
    let app_for_response = Rc::clone(app);
    dialog.connect_response(None, move |_, response| {
        if response == "accept" {
            on_accept(&app_for_response);
        }
    });
    dialog.present(Some(&app.window));
}

const ABOUT_BODY: &str = "\
Movie nights for two on Linux.

One virtual output, one PipeWire loopback per listener, separate volume and delay for each headphone. No configuration files are edited; everything is put back when the session ends.

Built with Rust, GTK4, libadwaita and PipeWire.
github.com/MiladKarandish/duet";

// ---------------------------------------------------------------------------
// Window construction
// ---------------------------------------------------------------------------

/// True when an executable named `program` exists on PATH.
fn program_in_path(program: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| {
                dir.join(program).is_file()
                    && std::fs::metadata(dir.join(program))
                        .map(|meta| meta.permissions().mode() & 0o111 != 0)
                        .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

fn mpv_socket_path() -> std::path::PathBuf {
    config::runtime_dir().join("mpv.sock")
}

/// Send `{"command":["add","audio-delay",…]}` to a running mpv IPC socket.
fn send_mpv_ipc(socket: &std::path::Path, delta_ms: i32) -> bool {
    use std::io::Write;
    let Ok(mut stream) = std::os::unix::net::UnixStream::connect(socket) else {
        return false;
    };
    let command = crate::model::mpv_ipc_add_delay(delta_ms);
    stream.write_all(command.as_bytes()).is_ok()
}

/// State behind the Lip Sync dialog so the fine-tune controls can update the
/// text and the mpv command without rebuilding the dialog.
struct LipSyncUi {
    app: Rc<App>,
    info: gtk::Label,
    trim_label: gtk::Label,
    status: gtk::Label,
    command: RefCell<String>,
    trim_ms: Cell<i64>,
    base_advance_ms: Option<i64>,
    socket: std::path::PathBuf,
}

impl LipSyncUi {
    fn advance_ms(&self) -> Option<i64> {
        self.base_advance_ms.map(|base| base + self.trim_ms.get())
    }

    fn refresh(&self) {
        let trim = self.trim_ms.get();
        let text = match self.base_advance_ms {
            Some(base) => {
                let advance = base + trim;
                let mpv_arg = crate::model::mpv_audio_delay_arg(advance);
                let detail = if trim == 0 {
                    format!("{base} ms slowest path")
                } else {
                    format!("{base} ms path {trim:+} ms trim")
                };
                let offset_line = if advance > 0 {
                    format!(
                        "Player offset: advance audio by {:.3} s ({detail})",
                        advance as f64 / 1000.0
                    )
                } else if advance < 0 {
                    format!(
                        "Player offset: delay audio by {:.3} s ({detail})",
                        (-advance) as f64 / 1000.0
                    )
                } else {
                    format!("Player offset: none ({detail})")
                };
                let vlc_ms = -advance;
                format!(
                    "{offset_line}\nmpv:  mpv {mpv_arg} \"movie.mkv\"\nVLC:  Track Synchronization → Audio track: {vlc_ms:+} ms"
                )
            }
            None => "Connect your headphones and start Duet to get a recommendation.".to_string(),
        };
        self.info.set_text(&text);
        self.trim_label.set_text(&format!(
            "Extra lip-sync trim: {trim:+} ms (saved in this profile)"
        ));
        let command = match self.base_advance_ms {
            Some(_) => format!(
                "mpv {} \"movie.mkv\"",
                crate::model::mpv_audio_delay_arg(self.advance_ms().unwrap_or(0))
            ),
            None => "mpv \"movie.mkv\"".to_string(),
        };
        *self.command.borrow_mut() = command;
    }

    fn set_status(&self, text: &str, error: bool) {
        if error {
            self.status.add_css_class("duet-status-error");
        } else {
            self.status.remove_css_class("duet-status-error");
        }
        self.status.set_text(text);
        self.status.set_visible(true);
    }

    fn adjust(&self, delta_ms: i32) {
        if self.base_advance_ms.is_none() {
            self.set_status("Connect your headphones and start Duet first.", true);
            return;
        }
        let current = self.trim_ms.get();
        let limit = crate::model::MAX_LIP_SYNC_TRIM_MS as i64;
        let next = (current + delta_ms as i64).clamp(-limit, limit);
        let actual = (next - current) as i32;
        if actual == 0 {
            self.set_status("Extra lip-sync trim is already at its limit.", true);
            return;
        }
        self.trim_ms.set(next);
        self.refresh();
        self.app
            .send(EngineCommand::AdjustLipSyncTrim { delta_ms: actual });
        if send_mpv_ipc(&self.socket, actual) {
            self.set_status(
                &format!("Trim {actual:+} ms — applied to the running mpv."),
                false,
            );
        } else {
            self.set_status(
                &format!("Trim {actual:+} ms — saved in this profile."),
                false,
            );
        }
    }
}

fn show_lip_sync_dialog(app: &Rc<App>) {
    let snapshot = app.snapshot();
    let (profile, devices) = match snapshot {
        Some(snapshot) => (snapshot.profile, snapshot.devices),
        None => (crate::model::Profile::default(), Vec::new()),
    };

    let mut rows: Vec<String> = Vec::new();
    for listener in &profile.listeners {
        let Some(device_name) = listener.device.as_deref() else {
            continue;
        };
        let Some(device) = devices
            .iter()
            .find(|device| device.sink_name == device_name)
        else {
            continue;
        };
        let total = listener
            .delay_ms
            .saturating_add(crate::model::listener_link_delay_ms(device));
        let link = match device.transport_delay_ms {
            Some(ms) => format!("{ms} ms link"),
            None if device.is_bluetooth() => format!(
                "{} ms link (assumed)",
                crate::model::ASSUMED_BLUETOOTH_DELAY_MS
            ),
            None => "wired".to_string(),
        };
        rows.push(format!(
            "{} · {}\n  {link} + {} ms sync = {total} ms",
            listener.name, device.description, listener.delay_ms
        ));
    }

    let recommended = crate::model::recommended_audio_delay_ms(&profile, &devices);
    let dialog = adw::AlertDialog::builder()
        .heading("Lip Sync")
        .body("Duet can only add delay — it cannot make Bluetooth audio arrive sooner. To line the picture up with your headphones, advance the audio in the player by the slowest path's latency.")
        .build();

    let controls = gtk::Box::new(gtk::Orientation::Vertical, 12);

    if !rows.is_empty() {
        let paths = gtk::Label::new(Some(&rows.join("\n")));
        paths.set_xalign(0.0);
        paths.set_wrap(true);
        paths.add_css_class("duet-small");
        controls.append(&paths);
    }

    let info = gtk::Label::new(None);
    info.set_xalign(0.0);
    info.set_wrap(true);
    info.add_css_class("duet-small");
    controls.append(&info);

    // ---- Fine-tune row -----------------------------------------------------
    let trim_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let earlier = gtk::Button::with_label("Audio earlier");
    earlier.set_tooltip_text(Some("Advance audio by 20 ms (saves to this profile)"));
    let later = gtk::Button::with_label("Audio later");
    later.set_tooltip_text(Some("Delay audio by 20 ms (saves to this profile)"));
    earlier.set_sensitive(recommended.is_some());
    later.set_sensitive(recommended.is_some());
    let trim_label = gtk::Label::new(None);
    trim_label.set_xalign(0.0);
    trim_label.add_css_class("duet-caption");
    trim_row.append(&earlier);
    trim_row.append(&later);
    controls.append(&trim_row);
    controls.append(&trim_label);

    // ---- Action buttons ----------------------------------------------------
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let copy_button = gtk::Button::with_label("Copy mpv command");
    let open_button = gtk::Button::with_label("Open movie in mpv…");
    buttons.append(&copy_button);
    buttons.append(&open_button);
    controls.append(&buttons);

    let status_label = gtk::Label::new(None);
    status_label.set_xalign(0.0);
    status_label.set_wrap(true);
    status_label.add_css_class("duet-caption");
    status_label.set_visible(false);
    controls.append(&status_label);

    let hint = gtk::Label::new(Some(
        "Headphone-to-headphone sync: use Test tone and the Sync delay slider on whichever headset sounds early.",
    ));
    hint.set_xalign(0.0);
    hint.set_wrap(true);
    hint.add_css_class("duet-caption");
    controls.append(&hint);

    dialog.set_extra_child(Some(&controls));
    dialog.add_response("close", "Close");
    dialog.set_default_response(Some("close"));
    dialog.set_close_response("close");

    let base_advance_ms = recommended.map(|ms| {
        // Player advance equals the slowest path; exact value mirrors
        // player_advance_ms with trim = 0.
        ms as i64
    });
    let ui = Rc::new(LipSyncUi {
        app: Rc::clone(app),
        info,
        trim_label,
        status: status_label,
        command: RefCell::new(String::new()),
        trim_ms: Cell::new(profile.lip_sync_trim_ms as i64),
        base_advance_ms,
        socket: mpv_socket_path(),
    });
    ui.refresh();

    {
        let ui = Rc::clone(&ui);
        earlier.connect_clicked(move |_| ui.adjust(20));
    }
    {
        let ui = Rc::clone(&ui);
        later.connect_clicked(move |_| ui.adjust(-20));
    }
    {
        let ui = Rc::clone(&ui);
        copy_button.connect_clicked(move |_| {
            let command = ui.command.borrow().clone();
            if let Some(display) = gtk::gdk::Display::default() {
                display.clipboard().set_text(&command);
                ui.set_status("Copied the mpv command to the clipboard.", false);
            } else {
                ui.set_status("No clipboard is available in this session.", true);
            }
        });
    }
    {
        let ui = Rc::clone(&ui);
        let window = app.window.clone();
        let dialog_for_open = dialog.clone();
        open_button.connect_clicked(move |_| {
            if !program_in_path("mpv") {
                ui.set_status(
                    "mpv was not found in your PATH. Install mpv or copy the command above.",
                    true,
                );
                return;
            }
            let file_dialog = gtk::FileDialog::builder()
                .title("Choose a movie to play in mpv")
                .modal(true)
                .build();
            let ui = Rc::clone(&ui);
            let dialog = dialog_for_open.clone();
            file_dialog.open(
                Some(&window),
                None::<&gtk::gio::Cancellable>,
                move |result| {
                    let Ok(file) = result else {
                        return; // cancelled or dismissed
                    };
                    let Some(path) = file.path() else {
                        return;
                    };
                    if let Some(parent) = ui.socket.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::remove_file(&ui.socket);
                    let advance = ui.advance_ms().unwrap_or(0);
                    let mut mpv = std::process::Command::new("mpv");
                    mpv.arg(crate::model::mpv_audio_delay_arg(advance));
                    mpv.arg(format!("--input-ipc-server={}", ui.socket.display()));
                    mpv.arg("--")
                        .arg(&path)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null());
                    match mpv.spawn() {
                        Ok(_) => {
                            let _ = dialog.close();
                        }
                        Err(err) => {
                            ui.set_status(&format!("Could not start mpv: {err}"), true);
                        }
                    }
                },
            );
        });
    }

    dialog.present(Some(&app.window));
}

/// Per-app routing: list apps currently playing audio and let the user pick
/// which ones go through the Duet mix (both headphones) and which bypass it.
fn show_apps_dialog(app: &Rc<App>) {
    let Some(snapshot) = app.snapshot() else {
        return;
    };

    let dialog = adw::AlertDialog::builder().heading("Playing Apps").build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 10);

    let intro = gtk::Label::new(Some(
        "Apps switched on play through Duet Movie Night on both headphones. Apps switched off bypass Duet and play directly to your usual output. The choice is saved in this profile.",
    ));
    intro.set_xalign(0.0);
    intro.set_wrap(true);
    intro.add_css_class("duet-small");
    content.append(&intro);

    if !snapshot.session.running {
        let hint = gtk::Label::new(Some(
            "Start Movie Night first. Apps that are playing will show up here.",
        ));
        hint.set_xalign(0.0);
        hint.set_wrap(true);
        hint.add_css_class("duet-caption");
        content.append(&hint);
    } else if snapshot.app_streams.is_empty() {
        let hint = gtk::Label::new(Some(
            "No apps are playing audio right now. Start a movie or music, then reopen this window.",
        ));
        hint.set_xalign(0.0);
        hint.set_wrap(true);
        hint.add_css_class("duet-caption");
        content.append(&hint);
    } else {
        for app_stream in &snapshot.app_streams {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            let name = gtk::Label::new(Some(&app_stream.app_name));
            name.set_xalign(0.0);
            name.set_hexpand(true);
            name.set_ellipsize(gtk::pango::EllipsizeMode::End);
            let toggle = gtk::Switch::new();
            toggle.set_active(!app_stream.excluded);
            toggle.set_valign(gtk::Align::Center);
            toggle.set_tooltip_text(Some(
                "On: play through both headphones. Off: bypass Duet and play directly.",
            ));
            let app_name = app_stream.app_name.clone();
            let app_for_toggle = Rc::clone(app);
            toggle.connect_state_set(move |_, state| {
                app_for_toggle.send(EngineCommand::SetAppIncluded {
                    app_name: app_name.clone(),
                    included: state,
                });
                glib::Propagation::Proceed
            });
            row.append(&name);
            row.append(&toggle);
            content.append(&row);
        }
    }

    dialog.set_extra_child(Some(&content));
    dialog.add_response("close", "Close");
    dialog.set_default_response(Some("close"));
    dialog.set_close_response("close");
    dialog.present(Some(&app.window));
}

fn load_css() {
    let Some(display) = gtk::gdk::Display::default() else {
        return;
    };
    let provider = gtk::CssProvider::new();
    provider.load_from_string(include_str!("style.css"));
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

fn menu_item(icon: &str, label: &str) -> gtk::Button {
    let button = gtk::Button::new();
    button.add_css_class("flat");
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let image = gtk::Image::from_icon_name(icon);
    let text = gtk::Label::new(Some(label));
    text.set_xalign(0.0);
    text.set_hexpand(true);
    row.append(&image);
    row.append(&text);
    button.set_child(Some(&row));
    button
}

fn icon_label_button(icon: &str, label: &str) -> (gtk::Button, gtk::Image, gtk::Label) {
    let image = gtk::Image::from_icon_name(icon);
    let text = gtk::Label::new(Some(label));
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.set_halign(gtk::Align::Center);
    row.append(&image);
    row.append(&text);
    let button = gtk::Button::new();
    button.set_child(Some(&row));
    (button, image, text)
}

fn build_app(
    application: &adw::Application,
    cmd_tx: Sender<EngineCommand>,
    initial: Snapshot,
) -> Rc<App> {
    load_css();

    let profile = &initial.profile;

    // ---- Hero card ---------------------------------------------------------
    let hero_title = gtk::Label::new(Some("Ready when you are"));
    hero_title.set_xalign(0.0);
    hero_title.set_wrap(true);
    hero_title.add_css_class("duet-hero-title");

    let hero_subtitle = gtk::Label::new(None);
    hero_subtitle.set_xalign(0.0);
    hero_subtitle.set_wrap(true);
    hero_subtitle.add_css_class("duet-hero-sub");

    let hero_text_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
    hero_text_box.set_hexpand(true);
    hero_text_box.append(&hero_title);
    hero_text_box.append(&hero_subtitle);

    let profile_names: Vec<&str> = initial
        .config
        .profiles
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    let profile_dropdown = gtk::DropDown::from_strings(&profile_names);
    profile_dropdown.set_tooltip_text(Some("Switch profile"));
    profile_dropdown.set_valign(gtk::Align::Start);

    let hero_top = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    hero_top.append(&hero_text_box);
    hero_top.append(&profile_dropdown);

    let (primary_button, primary_icon, primary_label) =
        icon_label_button("media-playback-start-symbolic", "Start Movie Night");
    primary_button.add_css_class("pill");
    primary_button.add_css_class("duet-primary");
    primary_button.add_css_class("suggested-action");

    let (tone_button, _tone_icon, _tone_label) =
        icon_label_button("audio-volume-high-symbolic", "Test tone");
    tone_button.add_css_class("pill");
    tone_button.add_css_class("duet-secondary");
    tone_button.set_tooltip_text(Some(
        "Play four identical ticks through both headphones to check their timing",
    ));
    tone_button.set_sensitive(false);

    let actions_row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    actions_row.append(&primary_button);
    actions_row.append(&tone_button);

    let master_icon = gtk::Image::from_icon_name("audio-volume-high-symbolic");
    master_icon.add_css_class("duet-dim");
    let master_caption = gtk::Label::new(Some("Master"));
    master_caption.add_css_class("duet-small");
    master_caption.add_css_class("duet-dim");
    let master_scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 100.0, 1.0);
    master_scale.set_draw_value(false);
    master_scale.set_hexpand(true);
    master_scale.set_increments(1.0, 10.0);
    master_scale.set_value(profile.master_volume as f64);
    master_scale.add_css_class("duet-master-scale");
    master_scale.set_valign(gtk::Align::Center);
    master_scale.set_tooltip_text(Some(
        "Overall volume of the Duet mix (also your media keys while the session runs)",
    ));
    let master_value = gtk::Label::new(Some(&format!("{}%", profile.master_volume)));
    master_value.set_width_chars(5);
    master_value.set_xalign(1.0);
    master_value.add_css_class("duet-small");
    let master_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    master_row.append(&master_icon);
    master_row.append(&master_caption);
    master_row.append(&master_scale);
    master_row.append(&master_value);

    let notice_list = gtk::Box::new(gtk::Orientation::Vertical, 8);
    notice_list.set_visible(false);

    let hero_card = gtk::Box::new(gtk::Orientation::Vertical, 14);
    hero_card.add_css_class("card");
    hero_card.add_css_class("duet-hero");
    hero_card.append(&hero_top);
    hero_card.append(&actions_row);
    hero_card.append(&master_row);
    hero_card.append(&notice_list);

    // ---- Listeners ---------------------------------------------------------
    let listeners_heading = gtk::Label::new(Some("Listeners"));
    listeners_heading.set_xalign(0.0);
    listeners_heading.set_hexpand(true);
    listeners_heading.add_css_class("duet-heading");

    let listeners_hint = gtk::Label::new(Some("Each person sets their own volume and delay."));
    listeners_hint.add_css_class("duet-caption");
    listeners_hint.set_valign(gtk::Align::End);

    let listeners_header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    listeners_header.append(&listeners_heading);
    listeners_header.append(&listeners_hint);

    let cards_row = gtk::Box::new(gtk::Orientation::Horizontal, 18);
    cards_row.set_homogeneous(true);
    cards_row.set_valign(gtk::Align::Start);

    let mut cards: Vec<Rc<ListenerCard>> = Vec::new();
    for (index, listener) in initial.profile.listeners.iter().enumerate() {
        let card = ListenerCard::new(listener, index, &initial.devices, cmd_tx.clone());
        cards_row.append(&card.root);
        cards.push(card);
    }

    let footer = gtk::Label::new(Some(
        "While a session runs, audio plays through a temporary “Duet Movie Night” output. Nothing is changed permanently.",
    ));
    footer.set_wrap(true);
    footer.set_justify(gtk::Justification::Center);
    footer.set_xalign(0.5);
    footer.add_css_class("duet-footer");

    let content = gtk::Box::new(gtk::Orientation::Vertical, 18);
    content.set_margin_top(28);
    content.set_margin_bottom(32);
    content.set_margin_start(22);
    content.set_margin_end(22);
    content.append(&hero_card);
    content.append(&listeners_header);
    content.append(&cards_row);
    content.append(&footer);

    let clamp = adw::Clamp::new();
    clamp.set_maximum_size(900);
    clamp.set_tightening_threshold(620);
    clamp.set_child(Some(&content));

    let scrolled = gtk::ScrolledWindow::new();
    scrolled.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scrolled.set_vexpand(true);
    scrolled.set_child(Some(&clamp));

    // ---- Header bar / menu -------------------------------------------------
    let menu_popover = gtk::Popover::new();
    let menu_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
    menu_box.set_margin_top(6);
    menu_box.set_margin_bottom(6);
    menu_box.set_margin_start(6);
    menu_box.set_margin_end(6);

    let item_new = menu_item("list-add-symbolic", "New Profile…");
    let item_rename = menu_item("document-edit-symbolic", "Rename Profile…");
    let item_delete = menu_item("user-trash-symbolic", "Delete Profile");
    let sep1 = gtk::Separator::new(gtk::Orientation::Horizontal);
    let item_apps = menu_item("applications-multimedia-symbolic", "Playing Apps…");
    item_apps.set_tooltip_text(Some(
        "Choose which apps play through Duet and which bypass it",
    ));
    let item_resync = menu_item("view-refresh-symbolic", "Re-sync Audio");
    item_resync.set_tooltip_text(Some(
        "Restart both headphone audio paths (fixes stuck or drifting sound)",
    ));
    let item_sync = menu_item("preferences-desktop-balance-symbolic", "Lip Sync…");
    let sep2 = gtk::Separator::new(gtk::Orientation::Horizontal);
    let item_about = menu_item("help-about-symbolic", "About Duet");
    let item_quit = menu_item("application-exit-symbolic", "Quit");
    menu_box.append(&item_new);
    menu_box.append(&item_rename);
    menu_box.append(&item_delete);
    menu_box.append(&sep1);
    menu_box.append(&item_apps);
    menu_box.append(&item_resync);
    menu_box.append(&item_sync);
    menu_box.append(&sep2);
    menu_box.append(&item_about);
    menu_box.append(&item_quit);
    menu_popover.set_child(Some(&menu_box));

    let menu_button = gtk::MenuButton::new();
    menu_button.set_icon_name("open-menu-symbolic");
    menu_button.set_popover(Some(&menu_popover));
    menu_button.add_css_class("flat");
    menu_button.set_tooltip_text(Some("Menu"));

    let header_bar = adw::HeaderBar::new();
    header_bar.pack_end(&menu_button);

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header_bar);
    toolbar_view.set_content(Some(&scrolled));

    let window = adw::ApplicationWindow::builder()
        .application(application)
        .title("Duet")
        .default_width(1000)
        .default_height(820)
        .width_request(760)
        .height_request(600)
        .build();
    window.set_content(Some(&toolbar_view));

    // ---- Assemble state ----------------------------------------------------
    let master_cmd = cmd_tx.clone();
    let master_debounce = Debounced::new(Duration::from_millis(80), move |volume: u8| {
        let _ = master_cmd.send(EngineCommand::SetMasterVolume { volume });
    });

    let app = Rc::new(App {
        cmd_tx: cmd_tx.clone(),
        window,
        widgets: Widgets {
            hero_title,
            hero_subtitle,
            primary_button: primary_button.clone(),
            primary_icon,
            primary_label,
            tone_button: tone_button.clone(),
            notice_list,
            notice_sig: RefCell::new(String::new()),
            profile_dropdown: profile_dropdown.clone(),
            profile_names: RefCell::new(Vec::new()),
            master_scale: master_scale.clone(),
            master_value,
            master_pending: Cell::new(None),
            master_debounce,
            cards,
        },
        state: UiState {
            last: RefCell::new(None),
            updating: Cell::new(false),
        },
    });

    // ---- Signals: hero -----------------------------------------------------
    {
        let app = Rc::clone(&app);
        primary_button.connect_clicked(move |_| {
            let running = app.snapshot().map(|s| s.session.running).unwrap_or(false);
            app.send(if running {
                EngineCommand::Stop
            } else {
                EngineCommand::Start
            });
        });
    }
    {
        let app = Rc::clone(&app);
        tone_button.connect_clicked(move |_| {
            app.send(EngineCommand::PlayTestTone);
        });
    }
    {
        let app = Rc::clone(&app);
        master_scale.connect_value_changed(move |scale| {
            if app.state.updating.get() {
                return;
            }
            let volume = scale.value().round().clamp(0.0, 100.0) as u8;
            app.widgets.master_value.set_text(&format!("{volume}%"));
            app.widgets
                .master_pending
                .set(Some((volume, Instant::now())));
            app.widgets.master_debounce.send(volume);
        });
    }
    {
        let app = Rc::clone(&app);
        profile_dropdown.connect_selected_notify(move |dropdown| {
            if app.state.updating.get() {
                return;
            }
            let index = dropdown.selected() as usize;
            let target = app.snapshot().and_then(|snapshot| {
                snapshot
                    .config
                    .profiles
                    .get(index)
                    .map(|profile| profile.id.clone())
                    .filter(|id| *id != snapshot.config.active_profile)
            });
            if let Some(id) = target {
                app.send(EngineCommand::SetProfile { id });
            }
        });
    }

    // ---- Signals: menu -----------------------------------------------------
    {
        let app = Rc::clone(&app);
        let popover = menu_popover.clone();
        item_new.connect_clicked(move |_| {
            popover.popdown();
            let app_dialog = Rc::clone(&app);
            prompt_text(
                &app_dialog,
                "New Profile",
                "Create a new profile from a copy of the current one. You can change headphones, volumes and delays afterwards.",
                "",
                "Create",
                |app, name| app.send(EngineCommand::AddProfile { name }),
            );
        });
    }
    {
        let app = Rc::clone(&app);
        let popover = menu_popover.clone();
        item_rename.connect_clicked(move |_| {
            popover.popdown();
            let Some(snapshot) = app.snapshot() else {
                return;
            };
            let current_id = snapshot.config.active_profile.clone();
            let current_name = snapshot.profile.name.clone();
            let app_dialog = Rc::clone(&app);
            prompt_text(
                &app_dialog,
                "Rename Profile",
                "Choose a name for this profile.",
                &current_name,
                "Rename",
                move |app, name| {
                    app.send(EngineCommand::RenameProfile {
                        id: current_id.clone(),
                        name,
                    })
                },
            );
        });
    }
    {
        let app = Rc::clone(&app);
        let popover = menu_popover.clone();
        item_delete.connect_clicked(move |_| {
            popover.popdown();
            let Some(snapshot) = app.snapshot() else { return };
            if snapshot.config.profiles.len() <= 1 {
                let app_dialog = Rc::clone(&app);
                show_alert(
                    &app_dialog,
                    "Delete Profile",
                    "Duet needs at least one profile, so this one cannot be deleted.",
                );
                return;
            }
            let id = snapshot.config.active_profile.clone();
            let name = snapshot.profile.name.clone();
            let app_dialog = Rc::clone(&app);
            confirm(
                &app_dialog,
                &format!("Delete “{name}”?"),
                "The profile and its saved headphones, volumes and delays will be removed. Your other profiles are not touched.",
                "Delete",
                true,
                move |app| app.send(EngineCommand::DeleteProfile { id: id.clone() }),
            );
        });
    }
    {
        let app = Rc::clone(&app);
        let popover = menu_popover.clone();
        item_apps.connect_clicked(move |_| {
            popover.popdown();
            let app_dialog = Rc::clone(&app);
            show_apps_dialog(&app_dialog);
        });
    }
    {
        let app = Rc::clone(&app);
        let popover = menu_popover.clone();
        item_resync.connect_clicked(move |_| {
            popover.popdown();
            app.send(EngineCommand::Resync);
        });
    }
    {
        let app = Rc::clone(&app);
        let popover = menu_popover.clone();
        item_sync.connect_clicked(move |_| {
            popover.popdown();
            let app_dialog = Rc::clone(&app);
            show_lip_sync_dialog(&app_dialog);
        });
    }
    {
        let app = Rc::clone(&app);
        let popover = menu_popover.clone();
        item_about.connect_clicked(move |_| {
            popover.popdown();
            let app_dialog = Rc::clone(&app);
            show_alert(
                &app_dialog,
                &format!("Duet {}", env!("CARGO_PKG_VERSION")),
                ABOUT_BODY,
            );
        });
    }
    {
        let app = Rc::clone(&app);
        let popover = menu_popover.clone();
        item_quit.connect_clicked(move |_| {
            popover.popdown();
            app.window.close();
        });
    }

    // ---- Window close: end the session cleanly -----------------------------
    {
        let app = Rc::clone(&app);
        let window = app.window.clone();
        window.connect_close_request(move |_| {
            app.send(EngineCommand::Quit);
            glib::Propagation::Proceed
        });
    }

    // ---- Keyboard shortcuts -------------------------------------------------
    {
        let group = gio::SimpleActionGroup::new();

        let toggle_session = gio::SimpleAction::new("toggle-session", None);
        {
            let app = Rc::clone(&app);
            toggle_session.connect_activate(move |_, _| {
                let running = app.snapshot().map(|s| s.session.running).unwrap_or(false);
                app.send(if running {
                    EngineCommand::Stop
                } else {
                    EngineCommand::Start
                });
            });
        }
        gio::prelude::ActionMapExt::add_action(&group, &toggle_session);

        let test_tone = gio::SimpleAction::new("test-tone", None);
        {
            let app = Rc::clone(&app);
            test_tone.connect_activate(move |_, _| app.send(EngineCommand::PlayTestTone));
        }
        gio::prelude::ActionMapExt::add_action(&group, &test_tone);

        let lip_sync = gio::SimpleAction::new("lip-sync", None);
        {
            let app = Rc::clone(&app);
            lip_sync.connect_activate(move |_, _| show_lip_sync_dialog(&app));
        }
        gio::prelude::ActionMapExt::add_action(&group, &lip_sync);

        let resync = gio::SimpleAction::new("resync", None);
        {
            let app = Rc::clone(&app);
            resync.connect_activate(move |_, _| app.send(EngineCommand::Resync));
        }
        gio::prelude::ActionMapExt::add_action(&group, &resync);

        app.window.insert_action_group("win", Some(&group));
        application.set_accels_for_action("win.toggle-session", &["<Control>Return"]);
        application.set_accels_for_action("win.test-tone", &["<Control>t"]);
        application.set_accels_for_action("win.lip-sync", &["<Control>l"]);
        application.set_accels_for_action("win.resync", &["<Control>r"]);
    }

    app
}

fn present_window(
    application: &adw::Application,
    cmd_tx: Sender<EngineCommand>,
    snapshots: async_channel::Receiver<Snapshot>,
) {
    if let Some(existing) = application.active_window() {
        existing.present();
        return;
    }

    let initial = match snapshots.recv_blocking() {
        Ok(snapshot) => snapshot,
        Err(_) => {
            eprintln!("error: the Duet audio engine stopped unexpectedly");
            application.quit();
            return;
        }
    };

    let app = build_app(application, cmd_tx, initial.clone());
    app.refresh(initial);
    app.window.present();

    // Development helper: open the lip-sync dialog shortly after launch so it
    // can be inspected/screenshotted without clicking (DUET_OPEN_LIP_SYNC=1).
    if std::env::var_os("DUET_OPEN_LIP_SYNC").is_some() {
        let app = Rc::clone(&app);
        let _ = glib::timeout_add_local(Duration::from_millis(900), move || {
            show_lip_sync_dialog(&app);
            glib::ControlFlow::Break
        });
    }

    // Development / documentation helper: render the window to a PNG once it
    // has settled, then close (set DUET_SCREENSHOT=/path/to.png).
    if let Some(path) = std::env::var_os("DUET_SCREENSHOT") {
        let path = std::path::PathBuf::from(path);
        let app = Rc::clone(&app);
        let _ = glib::timeout_add_seconds_local(2, move || {
            if let Err(err) = save_window_png(&app.window, &path) {
                eprintln!("could not save screenshot to {}: {err:#}", path.display());
            }
            app.window.close();
            glib::ControlFlow::Break
        });
    }

    let weak = Rc::downgrade(&app);
    std::mem::drop(glib::spawn_future_local(async move {
        while let Ok(snapshot) = snapshots.recv().await {
            let Some(app) = weak.upgrade() else {
                break;
            };
            app.refresh(snapshot);
        }
    }));
}

/// Render a window into a PNG with GTK's own renderer (works without any
/// compositor screenshot permissions).
fn save_window_png(window: &adw::ApplicationWindow, path: &std::path::Path) -> Result<()> {
    let width = window.width();
    let height = window.height();
    if width <= 0 || height <= 0 {
        anyhow::bail!("window is not mapped yet");
    }
    let paintable = gtk::WidgetPaintable::new(Some(window));
    let snapshot = gtk::Snapshot::new();
    paintable.snapshot(&snapshot, width as f64, height as f64);
    let node = snapshot
        .to_node()
        .ok_or_else(|| anyhow::anyhow!("the window produced nothing to render"))?;
    let renderer = window
        .renderer()
        .ok_or_else(|| anyhow::anyhow!("the window has no renderer"))?;
    let viewport = gtk::graphene::Rect::new(0.0, 0.0, width as f32, height as f32);
    let texture = renderer.render_texture(&node, Some(&viewport));
    texture
        .save_to_png(path)
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    Ok(())
}

/// Launch the GUI. `auto_start` immediately starts a session (used by
/// `duet start`). With `demo`, a simulated pair of headphones is used instead
/// of PipeWire and nothing is saved or played.
pub fn run(auto_start: bool, demo: bool) -> Result<()> {
    let (backend, config, config_path, runtime_path): (
        Box<dyn AudioBackend>,
        _,
        Option<std::path::PathBuf>,
        Option<std::path::PathBuf>,
    ) = if demo {
        (
            Box::new(MockBackend::new(demo::devices())),
            demo::config(),
            None,
            None,
        )
    } else {
        let config = config::load().context("could not load the Duet configuration")?;
        (
            Box::new(PipeWireBackend::new()),
            config,
            Some(config::config_path()),
            Some(runtime::record_path()),
        )
    };
    let engine = Engine::new(backend, config, config_path, runtime_path);

    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<EngineCommand>();
    let (snapshot_tx, snapshot_rx) = async_channel::unbounded::<Snapshot>();
    let worker_handle = worker::spawn_worker(engine, cmd_rx, snapshot_tx);

    let application = adw::Application::builder().application_id(APP_ID).build();
    {
        let cmd_tx = cmd_tx.clone();
        let snapshot_rx = snapshot_rx.clone();
        // Auto-start only for the first activation of the primary instance.
        // A second `duet start` that merely raises an existing window must not
        // start (and immediately tear down) a session in its own process.
        let auto_start_once = Cell::new(auto_start);
        application.connect_activate(move |app| {
            present_window(app, cmd_tx.clone(), snapshot_rx.clone());
            if auto_start_once.replace(false) {
                let _ = cmd_tx.send(EngineCommand::Start);
            }
        });
    }

    // Ctrl+C / SIGTERM close the window gracefully, which ends the session
    // through the normal path instead of leaving loopbacks behind.
    let stop_requested = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let flag = stop_requested.clone();
        let _ = ctrlc::set_handler(move || {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });
    }
    {
        let flag = stop_requested.clone();
        let app = application.clone();
        let _ = glib::timeout_add_local(Duration::from_millis(200), move || {
            if flag.load(std::sync::atomic::Ordering::SeqCst) {
                app.quit();
            }
            glib::ControlFlow::Continue
        });
    }

    // The CLI arguments were already consumed by clap; keep GTK from treating
    // a subcommand such as `start` as a file to open.
    let _ = application.run_with_args(&["duet"]);

    // Make sure the session is torn down before the process exits.
    let _ = cmd_tx.send(EngineCommand::Quit);
    let _ = worker_handle.join();
    Ok(())
}
