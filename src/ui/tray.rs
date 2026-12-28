//! Best-effort StatusNotifierItem tray icon (with a small DBusMenu).
//!
//! The icon is only registered when the session bus provides a
//! `org.kde.StatusNotifierWatcher` host (GNOME needs the AppIndicator
//! extension; stock GNOME has no tray, in which case Duet simply skips this).

use std::collections::HashMap;
use std::sync::mpsc::Sender;

use anyhow::{anyhow, bail, Context, Result};
use gtk::gio;
use gtk::glib;
use gtk::glib::prelude::*;

use super::{IntegrationEvent, IntegrationEventKind};

const ITEM_PATH: &str = "/StatusNotifierItem";
const MENU_PATH: &str = "/MenuBar";
const ITEM_IFACE: &str = "org.kde.StatusNotifierItem";
const MENU_IFACE: &str = "com.canonical.dbusmenu";
const REVISION: u32 = 1;

const SNI_XML: &str = r#"<node>
  <interface name="org.kde.StatusNotifierItem">
    <property name="Category" type="s" access="read"/>
    <property name="Id" type="s" access="read"/>
    <property name="Title" type="s" access="read"/>
    <property name="Status" type="s" access="read"/>
    <property name="WindowId" type="i" access="read"/>
    <property name="IconThemePath" type="s" access="read"/>
    <property name="IconName" type="s" access="read"/>
    <property name="IconPixmap" type="a(iiay)" access="read"/>
    <property name="OverlayIconName" type="s" access="read"/>
    <property name="OverlayIconPixmap" type="a(iiay)" access="read"/>
    <property name="AttentionIconName" type="s" access="read"/>
    <property name="AttentionIconPixmap" type="a(iiay)" access="read"/>
    <property name="AttentionMovieName" type="s" access="read"/>
    <property name="ToolTip" type="(sa(iiay)ss)" access="read"/>
    <property name="ItemIsMenu" type="b" access="read"/>
    <property name="Menu" type="o" access="read"/>
    <method name="ContextMenu">
      <arg name="x" type="i" direction="in"/>
      <arg name="y" type="i" direction="in"/>
    </method>
    <method name="Activate">
      <arg name="x" type="i" direction="in"/>
      <arg name="y" type="i" direction="in"/>
    </method>
    <method name="SecondaryActivate">
      <arg name="x" type="i" direction="in"/>
      <arg name="y" type="i" direction="in"/>
    </method>
    <method name="Scroll">
      <arg name="delta" type="i" direction="in"/>
      <arg name="orientation" type="s" direction="in"/>
    </method>
    <signal name="NewTitle"/>
    <signal name="NewIcon"/>
    <signal name="NewAttentionIcon"/>
    <signal name="NewOverlayIcon"/>
    <signal name="NewToolTip"/>
    <signal name="NewStatus">
      <arg name="status" type="s"/>
    </signal>
  </interface>
</node>"#;

const MENU_XML: &str = r#"<node>
  <interface name="com.canonical.dbusmenu">
    <property name="Version" type="u" access="read"/>
    <property name="TextDirection" type="s" access="read"/>
    <property name="Status" type="s" access="read"/>
    <property name="IconThemePath" type="as" access="read"/>
    <method name="GetLayout">
      <arg name="parentId" type="i" direction="in"/>
      <arg name="recursionDepth" type="i" direction="in"/>
      <arg name="propertyNames" type="as" direction="in"/>
      <arg name="revision" type="u" direction="out"/>
      <arg name="layout" type="(ia{sv}av)" direction="out"/>
    </method>
    <method name="GetGroupProperties">
      <arg name="ids" type="ai" direction="in"/>
      <arg name="propertyNames" type="as" direction="in"/>
      <arg name="properties" type="a(ia{sv})" direction="out"/>
    </method>
    <method name="GetProperty">
      <arg name="id" type="i" direction="in"/>
      <arg name="name" type="s" direction="in"/>
      <arg name="value" type="v" direction="out"/>
    </method>
    <method name="Event">
      <arg name="id" type="i" direction="in"/>
      <arg name="eventId" type="s" direction="in"/>
      <arg name="data" type="v" direction="in"/>
      <arg name="timestamp" type="u" direction="in"/>
    </method>
    <method name="EventGroup">
      <arg name="events" type="a(isvu)" direction="in"/>
      <arg name="idErrors" type="ai" direction="out"/>
    </method>
    <method name="AboutToShow">
      <arg name="id" type="i" direction="in"/>
      <arg name="needUpdate" type="b" direction="out"/>
    </method>
    <method name="AboutToShowGroup">
      <arg name="ids" type="ai" direction="in"/>
      <arg name="updatesNeeded" type="ai" direction="out"/>
      <arg name="idErrors" type="ai" direction="out"/>
    </method>
    <signal name="ItemsPropertiesUpdated">
      <arg name="updatedProps" type="a(ia{sv})"/>
      <arg name="removedProps" type="a(ias)"/>
    </signal>
    <signal name="LayoutUpdated">
      <arg name="revision" type="u"/>
      <arg name="parent" type="i"/>
    </signal>
    <signal name="ItemActivationRequested">
      <arg name="id" type="i"/>
      <arg name="timestamp" type="u"/>
    </signal>
  </interface>
