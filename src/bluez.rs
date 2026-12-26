//! Read the Bluetooth audio latency that headsets report over BlueZ.
//!
//! BlueZ exposes the AVDTP transport `Delay` property (in 0.1 ms units) on
//! `org.bluez.MediaTransport1`. We query it with `busctl` so no D-Bus client
//! dependency is needed, and fail soft (empty result) when BlueZ or the system
//! bus is unavailable.

use std::collections::HashMap;
use std::process::Command;
use std::time::Duration;

use crate::model::DeviceInfo;

/// One BlueZ media transport as far as latency is concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportLatency {
    /// Upper-case MAC address, e.g. `AA:BB:CC:DD:EE:01`.
    pub mac: String,
    /// Reported transport delay in milliseconds.
    pub delay_ms: u32,
    /// True while the transport is streaming (`State == "active"`).
    pub active: bool,
    /// Bluetooth A2DP codec id (codec dependent, informational).
    pub codec: Option<u32>,
}

/// Parse the JSON produced by
/// `busctl --system --json=short call org.bluez / org.freedesktop.DBus.ObjectManager GetManagedObjects`.
pub fn parse_transport_latencies(json: &str) -> Vec<TransportLatency> {
    let Ok(root) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let Some(objects) = root.get("data").and_then(|value| value.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for map in objects {
        let Some(map) = map.as_object() else {
            continue;
        };
        for (path, interfaces) in map {
            let Some(interfaces) = interfaces.as_object() else {
                continue;
            };
            let Some(props) = interfaces
                .get("org.bluez.MediaTransport1")
                .and_then(|value| value.as_object())
            else {
                continue;
            };
            let prop = |name: &str| -> Option<&serde_json::Value> {
                props.get(name).and_then(|entry| entry.get("data"))
            };
            let Some(delay_raw) = prop("Delay").and_then(|value| value.as_u64()) else {
                continue;
            };
            let device_path = prop("Device")
                .and_then(|value| value.as_str())
                .unwrap_or(path.as_str());
            let Some(mac) = mac_from_object_path(device_path) else {
                continue;
            };
            let delay_ms = ((delay_raw as f64) / 10.0).round() as u32;
            out.push(TransportLatency {
                mac,
                delay_ms,
                active: prop("State").and_then(|value| value.as_str()) == Some("active"),
                codec: prop("Codec")
                    .and_then(|value| value.as_u64())
                    .map(|value| value as u32),
            });
        }
    }
    out
}

fn mac_from_object_path(path: &str) -> Option<String> {
    let start = path.find("/dev_")? + "/dev_".len();
    let segment = path[start..].split('/').next()?;
    if segment.len() != 17 {
        return None;
    }
    let mac = segment.replace('_', ":").to_ascii_uppercase();
    let valid = mac.split(':').count() == 6
        && mac
            .split(':')
            .all(|part| part.len() == 2 && part.chars().all(|c| c.is_ascii_hexdigit()));
    valid.then_some(mac)
}

/// Collapse transports into one delay per MAC address. Active transports win;
/// if several are listed the largest delay is used. A reported delay of zero
/// is treated as "unknown".
pub fn delay_map_from(transports: &[TransportLatency]) -> HashMap<String, u32> {
    let mut active: HashMap<String, u32> = HashMap::new();
    let mut any: HashMap<String, u32> = HashMap::new();
    for transport in transports {
        if transport.delay_ms == 0 {
            continue;
        }
        let raise = |map: &mut HashMap<String, u32>| {
            map.entry(transport.mac.clone())
                .and_modify(|delay| *delay = (*delay).max(transport.delay_ms))
                .or_insert(transport.delay_ms);
        };
        raise(&mut any);
        if transport.active {
            raise(&mut active);
        }
    }
    for (mac, delay) in any {
        active.entry(mac).or_insert(delay);
    }
    active
}

/// Ask BlueZ for the current media transports (best effort).
pub fn query_transport_latencies() -> Vec<TransportLatency> {
    let mut cmd = Command::new("busctl");
    cmd.args([
        "--system",
        "--json=short",
        "call",
        "org.bluez",
        "/",
        "org.freedesktop.DBus.ObjectManager",
        "GetManagedObjects",
    ]);
    match crate::audio::pipewire::run_with_timeout(
        &mut cmd,
        "busctl (BlueZ media transports)",
        Duration::from_secs(3),
    ) {
        Ok(json) => parse_transport_latencies(&json),
        Err(_) => Vec::new(),
    }
}

/// Current reported transport delays, keyed by upper-case MAC address.
pub fn delay_map() -> HashMap<String, u32> {
    delay_map_from(&query_transport_latencies())
}

/// Fill `DeviceInfo::transport_delay_ms` from a MAC → ms map.
pub fn apply_to_devices(devices: &mut [DeviceInfo], delays: &HashMap<String, u32>) {
    for device in devices {
        device.transport_delay_ms = device
            .address
            .as_deref()
            .and_then(|address| delays.get(&address.to_ascii_uppercase()).copied());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"{
      "type": "a{oa{sa{sv}}}",
      "data": [{
        "/org/bluez/hci0": {
          "org.bluez.Media1": {}
        },
        "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_01/sep3/fd0": {
          "org.bluez.MediaTransport1": {
            "Device": {"type": "o", "data": "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_01"},
            "Codec": {"type": "y", "data": 255},
            "State": {"type": "s", "data": "active"},
            "Delay": {"type": "q", "data": 1500},
            "Volume": {"type": "q", "data": 97}
          }
        },
        "/org/bluez/hci0/dev_BB_BB_CC_DD_EE_02/sep1/fd1": {
          "org.bluez.MediaTransport1": {
            "Device": {"type": "o", "data": "/org/bluez/hci0/dev_BB_BB_CC_DD_EE_02"},
            "Codec": {"type": "y", "data": 0},
            "State": {"type": "s", "data": "idle"},
            "Delay": {"type": "q", "data": 900}
          }
        },
        "/org/bluez/hci0/dev_CC_BB_CC_DD_EE_03/sep1/fd2": {
          "org.bluez.MediaTransport1": {
            "Device": {"type": "o", "data": "/org/bluez/hci0/dev_CC_BB_CC_DD_EE_03"},
            "State": {"type": "s", "data": "active"},
            "Delay": {"type": "q", "data": 0}
          }
        },
        "/org/bluez/hci0/dev_BAD/sep1/fd3": {
          "org.bluez.MediaTransport1": {
            "State": {"type": "s", "data": "active"},
            "Delay": {"type": "q", "data": 1200}
          }
        }
      }]
    }"#;

    #[test]
    fn parses_active_and_idle_transports() {
        let transports = parse_transport_latencies(FIXTURE);
        assert_eq!(
            transports.len(),
            3,
            "zero delay and malformed paths are skipped"
        );
        let first = &transports[0];
        assert_eq!(first.mac, "AA:BB:CC:DD:EE:01");
        assert_eq!(first.delay_ms, 150);
        assert!(first.active);
        assert_eq!(first.codec, Some(255));

        let second = &transports[1];
        assert_eq!(second.mac, "BB:BB:CC:DD:EE:02");
        assert_eq!(second.delay_ms, 90);
        assert!(!second.active);

        let map = delay_map_from(&transports);
        assert_eq!(map.get("AA:BB:CC:DD:EE:01"), Some(&150));
        assert_eq!(
            map.get("BB:BB:CC:DD:EE:02"),
            Some(&90),
            "inactive transports are still usable as a fallback"
        );
    }

    #[test]
    fn active_transport_wins_over_inactive_for_same_mac() {
        let transports = vec![
            TransportLatency {
                mac: "AA:BB:CC:DD:EE:01".into(),
                delay_ms: 90,
                active: false,
                codec: Some(0),
            },
            TransportLatency {
                mac: "AA:BB:CC:DD:EE:01".into(),
                delay_ms: 150,
                active: true,
                codec: Some(255),
            },
        ];
        let map = delay_map_from(&transports);
        assert_eq!(map.len(), 1);
        assert_eq!(map["AA:BB:CC:DD:EE:01"], 150);
    }

    #[test]
    fn malformed_input_is_harmless() {
        assert!(parse_transport_latencies("").is_empty());
        assert!(parse_transport_latencies("not json").is_empty());
        assert!(parse_transport_latencies("{}").is_empty());
        assert!(parse_transport_latencies(r#"{"data":[]}"#).is_empty());
        assert!(mac_from_object_path("/devices/foo").is_none());
        assert!(mac_from_object_path("/dev_ZZ_ZZ_ZZ_ZZ_ZZ_ZZ").is_none());
        assert_eq!(
            mac_from_object_path("/org/bluez/hci0/dev_aa_bb_cc_dd_ee_ff"),
            Some("AA:BB:CC:DD:EE:FF".into())
        );
    }
}
