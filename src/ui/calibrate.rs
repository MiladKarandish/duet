//! Flash-&-click sync calibration wizard.
//!
//! A continuous click track plays through the Duet mix (all headphones) while
//! a large high-contrast stage flashes a little later. Each listener adjusts
//! their own sync-delay slider until their click lands on the flash. Delays
//! are saved immediately in the active profile through the normal engine
//! commands, and the derived player offset (Lip Sync) updates automatically.
//!
//! Timing model: the flash is scheduled `S` ms after the nominal click time,
//! where `S` is based on reported link latency plus headroom — never on the
//! current delay values — so calibrating again lands on the same target
//! instead of drifting upward. The small playback-pipeline startup delay is
//! absorbed into the real path length the user hears, so the resulting delays
//! reflect the actual headphone paths; the movie player advance then cancels
//! them out.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use gtk::glib;
use gtk::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;

use super::{App, Debounced};
use crate::engine::Snapshot;
use crate::model::{
    calibration_schedule_offset_ms, mpv_audio_delay_arg, player_advance_ms, Listener, MAX_DELAY_MS,
};
use crate::tone::{CALIBRATION_CLICK_COUNT, CALIBRATION_INTERVAL_MS, CALIBRATION_LEAD_IN_MS};
use crate::worker::EngineCommand;

/// How long the stage stays white after each click's flash point.
const FLASH_VISIBLE_MS: u64 = 80;
/// Main-loop tick while a calibration run is active (flash on/off timing).
const TICK_MS: u64 = 5;
/// Debounce for saving a dragged delay slider.
const DELAY_DEBOUNCE_MS: u64 = 160;
/// How long a locally pending delay value stays protected from snapshots.
const PENDING_TIMEOUT: Duration = Duration::from_secs(4);

struct CalibrationRow {
    id: String,
    root: gtk::Box,
    name_label: gtk::Label,
    caption_label: gtk::Label,
    scale: gtk::Scale,
    value_label: gtk::Label,
    updating: Cell<bool>,
    pending: Cell<Option<(u32, Instant)>>,
    debounce: Debounced<u32>,
}

impl CalibrationRow {
    fn new(
        listener: &Listener,
        index: usize,
        delay_ms: u32,
        caption: &str,
        cmd_tx: Sender<EngineCommand>,
    ) -> Rc<Self> {
        let avatar_text = if index < 26 {
            ((b'A' + index as u8) as char).to_string()
        } else {
            (index + 1).to_string()
        };
        let avatar = gtk::Label::new(Some(&avatar_text));
        avatar.set_halign(gtk::Align::Center);
        avatar.set_valign(gtk::Align::Center);
        avatar.add_css_class("duet-cal-avatar");
        avatar.add_css_class(
            [
                "duet-avatar-a",
                "duet-avatar-b",
                "duet-avatar-c",
                "duet-avatar-d",
            ][index % 4],
        );

        let name_label = gtk::Label::new(Some(&listener.name));
        name_label.set_xalign(0.0);
        name_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        name_label.set_tooltip_text(Some(&listener.name));
        name_label.add_css_class("duet-cal-name");

        let caption_label = gtk::Label::new(Some(caption));
        caption_label.set_xalign(0.0);
        caption_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        caption_label.set_tooltip_text(Some(caption));
        caption_label.add_css_class("duet-caption");
        caption_label.set_max_width_chars(28);

        let text_box = gtk::Box::new(gtk::Orientation::Vertical, 1);
        text_box.set_size_request(160, -1);
        text_box.set_valign(gtk::Align::Center);
        text_box.append(&name_label);
        text_box.append(&caption_label);

        let minus_button = gtk::Button::with_label("−");
        minus_button.add_css_class("flat");
        minus_button.add_css_class("circular");
        minus_button.add_css_class("duet-stepper");
        minus_button.set_valign(gtk::Align::Center);
        minus_button.set_tooltip_text(Some("5 ms less delay"));

        let scale =
            gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, MAX_DELAY_MS as f64, 5.0);
        scale.set_draw_value(false);
        scale.set_hexpand(true);
        scale.set_increments(5.0, 25.0);
        scale.set_value(delay_ms as f64);
        scale.set_valign(gtk::Align::Center);
        scale.set_tooltip_text(Some(&format!("Delay for {}", listener.name)));
        scale.update_property(&[gtk::accessible::Property::Label(&format!(
            "Delay for {}",
            listener.name
        ))]);

