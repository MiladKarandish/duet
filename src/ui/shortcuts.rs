//! Best-effort global shortcuts through the XDG Desktop Portal.
//!
//! The desktop portal asks the user (on GNOME, via its shortcut permission
//! dialog) before binding global keys. If the portal or backend does not
//! implement GlobalShortcuts, start() returns an error and Duet carries on.

use std::collections::HashMap;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib;

use super::{IntegrationEvent, IntegrationEventKind};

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
    connection: gio::DBusConnection,
    session: Mutex<Option<String>>,
    pending_requests: Mutex<Vec<String>>,
    subscriptions: Mutex<Vec<gio::SignalSubscription>>,
}

impl Shared {
    fn forget_request(&self, path: &str) {
        self.pending_requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|pending| pending != path);
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        // Detach callbacks first so a late portal response cannot run during
        // or after teardown.
        self.subscriptions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        let pending: Vec<String> = self
            .pending_requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .drain(..)
            .collect();
        for request in pending {
            let _ = close_portal_object(&self.connection, &request, REQUEST_IFACE);
        }
        let session = self
            .session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(session) = session {
            let _ = close_portal_object(&self.connection, &session, SESSION_IFACE);
        }
    }
}

fn close_portal_object(connection: &gio::DBusConnection, path: &str, iface: &str) -> Result<()> {
    connection
        .call_sync(
            Some(PORTAL_BUS),
            path,
            iface,
            "Close",
            None,
            None,
            gio::DBusCallFlags::NONE,
            500,
            None::<&gio::Cancellable>,
        )
        .map(|_| ())
        .map_err(anyhow::Error::from)
}

pub(super) struct ShortcutsService {
    id: u64,
    /// Keeps the portal session, pending requests, and signal subscriptions
    /// alive until the service is dropped; teardown happens in `Shared::drop`.
    _shared: Arc<Shared>,
}

impl ShortcutsService {
    pub(super) fn id(&self) -> u64 {
        self.id
    }

    pub(super) fn start(tx: Sender<IntegrationEvent>) -> Result<Self> {
        let connection = gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>)
            .context("no session bus is available")?;
        let shared = Arc::new(Shared {
            connection: connection.clone(),
            session: Mutex::new(None),
            pending_requests: Mutex::new(Vec::new()),
            subscriptions: Mutex::new(Vec::new()),
        });
        let id = super::next_integration_service_id();
        subscribe_activated(&connection, &shared, &tx, id);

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
            subscribe_create_response(&connection, &shared, &tx, path, id);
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
            subscribe_create_response(&connection, &shared, &tx, &request_path, id);
        }

        Ok(Self {
            id,
            _shared: shared,
        })
    }
}