</node>"#;

type MenuProps = HashMap<String, glib::Variant>;
type MenuLayout = (i32, MenuProps, Vec<glib::Variant>);

pub(super) struct TrayService {
    id: u64,
    connection: gio::DBusConnection,
    service_name: String,
    registrations: Vec<gio::RegistrationId>,
}

impl TrayService {
    pub(super) fn id(&self) -> u64 {
        self.id
    }

    pub(super) fn start(tx: Sender<IntegrationEvent>) -> Result<Self> {
        let connection = gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>)
            .context("no session bus is available")?;
        let id = super::next_integration_service_id();
        let service_name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
        let reply = connection
            .call_sync(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "RequestName",
                Some(&(service_name.as_str(), 0u32).to_variant()),
                Some(glib::VariantTy::new("(u)").unwrap()),
                gio::DBusCallFlags::NONE,
                1500,
                None::<&gio::Cancellable>,
            )
            .context("could not request the tray bus name")?;
        let result: u32 = reply.child_get(0);
        if result != 1 && result != 4 {
            bail!("could not own the tray bus name (DBus result {result})");
        }

        let item_node = match gio::DBusNodeInfo::for_xml(SNI_XML) {
            Ok(node) => node,
            Err(err) => {
                release_bus_name(&connection, &service_name);
                return Err(anyhow!(err.to_string()));
            }
        };
        let item_iface = match item_node.lookup_interface(ITEM_IFACE) {
            Some(iface) => iface,
            None => {
                release_bus_name(&connection, &service_name);
                return Err(anyhow!("missing StatusNotifierItem interface"));
            }
        };
        let icon_theme_path = std::env::var_os("HOME")
            .map(|home| std::path::PathBuf::from(home).join(".local/share/icons"))
            .filter(|path| path.is_dir())
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        let icon_theme_path_for_prop = icon_theme_path.clone();
        let item_tx = tx.clone();
        let item_registration = connection
            .register_object(ITEM_PATH, &item_iface)
            .method_call(
                move |_conn, _sender, _path, _iface, method, _params, invocation| {
                    match method {
                        "Activate" => {
                            let _ = item_tx.send(IntegrationEvent {
                                service: id,
                                kind: IntegrationEventKind::TrayShow,
                            });
                        }
                        "SecondaryActivate" => {
                            let _ = item_tx.send(IntegrationEvent {
                                service: id,
                                kind: IntegrationEventKind::TrayToggleSession,
                            });
                        }
                        _ => {}
                    }
                    invocation.return_value(None);
                },
            )
            .property(move |_conn, _sender, _path, _iface, property| {
                let empty_pixmaps: Vec<(i32, i32, Vec<u8>)> = Vec::new();
                match property {
                    "Category" => "ApplicationStatus".to_variant(),
                    "Id" => "duet".to_variant(),
                    "Title" => "Duet".to_variant(),
                    "Status" => "Active".to_variant(),
                    "WindowId" => 0i32.to_variant(),
                    "IconThemePath" => icon_theme_path_for_prop.clone().to_variant(),
                    "IconName" => "io.github.miladkarandish.Duet".to_variant(),
                    "IconPixmap" | "OverlayIconPixmap" | "AttentionIconPixmap" => {
                        empty_pixmaps.to_variant()
                    }
                    "OverlayIconName" | "AttentionIconName" | "AttentionMovieName" => {
                        String::new().to_variant()
                    }
                    "ToolTip" => ("", empty_pixmaps, "Duet", "Movie night headphones").to_variant(),
                    "ItemIsMenu" => false.to_variant(),
                    "Menu" => glib::variant::ObjectPath::try_from(MENU_PATH)
                        .map(|path| path.to_variant())
                        .unwrap_or_else(|_| {
                            glib::variant::ObjectPath::try_from("/")
                                .unwrap()
                                .to_variant()
                        }),
                    _ => glib::Variant::from(0i32),
                }
            })
            .build();
        let item_registration = match item_registration {
            Ok(registration) => registration,
            Err(err) => {
                release_bus_name(&connection, &service_name);
                return Err(anyhow!(err.to_string()))
                    .context("could not register the tray icon object");
            }
        };