        let plus_button = gtk::Button::with_label("+");
        plus_button.add_css_class("flat");
        plus_button.add_css_class("circular");
        plus_button.add_css_class("duet-stepper");
        plus_button.set_valign(gtk::Align::Center);
        plus_button.set_tooltip_text(Some("5 ms more delay"));

        let value_label = gtk::Label::new(Some(&format!("{delay_ms} ms")));
        value_label.set_width_chars(6);
        value_label.set_xalign(1.0);
        value_label.add_css_class("duet-small");

        let root = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        root.add_css_class("duet-cal-row");
        root.append(&avatar);
        root.append(&text_box);
        root.append(&minus_button);
        root.append(&scale);
        root.append(&plus_button);
        root.append(&value_label);

        let debounce_cmd = cmd_tx.clone();
        let debounce_id = listener.id.clone();
        let debounce = Debounced::new(Duration::from_millis(DELAY_DEBOUNCE_MS), move |ms: u32| {
            let _ = debounce_cmd.send(EngineCommand::SetDelay {
                id: debounce_id.clone(),
                delay_ms: ms,
            });
        });

        let row = Rc::new(Self {
            id: listener.id.clone(),
            root,
            name_label,
            caption_label,
            scale: scale.clone(),
            value_label,
            updating: Cell::new(false),
            pending: Cell::new(None),
            debounce,
        });

        {
            let row = Rc::clone(&row);
            scale.connect_value_changed(move |scale| {
                if row.updating.get() {
                    return;
                }
                let delay = scale.value().round().clamp(0.0, MAX_DELAY_MS as f64) as u32;
                row.apply_from_user(delay);
            });
        }
        {
            let row = Rc::clone(&row);
            minus_button.connect_clicked(move |_| {
                let current = row.current_delay();
                row.apply_from_user(current.saturating_sub(5));
            });
        }
        {
            let row = Rc::clone(&row);
            plus_button.connect_clicked(move |_| {
                let current = row.current_delay();
                row.apply_from_user(current.saturating_add(5).min(MAX_DELAY_MS));
            });
        }
        row
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn current_delay(&self) -> u32 {
        self.pending
            .get()
            .map(|(pending, _)| pending)
            .unwrap_or_else(|| self.scale.value().round() as u32)
    }

    fn apply_from_user(&self, delay_ms: u32) {
        let delay_ms = delay_ms.min(MAX_DELAY_MS);
        if (self.scale.value().round() as u32) != delay_ms {
            self.updating.set(true);
            self.scale.set_value(delay_ms as f64);
            self.updating.set(false);
        }
        self.value_label.set_text(&format!("{delay_ms} ms"));
        self.pending.set(Some((delay_ms, Instant::now())));
        self.debounce.send(delay_ms);
    }

    fn update(&self, name: &str, caption: &str, delay_ms: u32) {
        if self.name_label.text() != name {
            self.name_label.set_text(name);
            self.name_label.set_tooltip_text(Some(name));
        }
        if self.caption_label.text() != caption {
            self.caption_label.set_text(caption);
            self.caption_label.set_tooltip_text(Some(caption));
        }
        if let Some((pending, at)) = self.pending.get() {
            if pending == delay_ms || at.elapsed() >= PENDING_TIMEOUT {
                self.pending.set(None);
            }
        }
        let pending = self.pending.get().map(|(pending, _)| pending);
        let shown = pending.unwrap_or(delay_ms);
        if pending.is_none() && (self.scale.value().round() as u32) != shown {
            self.updating.set(true);
            self.scale.set_value(shown as f64);
            self.updating.set(false);
        }
        let text = format!("{shown} ms");
        if self.value_label.text() != text {
            self.value_label.set_text(&text);
        }
    }
}

struct RunState {
    next_flash_at: Instant,
    next_click: u32,
    flash_off_at: Option<Instant>,
}

