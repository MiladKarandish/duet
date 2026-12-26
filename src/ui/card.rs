//! The per-listener card: device picker, volume, sync delay and live status.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use gtk::prelude::*;

use super::Debounced;
use crate::engine::{ListenerStatus, ListenerView};
use crate::model::{rate_label, DeviceInfo, DeviceKind, Listener, MAX_DELAY_MS};
use crate::worker::EngineCommand;

const PENDING_TIMEOUT: Duration = Duration::from_secs(4);
const VOLUME_DEBOUNCE: Duration = Duration::from_millis(60);
const DELAY_DEBOUNCE: Duration = Duration::from_millis(180);

#[derive(Debug, Clone, PartialEq, Eq)]
struct Choice {
    value: Option<String>,
    label: String,
}

fn build_choices(devices: &[DeviceInfo], current: Option<&str>) -> Vec<Choice> {
    let mut choices = vec![Choice {
        value: None,
        label: "No headphone".to_string(),
    }];
    // Distinguish identical device names (e.g. two identical USB DACs).
    let mut totals: HashMap<&str, usize> = HashMap::new();
    for device in devices {
        *totals.entry(device.description.as_str()).or_default() += 1;
    }
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for device in devices {
        let count = seen.entry(device.description.as_str()).or_default();
        *count += 1;
        let label = if totals
            .get(device.description.as_str())
            .copied()
            .unwrap_or(0)
            > 1
        {
            format!("{} ({})", device.description, count)
        } else {
            device.description.clone()
        };
        choices.push(Choice {
            value: Some(device.sink_name.clone()),
            label,
        });
    }
    if let Some(current) = current {
        if !devices.iter().any(|d| d.sink_name == current) {
            choices.push(Choice {
                value: Some(current.to_string()),
                label: "Not connected — headphone offline".to_string(),
            });
        }
    }
    choices
}

fn profile_label(device: &DeviceInfo) -> Option<String> {
    if !device.is_bluetooth() {
        return None;
    }
    if device.is_headset_mode() {
        return Some("Headset mode (HFP)".to_string());
    }
    match device.card_profile.as_deref().or(device.profile.as_deref()) {
        Some(p) if p.starts_with("a2dp") => Some("A2DP".to_string()),
        Some(p) => Some(p.to_string()),
        None => None,
    }
}

pub struct ListenerCard {
    pub root: gtk::Box,
    id: String,
    cmd_tx: Sender<EngineCommand>,
    name_entry: gtk::Entry,
    device_dropdown: gtk::DropDown,
    choices: RefCell<Vec<Choice>>,
    kind_pill: gtk::Label,
    codec_pill: gtk::Label,
    rate_pill: gtk::Label,
    profile_pill: gtk::Label,
    latency_label: gtk::Label,
    quality_label: gtk::Label,
    volume_scale: gtk::Scale,
    volume_value: gtk::Label,
    mute_button: gtk::Button,
    mute_icon: gtk::Image,
    delay_scale: gtk::Scale,
    delay_value: gtk::Label,
    status_label: gtk::Label,
    remove_button: gtk::Button,
    updating: Cell<bool>,
    muted: Cell<bool>,
    pending_volume: Cell<Option<(u8, Instant)>>,
    pending_delay: Cell<Option<(u32, Instant)>>,
    debounce_volume: Debounced<u8>,
    debounce_delay: Debounced<u32>,
}