        let menu_node = match gio::DBusNodeInfo::for_xml(MENU_XML) {
            Ok(node) => node,
            Err(err) => {
                let _ = connection.unregister_object(item_registration);
                release_bus_name(&connection, &service_name);
                return Err(anyhow!(err.to_string()));
            }
        };
        let menu_iface = match menu_node.lookup_interface(MENU_IFACE) {
            Some(iface) => iface,
            None => {
                let _ = connection.unregister_object(item_registration);
                release_bus_name(&connection, &service_name);
                return Err(anyhow!("missing DBusMenu interface"));
            }
        };
        let menu_tx = tx.clone();
        let menu_service_id = id;
        let menu_registration = connection
            .register_object(MENU_PATH, &menu_iface)
            .method_call(
                move |_conn, _sender, _path, _iface, method, params, invocation| {
                    let reply = match method {
                        "GetLayout" => {
                            let parent: i32 = params.child_get(0);
                            let depth: i32 = params.child_get(1);
                            let layout = match parent {
                                0 => root_layout(depth),
                                1 => leaf(1, "Show Duet"),
                                2 => leaf(2, "Start / End Movie Night"),
                                3 => leaf(3, "Quit Duet"),
                                4 => separator(4),
                                _ => root_layout(depth),
                            };
                            Some((REVISION, layout).to_variant())
                        }
                        "GetGroupProperties" => {
                            let ids: Vec<i32> = params.child_get(0);
                            let entries: Vec<(i32, MenuProps)> = if ids.is_empty() {
                                all_items()
                                    .into_iter()
                                    .map(|(id, props, _)| (id, props))
                                    .collect()
                            } else {
                                ids.into_iter()
                                    .filter_map(|id| item_props(id).map(|props| (id, props)))
                                    .collect()
                            };
                            Some((entries,).to_variant())
                        }
                        "GetProperty" => {
                            let id: i32 = params.child_get(0);
                            let name: String = params.child_get(1);
                            let value = item_props(id)
                                .and_then(|props| props.get(&name).cloned())
                                .unwrap_or_else(|| String::new().to_variant());
                            Some((value,).to_variant())
                        }
                        "Event" => {
                            let id: i32 = params.child_get(0);
                            let event_id: String = params.child_get(1);
                            if event_id == "clicked" {
                                handle_menu_click(&menu_tx, id, menu_service_id);
                            }
                            None
                        }
                        "EventGroup" => {
                            let events: Vec<(i32, String, glib::Variant, u32)> =
                                params.child_get(0);
                            for (id, event_id, _, _) in events {
                                if event_id == "clicked" {
                                    handle_menu_click(&menu_tx, id, menu_service_id);
                                }
                            }
                            Some((Vec::<i32>::new(),).to_variant())
                        }
                        "AboutToShow" => Some((false,).to_variant()),
                        "AboutToShowGroup" => {
                            Some((Vec::<i32>::new(), Vec::<i32>::new()).to_variant())
                        }
                        _ => None,
                    };
                    invocation.return_value(reply.as_ref());
                },
            )
            .property(
                move |_conn, _sender, _path, _iface, property| match property {
                    "Version" => 3u32.to_variant(),
                    "TextDirection" => "ltr".to_variant(),
                    "Status" => "normal".to_variant(),
                    "IconThemePath" => Vec::<String>::new().to_variant(),
                    _ => glib::Variant::from(0u32),
                },
            )
            .build();
        let menu_registration = match menu_registration {
            Ok(registration) => registration,
            Err(err) => {
                let _ = connection.unregister_object(item_registration);
                release_bus_name(&connection, &service_name);
                return Err(anyhow!(err.to_string()))
                    .context("could not register the tray menu object");
            }
        };

