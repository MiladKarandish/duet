//! Hands-off Movie Night settings dialog: login autostart, background
//! behaviour, headphone-driven automatic sessions, and optional desktop
//! integration (tray icon, global shortcuts).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;

use super::App;
use crate::hands_off::{headphones_ready, unready_reasons};
use crate::worker::EngineCommand;

fn switch_row(title: &str, subtitle: &str, active: bool) -> (gtk::Box, gtk::Switch) {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 14);
    row.add_css_class("card");
    row.add_css_class("duet-hands-row");

    let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
    text.set_hexpand(true);
    let title_label = gtk::Label::new(Some(title));
    title_label.set_xalign(0.0);
    title_label.add_css_class("duet-hands-title");
    let subtitle_label = gtk::Label::new(Some(subtitle));
    subtitle_label.set_xalign(0.0);
    subtitle_label.set_wrap(true);
    subtitle_label.add_css_class("duet-caption");
    text.append(&title_label);
    text.append(&subtitle_label);

    let switch = gtk::Switch::new();
    switch.set_active(active);
    switch.set_valign(gtk::Align::Center);
    switch.set_tooltip_text(Some(title));
    switch.update_property(&[gtk::accessible::Property::Label(title)]);

    row.append(&text);
    row.append(&switch);
    (row, switch)
}

