//! Microphone/loopback latency measurement dialog.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;

use super::App;
use crate::engine::Snapshot;
use crate::hands_off::{headphones_ready, unready_reasons};
use crate::measure::{CaptureSource, MeasureTarget, MeasuredTarget};
use crate::worker::EngineCommand;

enum WorkerMsg {
    Progress(String),
    Finished(Result<Vec<MeasuredTarget>, String>),
}

pub(super) struct MeasureUi {
    pub(super) dialog: adw::Dialog,
    app: Rc<App>,
    sources: RefCell<Vec<CaptureSource>>,
    source_dropdown: gtk::DropDown,
    readiness_label: gtk::Label,
    status_label: gtk::Label,
    results_box: gtk::Box,
    measure_button: gtk::Button,
    cancel_button: gtk::Button,
    apply_button: gtk::Button,
    running: Cell<bool>,
    cancel_flag: RefCell<Option<Arc<AtomicBool>>>,
    receiver: RefCell<Option<Receiver<WorkerMsg>>>,
    poll_id: RefCell<Option<glib::SourceId>>,
    readiness_id: RefCell<Option<glib::SourceId>>,
    results: RefCell<Option<Vec<MeasuredTarget>>>,
}

fn targets_from_snapshot(snapshot: &Snapshot) -> Result<Vec<MeasureTarget>, String> {
    let reasons = unready_reasons(&snapshot.profile, &snapshot.devices);
    if !reasons.is_empty() {
        return Err(format!(
            "Connect and assign headphones for every listener first — waiting for: {}.",
            reasons.join(", ")
        ));
    }
    let mut targets = Vec::new();
    for listener in &snapshot.profile.listeners {
        let Some(device) = listener.device.as_deref() else {
            return Err("Every listener needs an assigned headphone first.".to_string());
        };
        targets.push(MeasureTarget {
            id: listener.id.clone(),
            name: listener.name.clone(),
            sink: device.to_string(),
        });
    }
    if targets.is_empty() {
        return Err("No listeners to measure.".to_string());
    }
    Ok(targets)
}

