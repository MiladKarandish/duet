//! GTK4 + libadwaita front-end for Duet.

mod calibrate;
mod card;
mod hands_off_ui;
mod measure_ui;
mod shortcuts;
mod tray;

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use gtk::gio;
use gtk::gio::prelude::ApplicationExtManual;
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
use crate::media::SystemMediaControl;
use crate::model::MAX_LISTENERS;
use crate::qr::{self, QrCode};
use crate::remote::{RemoteLink, RemoteServer};
use crate::runtime;
use crate::worker::{self, EngineCommand};

use card::ListenerCard;

const APP_ID: &str = "io.github.miladkarandish.Duet";
const PENDING_TIMEOUT: Duration = Duration::from_secs(4);
/// Keep a just-toggled Keep-running-in-the-background choice authoritative
/// while the worker catches up, even if the audio stack is slow.
const CLOSE_HINT_TIMEOUT: Duration = Duration::from_secs(15);
/// Give up waiting for Movie Night to start around a queued movie file after
/// this long, so a cancelled or stuck start cannot surprise the user later.
const PENDING_MOVIE_TIMEOUT: Duration = Duration::from_secs(30);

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
    cards_grid: gtk::Grid,
    cards: RefCell<Vec<Rc<ListenerCard>>>,
    add_listener_button: gtk::Button,
    remote_menu_label: gtk::Label,
}

#[derive(Debug, Clone)]
pub(super) struct IntegrationEvent {
    pub(super) service: u64,
    pub(super) kind: IntegrationEventKind,
}

#[derive(Debug, Clone)]
pub(super) enum IntegrationEventKind {
    TrayShow,
    TrayToggleSession,
    TrayQuit,
    ShortcutPressed(String),
    ShortcutsBound,
    ShortcutsError(String),
}

static NEXT_INTEGRATION_SERVICE: AtomicU64 = AtomicU64::new(1);

pub(super) fn next_integration_service_id() -> u64 {
    NEXT_INTEGRATION_SERVICE.fetch_add(1, Ordering::Relaxed)
}

struct App {
    cmd_tx: Sender<EngineCommand>,
    window: adw::ApplicationWindow,
    widgets: Widgets,
    state: UiState,
    /// The phone-remote HTTP server, present only while the user has switched
    /// it on. Dropping it closes the listening socket.
    remote: RefCell<Option<RemoteServer>>,
    /// The open flash-&-click calibration wizard, if any.
    calibration_ui: RefCell<Option<Rc<calibrate::CalibrationUi>>>,
    /// The open microphone/loopback latency measurement dialog, if any.
    measure_ui: RefCell<Option<Rc<measure_ui::MeasureUi>>>,
    /// Movie file waiting for an engine start before mpv is launched, with
    /// the time the request was made.
    pending_movie: RefCell<Option<(PathBuf, Instant)>>,
    /// True when the user explicitly chose Quit (so close-to-background lets it go).
    quitting: Cell<bool>,
    /// The mpv process Duet launched for a movie, if it is still running.
    mpv: RefCell<Option<std::process::Child>>,
    /// True for `--demo`, where movie playback must stay off.
    demo: bool,
    /// Most recent Keep-running-in-the-background choice while the worker
    /// catches up, so closing the window immediately after toggling it does
    /// not read a stale snapshot.
    close_hint: Cell<Option<(bool, Instant)>>,
    /// Best-effort StatusNotifier tray service, when enabled and available.
    tray: RefCell<Option<tray::TrayService>>,
    tray_id: Cell<Option<u64>>,
    tray_error: RefCell<Option<String>>,
    /// Best-effort XDG portal global-shortcuts service, when enabled.
    shortcuts: RefCell<Option<shortcuts::ShortcutsService>>,
    shortcuts_id: Cell<Option<u64>>,
    shortcuts_error: RefCell<Option<String>>,
    integration_tx: Sender<IntegrationEvent>,
    integration_rx: RefCell<Option<Receiver<IntegrationEvent>>>,
}

impl App {
    /// Remember and send the background preference immediately, before the
    /// worker round-trip updates the snapshot.
    fn set_close_to_background(&self, enabled: bool) {
        self.close_hint.set(Some((enabled, Instant::now())));
        self.send(EngineCommand::SetCloseToBackground { enabled });
    }

    fn close_to_background_preference(&self) -> bool {
        if let Some((enabled, at)) = self.close_hint.get() {
            if at.elapsed() < CLOSE_HINT_TIMEOUT {
                return enabled;
            }
        }
        self.snapshot()
            .map(|snapshot| snapshot.config.hands_off.close_to_background)
            .unwrap_or(false)
    }

    fn send(&self, command: EngineCommand) {
        if matches!(command, EngineCommand::Stop) {
            // A pending movie request belongs to the Start it issued; ending
            // Movie Night cancels it.
            self.pending_movie.borrow_mut().take();
        }
        let _ = self.cmd_tx.send(command);
    }

    fn snapshot(&self) -> Option<Snapshot> {
        self.state.last.borrow().clone()
    }

    fn remote_enabled(&self) -> bool {
        self.remote.borrow().is_some()
    }

    fn remote_links(&self) -> Vec<RemoteLink> {
        self.remote
            .borrow()
            .as_ref()
            .map(RemoteServer::links)
            .unwrap_or_default()
    }

    /// Start the opt-in phone remote. Every listener receives a fresh token;
    /// nothing listens on the network until this succeeds.
    fn enable_remote(&self) -> Result<()> {
        let mut slot = self.remote.borrow_mut();
        if slot.is_some() {
            return Ok(());
        }
        let snapshot = self
            .snapshot()
            .context("Duet is still starting — try again in a moment")?;
        let media = std::sync::Arc::new(SystemMediaControl::new());
        let server = RemoteServer::start(self.cmd_tx.clone(), &snapshot, media)?;
        *slot = Some(server);
        Ok(())
    }

    fn disable_remote(&self) {
        self.remote.borrow_mut().take();
    }

    fn calibration_ui(&self) -> Option<Rc<calibrate::CalibrationUi>> {
        self.calibration_ui.borrow().clone()
    }

    fn set_calibration_ui(&self, ui: Rc<calibrate::CalibrationUi>) {
        *self.calibration_ui.borrow_mut() = Some(ui);
    }

    fn clear_calibration_ui(&self) {
        self.calibration_ui.borrow_mut().take();
    }

    fn measure_ui(&self) -> Option<Rc<measure_ui::MeasureUi>> {
        self.measure_ui.borrow().clone()
    }

    fn set_measure_ui(&self, ui: Rc<measure_ui::MeasureUi>) {
        *self.measure_ui.borrow_mut() = Some(ui);
    }

    fn clear_measure_ui(&self) {
        self.measure_ui.borrow_mut().take();
    }

    fn is_demo(&self) -> bool {
        self.demo
    }