/// The live calibration dialog. Present only while the wizard is open; App
/// forwards every engine snapshot to [`CalibrationUi::on_snapshot`].
pub(super) struct CalibrationUi {
    app: Rc<App>,
    dialog: adw::Dialog,
    stage: gtk::DrawingArea,
    flash_state: Rc<Cell<bool>>,
    status_label: gtk::Label,
    start_button: gtk::Button,
    offset_label: gtk::Label,
    rows_box: gtk::Box,
    rows: RefCell<Vec<Rc<CalibrationRow>>>,
    pending_start_session: Cell<bool>,
    pending_audio: Cell<bool>,
    auto_started_session: Cell<bool>,
    schedule_offset_ms: Cell<u32>,
    run: RefCell<Option<RunState>>,
    generation: Cell<u64>,
}

impl CalibrationUi {
    fn set_status(&self, text: &str, error: bool) {
        self.status_label.set_text(text);
        if error {
            self.status_label.add_css_class("duet-status-error");
        } else {
            self.status_label.remove_css_class("duet-status-error");
        }
    }

    fn set_flash(&self, flashing: bool) {
        if self.flash_state.get() != flashing {
            self.flash_state.set(flashing);
            self.stage.queue_draw();
        }
    }

    fn set_button_running(&self, running: bool) {
        self.start_button.set_label(if running {
            "Stop"
        } else {
            "Start flash & click"
        });
        if running {
            self.start_button.remove_css_class("suggested-action");
            self.start_button.add_css_class("destructive-action");
        } else {
            self.start_button.remove_css_class("destructive-action");
            self.start_button.add_css_class("suggested-action");
        }
    }

    fn update_offset(&self, snapshot: &Snapshot) {
        let text = match player_advance_ms(&snapshot.profile, &snapshot.devices) {
            Some(advance) => format!(
                "Player offset now: mpv {} (lip-sync trim {:?} ms)",
                mpv_audio_delay_arg(advance),
                snapshot.profile.lip_sync_trim_ms
            ),
            None => "Player offset: connect a headphone to compute".to_string(),
        };
        if self.offset_label.text() != text {
            self.offset_label.set_text(&text);
        }
    }

    fn row_caption(snapshot: &Snapshot, listener: &Listener) -> String {
        let view = snapshot
            .session
            .listeners
            .iter()
            .find(|view| view.id == listener.id);
        let device = listener.device.as_deref().and_then(|name| {
            snapshot
                .devices
                .iter()
                .find(|device| device.sink_name == name)
        });
        let description = match device {
            Some(device) => device.description.clone(),
            None if listener.device.is_some() => "Headphones not connected".to_string(),
            None => "No headphone".to_string(),
        };
        let status = view.map(|view| view.status.label());
        match status.as_deref() {
            Some("Stopped") | None => description,
            Some("Active") => format!("{description} · Active"),
            Some(other) => format!("{description} · {other}"),
        }
    }

    fn ensure_rows(&self, snapshot: &Snapshot) {
        let listeners = &snapshot.profile.listeners;
        let rebuild = {
            let rows = self.rows.borrow();
            rows.len() != listeners.len()
                || rows
                    .iter()
                    .zip(listeners.iter())
                    .any(|(row, listener)| row.id() != listener.id)
        };
        if rebuild {
            while let Some(child) = self.rows_box.first_child() {
                self.rows_box.remove(&child);
            }
            let mut rows = self.rows.borrow_mut();
            rows.clear();
            for (index, listener) in listeners.iter().enumerate() {
                let view = snapshot
                    .session
                    .listeners
                    .iter()
                    .find(|view| view.id == listener.id);
                let delay = view.map(|view| view.delay_ms).unwrap_or(listener.delay_ms);
                let caption = Self::row_caption(snapshot, listener);
                let row =
                    CalibrationRow::new(listener, index, delay, &caption, self.app.cmd_tx.clone());
                self.rows_box.append(&row.root);
                rows.push(row);
            }
        }
        let rows = self.rows.borrow();
        for (index, listener) in listeners.iter().enumerate() {
            if let Some(row) = rows.get(index) {
                let view = snapshot
                    .session
                    .listeners
                    .iter()
                    .find(|view| view.id == listener.id);
                let delay = view.map(|view| view.delay_ms).unwrap_or(listener.delay_ms);
                let caption = Self::row_caption(snapshot, listener);
                row.update(&listener.name, &caption, delay);
            }
        }
    }