pub(super) fn show_measure_dialog(app: &Rc<App>) {
    if let Some(existing) = app.measure_ui() {
        existing.dialog.present(Some(&app.window));
        return;
    }
    let Some(_) = app.snapshot() else {
        return;
    };

    let (sources, source_error) = match crate::measure::list_sources() {
        Ok(sources) => (sources, None),
        Err(err) => (
            Vec::new(),
            Some(format!("Could not list input sources: {err:#}")),
        ),
    };
    let labels: Vec<String> = if sources.is_empty() {
        vec!["No input sources found".to_string()]
    } else {
        sources.iter().map(CaptureSource::label).collect()
    };
    let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let source_dropdown = gtk::DropDown::from_strings(&label_refs);
    source_dropdown.set_hexpand(true);
    source_dropdown.set_tooltip_text(Some(
        "Microphone or loopback input used to hear the test clicks",
    ));
    source_dropdown
        .update_property(&[gtk::accessible::Property::Label("Measurement input source")]);
    if sources.is_empty() {
        source_dropdown.set_sensitive(false);
    } else if let Ok(wanted) = std::env::var("DUET_MEASURE_SOURCE") {
        if let Some(index) = sources.iter().position(|source| source.name == wanted) {
            source_dropdown.set_selected(index as u32);
        }
    }

    let dialog = adw::Dialog::builder()
        .title("Measure Latency")
        .content_width(640)
        .content_height(600)
        .follows_content_size(false)
        .build();

    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(10);
    content.set_margin_bottom(18);
    content.set_margin_start(18);
    content.set_margin_end(18);

    let heading_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let heading = gtk::Label::new(Some("Measure Latency"));
    heading.set_xalign(0.0);
    heading.set_hexpand(true);
    heading.add_css_class("duet-remote-heading");
    let close_button = gtk::Button::from_icon_name("window-close-symbolic");
    close_button.add_css_class("flat");
    close_button.add_css_class("circular");
    close_button.set_valign(gtk::Align::Center);
    close_button.set_tooltip_text(Some("Close"));
    close_button.update_property(&[gtk::accessible::Property::Label(
        "Close latency measurement",
    )]);
    heading_row.append(&heading);
    heading_row.append(&close_button);
    content.append(&heading_row);

    let intro = gtk::Label::new(Some(
        "Duet plays a short chirp through each headphone in turn and listens with a microphone or line/loopback input. The measured arrival gaps become recommended Sync delays for this profile.",
    ));
    intro.set_xalign(0.0);
    intro.set_wrap(true);
    intro.add_css_class("duet-small");
    content.append(&intro);

    let source_title = gtk::Label::new(Some("Listen with"));
    source_title.set_xalign(0.0);
    source_title.add_css_class("duet-caption");
    let source_row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    source_row.append(&source_title);
    source_row.append(&source_dropdown);
    content.append(&source_row);

    let source_hint = gtk::Label::new(Some(
        "Choose a microphone, line input or physical loopback. Monitor sources only measure the software path, not headphone transport latency.",
    ));
    source_hint.set_xalign(0.0);
    source_hint.set_wrap(true);
    source_hint.add_css_class("duet-caption");
    content.append(&source_hint);

    let readiness_label = gtk::Label::new(None);
    readiness_label.set_xalign(0.0);
    readiness_label.set_wrap(true);
    readiness_label.add_css_class("duet-small");
    content.append(&readiness_label);

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let measure_button = gtk::Button::with_label("Measure");
    measure_button.add_css_class("pill");
    measure_button.add_css_class("duet-secondary");
    measure_button.add_css_class("suggested-action");
    measure_button.set_tooltip_text(Some(
        "Play a chirp through each headphone and record it with the selected input",
    ));
    let cancel_button = gtk::Button::with_label("Cancel measurement");
    cancel_button.add_css_class("pill");
    cancel_button.add_css_class("duet-secondary");
    cancel_button.set_visible(false);
    let apply_button = gtk::Button::with_label("Apply delays");
    apply_button.add_css_class("pill");
    apply_button.add_css_class("suggested-action");
    apply_button.set_sensitive(false);
    apply_button.set_tooltip_text(Some(
        "Replace each listener's Sync delay with the measured value",
    ));
    actions.append(&measure_button);
    actions.append(&cancel_button);
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    actions.append(&spacer);
    actions.append(&apply_button);
    content.append(&actions);

    let status_label = gtk::Label::new(Some(
        "Place the microphone where it can hear every headphone, keep the room quiet, and set a comfortable volume before measuring.",
    ));
    status_label.set_xalign(0.0);
    status_label.set_wrap(true);
    status_label.add_css_class("duet-small");
    content.append(&status_label);

    let results_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.append(&results_box);

    let footer = gtk::Label::new(Some(
        "This measures relative headphone timing; the microphone and software path are common to every click and cancel out. For audio-vs-picture offset, keep using Lip Sync or Calibrate Sync. Sync delays are saved to this profile.",
    ));
    footer.set_xalign(0.0);
    footer.set_wrap(true);
    footer.add_css_class("duet-caption");
    content.append(&footer);

    let clamp = adw::Clamp::new();
    clamp.set_maximum_size(600);
    clamp.set_tightening_threshold(500);
    clamp.set_child(Some(&content));
    let scrolled = gtk::ScrolledWindow::new();
    scrolled.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scrolled.set_vexpand(true);
    scrolled.set_child(Some(&clamp));

    let ui = Rc::new(MeasureUi {
        dialog: dialog.clone(),
        app: Rc::clone(app),
        sources: RefCell::new(sources),
        source_dropdown: source_dropdown.clone(),
        readiness_label: readiness_label.clone(),
        status_label: status_label.clone(),
        results_box,
        measure_button: measure_button.clone(),
        cancel_button: cancel_button.clone(),
        apply_button: apply_button.clone(),
        running: Cell::new(false),
        cancel_flag: RefCell::new(None),
        receiver: RefCell::new(None),
        poll_id: RefCell::new(None),
        readiness_id: RefCell::new(None),
        results: RefCell::new(None),
    });
    if let Some(error) = source_error {
        ui.set_status(&error, true);
    } else if ui.sources.borrow().is_empty() {
        ui.set_status(
            "No microphone or loopback input was found. Connect an input and reopen this dialog.",
            true,
        );
    }
    ui.refresh_readiness();

    {
        let weak = Rc::downgrade(&ui);
        measure_button.connect_clicked(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.start_measure();
            }
        });
    }
    {
        let weak = Rc::downgrade(&ui);
        cancel_button.connect_clicked(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.cancel_measure();
            }
        });
    }
    {
        let weak = Rc::downgrade(&ui);
        apply_button.connect_clicked(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.apply_results();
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
                app.clear_measure_ui();
            }
        });
    }
    {
        let weak = Rc::downgrade(&ui);
        let id = glib::timeout_add_local(Duration::from_millis(300), move || {
            let Some(ui) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if !ui.running.get() {
                ui.refresh_readiness();
            }
            glib::ControlFlow::Continue
        });
        *ui.readiness_id.borrow_mut() = Some(id);
    }

    app.set_measure_ui(Rc::clone(&ui));
    dialog.set_child(Some(&scrolled));
    dialog.present(Some(&app.window));
}