impl ListenerCard {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn new(
        listener: &Listener,
        index: usize,
        devices: &[DeviceInfo],
        cmd_tx: Sender<EngineCommand>,
    ) -> Rc<Self> {
        let id = listener.id.clone();

        // --- header ---------------------------------------------------------
        let avatar_text = if index < 26 {
            ((b'A' + index as u8) as char).to_string()
        } else {
            (index + 1).to_string()
        };
        let avatar = gtk::Label::new(Some(&avatar_text));
        avatar.set_halign(gtk::Align::Center);
        avatar.set_valign(gtk::Align::Center);
        avatar.set_size_request(42, 42);
        avatar.add_css_class("duet-avatar");
        avatar.add_css_class(
            [
                "duet-avatar-a",
                "duet-avatar-b",
                "duet-avatar-c",
                "duet-avatar-d",
            ][index % 4],
        );

        let name_entry = gtk::Entry::new();
        name_entry.set_text(&listener.name);
        name_entry.set_has_frame(false);
        name_entry.add_css_class("duet-name-entry");
        name_entry.set_width_chars(10);
        name_entry.set_max_width_chars(18);
        name_entry.set_max_length(64);
        name_entry.set_hexpand(true);
        name_entry.set_tooltip_text(Some("Listener name — press Enter to rename"));

        let status_label = gtk::Label::new(Some("Ready"));
        status_label.add_css_class("duet-card-status");
        status_label.add_css_class("duet-status-dim");
        status_label.set_halign(gtk::Align::End);
        status_label.set_valign(gtk::Align::Center);
        status_label.set_xalign(1.0);
        status_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        status_label.set_max_width_chars(24);
        status_label.set_width_chars(6);

        let remove_button = gtk::Button::from_icon_name("user-trash-symbolic");
        remove_button.add_css_class("flat");
        remove_button.add_css_class("circular");
        remove_button.add_css_class("duet-card-remove");
        remove_button.set_valign(gtk::Align::Center);
        remove_button.set_tooltip_text(Some("Remove this listener"));
        remove_button.update_property(&[gtk::accessible::Property::Label("Remove this listener")]);
        remove_button.set_visible(false);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        header.append(&avatar);
        header.append(&name_entry);
        header.append(&status_label);
        header.append(&remove_button);

        // --- headphone picker ----------------------------------------------
        let choices = build_choices(devices, listener.device.as_deref());
        let labels: Vec<&str> = choices.iter().map(|c| c.label.as_str()).collect();
        let device_dropdown = gtk::DropDown::from_strings(&labels);
        device_dropdown.set_hexpand(true);
        device_dropdown.set_tooltip_text(Some("Choose the headphone for this listener"));
        let selected = choices
            .iter()
            .position(|c| c.value == listener.device)
            .unwrap_or(0);
        device_dropdown.set_selected(selected as u32);

        let device_caption = gtk::Label::new(Some("Headphone"));
        device_caption.set_xalign(0.0);
        device_caption.add_css_class("duet-caption");
        let device_block = gtk::Box::new(gtk::Orientation::Vertical, 5);
        device_block.append(&device_caption);
        device_block.append(&device_dropdown);

        // --- quality pills --------------------------------------------------
        let make_pill = |text: &str| {
            let label = gtk::Label::new(Some(text));
            label.add_css_class("duet-pill");
            label.set_valign(gtk::Align::Center);
            label.set_visible(false);
            label
        };
        let kind_pill = make_pill("Bluetooth");
        let codec_pill = make_pill("LDAC");
        let rate_pill = make_pill("48 kHz");
        let profile_pill = make_pill("A2DP");

        let pills_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        pills_row.append(&kind_pill);
        pills_row.append(&codec_pill);
        pills_row.append(&rate_pill);
        pills_row.append(&profile_pill);

        let latency_label = gtk::Label::new(None);
        latency_label.set_xalign(0.0);
        latency_label.add_css_class("duet-caption");
        latency_label.set_visible(false);

        let quality_label = gtk::Label::new(None);
        quality_label.set_wrap(true);
        quality_label.set_xalign(0.0);
        quality_label.add_css_class("duet-small");
        quality_label.set_visible(false);

        // --- volume ---------------------------------------------------------
        let mute_icon = gtk::Image::from_icon_name("audio-volume-high-symbolic");
        let mute_button = gtk::Button::new();
        mute_button.set_child(Some(&mute_icon));
        mute_button.add_css_class("flat");
        mute_button.add_css_class("circular");
        mute_button.set_valign(gtk::Align::Center);
        mute_button.set_tooltip_text(Some("Mute"));

        let volume_scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 100.0, 1.0);
        volume_scale.set_draw_value(false);
        volume_scale.set_hexpand(true);
        volume_scale.set_increments(1.0, 10.0);
        volume_scale.set_value(listener.volume as f64);
        volume_scale.set_tooltip_text(Some("Volume for this listener"));
        volume_scale.set_valign(gtk::Align::Center);

        let volume_value = gtk::Label::new(Some(&format!("{}%", listener.volume)));
        volume_value.set_width_chars(5);
        volume_value.set_xalign(1.0);
        volume_value.add_css_class("duet-small");

        let volume_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        volume_row.append(&mute_button);
        volume_row.append(&volume_scale);
        volume_row.append(&volume_value);