    /// Called by `App::refresh` for every engine snapshot.
    pub(super) fn on_snapshot(self: &Rc<Self>, snapshot: &Snapshot) {
        self.ensure_rows(snapshot);
        self.update_offset(snapshot);

        if self.pending_start_session.get() {
            if snapshot.session.running && snapshot.session.mix_present {
                self.pending_start_session.set(false);
                self.start_audio_with(snapshot);
            } else if let Some(notice) = &snapshot.notice {
                self.pending_start_session.set(false);
                self.auto_started_session.set(false);
                self.set_button_running(false);
                self.set_status(notice, true);
            }
        }

        if self.pending_audio.get() {
            if snapshot.calibration_playing {
                self.pending_audio.set(false);
                self.begin_playback();
            } else if let Some(notice) = &snapshot.notice {
                self.pending_audio.set(false);
                self.set_button_running(false);
                self.set_status(notice, true);
                if self.auto_started_session.replace(false) {
                    self.app.send(EngineCommand::Stop);
                }
            }
        }

        if self.run.borrow().is_some() && !snapshot.calibration_playing && !self.pending_audio.get()
        {
            *self.run.borrow_mut() = None;
            self.bump_generation();
            self.set_flash(false);
            self.set_button_running(false);
            self.set_status("Calibration sound stopped.", false);
        }
    }

    fn bump_generation(&self) -> u64 {
        let next = self.generation.get().wrapping_add(1);
        self.generation.set(next);
        next
    }

    fn start_clicked(self: &Rc<Self>) {
        if self.pending_start_session.get()
            || self.pending_audio.get()
            || self.run.borrow().is_some()
        {
            self.cancel_playback("Stopped.");
            return;
        }
        let Some(snapshot) = self.app.snapshot() else {
            self.set_status("Duet is still starting — try again in a moment.", true);
            return;
        };
        self.set_button_running(true);
        if snapshot.session.running && snapshot.session.mix_present {
            self.start_audio_with(&snapshot);
        } else {
            self.auto_started_session.set(true);
            self.pending_start_session.set(true);
            self.set_status("Starting Movie Night for calibration…", false);
            self.app.send(EngineCommand::Start);
        }
    }

    fn start_audio_with(&self, snapshot: &Snapshot) {
        match calibration_schedule_offset_ms(&snapshot.profile, &snapshot.devices) {
            Some(schedule) => {
                self.schedule_offset_ms.set(schedule);
                self.pending_audio.set(true);
                self.set_button_running(true);
                self.set_status("Loading click track…", false);
                self.app.send(EngineCommand::StartCalibrationTone);
            }
            None => {
                self.set_button_running(false);
                let any_connected = snapshot.profile.listeners.iter().any(|listener| {
                    listener
                        .device
                        .as_deref()
                        .map(|device| {
                            snapshot
                                .devices
                                .iter()
                                .any(|candidate| candidate.sink_name == device)
                        })
                        .unwrap_or(false)
                });
                if any_connected {
                    self.set_status(
                        "Reported headphone latencies are too far apart for the 0–600 ms delay range.",
                        true,
                    );
                } else {
                    self.set_status("Connect and assign at least one headphone first.", true);
                }
                if self.auto_started_session.get() && snapshot.session.running {
                    self.auto_started_session.set(false);
                    self.app.send(EngineCommand::Stop);
                }
            }
        }
    }