impl MeasureUi {
    fn set_status(&self, text: &str, error: bool) {
        self.status_label.set_text(text);
        if error {
            self.status_label.add_css_class("duet-status-error");
        } else {
            self.status_label.remove_css_class("duet-status-error");
        }
    }

    fn refresh_readiness(self: &Rc<Self>) {
        let Some(snapshot) = self.app.snapshot() else {
            self.readiness_label.set_text("Waiting for Duet to start…");
            self.readiness_label.add_css_class("duet-status-error");
            if !self.running.get() {
                self.measure_button.set_sensitive(false);
            }
            return;
        };
        let ready = headphones_ready(&snapshot.profile, &snapshot.devices);
        if ready {
            self.readiness_label.set_text(
                "All assigned headphones are connected. Keep the room quiet and set a comfortable volume.",
            );
            self.readiness_label.remove_css_class("duet-status-error");
        } else {
            let reasons = unready_reasons(&snapshot.profile, &snapshot.devices);
            let text = if reasons.is_empty() {
                "Connect and assign headphones before measuring.".to_string()
            } else {
                format!("Waiting for: {}.", reasons.join(", "))
            };
            if self.readiness_label.text() != text {
                self.readiness_label.set_text(&text);
            }
            self.readiness_label.add_css_class("duet-status-error");
        }
        if !self.running.get() {
            let have_source = !self.sources.borrow().is_empty();
            self.measure_button.set_sensitive(ready && have_source);
            self.source_dropdown.set_sensitive(have_source);
        }
    }

    fn start_measure(self: &Rc<Self>) {
        if self.running.get() {
            return;
        }
        let Some(snapshot) = self.app.snapshot() else {
            self.set_status("Duet is still starting — try again in a moment.", true);
            return;
        };
        let targets = match targets_from_snapshot(&snapshot) {
            Ok(targets) => targets,
            Err(message) => {
                self.set_status(&message, true);
                self.refresh_readiness();
                return;
            }
        };
        let selected = self.source_dropdown.selected() as usize;
        let Some(source) = self.sources.borrow().get(selected).cloned() else {
            self.set_status("Choose a microphone or loopback input first.", true);
            return;
        };

        self.results.borrow_mut().take();
        while let Some(child) = self.results_box.first_child() {
            self.results_box.remove(&child);
        }
        self.apply_button.set_sensitive(false);
        self.apply_button.set_label("Apply delays");
        self.set_status("Starting measurement…", false);
        self.running.set(true);
        self.measure_button.set_sensitive(false);
        self.source_dropdown.set_sensitive(false);
        self.cancel_button.set_visible(true);
        self.cancel_button.set_sensitive(true);

        let cancel = Arc::new(AtomicBool::new(false));
        *self.cancel_flag.borrow_mut() = Some(Arc::clone(&cancel));
        let (tx, rx) = mpsc::channel();
        *self.receiver.borrow_mut() = Some(rx);
        let target_list = targets;
        let source_name = source.name;
        let spawned = thread::Builder::new()
            .name("duet-measure".to_string())
            .spawn(move || {
                let result =
                    crate::measure::measure(&target_list, &source_name, &cancel, |message| {
                        let _ = tx.send(WorkerMsg::Progress(message.to_string()));
                    });
                let _ = tx.send(WorkerMsg::Finished(
                    result.map_err(|err| format!("{err:#}")),
                ));
            });
        if let Err(err) = spawned {
            self.running.set(false);
            self.cancel_flag.borrow_mut().take();
            self.receiver.borrow_mut().take();
            self.cancel_button.set_visible(false);
            self.set_status(&format!("Could not start the measurement: {err}"), true);
            self.refresh_readiness();
            return;
        }
        self.start_poll();
    }

