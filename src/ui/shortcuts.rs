//! Best-effort global shortcuts through the XDG Desktop Portal.
//!
//! The desktop portal asks the user (on GNOME, via its shortcut permission
//! dialog) before binding global keys. If the portal or backend does not
//! implement GlobalShortcuts, start() returns an error and Duet carries on.

use std::collections::HashMap;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib;

use super::IntegrationEvent;

const PORTAL_BUS: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_IFACE: &str = "org.freedesktop.portal.GlobalShortcuts";
const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
const SESSION_IFACE: &str = "org.freedesktop.portal.Session";

const SHORTCUTS: &[(&str, &str, &str)] = &[
    ("toggle-session", "Start or end Movie Night", "CTRL+ALT+m"),
    ("test-tone", "Play the Duet test tone", "CTRL+ALT+SHIFT+t"),
];

struct Shared {
    session: Mutex<Option<String>>,
    subscriptions: Mutex<Vec<gio::SignalSubscription>>,
}

pub(super) struct ShortcutsService {
    connection: gio::DBusConnection,
    shared: Arc<Shared>,
}

impl ShortcutsService {
    pub(super) fn start(tx: Sender<IntegrationEvent>) -> Result<Self> {
        let connection = gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>)
            .context("no session bus is available")?;
        let shared = Arc::new(Shared {
            session: Mutex::new(None),
            subscriptions: Mutex::new(Vec::new()),
        });
        subscribe_activated(&connection, &shared, &tx);

        let create_token = format!("duet_create_{}", unique_suffix());
        let session_token = format!("duet_session_{}", unique_suffix());
        let mut options = HashMap::<String, glib::Variant>::new();
        options.insert(
            "handle_token".to_string(),
            create_token.clone().to_variant(),
        );
        options.insert(
            "session_handle_token".to_string(),
            session_token.to_variant(),
        );

        // Subscribe before calling: the portal can emit Response as soon as
        // the call returns. The predicted path is derived from our unique bus
        // name and handle token, per the portal request convention.
        let predicted = request_path(&connection, &create_token);
        if let Some(path) = predicted.as_deref() {
            subscribe_create_response(&connection, &shared, &tx, path);
        }
        let reply = connection
            .call_sync(
                Some(PORTAL_BUS),
                PORTAL_PATH,
                PORTAL_IFACE,
                "CreateSession",
                Some(&(options,).to_variant()),
                None,
                gio::DBusCallFlags::NONE,
                4000,
                None::<&gio::Cancellable>,
            )
            .map_err(|err| {
                anyhow!("the desktop portal does not provide global shortcuts ({err})")
            })?;
        let request_path = reply.child_get::<String>(0);
        if predicted.as_deref() != Some(request_path.as_str()) {
            subscribe_create_response(&connection, &shared, &tx, &request_path);
        }

        Ok(Self { connection, shared })
    }
}

fn subscribe_activated(
    connection: &gio::DBusConnection,
    shared: &Arc<Shared>,
    tx: &Sender<IntegrationEvent>,
) {
    let tx = tx.clone();
    let shared_signal = Arc::clone(shared);
    let subscription = connection.subscribe_to_signal(
        Some(PORTAL_BUS),
        Some(PORTAL_IFACE),
        Some("Activated"),
        Some(PORTAL_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let Some((session, shortcut_id, _timestamp, _options)) =
                signal
                    .parameters
                    .get::<(String, String, u64, HashMap<String, glib::Variant>)>()
            else {
                return;
            };
            let current = shared_signal
                .session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if current.as_deref() == Some(session.as_str()) {
                let _ = tx.send(IntegrationEvent::ShortcutPressed(shortcut_id));
            }
        },
    );
    shared
        .subscriptions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(subscription);
}

fn subscribe_create_response(
    connection: &gio::DBusConnection,
    shared: &Arc<Shared>,
    tx: &Sender<IntegrationEvent>,
    path: &str,
) {
    let tx = tx.clone();
    let shared_signal = Arc::clone(shared);
    let connection_next = connection.clone();
    let subscription = connection.subscribe_to_signal(
        Some(PORTAL_BUS),
        Some(REQUEST_IFACE),
        Some("Response"),
        Some(path),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let Some((code, results)) = signal
                .parameters
                .get::<(u32, HashMap<String, glib::Variant>)>()
            else {
                return;
            };
            if code != 0 {
                let _ = tx.send(IntegrationEvent::ShortcutsError(
                    "Global shortcut setup was cancelled or denied.".to_string(),
                ));
                return;
            }
            let Some(session) = results
                .get("session_handle")
                .and_then(|value| value.str())
                .map(str::to_string)
            else {
                let _ = tx.send(IntegrationEvent::ShortcutsError(
                    "The desktop portal did not return a shortcut session.".to_string(),
                ));
                return;
            };
            *shared_signal
                .session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(session.clone());
            if let Err(err) = bind_shortcuts(&connection_next, &shared_signal, &session, &tx) {
                let _ = tx.send(IntegrationEvent::ShortcutsError(format!(
                    "Could not request global shortcuts: {err:#}"
                )));
            }
        },
    );
    shared
        .subscriptions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(subscription);
}