        // Only advertise after the objects exist so the host can query them.
        if let Err(err) = connection.call_sync(
            Some("org.kde.StatusNotifierWatcher"),
            "/StatusNotifierWatcher",
            "org.kde.StatusNotifierWatcher",
            "RegisterStatusNotifierItem",
            Some(&(service_name.as_str(),).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            2000,
            None::<&gio::Cancellable>,
        ) {
            let _ = connection.unregister_object(item_registration);
            let _ = connection.unregister_object(menu_registration);
            release_bus_name(&connection, &service_name);
            return Err(anyhow!(
                "the desktop has no StatusNotifier tray host ({err})"
            ));
        }

        Ok(Self {
            id,
            connection,
            service_name,
            registrations: vec![item_registration, menu_registration],
        })
    }
}

impl Drop for TrayService {
    fn drop(&mut self) {
        for registration in self.registrations.drain(..) {
            let _ = self.connection.unregister_object(registration);
        }
        release_bus_name(&self.connection, &self.service_name);
    }
}

fn release_bus_name(connection: &gio::DBusConnection, service_name: &str) {
    let _ = connection.call_sync(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "ReleaseName",
        Some(&(service_name,).to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        500,
        None::<&gio::Cancellable>,
    );
}

fn handle_menu_click(tx: &Sender<IntegrationEvent>, id: i32, service_id: u64) {
    let kind = match id {
        1 => IntegrationEventKind::TrayShow,
        2 => IntegrationEventKind::TrayToggleSession,
        3 => IntegrationEventKind::TrayQuit,
        _ => return,
    };
    let _ = tx.send(IntegrationEvent {
        service: service_id,
        kind,
    });
}

fn leaf(id: i32, label: &str) -> MenuLayout {
    let mut props = MenuProps::new();
    props.insert("label".to_string(), label.to_variant());
    props.insert("enabled".to_string(), true.to_variant());
    props.insert("visible".to_string(), true.to_variant());
    (id, props, Vec::new())
}

fn separator(id: i32) -> MenuLayout {
    let mut props = MenuProps::new();
    props.insert("type".to_string(), "separator".to_variant());
    props.insert("visible".to_string(), true.to_variant());
    (id, props, Vec::new())
}

fn root_layout(recursion_depth: i32) -> MenuLayout {
    let mut props = MenuProps::new();
    props.insert("children-display".to_string(), "submenu".to_variant());
    let children = if recursion_depth == 0 {
        Vec::new()
    } else {
        vec![
            leaf(1, "Show Duet").to_variant(),
            leaf(2, "Start / End Movie Night").to_variant(),
            separator(4).to_variant(),
            leaf(3, "Quit Duet").to_variant(),
        ]
    };
    (0, props, children)
}

fn all_items() -> Vec<MenuLayout> {
    vec![
        root_layout(1),
        leaf(1, "Show Duet"),
        leaf(2, "Start / End Movie Night"),
        leaf(3, "Quit Duet"),
        separator(4),
    ]
}

fn item_props(id: i32) -> Option<MenuProps> {
    all_items()
        .into_iter()
        .find(|(item_id, _, _)| *item_id == id)
        .map(|(_, props, _)| props)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn menu_layout_exposes_expected_actions() {
        let (_, _, children) = root_layout(1);
        assert_eq!(children.len(), 4);
        let labels: Vec<String> = all_items()
            .into_iter()
            .filter_map(|(id, props, _)| {
                (id > 0)
                    .then(|| props.get("label").and_then(|value| value.str()))
                    .flatten()
                    .map(str::to_string)
            })
            .collect();
        assert!(labels.iter().any(|label| label == "Show Duet"));
        assert!(labels
            .iter()
            .any(|label| label == "Start / End Movie Night"));
        assert!(labels.iter().any(|label| label == "Quit Duet"));
    }

    #[test]
    fn menu_clicks_map_to_service_events() {
        let (tx, rx) = mpsc::channel();
        handle_menu_click(&tx, 2, 42);
        let event = rx.recv().unwrap();
        assert_eq!(event.service, 42);
        assert!(matches!(
            event.kind,
            IntegrationEventKind::TrayToggleSession
        ));
        handle_menu_click(&tx, 99, 42);
        assert!(rx.try_recv().is_err());
    }
}