    fn start_poll(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        let id = glib::timeout_add_local(Duration::from_millis(50), move || {
            let Some(ui) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let mut progress = None;
            let mut finished = None;
            if let Some(receiver) = ui.receiver.borrow().as_ref() {
                loop {
                    match receiver.try_recv() {
                        Ok(WorkerMsg::Progress(message)) => progress = Some(message),
                        Ok(WorkerMsg::Finished(result)) => {
                            finished = Some(result);
                            break;
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            finished = Some(Err("Measurement ended unexpectedly.".to_string()));
                            break;
                        }
                    }
                }
            } else {
                finished = Some(Err("Measurement ended unexpectedly.".to_string()));
            }
            if let Some(message) = progress {
                ui.set_status(&message, false);
            }
            if let Some(result) = finished {
                ui.poll_id.borrow_mut().take();
                ui.finish(result);
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
        *self.poll_id.borrow_mut() = Some(id);
    }

    fn finish(self: &Rc<Self>, result: Result<Vec<MeasuredTarget>, String>) {
        self.running.set(false);
        self.receiver.borrow_mut().take();
        self.cancel_flag.borrow_mut().take();
        self.cancel_button.set_visible(false);
        self.cancel_button.set_sensitive(true);
        match result {
            Ok(items) => {
                let clipped = items.iter().any(|item| item.clipped);
                self.render_results(&items);
                *self.results.borrow_mut() = Some(items);
                self.apply_button.set_sensitive(true);
                let message = if clipped {
                    "Measurement complete. The largest gap exceeded the 600 ms delay limit, so delays were capped."
                } else {
                    "Measurement complete. Review the suggested delays and press Apply delays."
                };
                self.set_status(message, false);
            }
            Err(message) if message == "Measurement cancelled" => {
                self.set_status("Measurement cancelled.", false);
            }
            Err(message) => self.set_status(&message, true),
        }
        self.refresh_readiness();
    }

    fn render_results(&self, items: &[MeasuredTarget]) {
        while let Some(child) = self.results_box.first_child() {
            self.results_box.remove(&child);
        }
        for item in items {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            row.add_css_class("duet-cal-row");
            let text = gtk::Box::new(gtk::Orientation::Vertical, 1);
            text.set_hexpand(true);
            let name = gtk::Label::new(Some(&item.name));
            name.set_xalign(0.0);
            name.set_ellipsize(gtk::pango::EllipsizeMode::End);
            name.set_tooltip_text(Some(&item.name));
            name.add_css_class("duet-cal-name");
            let detail_text = if item.gap_ms < 0.5 {
                "Slowest path (reference)".to_string()
            } else if item.clipped {
                format!(
                    "Arrives {:.0} ms earlier than the slowest (capped)",
                    item.gap_ms
                )
            } else {
                format!("Arrives {:.0} ms earlier than the slowest", item.gap_ms)
            };
            let detail = gtk::Label::new(Some(&detail_text));
            detail.set_xalign(0.0);
            detail.set_ellipsize(gtk::pango::EllipsizeMode::End);
            detail.set_tooltip_text(Some(&detail_text));
            detail.add_css_class("duet-caption");
            text.append(&name);
            text.append(&detail);
            let delay = gtk::Label::new(Some(&format!("Delay {} ms", item.suggested_delay_ms)));
            delay.set_xalign(1.0);
            delay.set_width_chars(10);
            delay.add_css_class("duet-cal-offset");
            row.append(&text);
            row.append(&delay);
            self.results_box.append(&row);
        }
        let note = gtk::Label::new(Some(
            "Applying replaces each listener's current Sync delay. For audio-vs-picture offset, use Lip Sync or Calibrate Sync.",
        ));
        note.set_xalign(0.0);
        note.set_wrap(true);
        note.add_css_class("duet-caption");
        self.results_box.append(&note);
    }

    fn apply_results(&self) {
        let Some(items) = self.results.borrow().clone() else {
            return;
        };
        for item in &items {
            self.app.send(EngineCommand::SetDelay {
                id: item.id.clone(),
                delay_ms: item.suggested_delay_ms,
            });
        }
        self.apply_button.set_sensitive(false);
        self.apply_button.set_label("Applied");
        self.set_status("Applied the measured delays to the active profile.", false);
    }

    fn cancel_measure(&self) {
        if let Some(flag) = self.cancel_flag.borrow().as_ref() {
            flag.store(true, Ordering::Relaxed);
        }
        self.cancel_button.set_sensitive(false);
        self.set_status("Cancelling…", false);
    }

    fn shutdown(&self) {
        if let Some(flag) = self.cancel_flag.borrow().as_ref() {
            flag.store(true, Ordering::Relaxed);
        }
        if let Some(id) = self.readiness_id.borrow_mut().take() {
            id.remove();
        }
        if let Some(id) = self.poll_id.borrow_mut().take() {
            id.remove();
        }
        self.receiver.borrow_mut().take();
    }
}