fn bind_shortcuts(
    connection: &gio::DBusConnection,
    shared: &Arc<Shared>,
    session: &str,
    tx: &Sender<IntegrationEvent>,
) -> Result<()> {
    let session_path = glib::variant::ObjectPath::try_from(session)
        .map_err(|_| anyhow!("portal returned an invalid session handle"))?;
    let shortcuts: Vec<(String, HashMap<String, glib::Variant>)> = SHORTCUTS
        .iter()
        .map(|(id, description, preferred)| {
            let mut options = HashMap::new();
            options.insert("description".to_string(), (*description).to_variant());
            options.insert("preferred_trigger".to_string(), (*preferred).to_variant());
            ((*id).to_string(), options)
        })
        .collect();
    let bind_token = format!("duet_bind_{}", unique_suffix());
    let mut options = HashMap::<String, glib::Variant>::new();
    options.insert("handle_token".to_string(), bind_token.clone().to_variant());

    let predicted = request_path(connection, &bind_token);
    if let Some(path) = predicted.as_deref() {
        subscribe_bind_response(connection, shared, tx, path);
    }
    let reply = connection
        .call_sync(
            Some(PORTAL_BUS),
            PORTAL_PATH,
            PORTAL_IFACE,
            "BindShortcuts",
            Some(&(session_path, shortcuts, "", options).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            4000,
            None::<&gio::Cancellable>,
        )
        .context("portal rejected BindShortcuts")?;
    let request_path = reply.child_get::<String>(0);
    if predicted.as_deref() != Some(request_path.as_str()) {
        subscribe_bind_response(connection, shared, tx, &request_path);
    }
    Ok(())
}

fn subscribe_bind_response(
    connection: &gio::DBusConnection,
    shared: &Arc<Shared>,
    tx: &Sender<IntegrationEvent>,
    path: &str,
) {
    let tx = tx.clone();
    let subscription = connection.subscribe_to_signal(
        Some(PORTAL_BUS),
        Some(REQUEST_IFACE),
        Some("Response"),
        Some(path),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let Some((code, results)) = signal
                .parameters
                .get::<(u32, HashMap<String, glib::Variant>)>()
            else {
                return;
            };
            if code != 0 {
                let _ = tx.send(IntegrationEvent::ShortcutsError(
                    "Global shortcuts were not enabled (request declined).".to_string(),
                ));
                return;
            }
            let bound: Vec<(String, HashMap<String, glib::Variant>)> = results
                .get("shortcuts")
                .and_then(|value| value.get())
                .unwrap_or_default();
            let ids: Vec<String> = bound.into_iter().map(|(id, _)| id).collect();
            if ids.is_empty() {
                let _ = tx.send(IntegrationEvent::ShortcutsError(
                    "No global shortcuts were granted by the desktop.".to_string(),
                ));
                return;
            }
            let _ = tx.send(IntegrationEvent::ShortcutsBound);
        },
    );
    shared
        .subscriptions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(subscription);
}

/// Standard portal request path for our unique bus name and handle token.
fn request_path(connection: &gio::DBusConnection, token: &str) -> Option<String> {
    let unique = connection.unique_name()?;
    let sender = unique.trim_start_matches(':').replace('.', "_");
    Some(format!(
        "/org/freedesktop/portal/desktop/request/{sender}/{token}"
    ))
}

fn unique_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{}_{}", std::process::id(), nanos)
}

impl Drop for ShortcutsService {
    fn drop(&mut self) {
        let session = self
            .shared
            .session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(session) = session {
            let _ = self.connection.call_sync(
                Some(PORTAL_BUS),
                &session,
                SESSION_IFACE,
                "Close",
                None,
                None,
                gio::DBusCallFlags::NONE,
                500,
                None::<&gio::Cancellable>,
            );
        }
        self.shared
            .subscriptions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }
}