fn subscribe_activated(
    connection: &gio::DBusConnection,
    shared: &Arc<Shared>,
    tx: &Sender<IntegrationEvent>,
    id: u64,
) {
    let tx = tx.clone();
    let shared_signal = Arc::downgrade(shared);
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
            let Some(shared_signal) = shared_signal.upgrade() else {
                return;
            };
            let current = shared_signal
                .session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if current.as_deref() == Some(session.as_str()) {
                let _ = tx.send(IntegrationEvent {
                    service: id,
                    kind: IntegrationEventKind::ShortcutPressed(shortcut_id),
                });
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
    id: u64,
) {
    shared
        .pending_requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(path.to_string());
    let tx = tx.clone();
    let shared_signal: Weak<Shared> = Arc::downgrade(shared);
    let connection_next = connection.clone();
    let request_path = path.to_string();
    let subscription = connection.subscribe_to_signal(
        Some(PORTAL_BUS),
        Some(REQUEST_IFACE),
        Some("Response"),
        Some(path),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let Some(shared_signal) = shared_signal.upgrade() else {
                return;
            };
            shared_signal.forget_request(&request_path);
            let Some((code, results)) = signal
                .parameters
                .get::<(u32, HashMap<String, glib::Variant>)>()
            else {
                return;
            };
            if code != 0 {
                let _ = tx.send(IntegrationEvent {
                    service: id,
                    kind: IntegrationEventKind::ShortcutsError(
                        "Global shortcut setup was cancelled or denied.".to_string(),
                    ),
                });
                return;
            }
            let Some(session) = results
                .get("session_handle")
                .and_then(|value| value.str())
                .map(str::to_string)
            else {
                let _ = tx.send(IntegrationEvent {
                    service: id,
                    kind: IntegrationEventKind::ShortcutsError(
                        "The desktop portal did not return a shortcut session.".to_string(),
                    ),
                });
                return;
            };
            *shared_signal
                .session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(session.clone());
            if let Err(err) = bind_shortcuts(&connection_next, &shared_signal, &session, &tx, id) {
                let _ = tx.send(IntegrationEvent {
                    service: id,
                    kind: IntegrationEventKind::ShortcutsError(format!(
                        "Could not request global shortcuts: {err:#}"
                    )),
                });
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
    id: u64,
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
        subscribe_bind_response(connection, shared, tx, path, id);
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
        subscribe_bind_response(connection, shared, tx, &request_path, id);
    }
    Ok(())
}

fn subscribe_bind_response(
    connection: &gio::DBusConnection,
    shared: &Arc<Shared>,
    tx: &Sender<IntegrationEvent>,
    path: &str,
    id: u64,
) {
    shared
        .pending_requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(path.to_string());
    let tx = tx.clone();
    let shared_signal: Weak<Shared> = Arc::downgrade(shared);
    let request_path = path.to_string();
    let subscription = connection.subscribe_to_signal(
        Some(PORTAL_BUS),
        Some(REQUEST_IFACE),
        Some("Response"),
        Some(path),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let Some(shared_signal) = shared_signal.upgrade() else {
                return;
            };
            shared_signal.forget_request(&request_path);
            let Some((code, results)) = signal
                .parameters
                .get::<(u32, HashMap<String, glib::Variant>)>()
            else {
                return;
            };
            if code != 0 {
                let _ = tx.send(IntegrationEvent {
                    service: id,
                    kind: IntegrationEventKind::ShortcutsError(
                        "Global shortcuts were not enabled (request declined).".to_string(),
                    ),
                });
                return;
            }
            let bound: Vec<(String, HashMap<String, glib::Variant>)> = results
                .get("shortcuts")
                .and_then(|value| value.get())
                .unwrap_or_default();
            let ids: Vec<String> = bound.into_iter().map(|(id, _)| id).collect();
            if let Err(message) = validate_bound_shortcuts(&ids) {
                let _ = tx.send(IntegrationEvent {
                    service: id,
                    kind: IntegrationEventKind::ShortcutsError(message),
                });
                return;
            }
            let _ = tx.send(IntegrationEvent {
                service: id,
                kind: IntegrationEventKind::ShortcutsBound,
            });
        },
    );
    shared
        .subscriptions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(subscription);
}

fn validate_bound_shortcuts(ids: &[String]) -> std::result::Result<(), String> {
    if ids.is_empty() {
        return Err("No global shortcuts were granted by the desktop.".to_string());
    }
    let missing: Vec<&str> = SHORTCUTS
        .iter()
        .map(|(id, _, _)| *id)
        .filter(|expected| !ids.iter().any(|got| got == expected))
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "The desktop did not grant all requested global shortcuts (missing: {}).",
            missing.join(", ")
        ))
    }
}

/// Standard portal request path for our unique bus name and handle token.
fn request_path(connection: &gio::DBusConnection, token: &str) -> Option<String> {
    connection
        .unique_name()
        .map(|unique| request_path_for(&unique, token))
}

fn request_path_for(unique_name: &str, token: &str) -> String {
    let sender = unique_name.trim_start_matches(':').replace('.', "_");
    format!("/org/freedesktop/portal/desktop/request/{sender}/{token}")
}

fn unique_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{}_{}", std::process::id(), nanos)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predicts_portal_request_paths() {
        assert_eq!(
            request_path_for(":1.42", "duet_create_1"),
            "/org/freedesktop/portal/desktop/request/1_42/duet_create_1"
        );
    }

    #[test]
    fn requires_both_shortcuts_to_be_granted() {
        let both = vec!["toggle-session".to_string(), "test-tone".to_string()];
        assert!(validate_bound_shortcuts(&both).is_ok());
        assert!(validate_bound_shortcuts(&[]).is_err());
        let partial = vec!["toggle-session".to_string()];
        let error = validate_bound_shortcuts(&partial).unwrap_err();
        assert!(error.contains("test-tone"), "{error}");
    }
}