    fn begin_playback(self: &Rc<Self>) {
        let schedule = u64::from(self.schedule_offset_ms.get());
        let start = Instant::now();
        let next_flash_at =
            start + Duration::from_millis(u64::from(CALIBRATION_LEAD_IN_MS) + schedule);
        *self.run.borrow_mut() = Some(RunState {
            next_flash_at,
            next_click: 0,
            flash_off_at: None,
        });
        self.set_button_running(true);
        self.set_status(
            "Running — add delay if the click sounds before the flash; reduce it if after.",
            false,
        );
        let generation = self.bump_generation();
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(TICK_MS), move || {
            let Some(ui) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if ui.generation.get() != generation {
                return glib::ControlFlow::Break;
            }
            ui.tick()
        });
    }

    fn tick(&self) -> glib::ControlFlow {
        let Some(mut run) = self.run.borrow_mut().take() else {
            self.set_flash(false);
            return glib::ControlFlow::Break;
        };
        let now = Instant::now();
        if let Some(off_at) = run.flash_off_at {
            if now >= off_at {
                self.set_flash(false);
                run.flash_off_at = None;
            }
        }
        if run.next_click >= CALIBRATION_CLICK_COUNT {
            if run.flash_off_at.is_none() {
                self.finish_playback();
                return glib::ControlFlow::Break;
            }
            *self.run.borrow_mut() = Some(run);
            return glib::ControlFlow::Continue;
        }
        if run.flash_off_at.is_none() && now >= run.next_flash_at {
            self.set_flash(true);
            run.flash_off_at = Some(now + Duration::from_millis(FLASH_VISIBLE_MS));
            run.next_click += 1;
            run.next_flash_at += Duration::from_millis(u64::from(CALIBRATION_INTERVAL_MS));
        }
        *self.run.borrow_mut() = Some(run);
        glib::ControlFlow::Continue
    }

    fn finish_playback(&self) {
        *self.run.borrow_mut() = None;
        self.bump_generation();
        self.set_flash(false);
        self.app.send(EngineCommand::StopCalibrationTone);
        self.set_button_running(false);
        self.set_status("Playback finished — press Start to run it again.", false);
    }

    fn cancel_playback(&self, message: &str) {
        self.pending_start_session.set(false);
        self.pending_audio.set(false);
        *self.run.borrow_mut() = None;
        self.bump_generation();
        self.set_flash(false);
        self.app.send(EngineCommand::StopCalibrationTone);
        self.set_button_running(false);
        self.set_status(message, false);
    }

    pub(super) fn shutdown(&self) {
        self.pending_start_session.set(false);
        self.pending_audio.set(false);
        *self.run.borrow_mut() = None;
        self.bump_generation();
        self.set_flash(false);
        self.app.send(EngineCommand::StopCalibrationTone);
        if self.auto_started_session.replace(false) {
            self.app.send(EngineCommand::Stop);
        }
    }
}

fn draw_stage(cr: &gtk::cairo::Context, width: i32, height: i32, flashing: bool) {
    use std::f64::consts::{FRAC_PI_2, PI};

    let width = f64::from(width);
    let height = f64::from(height);
    let radius = 16.0_f64;
    cr.new_sub_path();
    cr.arc(width - radius, radius, radius, -FRAC_PI_2, 0.0);
    cr.arc(width - radius, height - radius, radius, 0.0, FRAC_PI_2);
    cr.arc(radius, height - radius, radius, FRAC_PI_2, PI);
    cr.arc(radius, radius, radius, PI, 3.0 * FRAC_PI_2);
    cr.close_path();
    if flashing {
        cr.set_source_rgb(1.0, 1.0, 1.0);
        let _ = cr.fill();
        return;
    }
    cr.set_source_rgb(0.035, 0.035, 0.045);
    let _ = cr.fill();
    // A faint focus ring gives the eye a stable place to wait for the flash.
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.12);
    cr.set_line_width(2.0);
    let ring = (height * 0.18).clamp(20.0, 44.0);
    cr.arc(width / 2.0, height / 2.0, ring, 0.0, 2.0 * PI);
    let _ = cr.stroke();
}

