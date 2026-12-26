//! Demo data for `duet --demo`: two simulated headphones so the interface can
//! be explored (and screenshots taken) without touching real audio devices.

use crate::model::{AppConfig, DeviceInfo, DeviceKind, Listener};

fn headphone(
    sink_name: &str,
    description: &str,
    codec: &str,
    address: &str,
    is_default: bool,
) -> DeviceInfo {
    DeviceInfo {
        sink_name: sink_name.to_string(),
        description: description.to_string(),
        state: "SUSPENDED".to_string(),
        kind: DeviceKind::Bluetooth,
        codec: Some(codec.to_string()),
        profile: Some("a2dp-sink".to_string()),
        card_profile: Some("a2dp-sink".to_string()),
        rate_hz: 48_000,
        address: Some(address.to_string()),
        card_name: Some(format!("bluez_card.{}", address.replace(':', "_"))),
        is_default,
        transport_delay_ms: Some(150),
    }
}

/// Two Bluetooth headphones using the stable LDAC + SBC combination on a
/// shared adapter.
pub fn devices() -> Vec<DeviceInfo> {
    vec![
        headphone(
            "bluez_output.AA_BB_CC_DD_EE_01.1",
            "soundcore Space One",
            "ldac",
            "AA:BB:CC:DD:EE:01",
            true,
        ),
        headphone(
            "bluez_output.AA_BB_CC_DD_EE_02.1",
            "Soundcore Life Note 3i",
            "sbc",
            "AA:BB:CC:DD:EE:02",
            false,
        ),
    ]
}

/// A ready-to-go Movie Night profile for the simulated headphones.
pub fn config() -> AppConfig {
    let mut config = AppConfig::default();
    let profile = config.active_profile_mut();
    profile.name = "Movie Night".to_string();
    profile.master_volume = 85;
    profile.listeners = vec![
        Listener {
            id: "a".to_string(),
            name: "Milad".to_string(),
            device: Some("bluez_output.AA_BB_CC_DD_EE_01.1".to_string()),
            volume: 72,
            muted: false,
            delay_ms: 0,
        },
        Listener {
            id: "b".to_string(),
            name: "Guest".to_string(),
            device: Some("bluez_output.AA_BB_CC_DD_EE_02.1".to_string()),
            volume: 58,
            muted: false,
            delay_ms: 140,
        },
    ];
    config.normalize();
    config
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_configuration_is_consistent() {
        let devices = devices();
        let config = config();
        let profile = config.active_profile();
        assert_eq!(devices.len(), 2);
        for listener in &profile.listeners {
            let device = listener.device.as_deref().unwrap();
            assert!(
                devices.iter().any(|d| d.sink_name == device),
                "listener device must exist in the demo devices"
            );
        }
        assert_ne!(profile.listeners[0].device, profile.listeners[1].device);
        assert_eq!(profile.listeners[1].delay_ms, 140);
    }
}