    fn integration_error(&self) -> Option<String> {
        let mut messages = Vec::new();
        if let Some(error) = self.tray_error.borrow().clone() {
            messages.push(error);
        }
        if let Some(error) = self.shortcuts_error.borrow().clone() {
            messages.push(error);
        }
        if messages.is_empty() {
            None
        } else {
            Some(messages.join("\n"))
        }
    }

    fn shutdown_services(&self) {
        self.tray_id.set(None);
        self.shortcuts_id.set(None);
        self.tray.borrow_mut().take();
        self.shortcuts.borrow_mut().take();
        if let Some(ui) = self.measure_ui() {
            ui.shutdown();
        }
    }

    fn cancel_measurement_if_running(&self) {
        if let Some(ui) = self.measure_ui() {
            ui.cancel_running();
        }
    }

    /// Quit immediately and cleanly, even when a modal dialog is open (a
    /// regular window.close() would dismiss the dialog first instead of
    /// closing Duet).
    fn quit_now(&self) {
        self.quitting.set(true);
        self.shutdown_services();
        self.disable_remote();
        self.stop_mpv();
        self.send(EngineCommand::Quit);
        self.window.destroy();
    }

    fn toggle_session(&self) {
        let running = self
            .snapshot()
            .map(|snapshot| snapshot.session.running)
            .unwrap_or(false);
        self.send(if running {
            EngineCommand::Stop
        } else {
            EngineCommand::Start
        });
    }

    /// Returns whether the requested state was applied synchronously. A
    /// failed enable sends the observed `false` back to the worker so the
    /// saved preference and switch agree.
    fn set_tray_icon(&self, enabled: bool) -> bool {
        if self.demo {
            if enabled {
                *self.tray_error.borrow_mut() =
                    Some("Desktop integration is disabled in demo mode.".to_string());
                self.send(EngineCommand::SetTrayIcon { enabled: false });
                return false;
            }
            return true;
        }
        if !enabled {
            self.tray_id.set(None);
            self.tray.borrow_mut().take();
            self.tray_error.borrow_mut().take();
            self.send(EngineCommand::SetTrayIcon { enabled: false });
            return true;
        }
        if self.tray.borrow().is_some() {
            return true;
        }
        match tray::TrayService::start(self.integration_tx.clone()) {
            Ok(service) => {
                self.tray_id.set(Some(service.id()));
                *self.tray.borrow_mut() = Some(service);
                self.tray_error.borrow_mut().take();
                self.send(EngineCommand::SetTrayIcon { enabled: true });
                true
            }
            Err(err) => {
                self.tray_id.set(None);
                *self.tray_error.borrow_mut() = Some(format!(
                    "Tray icon is not available on this desktop: {err:#}"
                ));
                self.send(EngineCommand::SetTrayIcon { enabled: false });
                false
            }
        }
    }

    fn set_global_shortcuts(&self, enabled: bool) -> bool {
        if self.demo {
            if enabled {
                *self.shortcuts_error.borrow_mut() =
                    Some("Desktop integration is disabled in demo mode.".to_string());
                self.send(EngineCommand::SetGlobalShortcuts { enabled: false });
                return false;
            }
            return true;
        }
        if !enabled {
            self.shortcuts_id.set(None);
            self.shortcuts.borrow_mut().take();
            self.shortcuts_error.borrow_mut().take();
            self.send(EngineCommand::SetGlobalShortcuts { enabled: false });
            return true;
        }
        if self.shortcuts.borrow().is_some() {
            return true;
        }
        self.shortcuts_error.borrow_mut().take();
        match shortcuts::ShortcutsService::start(self.integration_tx.clone()) {
            Ok(service) => {
                self.shortcuts_id.set(Some(service.id()));
                *self.shortcuts.borrow_mut() = Some(service);
                self.send(EngineCommand::SetGlobalShortcuts { enabled: true });
                true
            }
            Err(err) => {
                self.shortcuts_id.set(None);
                *self.shortcuts_error.borrow_mut() =
                    Some(format!("Global shortcuts are not available: {err:#}"));
                self.send(EngineCommand::SetGlobalShortcuts { enabled: false });
                false
            }
        }
    }

    fn handle_integration_event(&self, event: IntegrationEvent) {
        match event.kind {
            IntegrationEventKind::TrayShow => {
                if self.tray_id.get() == Some(event.service) {
                    self.window.present();
                }
            }
            IntegrationEventKind::TrayToggleSession => {
                if self.tray_id.get() == Some(event.service) {
                    self.toggle_session();
                }
            }
            IntegrationEventKind::TrayQuit => {
                if self.tray_id.get() == Some(event.service) {
                    self.quit_now();
                }
            }
            IntegrationEventKind::ShortcutPressed(id) => {
                if self.shortcuts_id.get() == Some(event.service) {
                    match id.as_str() {
                        "toggle-session" => self.toggle_session(),
                        "test-tone" => self.send(EngineCommand::PlayTestTone),
                        _ => {}
                    }
                }
            }
            IntegrationEventKind::ShortcutsBound => {
                if self.shortcuts_id.get() == Some(event.service) {
                    self.shortcuts_error.borrow_mut().take();
                }
            }
            IntegrationEventKind::ShortcutsError(message) => {
                if self.shortcuts_id.get() == Some(event.service) {
                    *self.shortcuts_error.borrow_mut() = Some(message);
                    self.shortcuts_id.set(None);
                    self.shortcuts.borrow_mut().take();
                    self.send(EngineCommand::SetGlobalShortcuts { enabled: false });
                }
            }
        }
    }

    /// True when Duet can launch a movie player; otherwise shows a clear
    /// explanation and returns false.
    fn movie_playback_ready(&self) -> bool {
        if self.demo {
            show_alert_on(
                &self.window,
                "Demo mode",
                "Movie files are not played in demo mode — start Duet normally to watch on your headphones.",
            );
            return false;
        }
        if !program_in_path("mpv") {
            show_alert_on(
                &self.window,
                "mpv was not found",
                "Duet plays movies with mpv. Install mpv with your package manager, then try again.",
            );
            return false;
        }
        true
    }

    /// Launch a movie on all headphones: start Movie Night if needed and open
    /// mpv with the current lip-sync offset and private IPC socket. The launch
    /// is always confirmed against a fresh engine snapshot, so a request that
    /// races with a stop still plays once the session is genuinely running.
    fn request_play_movie(&self, path: PathBuf) {
        if !self.movie_playback_ready() {
            return;
        }
        if !path.exists() {
            show_alert_on(
                &self.window,
                "Movie not found",
                &format!(
                    "Duet could not find “{}”. Check the file name and try again.",
                    path.display()
                ),
            );
            return;
        }
        *self.pending_movie.borrow_mut() = Some((path, Instant::now()));
        self.send(EngineCommand::Start);
    }