        // --- delay ----------------------------------------------------------
        let delay_title = gtk::Label::new(Some("Sync delay"));
        delay_title.set_xalign(0.0);
        delay_title.set_hexpand(true);
        delay_title.add_css_class("duet-small");
        delay_title.set_tooltip_text(Some(
            "Adds delay to this headphone so everyone hears the same moment",
        ));

        let delay_value = gtk::Label::new(Some(&format!("{} ms", listener.delay_ms)));
        delay_value.set_xalign(1.0);
        delay_value.add_css_class("duet-small");

        let delay_header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        delay_header.append(&delay_title);
        delay_header.append(&delay_value);

        let minus_button = gtk::Button::with_label("−");
        minus_button.add_css_class("flat");
        minus_button.add_css_class("circular");
        minus_button.add_css_class("duet-stepper");
        minus_button.set_tooltip_text(Some("5 ms less delay"));

        let delay_scale =
            gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, MAX_DELAY_MS as f64, 5.0);
        delay_scale.set_draw_value(false);
        delay_scale.set_hexpand(true);
        delay_scale.set_increments(5.0, 25.0);
        delay_scale.set_value(listener.delay_ms as f64);
        delay_scale.set_tooltip_text(Some("Delay added to this listener, in milliseconds"));
        delay_scale.set_valign(gtk::Align::Center);

        let plus_button = gtk::Button::with_label("+");
        plus_button.add_css_class("flat");
        plus_button.add_css_class("circular");
        plus_button.add_css_class("duet-stepper");
        plus_button.set_tooltip_text(Some("5 ms more delay"));

        let delay_controls = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        delay_controls.append(&minus_button);
        delay_controls.append(&delay_scale);
        delay_controls.append(&plus_button);

        let delay_caption = gtk::Label::new(Some(
            "Adds delay to this headphone so everyone plays in step.",
        ));
        delay_caption.set_xalign(0.0);
        delay_caption.set_wrap(true);
        delay_caption.add_css_class("duet-caption");

        // --- assemble -------------------------------------------------------
        let root = gtk::Box::new(gtk::Orientation::Vertical, 12);
        root.add_css_class("card");
        root.add_css_class("duet-card");
        root.set_hexpand(true);
        root.append(&header);
        root.append(&device_block);
        root.append(&pills_row);
        root.append(&latency_label);
        root.append(&quality_label);
        root.append(&volume_row);
        root.append(&delay_header);
        root.append(&delay_controls);
        root.append(&delay_caption);

        let volume_cmd = cmd_tx.clone();
        let volume_id = id.clone();
        let debounce_volume = Debounced::new(VOLUME_DEBOUNCE, move |v: u8| {
            let _ = volume_cmd.send(EngineCommand::SetVolume {
                id: volume_id.clone(),
                volume: v,
            });
        });

        let delay_cmd = cmd_tx.clone();
        let delay_id = id.clone();
        let debounce_delay = Debounced::new(DELAY_DEBOUNCE, move |ms: u32| {
            let _ = delay_cmd.send(EngineCommand::SetDelay {
                id: delay_id.clone(),
                delay_ms: ms,
            });
        });

        let card = Rc::new(Self {
            root,
            id,
            cmd_tx,
            name_entry: name_entry.clone(),
            device_dropdown: device_dropdown.clone(),
            choices: RefCell::new(choices),
            kind_pill,
            codec_pill,
            rate_pill,
            profile_pill,
            latency_label,
            quality_label,
            volume_scale: volume_scale.clone(),
            volume_value,
            mute_button: mute_button.clone(),
            mute_icon,
            delay_scale: delay_scale.clone(),
            delay_value,
            status_label,
            remove_button: remove_button.clone(),
            updating: Cell::new(false),
            muted: Cell::new(listener.muted),
            pending_volume: Cell::new(None),
            pending_delay: Cell::new(None),
            debounce_volume,
            debounce_delay,
        });

        // --- signals --------------------------------------------------------
        {
            let card = Rc::clone(&card);
            remove_button.connect_clicked(move |_| {
                let _ = card.cmd_tx.send(EngineCommand::RemoveListener {
                    id: card.id.clone(),
                });
            });
        }
        {
            let card = Rc::clone(&card);
            name_entry.connect_activate(move |entry| {
                let name = entry.text().trim().to_string();
                if !name.is_empty() {
                    let _ = card.cmd_tx.send(EngineCommand::RenameListener {
                        id: card.id.clone(),
                        name,
                    });
                }
            });
        }
        {
            let card = Rc::clone(&card);
            let focus = gtk::EventControllerFocus::new();
            focus.connect_leave(move |_| {
                let name = card.name_entry.text().trim().to_string();
                if !name.is_empty() && card.name_entry.text() != name {
                    let _ = card.cmd_tx.send(EngineCommand::RenameListener {
                        id: card.id.clone(),
                        name,
                    });
                }
            });
            name_entry.add_controller(focus);
        }
        {
            let card = Rc::clone(&card);
            device_dropdown.connect_selected_notify(move |dropdown| {
                if card.updating.get() {
                    return;
                }
                let index = dropdown.selected() as usize;
                let choice = card.choices.borrow().get(index).cloned();
                if let Some(choice) = choice {
                    let _ = card.cmd_tx.send(EngineCommand::SetDevice {
                        id: card.id.clone(),
                        device: choice.value,
                    });
                }
            });
        }
        {
            let card = Rc::clone(&card);
            volume_scale.connect_value_changed(move |scale| {
                if card.updating.get() {
                    return;
                }
                let value = scale.value().round().clamp(0.0, 100.0) as u8;
                card.apply_volume_from_user(value);
            });
        }
        {
            let card = Rc::clone(&card);
            delay_scale.connect_value_changed(move |scale| {
                if card.updating.get() {
                    return;
                }
                let value = scale.value().round().clamp(0.0, MAX_DELAY_MS as f64) as u32;
                card.apply_delay_from_user(value);
            });
        }
        {
            let card = Rc::clone(&card);
            mute_button.connect_clicked(move |_| {
                let new_muted = !card.muted.get();
                card.muted.set(new_muted);
                let volume = card
                    .pending_volume
                    .get()
                    .map(|p| p.0)
                    .unwrap_or_else(|| card.volume_scale.value().round() as u8);
                card.refresh_mute_icon(new_muted, volume);
                let _ = card.cmd_tx.send(EngineCommand::SetMuted {
                    id: card.id.clone(),
                    muted: new_muted,
                });
            });
        }
        {
            let card = Rc::clone(&card);
            minus_button.connect_clicked(move |_| {
                let current = card.current_delay();
                card.apply_delay_from_user(current.saturating_sub(5));
            });
        }
        {
            let card = Rc::clone(&card);
            plus_button.connect_clicked(move |_| {
                let current = card.current_delay();
                card.apply_delay_from_user(current.saturating_add(5).min(MAX_DELAY_MS));
            });
        }

        card.refresh_mute_icon(listener.muted, listener.volume);
        card
    }

    /// Show the remove button only while there is more than one listener.
    pub fn set_can_remove(&self, can_remove: bool) {
        if self.remove_button.is_visible() != can_remove {
            self.remove_button.set_visible(can_remove);
        }
    }

    fn current_delay(&self) -> u32 {
        self.pending_delay
            .get()
            .map(|p| p.0)
            .unwrap_or_else(|| self.delay_scale.value().round() as u32)
    }

    fn apply_volume_from_user(&self, volume: u8) {
        let volume = volume.min(100);
        if (self.volume_scale.value().round() as u8) != volume {
            self.updating.set(true);
            self.volume_scale.set_value(volume as f64);
            self.updating.set(false);
        }
        self.volume_value.set_text(&format!("{volume}%"));
        self.pending_volume.set(Some((volume, Instant::now())));
        self.debounce_volume.send(volume);
        self.refresh_mute_icon(self.muted.get(), volume);
    }

    fn apply_delay_from_user(&self, delay_ms: u32) {
        let delay_ms = delay_ms.min(MAX_DELAY_MS);
        if (self.delay_scale.value().round() as u32) != delay_ms {
            self.updating.set(true);
            self.delay_scale.set_value(delay_ms as f64);
            self.updating.set(false);
        }
        self.delay_value.set_text(&format!("{delay_ms} ms"));
        self.pending_delay.set(Some((delay_ms, Instant::now())));
        self.debounce_delay.send(delay_ms);
    }

    fn refresh_mute_icon(&self, muted: bool, volume: u8) {
        let icon = if muted || volume == 0 {
            "audio-volume-muted-symbolic"
        } else if volume < 34 {
            "audio-volume-low-symbolic"
        } else if volume < 67 {
            "audio-volume-medium-symbolic"
        } else {
            "audio-volume-high-symbolic"
        };
        self.mute_icon.set_icon_name(Some(icon));
        self.mute_icon.set_opacity(if muted { 0.55 } else { 1.0 });
        self.mute_button
            .set_tooltip_text(Some(if muted { "Unmute" } else { "Mute" }));
    }

    fn set_pill(label: &gtk::Label, text: Option<&str>) {
        match text {
            Some(text) if !text.is_empty() => {
                if label.text() != text {
                    label.set_text(text);
                }
                label.set_visible(true);
            }
            _ => label.set_visible(false),
        }
    }

    fn set_status(&self, text: &str, class: &str) {
        if self.status_label.text() != text {
            self.status_label.set_text(text);
        }
        self.status_label.set_tooltip_text(Some(text));
        for old in [
            "duet-status-ok",
            "duet-status-warn",
            "duet-status-error",
            "duet-status-dim",
        ] {
            if old != class {
                self.status_label.remove_css_class(old);
            }
        }
        self.status_label.add_css_class(class);
    }

    fn set_quality(&self, text: Option<(&str, &str)>) {
        for old in ["duet-status-ok", "duet-status-warn", "duet-status-error"] {
            self.quality_label.remove_css_class(old);
        }
        match text {
            Some((text, class)) => {
                if self.quality_label.text() != text {
                    self.quality_label.set_text(text);
                }
                self.quality_label.add_css_class(class);
                self.quality_label.set_visible(true);
            }
            None => self.quality_label.set_visible(false),
        }
    }

    /// Update every widget from a fresh engine snapshot.
    pub fn update(&self, view: &ListenerView, devices: &[DeviceInfo]) {
        // Name (do not fight the user while they are typing).
        if !self.name_entry.has_focus() && self.name_entry.text() != view.name {
            self.name_entry.set_text(&view.name);
        }

        // Device picker choices.
        let new_choices = build_choices(devices, view.device.as_deref());
        let selected = new_choices
            .iter()
            .position(|c| c.value == view.device)
            .unwrap_or(0);
        if *self.choices.borrow() != new_choices {
            let labels: Vec<&str> = new_choices.iter().map(|c| c.label.as_str()).collect();
            let list = gtk::StringList::new(&labels);
            self.updating.set(true);
            self.device_dropdown.set_model(Some(&list));
            self.device_dropdown.set_selected(selected as u32);
            self.updating.set(false);
            *self.choices.borrow_mut() = new_choices;
        } else if self.device_dropdown.selected() as usize != selected {
            self.updating.set(true);
            self.device_dropdown.set_selected(selected as u32);
            self.updating.set(false);
        }

        let device = view
            .device
            .as_deref()
            .and_then(|name| devices.iter().find(|d| d.sink_name == name));

        // Quality pills and warnings.
        match device {
            Some(d) => {
                Self::set_pill(
                    &self.kind_pill,
                    Some(match d.kind {
                        DeviceKind::Bluetooth => "Bluetooth",
                        DeviceKind::Wired => "Wired",
                        DeviceKind::Other => "Audio",
                    }),
                );
                Self::set_pill(&self.codec_pill, d.codec_label().as_deref());
                Self::set_pill(&self.rate_pill, rate_label(d.rate_hz).as_deref());
                Self::set_pill(&self.profile_pill, profile_label(d).as_deref());
                match d.transport_delay_ms.filter(|ms| *ms > 0) {
                    Some(ms) => {
                        let text = format!("Reported Bluetooth latency: ~{ms} ms");
                        if self.latency_label.text() != text {
                            self.latency_label.set_text(&text);
                        }
                        self.latency_label.set_visible(true);
                    }
                    None => self.latency_label.set_visible(false),
                }
                let quality = if d.is_headset_mode() {
                    Some((
                        format!(
                            "Headset mode is active — {} sounds like a phone call. Reconnect it in A2DP / high-fidelity mode.",
                            d.description
                        ),
                        "duet-status-error",
                    ))
                } else if d.rate_hz != 0 && d.rate_hz != 48_000 {
                    Some((
                        format!(
                            "Running at {} instead of 48 kHz — movie audio will be resampled.",
                            rate_label(d.rate_hz).unwrap_or_default()
                        ),
                        "duet-status-warn",
                    ))
                } else {
                    None
                };
                self.set_quality(
                    quality
                        .as_ref()
                        .map(|(text, class)| (text.as_str(), *class)),
                );
            }
            None => {
                Self::set_pill(&self.kind_pill, None);
                Self::set_pill(&self.codec_pill, None);
                Self::set_pill(&self.rate_pill, None);
                Self::set_pill(&self.profile_pill, None);
                self.latency_label.set_visible(false);
                self.set_quality(None);
            }
        }

        // Live status.
        let (status_text, status_class) = match &view.status {
            ListenerStatus::Active { .. } => ("Active".to_string(), "duet-status-ok"),
            ListenerStatus::Connecting => ("Connecting…".to_string(), "duet-status-warn"),
            ListenerStatus::Waiting { reason } => (reason.clone(), "duet-status-warn"),
            ListenerStatus::Idle => ("No headphone assigned".to_string(), "duet-status-dim"),
            ListenerStatus::Error { message } => (message.clone(), "duet-status-error"),
            ListenerStatus::Stopped => {
                if view.device.is_none() {
                    ("No headphone".to_string(), "duet-status-dim")
                } else if device.is_some() {
                    ("Ready".to_string(), "duet-status-dim")
                } else {
                    ("Not connected".to_string(), "duet-status-dim")
                }
            }
        };
        self.set_status(&status_text, status_class);

        // Volume (keep local pending value while the command is in flight).
        if let Some((pending, at)) = self.pending_volume.get() {
            if pending == view.volume || at.elapsed() >= PENDING_TIMEOUT {
                self.pending_volume.set(None);
            }
        }
        let pending_volume = self.pending_volume.get().map(|p| p.0);
        let shown_volume = pending_volume.unwrap_or(view.volume);
        if pending_volume.is_none() && (self.volume_scale.value().round() as u8) != shown_volume {
            self.updating.set(true);
            self.volume_scale.set_value(shown_volume as f64);
            self.updating.set(false);
        }
        let volume_text = format!("{shown_volume}%");
        if self.volume_value.text() != volume_text {
            self.volume_value.set_text(&volume_text);
        }
        self.muted.set(view.muted);
        self.refresh_mute_icon(view.muted, shown_volume);

        // Delay.
        if let Some((pending, at)) = self.pending_delay.get() {
            if pending == view.delay_ms || at.elapsed() >= PENDING_TIMEOUT {
                self.pending_delay.set(None);
            }
        }
        let pending_delay = self.pending_delay.get().map(|p| p.0);
        let shown_delay = pending_delay.unwrap_or(view.delay_ms);
        if pending_delay.is_none() && (self.delay_scale.value().round() as u32) != shown_delay {
            self.updating.set(true);
            self.delay_scale.set_value(shown_delay as f64);
            self.updating.set(false);
        }
        let delay_text = format!("{shown_delay} ms");
        if self.delay_value.text() != delay_text {
            self.delay_value.set_text(&delay_text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(sink_name: &str, description: &str) -> DeviceInfo {
        DeviceInfo {
            sink_name: sink_name.to_string(),
            description: description.to_string(),
            state: "SUSPENDED".to_string(),
            kind: DeviceKind::Wired,
            codec: None,
            profile: None,
            card_profile: None,
            rate_hz: 48_000,
            address: None,
            card_name: None,
            is_default: false,
            transport_delay_ms: None,
        }
    }

    #[test]
    fn duplicate_device_names_are_disambiguated() {
        let devices = vec![
            device("alsa_output.usb-a", "USB DAC"),
            device("alsa_output.usb-b", "USB DAC"),
            device("alsa_output.builtin", "Built-in Audio"),
        ];
        let choices = build_choices(&devices, Some("alsa_output.usb-b"));
        assert_eq!(choices[0].value, None);
        assert_eq!(choices[1].label, "USB DAC (1)");
        assert_eq!(choices[2].label, "USB DAC (2)");
        assert_eq!(choices[3].label, "Built-in Audio");
        assert_eq!(
            choices[2].value.as_deref(),
            Some("alsa_output.usb-b"),
            "values stay tied to the real sink names"
        );
    }

    #[test]
    fn offline_current_device_is_appended() {
        let devices = vec![device("alsa_output.builtin", "Built-in Audio")];
        let choices = build_choices(&devices, Some("bluez_output.GONE.1"));
        let last = choices.last().unwrap();
        assert_eq!(last.value.as_deref(), Some("bluez_output.GONE.1"));
        assert!(last.label.contains("Not connected"));
        // A plain "No headphone" selection adds no offline entry.
        let choices = build_choices(&devices, None);
        assert_eq!(choices.len(), 2);
    }
}