pub(super) fn show_hands_off_dialog(app: &Rc<App>) {
    let Some(snapshot) = app.snapshot() else {
        return;
    };
    let initial = snapshot.config.hands_off;

    let dialog = adw::Dialog::builder()
        .title("Hands-off Movie Night")
        .content_width(600)
        .content_height(640)
        .follows_content_size(false)
        .build();

    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(10);
    content.set_margin_bottom(18);
    content.set_margin_start(18);
    content.set_margin_end(18);

    let heading_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let heading = gtk::Label::new(Some("Hands-off Movie Night"));
    heading.set_xalign(0.0);
    heading.set_hexpand(true);
    heading.add_css_class("duet-remote-heading");
    let close_button = gtk::Button::from_icon_name("window-close-symbolic");
    close_button.add_css_class("flat");
    close_button.add_css_class("circular");
    close_button.set_valign(gtk::Align::Center);
    close_button.set_tooltip_text(Some("Close"));
    close_button.update_property(&[gtk::accessible::Property::Label("Close hands-off settings")]);
    heading_row.append(&heading);
    heading_row.append(&close_button);
    content.append(&heading_row);

    let intro = gtk::Label::new(Some(
        "Let Duet take care of starting and stopping Movie Night around your headphones. Settings are saved immediately.",
    ));
    intro.set_xalign(0.0);
    intro.set_wrap(true);
    intro.add_css_class("duet-small");
    content.append(&intro);

    let (start_row, start_switch) = switch_row(
        "Start Duet at login",
        "Launch quietly in the background when you log in. Open Duet from the app grid or by running duet to show the window.",
        initial.start_at_login,
    );
    let (background_row, background_switch) = switch_row(
        "Keep running in the background",
        "Closing the window hides Duet and keeps the current session running. Choose Quit Duet from the menu to exit completely.",
        initial.close_to_background,
    );
    let (auto_row, auto_switch) = switch_row(
        "Auto-start with headphones",
        "Start Movie Night when every assigned headphone is connected, and end it about 5 seconds after one disconnects. If you end Movie Night yourself, it waits until the headphones reconnect.",
        initial.auto_session,
    );
    content.append(&start_row);
    content.append(&background_row);
    content.append(&auto_row);

    let integration_caption = gtk::Label::new(Some("Desktop integration (optional)"));
    integration_caption.set_xalign(0.0);
    integration_caption.add_css_class("duet-caption");
    content.append(&integration_caption);
    let (tray_row, tray_switch) = switch_row(
        "Show a tray icon when supported",
        "Adds a tray icon when the desktop exposes a StatusNotifier/AppIndicator host. Stock GNOME needs the AppIndicator extension; without a host this switch reports that it is unavailable.",
        initial.tray_icon,
    );
    let (shortcuts_row, shortcuts_switch) = switch_row(
        "Global keyboard shortcuts (experimental)",
        "Ask the desktop portal for shortcuts to start/end Movie Night and play the test tone. GNOME shows a permission dialog; support varies by desktop.",
        initial.global_shortcuts,
    );
    content.append(&tray_row);
    content.append(&shortcuts_row);

    let status_label = gtk::Label::new(None);
    status_label.set_xalign(0.0);
    status_label.set_wrap(true);
    status_label.add_css_class("duet-small");
    status_label.add_css_class("duet-status-dim");
    status_label.set_visible(false);
    content.append(&status_label);

    let error_label = gtk::Label::new(None);
    error_label.set_xalign(0.0);
    error_label.set_wrap(true);
    error_label.add_css_class("duet-small");
    error_label.add_css_class("duet-remote-error");
    error_label.set_visible(false);
    content.append(&error_label);

    let footer = gtk::Label::new(Some(
        "Auto-start uses the active profile's headphone assignments. In background mode, launch Duet again (or click its icon) to reopen the window; closing the wizard does not stop anything.",
    ));
    footer.set_xalign(0.0);
    footer.set_wrap(true);
    footer.add_css_class("duet-caption");
    content.append(&footer);

    let clamp = adw::Clamp::new();
    clamp.set_maximum_size(560);
    clamp.set_tightening_threshold(460);
    clamp.set_child(Some(&content));

    let scrolled = gtk::ScrolledWindow::new();
    scrolled.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scrolled.set_vexpand(true);
    scrolled.set_child(Some(&clamp));

    let updating = Rc::new(Cell::new(false));
    {
        let app = Rc::clone(app);
        let updating = Rc::clone(&updating);
        start_switch.connect_active_notify(move |switch| {
            if updating.get() {
                return;
            }
            app.send(EngineCommand::SetStartAtLogin {
                enabled: switch.is_active(),
            });
        });
    }
    {
        let app = Rc::clone(app);
        let updating = Rc::clone(&updating);
        background_switch.connect_active_notify(move |switch| {
            if updating.get() {
                return;
            }
            app.set_close_to_background(switch.is_active());
        });
    }
    {
        let app = Rc::clone(app);
        let updating = Rc::clone(&updating);
        auto_switch.connect_active_notify(move |switch| {
            if updating.get() {
                return;
            }
            app.send(EngineCommand::SetAutoSession {
                enabled: switch.is_active(),
            });
        });
    }
    {
        let app = Rc::clone(app);
        let updating = Rc::clone(&updating);
        tray_switch.connect_active_notify(move |switch| {
            if updating.get() {
                return;
            }
            app.set_tray_icon(switch.is_active());
        });
    }
    {
        let app = Rc::clone(app);
        let updating = Rc::clone(&updating);
        shortcuts_switch.connect_active_notify(move |switch| {
            if updating.get() {
                return;
            }
            app.set_global_shortcuts(switch.is_active());
        });
    }

    {
        let dialog_for_close = dialog.clone();
        close_button.connect_clicked(move |_| {
            dialog_for_close.close();
        });
    }

    let timer_id: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
    {
        let app = Rc::clone(app);
        let updating = Rc::clone(&updating);
        let start_switch = start_switch.clone();
        let background_switch = background_switch.clone();
        let auto_switch = auto_switch.clone();
        let tray_switch = tray_switch.clone();
        let shortcuts_switch = shortcuts_switch.clone();
        let status_label = status_label.clone();
        let error_label = error_label.clone();
        let id = glib::timeout_add_local(Duration::from_millis(200), move || {
            let Some(snapshot) = app.snapshot() else {
                return glib::ControlFlow::Continue;
            };
            let settings = snapshot.config.hands_off;
            updating.set(true);
            if start_switch.is_active() != settings.start_at_login {
                start_switch.set_active(settings.start_at_login);
            }
            if background_switch.is_active() != settings.close_to_background {
                background_switch.set_active(settings.close_to_background);
            }
            if auto_switch.is_active() != settings.auto_session {
                auto_switch.set_active(settings.auto_session);
            }
            if tray_switch.is_active() != settings.tray_icon {
                tray_switch.set_active(settings.tray_icon);
            }
            if shortcuts_switch.is_active() != settings.global_shortcuts {
                shortcuts_switch.set_active(settings.global_shortcuts);
            }
            updating.set(false);

            let notice_error = snapshot
                .notice
                .as_deref()
                .filter(|notice| notice.to_ascii_lowercase().contains("autostart"))
                .map(str::to_string);
            let integration_error = app.integration_error();
            if let Some(error) = integration_error.or(notice_error) {
                if error_label.text() != error {
                    error_label.set_text(&error);
                }
                error_label.set_visible(true);
            } else {
                error_label.set_visible(false);
            }

            if settings.auto_session {
                let text = if headphones_ready(&snapshot.profile, &snapshot.devices) {
                    if snapshot.session.running {
                        "All assigned headphones are connected — Movie Night is running."
                            .to_string()
                    } else {
                        // The session may be stopped because of a manual End
                        // Movie Night, so don't promise an immediate start.
                        "All assigned headphones are connected — ready for Movie Night.".to_string()
                    }
                } else {
                    let reasons = unready_reasons(&snapshot.profile, &snapshot.devices);
                    format!("Waiting for: {}.", reasons.join(", "))
                };
                if status_label.text() != text {
                    status_label.set_text(&text);
                }
                status_label.set_visible(true);
            } else {
                status_label.set_visible(false);
            }
            glib::ControlFlow::Continue
        });
        *timer_id.borrow_mut() = Some(id);
    }
    {
        let timer_id = Rc::clone(&timer_id);
        dialog.connect_closed(move |_| {
            if let Some(id) = timer_id.borrow_mut().take() {
                id.remove();
            }
        });
    }

    dialog.set_child(Some(&scrolled));
    dialog.present(Some(&app.window));
}