    fn launch_movie(&self, path: &Path, snapshot: &Snapshot) {
        let advance =
            crate::model::player_advance_ms(&snapshot.profile, &snapshot.devices).unwrap_or(0);
        if let Err(err) = self.play_movie_in_mpv(path, advance) {
            show_alert_on(
                &self.window,
                "Could not play the movie",
                &format!(
                    "Duet could not start mpv: {err}. Check that mpv is installed and can start, then try again."
                ),
            );
        }
    }

    /// Reap a Duet-launched mpv that exited on its own (and clear its socket).
    fn reap_mpv(&self) {
        let mut slot = self.mpv.borrow_mut();
        let exited = match slot.as_mut() {
            Some(child) => !matches!(child.try_wait(), Ok(None)),
            None => false,
        };
        if exited {
            slot.take();
            let _ = std::fs::remove_file(mpv_socket_path());
        }
    }

    /// Stop the mpv Duet launched (if any) and remove its IPC socket, so no
    /// movie keeps playing on the restored output after Movie Night ends.
    fn stop_mpv(&self) {
        if let Some(mut child) = self.mpv.borrow_mut().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_file(mpv_socket_path());
    }

    /// Play `path` in mpv with the given audio advance. A still-running
    /// Duet mpv is switched to the new movie over IPC instead of stacking a
    /// second overlapping player; the child is remembered so it can be reaped
    /// and stopped along with the session.
    fn play_movie_in_mpv(&self, path: &Path, advance_ms: i64) -> std::io::Result<()> {
        self.reap_mpv();
        let socket = mpv_socket_path();
        let mut slot = self.mpv.borrow_mut();
        if slot.is_some() {
            if let Some(path_text) = path.to_str() {
                if let Ok(stream) = std::os::unix::net::UnixStream::connect(&socket) {
                    if send_mpv_play_commands(&stream, advance_ms, path_text) {
                        return Ok(());
                    }
                }
            }
            // Unresponsive player: replace it rather than leave two playing.
            if let Some(mut child) = slot.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        let child = spawn_mpv(&socket, advance_ms, path)?;
        *slot = Some(child);
        Ok(())
    }

    fn handle_pending_movie(&self, snapshot: &Snapshot) {
        enum Pending {
            Wait,
            Launch,
            Drop { notify: bool },
        }
        let action = {
            let pending = self.pending_movie.borrow();
            let Some((_, requested_at)) = pending.as_ref() else {
                return;
            };
            if snapshot.session.running && snapshot.session.mix_present {
                Pending::Launch
            } else if !snapshot.session.running
                && snapshot
                    .notice
                    .as_deref()
                    .is_some_and(|notice| notice.starts_with("Could not start Movie Night"))
            {
                // Start failed; the notice is already visible on the main window.
                Pending::Drop { notify: false }
            } else if requested_at.elapsed() >= PENDING_MOVIE_TIMEOUT {
                Pending::Drop { notify: true }
            } else {
                Pending::Wait
            }
        };
        match action {
            Pending::Wait => {}
            Pending::Drop { notify } => {
                self.pending_movie.borrow_mut().take();
                if notify {
                    show_alert_on(
                        &self.window,
                        "Movie Night did not start",
                        "Duet could not start Movie Night in time, so the movie was not opened. Check the notices on the main window and try again.",
                    );
                }
            }
            Pending::Launch => {
                if let Some((path, _)) = self.pending_movie.borrow_mut().take() {
                    self.launch_movie(&path, snapshot);
                }
            }
        }
    }

    /// Keep the menu label honest about whether the phone remote is listening.
    fn refresh_remote_menu(&self) {
        let text = if self.remote_enabled() {
            "Phone Remote (On)…"
        } else {
            "Phone Remote…"
        };
        if self.widgets.remote_menu_label.text() != text {
            self.widgets.remote_menu_label.set_text(text);
        }
    }

    /// Apply a new engine snapshot to the whole window.
    fn refresh(&self, snapshot: Snapshot) {
        // Keep the phone remote's view of the engine current.
        if let Some(server) = self.remote.borrow().as_ref() {
            server.update_from_snapshot(&snapshot);
        }
        if let Some((enabled, _)) = self.close_hint.get() {
            if snapshot.config.hands_off.close_to_background == enabled {
                self.close_hint.set(None);
            }
        }
        let was_running = self
            .state
            .last
            .borrow()
            .as_ref()
            .map(|previous| previous.session.running)
            .unwrap_or(false);
        self.reap_mpv();
        if was_running && !snapshot.session.running {
            // Movie Night ended: do not leave a Duet-launched movie playing
            // on the output Duet just handed back.
            self.stop_mpv();
        }
        // Forward live snapshots to the calibration wizard while it is open.
        if let Some(ui) = self.calibration_ui() {
            ui.on_snapshot(&snapshot);
        }
        // Launch a movie requested through "Play Movie on All Headphones" as
        // soon as the session is up.
        self.handle_pending_movie(&snapshot);
        self.refresh_remote_menu();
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

        // Listener cards: rebuild when listeners are added/removed or the
        // profile changes shape, otherwise update the existing cards in place.
        let listener_ids: Vec<&str> = snapshot
            .profile
            .listeners
            .iter()
            .map(|listener| listener.id.as_str())
            .collect();
        let needs_rebuild = {
            let cards = w.cards.borrow();
            cards.len() != listener_ids.len()
                || cards
                    .iter()
                    .zip(listener_ids.iter())
                    .any(|(card, id)| card.id() != *id)
        };
        if needs_rebuild {
            while let Some(child) = w.cards_grid.first_child() {
                w.cards_grid.remove(&child);
            }
            let mut cards = w.cards.borrow_mut();
            cards.clear();
            for (index, listener) in snapshot.profile.listeners.iter().enumerate() {
                let card =
                    ListenerCard::new(listener, index, &snapshot.devices, self.cmd_tx.clone());
                w.cards_grid
                    .attach(&card.root, (index % 2) as i32, (index / 2) as i32, 1, 1);
                cards.push(card);
            }
        }
        let can_remove = snapshot.profile.listeners.len() > 1;
        {
            let cards = w.cards.borrow();
            for card in cards.iter() {
                if let Some(view) = snapshot
                    .session
                    .listeners
                    .iter()
                    .find(|view| view.id == card.id())
                {
                    card.update(view, &snapshot.devices);
                }
                card.set_can_remove(can_remove);
            }
        }
        let at_limit = snapshot.profile.listeners.len() >= MAX_LISTENERS;
        w.add_listener_button.set_sensitive(!at_limit);
        let add_tooltip = if at_limit {
            format!("This profile already has the maximum of {MAX_LISTENERS} listeners")
        } else {
            "Add another headphone and listener".to_string()
        };
        w.add_listener_button.set_tooltip_text(Some(&add_tooltip));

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

fn show_alert_on(parent: &impl IsA<gtk::Widget>, heading: &str, body: &str) {
    let dialog = adw::AlertDialog::builder()
        .heading(heading)
        .body(body)
        .build();
    dialog.add_response("ok", "Got it");
    dialog.set_default_response(Some("ok"));
    dialog.set_close_response("ok");
    dialog.present(Some(parent));
}

fn show_alert(app: &Rc<App>, heading: &str, body: &str) {
    show_alert_on(&app.window, heading, body);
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
Movie nights for two on Linux, with room for up to four listeners.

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

/// Start mpv playing `path` with the given audio advance and a private IPC
/// socket for live lip-sync tuning.
fn spawn_mpv(socket: &Path, advance_ms: i64, path: &Path) -> std::io::Result<std::process::Child> {
    if let Some(parent) = socket.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::remove_file(socket);
    let mut mpv = std::process::Command::new("mpv");
    mpv.arg(crate::model::mpv_audio_delay_arg(advance_ms));
    mpv.arg(format!("--input-ipc-server={}", socket.display()));
    mpv.arg("--").arg(path);
    mpv.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    mpv.spawn()
}

fn set_mpv_timeouts(stream: &std::os::unix::net::UnixStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(800)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(800)));
}

/// Write one IPC command and wait for mpv's matching reply. Asynchronous
/// event lines are skipped (bounded); closing the socket must wait for the
/// reply or mpv may not process the command at all.
fn write_mpv_command(
    stream: &std::os::unix::net::UnixStream,
    reader: &mut impl std::io::BufRead,
    command: &str,
) -> bool {
    use std::io::Write;
    let mut writer = stream;
    if writer.write_all(command.as_bytes()).is_err() {
        return false;
    }
    for _ in 0..64 {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return false,
            Ok(_) => {}
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if value.get("request_id").is_none() {
            continue;
        }
        return value.get("error").and_then(|error| error.as_str()) == Some("success");
    }
    false
}

/// Send the audio-delay, loadfile and unpause commands to an already-running
/// Duet mpv over its IPC socket.
fn send_mpv_play_commands(
    stream: &std::os::unix::net::UnixStream,
    advance_ms: i64,
    path_text: &str,
) -> bool {
    set_mpv_timeouts(stream);
    let mut reader = std::io::BufReader::new(stream);
    let commands = [
        crate::model::mpv_ipc_set_delay(advance_ms),
        crate::model::mpv_ipc_loadfile(path_text),
        crate::model::mpv_ipc_unpause().to_string(),
    ];
    commands
        .iter()
        .all(|command| write_mpv_command(stream, &mut reader, command))
}

/// Pick a movie file and request playing it on all headphones.
fn choose_movie_for_play(app: &Rc<App>) {
    if !app.movie_playback_ready() {
        return;
    }
    let file_dialog = gtk::FileDialog::builder()
        .title("Choose a movie to play on all headphones")
        .modal(true)
        .build();
    let window = app.window.clone();
    let app = Rc::clone(app);
    file_dialog.open(
        Some(&window),
        None::<&gtk::gio::Cancellable>,
        move |result| {
            let Ok(file) = result else {
                return; // cancelled or dismissed
            };
            if let Some(path) = file.path() {
                app.request_play_movie(path);
            }
        },
    );
}

/// Send `{"command":["add","audio-delay",…]}` to a running mpv IPC socket
/// and wait for its reply.
fn send_mpv_ipc(socket: &std::path::Path, delta_ms: i32) -> bool {
    let Ok(stream) = std::os::unix::net::UnixStream::connect(socket) else {
        return false;
    };
    set_mpv_timeouts(&stream);
    let mut reader = std::io::BufReader::new(&stream);
    let command = crate::model::mpv_ipc_add_delay(delta_ms);
    write_mpv_command(&stream, &mut reader, &command)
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
        if send_mpv_ipc(&mpv_socket_path(), actual) {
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
                    let advance = ui.advance_ms().unwrap_or(0);
                    match ui.app.play_movie_in_mpv(&path, advance) {
                        Ok(()) => {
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
/// which ones go through the Duet mix (all headphones) and which bypass it.
fn show_apps_dialog(app: &Rc<App>) {
    let Some(snapshot) = app.snapshot() else {
        return;
    };

    let dialog = adw::AlertDialog::builder().heading("Playing Apps").build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 10);

    let intro = gtk::Label::new(Some(
        "Apps switched on play through Duet Movie Night on all headphones. Apps switched off bypass Duet and play directly to your usual output. The choice is saved in this profile.",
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
                "On: play through all headphones. Off: bypass Duet and play directly.",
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

/// Size of the QR code widget in the Phone Remote dialog.
const QR_WIDGET_PIXELS: i32 = 200;

/// The Phone Remote dialog state: the switch, the container that holds the
/// per-listener QR cards, and an inline error label.
struct RemoteDialogUi {
    app: Rc<App>,
    switch: gtk::Switch,
    links_box: gtk::Box,
    error: gtk::Label,
    updating: Cell<bool>,
}

impl RemoteDialogUi {
    fn refresh_links(&self) {
        while let Some(child) = self.links_box.first_child() {
            self.links_box.remove(&child);
        }
        let links = self.app.remote_links();
        self.links_box.set_visible(!links.is_empty());
        for link in links {
            let card = build_remote_link_card(&link);
            self.links_box.append(&card);
        }
    }

    fn toggle(&self, active: bool) {
        if self.updating.get() {
            return;
        }
        if active {
            match self.app.enable_remote() {
                Ok(()) => {
                    self.error.set_visible(false);
                }
                Err(err) => {
                    self.error
                        .set_text(&format!("Could not start the phone remote: {err:#}"));
                    self.error.set_visible(true);
                    self.updating.set(true);
                    self.switch.set_active(false);
                    self.updating.set(false);
                    self.links_box.set_visible(false);
                    return;
                }
            }
        } else {
            self.app.disable_remote();
            self.error.set_visible(false);
        }
        self.app.refresh_remote_menu();
        self.refresh_links();
    }
}

/// One listener's card in the Phone Remote dialog: QR code, name, URL and a
/// copy button.
fn build_remote_link_card(link: &RemoteLink) -> gtk::Box {
    let card = gtk::Box::new(gtk::Orientation::Horizontal, 18);
    card.add_css_class("card");
    card.add_css_class("duet-remote-card");

    match qr::encode(&link.url) {
        Ok(code) => card.append(&build_qr_area(code)),
        Err(err) => {
            let fallback = gtk::Label::new(Some(&format!(
                "Could not draw the QR code ({err}). Use the link on the right."
            )));
            fallback.set_wrap(true);
            fallback.set_max_width_chars(20);
            fallback.add_css_class("duet-caption");
            card.append(&fallback);
        }
    }

    let info = gtk::Box::new(gtk::Orientation::Vertical, 6);
    info.set_hexpand(true);
    info.set_valign(gtk::Align::Center);

    let name = gtk::Label::new(Some(&link.listener_name));
    name.set_xalign(0.0);
    name.set_ellipsize(gtk::pango::EllipsizeMode::End);
    name.set_tooltip_text(Some(&link.listener_name));
    name.add_css_class("duet-remote-name");

    let hint = gtk::Label::new(Some("Scan with the phone camera"));
    hint.set_xalign(0.0);
    hint.add_css_class("duet-caption");

    let url_label = gtk::Label::new(Some(&link.url));
    url_label.set_xalign(0.0);
    url_label.set_wrap(true);
    url_label.set_wrap_mode(gtk::pango::WrapMode::Char);
    url_label.set_selectable(true);
    url_label.set_tooltip_text(Some(
        "Open this address in the phone's browser if the camera cannot scan the code",
    ));
    url_label.add_css_class("duet-remote-url");

    let copy_button = gtk::Button::with_label("Copy link");
    copy_button.set_halign(gtk::Align::Start);
    copy_button.set_tooltip_text(Some("Copy this listener's private link"));
    {
        let url = link.url.clone();
        copy_button.connect_clicked(move |button| {
            if let Some(display) = gtk::gdk::Display::default() {
                display.clipboard().set_text(&url);
                button.set_label("Copied");
                let button = button.clone();
                glib::timeout_add_local_once(Duration::from_millis(1400), move || {
                    button.set_label("Copy link");
                });
            }
        });
    }

    info.append(&name);
    info.append(&hint);
    info.append(&url_label);
    info.append(&copy_button);
    card.append(&info);
    card
}

/// A crisp, vector-rendered QR code with a white quiet zone.
fn build_qr_area(code: QrCode) -> gtk::DrawingArea {
    let area = gtk::DrawingArea::new();
    area.set_content_width(QR_WIDGET_PIXELS);
    area.set_content_height(QR_WIDGET_PIXELS);
    area.set_halign(gtk::Align::Center);
    area.set_valign(gtk::Align::Center);
    area.set_tooltip_text(Some("Scan this code with the listener's phone camera"));
    area.set_draw_func(move |_, cr, width, height| {
        draw_qr(cr, &code, width, height);
    });
    area
}

fn draw_qr(cr: &gtk::cairo::Context, code: &QrCode, width: i32, height: i32) {
    use std::f64::consts::{FRAC_PI_2, PI};

    let width = f64::from(width);
    let height = f64::from(height);
    // White rounded tile so the code stays scannable in dark themes too.
    let radius = 14.0_f64;
    cr.new_sub_path();
    cr.arc(width - radius, radius, radius, -FRAC_PI_2, 0.0);
    cr.arc(width - radius, height - radius, radius, 0.0, FRAC_PI_2);
    cr.arc(radius, height - radius, radius, FRAC_PI_2, PI);
    cr.arc(radius, radius, radius, PI, 3.0 * FRAC_PI_2);
    cr.close_path();
    cr.set_source_rgb(1.0, 1.0, 1.0);
    let _ = cr.fill();

    let quiet = qr::QUIET_ZONE;
    let total = (code.size() + 2 * quiet) as f64;
    let scale = (width.min(height) / total).floor().max(1.0);
    let side = scale * total;
    let ox = ((width - side) / 2.0).floor();
    let oy = ((height - side) / 2.0).floor();
    cr.set_source_rgb(0.07, 0.07, 0.09);
    for y in 0..code.size() {
        for x in 0..code.size() {
            if code.is_dark(x, y) {
                cr.rectangle(
                    ox + (x + quiet) as f64 * scale,
                    oy + (y + quiet) as f64 * scale,
                    scale,
                    scale,
                );
            }
        }
    }
    let _ = cr.fill();
}

/// The Phone Remote dialog: opt-in switch and one QR card per listener.
fn show_remote_dialog(app: &Rc<App>) {
    let dialog = adw::Dialog::builder()
        .title("Phone Remote")
        .content_width(624)
        .content_height(744)
        .follows_content_size(false)
        .build();

    let content = gtk::Box::new(gtk::Orientation::Vertical, 14);
    content.set_margin_top(12);
    content.set_margin_bottom(20);
    content.set_margin_start(18);
    content.set_margin_end(18);

    // AdwDialog has no built-in header: provide a title row with a close
    // button so it is obvious how to dismiss the panel (Esc also works).
    let heading_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let heading = gtk::Label::new(Some("Phone Remote"));
    heading.set_xalign(0.0);
    heading.set_hexpand(true);
    heading.add_css_class("duet-remote-heading");
    let close_button = gtk::Button::from_icon_name("window-close-symbolic");
    close_button.add_css_class("flat");
    close_button.add_css_class("circular");
    close_button.set_valign(gtk::Align::Center);
    close_button.set_tooltip_text(Some("Close"));
    close_button.update_property(&[gtk::accessible::Property::Label("Close phone remote")]);
    {
        let dialog_for_close = dialog.clone();
        close_button.connect_clicked(move |_| {
            dialog_for_close.close();
        });
    }
    heading_row.append(&heading);
    heading_row.append(&close_button);
    content.append(&heading_row);

    let intro = gtk::Label::new(Some(
        "Let each listener control their own volume, mute and sync delay from a phone on the same Wi‑Fi, see headphone readiness, and start or end Movie Night together. No app to install — just scan the QR code with the phone camera.",
    ));
    intro.set_xalign(0.0);
    intro.set_wrap(true);
    intro.add_css_class("duet-small");
    content.append(&intro);

    // ---- Enable switch -----------------------------------------------------
    let toggle_card = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    toggle_card.add_css_class("card");
    toggle_card.add_css_class("duet-remote-toggle");
    let toggle_text = gtk::Box::new(gtk::Orientation::Vertical, 2);
    toggle_text.set_hexpand(true);
    let toggle_title = gtk::Label::new(Some("Phone remote"));
    toggle_title.set_xalign(0.0);
    toggle_title.add_css_class("duet-remote-title");
    let toggle_subtitle = gtk::Label::new(Some(
        "Off by default. New private links are created every time you turn this on.",
    ));
    toggle_subtitle.set_xalign(0.0);
    toggle_subtitle.set_wrap(true);
    toggle_subtitle.add_css_class("duet-caption");
    toggle_text.append(&toggle_title);
    toggle_text.append(&toggle_subtitle);
    let switch = gtk::Switch::new();
    switch.set_valign(gtk::Align::Center);
    switch.set_active(app.remote_enabled());
    switch.set_tooltip_text(Some("Turn the phone remote on or off"));
    toggle_card.append(&toggle_text);
    toggle_card.append(&switch);
    content.append(&toggle_card);

    let error = gtk::Label::new(None);
    error.set_xalign(0.0);
    error.set_wrap(true);
    error.add_css_class("duet-small");
    error.add_css_class("duet-remote-error");
    error.set_visible(false);
    content.append(&error);

    let links_box = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.append(&links_box);

    let footer = gtk::Label::new(Some(
        "Each listener's link controls their own volume, mute and delay, shows headphone readiness, and shares Movie Night start/end plus pause and resume. Only devices on this Wi‑Fi with a listener's link can connect; turn the remote off or quit Duet to revoke access.",
    ));
    footer.set_xalign(0.0);
    footer.set_wrap(true);
    footer.add_css_class("duet-caption");
    content.append(&footer);

    let clamp = adw::Clamp::new();
    clamp.set_maximum_size(580);
    clamp.set_tightening_threshold(480);
    clamp.set_child(Some(&content));

    let scrolled = gtk::ScrolledWindow::new();
    scrolled.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scrolled.set_vexpand(true);
    scrolled.set_child(Some(&clamp));

    let ui = Rc::new(RemoteDialogUi {
        app: Rc::clone(app),
        switch: switch.clone(),
        links_box,
        error,
        updating: Cell::new(false),
    });
    ui.refresh_links();

    {
        let ui = Rc::clone(&ui);
        switch.connect_active_notify(move |switch| {
            ui.toggle(switch.is_active());
        });
    }

    dialog.set_child(Some(&scrolled));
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

fn menu_item_with_label(icon: &str, label: &str) -> (gtk::Button, gtk::Label) {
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
    (button, text)
}

fn menu_item(icon: &str, label: &str) -> gtk::Button {
    menu_item_with_label(icon, label).0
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
    demo: bool,
) -> Rc<App> {
    load_css();

    let profile = &initial.profile;
    let hands_off = initial.config.hands_off;
    let (integration_tx, integration_rx) = std::sync::mpsc::channel::<IntegrationEvent>();
    let mut startup_tray_error = None;
    let mut startup_shortcuts_error = None;
    let mut startup_reverts = Vec::new();
    let mut tray_id = None;
    let tray_service = if !demo && hands_off.tray_icon {
        match tray::TrayService::start(integration_tx.clone()) {
            Ok(service) => {
                tray_id = Some(service.id());
                Some(service)
            }
            Err(err) => {
                startup_tray_error = Some(format!(
                    "Tray icon is not available on this desktop: {err:#}"
                ));
                startup_reverts.push(EngineCommand::SetTrayIcon { enabled: false });
                None
            }
        }
    } else {
        None
    };
    let mut shortcuts_id = None;
    let shortcuts_service = if !demo && hands_off.global_shortcuts {
        match shortcuts::ShortcutsService::start(integration_tx.clone()) {
            Ok(service) => {
                shortcuts_id = Some(service.id());
                Some(service)
            }
            Err(err) => {
                startup_shortcuts_error =
                    Some(format!("Global shortcuts are not available: {err:#}"));
                startup_reverts.push(EngineCommand::SetGlobalShortcuts { enabled: false });
                None
            }
        }
    } else {
        None
    };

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
        "Play four identical ticks through all headphones to check their timing",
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
    listeners_heading.set_valign(gtk::Align::Center);
    listeners_heading.add_css_class("duet-heading");

    let listeners_hint = gtk::Label::new(Some("Each person sets their own volume and delay."));
    listeners_hint.add_css_class("duet-caption");
    listeners_hint.set_valign(gtk::Align::Center);

    let (add_listener_button, _add_listener_icon, _add_listener_label) =
        icon_label_button("list-add-symbolic", "Add listener");
    add_listener_button.add_css_class("duet-add-listener");
    add_listener_button.set_valign(gtk::Align::Center);
    add_listener_button.set_tooltip_text(Some("Add another headphone and listener"));
    add_listener_button.update_property(&[gtk::accessible::Property::Label("Add listener")]);

    let listeners_header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    listeners_header.append(&listeners_heading);
    listeners_header.append(&listeners_hint);
    listeners_header.append(&add_listener_button);

    let cards_grid = gtk::Grid::new();
    cards_grid.set_column_homogeneous(true);
    cards_grid.set_column_spacing(18);
    cards_grid.set_row_spacing(18);
    cards_grid.set_valign(gtk::Align::Start);

    let mut cards: Vec<Rc<ListenerCard>> = Vec::new();
    for (index, listener) in initial.profile.listeners.iter().enumerate() {
        let card = ListenerCard::new(listener, index, &initial.devices, cmd_tx.clone());
        cards_grid.attach(&card.root, (index % 2) as i32, (index / 2) as i32, 1, 1);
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
    content.append(&cards_grid);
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
    let item_play_movie = menu_item("video-x-generic-symbolic", "Play Movie on All Headphones…");
    item_play_movie.set_tooltip_text(Some(
        "Start Movie Night if needed and open a movie in mpv with the right lip-sync offset",
    ));
    let item_apps = menu_item("applications-multimedia-symbolic", "Playing Apps…");
    item_apps.set_tooltip_text(Some(
        "Choose which apps play through Duet and which bypass it",
    ));
    let (item_remote, remote_menu_label) = menu_item_with_label("phone-symbolic", "Phone Remote…");
    item_remote.set_tooltip_text(Some(
        "Let each listener control their own volume, mute and delay from a phone, see readiness, and start or end Movie Night",
    ));
    let item_resync = menu_item("view-refresh-symbolic", "Re-sync Audio");
    item_resync.set_tooltip_text(Some(
        "Restart every headphone audio path (fixes stuck or drifting sound)",
    ));
    let item_sync = menu_item("preferences-desktop-balance-symbolic", "Lip Sync…");
    let item_calibrate = menu_item("video-display-symbolic", "Calibrate Sync…");
    item_calibrate.set_tooltip_text(Some(
        "Line each listener's click up with a flashing screen and save their delay",
    ));
    let item_measure = menu_item("audio-input-microphone-symbolic", "Measure Latency…");
    item_measure.set_tooltip_text(Some(
        "Measure each headphone's real arrival time with a microphone or loopback input",
    ));
    let item_hands_off = menu_item("preferences-system-symbolic", "Hands-off Movie Night…");
    item_hands_off.set_tooltip_text(Some(
        "Start at login, keep running in the background, and start with your headphones",
    ));
    let sep2 = gtk::Separator::new(gtk::Orientation::Horizontal);
    let item_about = menu_item("help-about-symbolic", "About Duet");
    let item_quit = menu_item("application-exit-symbolic", "Quit Duet");
    menu_box.append(&item_new);
    menu_box.append(&item_rename);
    menu_box.append(&item_delete);
    menu_box.append(&sep1);
    menu_box.append(&item_play_movie);
    menu_box.append(&item_apps);
    menu_box.append(&item_remote);
    menu_box.append(&item_resync);
    menu_box.append(&item_sync);
    menu_box.append(&item_calibrate);
    menu_box.append(&item_measure);
    menu_box.append(&item_hands_off);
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
            cards_grid,
            cards: RefCell::new(cards),
            add_listener_button: add_listener_button.clone(),
            remote_menu_label,
        },
        state: UiState {
            last: RefCell::new(None),
            updating: Cell::new(false),
        },
        remote: RefCell::new(None),
        calibration_ui: RefCell::new(None),
        measure_ui: RefCell::new(None),
        pending_movie: RefCell::new(None),
        quitting: Cell::new(false),
        mpv: RefCell::new(None),
        demo,
        close_hint: Cell::new(None),
        tray: RefCell::new(tray_service),
        tray_id: Cell::new(tray_id),
        tray_error: RefCell::new(startup_tray_error),
        shortcuts: RefCell::new(shortcuts_service),
        shortcuts_id: Cell::new(shortcuts_id),
        shortcuts_error: RefCell::new(startup_shortcuts_error),
        integration_tx,
        integration_rx: RefCell::new(Some(integration_rx)),
    });
    for command in startup_reverts {
        let _ = app.cmd_tx.send(command);
    }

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
        add_listener_button.connect_clicked(move |_| {
            app.send(EngineCommand::AddListener);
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
        item_play_movie.connect_clicked(move |_| {
            popover.popdown();
            choose_movie_for_play(&app);
        });
    }
    {
        let app = Rc::clone(&app);
        let popover = menu_popover.clone();
        item_measure.connect_clicked(move |_| {
            popover.popdown();
            measure_ui::show_measure_dialog(&app);
        });
    }
    {
        let app = Rc::clone(&app);
        let popover = menu_popover.clone();
        item_hands_off.connect_clicked(move |_| {
            popover.popdown();
            hands_off_ui::show_hands_off_dialog(&app);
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
        item_remote.connect_clicked(move |_| {
            popover.popdown();
            let app_dialog = Rc::clone(&app);
            show_remote_dialog(&app_dialog);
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
        item_calibrate.connect_clicked(move |_| {
            popover.popdown();
            let app_dialog = Rc::clone(&app);
            calibrate::show_calibration_dialog(&app_dialog);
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
            app.quit_now();
        });
    }

    // ---- Window close: Quit, or hide when background mode is on ------------
    {
        let app = Rc::clone(&app);
        let window = app.window.clone();
        window.connect_close_request(move |_| {
            if app.quitting.get() {
                app.shutdown_services();
                app.disable_remote();
                app.stop_mpv();
                app.send(EngineCommand::Quit);
                return glib::Propagation::Proceed;
            }
            if app.close_to_background_preference() {
                app.cancel_measurement_if_running();
                app.window.set_visible(false);
                glib::Propagation::Stop
            } else {
                app.shutdown_services();
                app.disable_remote();
                app.stop_mpv();
                app.send(EngineCommand::Quit);
                glib::Propagation::Proceed
            }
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

        let calibrate_action = gio::SimpleAction::new("calibrate", None);
        {
            let app = Rc::clone(&app);
            calibrate_action.connect_activate(move |_, _| {
                calibrate::show_calibration_dialog(&app);
            });
        }
        gio::prelude::ActionMapExt::add_action(&group, &calibrate_action);

        app.window.insert_action_group("win", Some(&group));
        application.set_accels_for_action("win.toggle-session", &["<Control>Return"]);
        application.set_accels_for_action("win.test-tone", &["<Control>t"]);
        application.set_accels_for_action("win.lip-sync", &["<Control>l"]);
        application.set_accels_for_action("win.resync", &["<Control>r"]);
        application.set_accels_for_action("win.calibrate", &["<Control><Shift>c"]);
    }

    // Poll tray / portal events on the GTK main loop.
    {
        let weak = Rc::downgrade(&app);
        let _ = glib::timeout_add_local(Duration::from_millis(120), move || {
            let Some(app) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let mut events = Vec::new();
            let mut disconnected = false;
            {
                let rx_ref = app.integration_rx.borrow();
                let Some(rx) = rx_ref.as_ref() else {
                    return glib::ControlFlow::Break;
                };
                loop {
                    match rx.try_recv() {
                        Ok(event) => events.push(event),
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            disconnected = true;
                            break;
                        }
                    }
                }
            }
            if disconnected {
                app.integration_rx.borrow_mut().take();
            }
            for event in events {
                app.handle_integration_event(event);
            }
            glib::ControlFlow::Continue
        });
    }

    app
}

fn present_window(
    application: &adw::Application,
    cmd_tx: Sender<EngineCommand>,
    snapshots: async_channel::Receiver<Snapshot>,
    app_handle: &Rc<RefCell<Option<Weak<App>>>>,
    pending_play: &Rc<RefCell<Option<PathBuf>>>,
    present: bool,
    demo: bool,
) {
    if let Some(app) = app_handle.borrow().as_ref().and_then(Weak::upgrade) {
        if present {
            app.window.present();
        }
        if let Some(path) = pending_play.borrow_mut().take() {
            app.window.present();
            app.request_play_movie(path);
        }
        return;
    }
    if let Some(existing) = application.active_window() {
        if present {
            existing.present();
        }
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

    let app = build_app(application, cmd_tx, initial.clone(), demo);
    app.refresh(initial);
    *app_handle.borrow_mut() = Some(Rc::downgrade(&app));
    if present {
        app.window.present();
    }
    if let Some(path) = pending_play.borrow_mut().take() {
        app.window.present();
        app.request_play_movie(path);
    }

    // Development helper: open the lip-sync dialog shortly after launch so it
    // can be inspected/screenshotted without clicking (DUET_OPEN_LIP_SYNC=1).
    if std::env::var_os("DUET_OPEN_LIP_SYNC").is_some() {
        let app = Rc::clone(&app);
        let _ = glib::timeout_add_local(Duration::from_millis(900), move || {
            show_lip_sync_dialog(&app);
            glib::ControlFlow::Break
        });
    }

    // Development helper: open the phone-remote dialog shortly after launch
    // (DUET_OPEN_REMOTE=1). With DUET_REMOTE_ON=1 the remote is also enabled
    // and its links are printed so scripted end-to-end checks can use them.
    if std::env::var_os("DUET_OPEN_REMOTE").is_some() {
        let app = Rc::clone(&app);
        let _ = glib::timeout_add_local(Duration::from_millis(900), move || {
            if std::env::var_os("DUET_REMOTE_ON").is_some() {
                match app.enable_remote() {
                    Ok(()) => {
                        for link in app.remote_links() {
                            eprintln!("DUET_REMOTE_LINK {} {}", link.listener_id, link.url);
                        }
                    }
                    Err(err) => eprintln!("could not enable the phone remote: {err:#}"),
                }
            }
            show_remote_dialog(&app);
            glib::ControlFlow::Break
        });
    }

    // Development / documentation helper: open the calibration wizard shortly
    // after launch so it can be inspected/screenshotted (DUET_OPEN_CALIBRATE=1).
    if std::env::var_os("DUET_OPEN_CALIBRATE").is_some() {
        let app = Rc::clone(&app);
        let _ = glib::timeout_add_local(Duration::from_millis(900), move || {
            calibrate::show_calibration_dialog(&app);
            glib::ControlFlow::Break
        });
    }

    // Development / documentation helper: open the microphone measurement
    // dialog shortly after launch (DUET_OPEN_MEASURE=1).
    if std::env::var_os("DUET_OPEN_MEASURE").is_some() {
        let app = Rc::clone(&app);
        let _ = glib::timeout_add_local(Duration::from_millis(900), move || {
            measure_ui::show_measure_dialog(&app);
            glib::ControlFlow::Break
        });
    }

    // Development / documentation helper: open the hands-off settings dialog
    // shortly after launch (DUET_OPEN_HANDS_OFF=1).
    if std::env::var_os("DUET_OPEN_HANDS_OFF").is_some() {
        let app = Rc::clone(&app);
        let _ = glib::timeout_add_local(Duration::from_millis(900), move || {
            hands_off_ui::show_hands_off_dialog(&app);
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
            app.quit_now();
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
    run_inner(auto_start, demo, false, None)
}

/// Launch the GUI hidden, so login autostart waits quietly for headphones.
pub fn run_background(demo: bool) -> Result<()> {
    run_inner(false, demo, true, None)
}

/// Launch the GUI and start playing `file` on all headphones.
pub fn run_play(file: PathBuf) -> Result<()> {
    run_inner(false, false, false, Some(file))
}

fn run_inner(
    auto_start: bool,
    demo: bool,
    background: bool,
    play_file: Option<PathBuf>,
) -> Result<()> {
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
    // Spawn the engine worker only once GApplication activates the primary
    // instance. A second `duet` / `duet play` process is a remote that only
    // forwards activate/open over D-Bus: it must never tick, auto-start or
    // otherwise touch audio while the real app is in charge.
    let engine_slot = Rc::new(RefCell::new(Some(engine)));
    let cmd_rx_slot = Rc::new(RefCell::new(Some(cmd_rx)));
    let worker_handle: Rc<RefCell<Option<std::thread::JoinHandle<()>>>> =
        Rc::new(RefCell::new(None));
    let ensure_worker = {
        let engine_slot = Rc::clone(&engine_slot);
        let cmd_rx_slot = Rc::clone(&cmd_rx_slot);
        let worker_handle = Rc::clone(&worker_handle);
        let snapshot_tx = snapshot_tx.clone();
        Rc::new(move || {
            if worker_handle.borrow().is_some() {
                return;
            }
            let Some(engine) = engine_slot.borrow_mut().take() else {
                return;
            };
            let Some(cmd_rx) = cmd_rx_slot.borrow_mut().take() else {
                return;
            };
            let handle = worker::spawn_worker(engine, cmd_rx, snapshot_tx.clone());
            *worker_handle.borrow_mut() = Some(handle);
        })
    };

    let application = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_OPEN)
        .build();
    let app_handle: Rc<RefCell<Option<Weak<App>>>> = Rc::new(RefCell::new(None));
    let pending_play: Rc<RefCell<Option<PathBuf>>> = Rc::new(RefCell::new(None));
    let first_activation = Rc::new(Cell::new(true));
    {
        let cmd_tx = cmd_tx.clone();
        let snapshot_rx = snapshot_rx.clone();
        let app_handle = Rc::clone(&app_handle);
        let pending_play = Rc::clone(&pending_play);
        let first_activation = Rc::clone(&first_activation);
        let ensure_worker = Rc::clone(&ensure_worker);
        // Auto-start only for the first activation of the primary instance.
        // A second `duet start` that merely raises an existing window must not
        // start (and immediately tear down) a session in its own process.
        let auto_start_once = Cell::new(auto_start);
        application.connect_activate(move |app| {
            ensure_worker();
            let first = first_activation.replace(false);
            let present = !(first && background);
            present_window(
                app,
                cmd_tx.clone(),
                snapshot_rx.clone(),
                &app_handle,
                &pending_play,
                present,
                demo,
            );
            if auto_start_once.replace(false) {
                let _ = cmd_tx.send(EngineCommand::Start);
            }
        });
    }
    {
        let cmd_tx = cmd_tx.clone();
        let snapshot_rx = snapshot_rx.clone();
        let app_handle = Rc::clone(&app_handle);
        let pending_play = Rc::clone(&pending_play);
        let first_activation = Rc::clone(&first_activation);
        let ensure_worker = Rc::clone(&ensure_worker);
        // File arguments arrive here, both for a fresh primary instance and
        // when a second `duet play FILE` forwards them to the running one.
        application.connect_open(move |app, files, _hint| {
            if let Some(path) = files.iter().find_map(|file| file.path()) {
                *pending_play.borrow_mut() = Some(path);
            } else {
                return;
            }
            ensure_worker();
            let first = first_activation.replace(false);
            let present = !(first && background);
            present_window(
                app,
                cmd_tx.clone(),
                snapshot_rx.clone(),
                &app_handle,
                &pending_play,
                present,
                demo,
            );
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
        let app_handle = Rc::clone(&app_handle);
        let _ = glib::timeout_add_local(Duration::from_millis(200), move || {
            if flag.load(std::sync::atomic::Ordering::SeqCst) {
                if let Some(app) = app_handle.borrow().as_ref().and_then(Weak::upgrade) {
                    app.quit_now();
                }
                app.quit();
            }
            glib::ControlFlow::Continue
        });
    }

    // The CLI arguments were consumed by clap. For `duet play FILE` we hand
    // the file to GApplication so a second invocation forwards it to the
    // already-running instance (which raises its window and plays the movie).
    // All other invocations keep GTK from treating subcommands as files.
    // Resolve a relative movie path against this process's working directory
    // before GApplication sees it: remote instances may have a different
    // working directory, and a file name starting with '-' would otherwise
    // look like an option to GApplication's parser.
    let play_path = play_file.map(|path| {
        if path.is_absolute() {
            path
        } else {
            match std::env::current_dir() {
                Ok(cwd) => cwd.join(path),
                Err(_) => path,
            }
        }
    });
    let _ = match &play_path {
        Some(path) => {
            let args = [std::ffi::OsStr::new("duet"), path.as_os_str()];
            application.run_with_args_os(&args)
        }
        None => application.run_with_args(&["duet"]),
    };

    // Any exit path (including one outside close_request) must not leave a
    // Duet-launched mpv playing on the restored output.
    if let Some(app) = app_handle.borrow().as_ref().and_then(Weak::upgrade) {
        app.stop_mpv();
    }

    // Make sure the session is torn down before the process exits. A remote
    // invocation never spawned a worker, so there is nothing to stop there.
    if let Some(handle) = worker_handle.borrow_mut().take() {
        let _ = cmd_tx.send(EngineCommand::Quit);
        let _ = handle.join();
    }
    Ok(())
}