pub(super) fn show_calibration_dialog(app: &Rc<App>) {
    if let Some(existing) = app.calibration_ui() {
        existing.dialog.present(Some(&app.window));
        return;
    }
    let Some(snapshot) = app.snapshot() else {
        return;
    };

    let dialog = adw::Dialog::builder()
        .title("Calibrate Sync")
        .content_width(720)
        .content_height(700)
        .follows_content_size(false)
        .build();

    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(10);
    content.set_margin_bottom(18);
    content.set_margin_start(18);
    content.set_margin_end(18);

    let heading_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let heading = gtk::Label::new(Some("Calibrate Sync"));
    heading.set_xalign(0.0);
    heading.set_hexpand(true);
    heading.add_css_class("duet-remote-heading");
    let close_button = gtk::Button::from_icon_name("window-close-symbolic");
    close_button.add_css_class("flat");
    close_button.add_css_class("circular");
    close_button.set_valign(gtk::Align::Center);
    close_button.set_tooltip_text(Some("Close"));
    close_button.update_property(&[gtk::accessible::Property::Label("Close calibration")]);
    heading_row.append(&heading);
    heading_row.append(&close_button);
    content.append(&heading_row);

    let intro = gtk::Label::new(Some(
        "Watch the white flash after each click and adjust each listener until their click lands on the flash. Add delay if the click sounds before the flash; reduce it if it sounds after.",
    ));
    intro.set_xalign(0.0);
    intro.set_wrap(true);
    intro.add_css_class("duet-small");
    content.append(&intro);

    let flash_state = Rc::new(Cell::new(false));
    let stage = gtk::DrawingArea::new();
    stage.set_hexpand(true);
    stage.set_content_height(180);
    stage.set_valign(gtk::Align::Start);
    stage.update_property(&[gtk::accessible::Property::Label("Flash stage")]);
    {
        let flash_state = Rc::clone(&flash_state);
        stage.set_draw_func(move |_, cr, width, height| {
            draw_stage(cr, width, height, flash_state.get());
        });
    }
    content.append(&stage);

    let status_label = gtk::Label::new(Some(
        "Press Start when everyone can see the screen; the delay sliders save as you move them.",
    ));
    status_label.set_xalign(0.0);
    status_label.set_wrap(true);
    status_label.add_css_class("duet-small");
    content.append(&status_label);

    let controls_row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    let start_button = gtk::Button::with_label("Start flash & click");
    start_button.add_css_class("pill");
    start_button.add_css_class("duet-secondary");
    start_button.add_css_class("suggested-action");
    start_button.set_valign(gtk::Align::Center);
    start_button.set_tooltip_text(Some("Play the click track and start flashing"));
    let offset_label = gtk::Label::new(None);
    offset_label.set_xalign(0.0);
    offset_label.set_hexpand(true);
    offset_label.set_wrap(true);
    offset_label.set_valign(gtk::Align::Center);
    offset_label.add_css_class("duet-cal-offset");
    controls_row.append(&start_button);
    controls_row.append(&offset_label);
    content.append(&controls_row);

    let rows_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.append(&rows_box);

    let footer = gtk::Label::new(Some(
        "Delays are saved in this profile automatically; the player offset above is ready to use from Lip Sync…. Starting here also starts Movie Night if needed, and closing the wizard restores it.",
    ));
    footer.set_xalign(0.0);
    footer.set_wrap(true);
    footer.add_css_class("duet-caption");
    content.append(&footer);

    let clamp = adw::Clamp::new();
    clamp.set_maximum_size(680);
    clamp.set_tightening_threshold(520);
    clamp.set_child(Some(&content));

    let scrolled = gtk::ScrolledWindow::new();
    scrolled.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scrolled.set_vexpand(true);
    scrolled.set_child(Some(&clamp));

    let ui = Rc::new(CalibrationUi {
        app: Rc::clone(app),
        dialog: dialog.clone(),
        stage,
        flash_state,
        status_label,
        start_button: start_button.clone(),
        offset_label,
        rows_box,
        rows: RefCell::new(Vec::new()),
        pending_start_session: Cell::new(false),
        pending_audio: Cell::new(false),
        auto_started_session: Cell::new(false),
        schedule_offset_ms: Cell::new(0),
        run: RefCell::new(None),
        generation: Cell::new(0),
    });
    ui.ensure_rows(&snapshot);
    ui.update_offset(&snapshot);

    {
        let weak = Rc::downgrade(&ui);
        start_button.connect_clicked(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.start_clicked();
            }
        });
    }
    {
        let weak = Rc::downgrade(&ui);
        close_button.connect_clicked(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.dialog.close();
            }
        });
    }
    {
        let weak_ui = Rc::downgrade(&ui);
        let weak_app = Rc::downgrade(app);
        dialog.connect_closed(move |_| {
            if let Some(ui) = weak_ui.upgrade() {
                ui.shutdown();
            }
            if let Some(app) = weak_app.upgrade() {
                app.clear_calibration_ui();
            }
        });
    }

    app.set_calibration_ui(Rc::clone(&ui));
    dialog.set_child(Some(&scrolled));
    dialog.present(Some(&app.window));
}
