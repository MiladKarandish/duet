//! Pure parsers for the `pactl` text output we rely on.
//!
//! Everything here is deterministic and unit-tested against captured output so
//! that the rest of the app never has to guess about PipeWire state.

use std::collections::HashMap;

use crate::model::{DeviceInfo, DeviceKind};

/// A parsed `pactl list sinks` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawSink {
    pub id: u32,
    pub state: String,
    pub name: String,
    pub description: String,
    pub props: HashMap<String, String>,
}

/// A parsed `pactl list cards` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawCard {
    pub id: u32,
    pub name: String,
    pub active_profile: Option<String>,
}

/// A parsed `pactl list sink-inputs` entry (a playback stream).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawSinkInput {
    pub index: u32,
    pub sink_id: Option<u32>,
    pub mute: bool,
    pub props: HashMap<String, String>,
}

impl RawSinkInput {
    pub fn node_name(&self) -> Option<&str> {
        self.props.get("node.name").map(String::as_str)
    }

    pub fn media_name(&self) -> Option<&str> {
        self.props.get("media.name").map(String::as_str)
    }

    pub fn app_name(&self) -> Option<&str> {
        self.props
            .get("application.name")
            .or_else(|| self.props.get("media.name"))
            .map(String::as_str)
    }
}

/// Split a `pactl list ...` dump into blocks that begin with `prefix` followed
/// by `#<number>`.
fn blocks(text: &str, prefix: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current: Option<Vec<&str>> = None;

    for line in text.lines() {
        let is_header = line
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix(" #"))
            .map(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
            .unwrap_or(false);

        if is_header {
            if let Some(block) = current.take() {
                out.push(block.join("\n"));
            }
            current = Some(vec![line]);
            continue;
        }

        if let Some(block) = current.as_mut() {
            if line.trim().is_empty() {
                out.push(std::mem::take(block).join("\n"));
                current = None;
            } else {
                block.push(line);
            }
        }
    }
    if let Some(block) = current {
        out.push(block.join("\n"));
    }
    out
}

fn header_id(block: &str) -> Option<u32> {
    let first = block.lines().next()?;
    let (_, id) = first.rsplit_once('#')?;
    id.trim().parse().ok()
}

/// Extract top-level `\tKey: value` fields and `\tProperties:` entries from a
/// block. Section nesting is shallow in `pactl` output (one tab per level), so
/// we track the property section explicitly.
fn parse_fields(block: &str) -> (HashMap<String, String>, HashMap<String, String>) {
    let mut fields = HashMap::new();
    let mut props = HashMap::new();
    let mut in_props = false;

    for line in block.lines().skip(1) {
        if line.starts_with("\tProperties:") {
            in_props = true;
            continue;
        }
        if in_props {
            if let Some(rest) = line.strip_prefix("\t\t") {
                if let Some((key, value)) = rest.split_once(" = ") {
                    props.insert(key.trim().to_string(), unquote(value.trim()));
                    continue;
                }
            }
            in_props = false;
        }
        if let Some(rest) = line.strip_prefix('\t') {
            if rest.starts_with('\t') {
                continue;
            }
            if let Some((key, value)) = rest.split_once(':') {
                fields.insert(key.trim().to_string(), value.trim().to_string());
            }
        }
    }
    (fields, props)
}

fn unquote(value: &str) -> String {
    let v = value.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        v[1..v.len() - 1].to_string()
    } else {
        v.to_string()
    }
}

fn parse_u32(value: &str) -> Option<u32> {
    value.trim().parse().ok()
}

pub fn parse_sinks(text: &str) -> Vec<RawSink> {
    blocks(text, "Sink")
        .iter()
        .filter_map(|block| {
            let id = header_id(block)?;
            let (fields, props) = parse_fields(block);
            Some(RawSink {
                id,
                state: fields.get("State").cloned().unwrap_or_default(),
                name: fields
                    .get("Name")
                    .cloned()
                    .or_else(|| props.get("node.name").cloned())
                    .unwrap_or_default(),
                description: fields
                    .get("Description")
                    .cloned()
                    .or_else(|| props.get("device.description").cloned())
                    .unwrap_or_default(),
                props,
            })
        })
        .collect()
}

pub fn parse_cards(text: &str) -> Vec<RawCard> {
    blocks(text, "Card")
        .iter()
        .filter_map(|block| {
            let id = header_id(block)?;
            let (fields, props) = parse_fields(block);
            Some(RawCard {
                id,
                name: fields
                    .get("Name")
                    .cloned()
                    .or_else(|| props.get("device.name").cloned())
                    .unwrap_or_default(),
                active_profile: fields.get("Active Profile").cloned(),
            })
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawSource {
    pub name: String,
    pub description: String,
    pub is_monitor: bool,
}

/// Parse input sources (microphones, line inputs and loopback monitors) from
/// `pactl list sources`.
pub fn parse_sources(text: &str) -> Vec<RawSource> {
    blocks(text, "Source")
        .iter()
        .filter_map(|block| {
            let block = block.as_str();
            header_id(block)?;
            let (fields, props) = parse_fields(block);
            let name = fields
                .get("Name")
                .cloned()
                .or_else(|| props.get("node.name").cloned())
                .unwrap_or_default();
            if name.is_empty() {
                return None;
            }
            let description = fields
                .get("Description")
                .cloned()
                .or_else(|| props.get("device.description").cloned())
                .unwrap_or_else(|| name.clone());
            let monitor_of_sink = fields
                .get("Monitor of Sink")
                .map(|sink| !sink.is_empty() && sink != "n/a")
                .unwrap_or(false);
            let is_monitor = monitor_of_sink
                || props
                    .get("device.class")
                    .map(|class| class == "monitor")
                    .unwrap_or(false)
                || name.ends_with(".monitor");
            Some(RawSource {
                name,
                description,
                is_monitor,
            })
        })
        .collect()
}

pub fn parse_sink_inputs(text: &str) -> Vec<RawSinkInput> {
    blocks(text, "Sink Input")
        .iter()
        .filter_map(|block| {
            let index = header_id(block)?;
            let (fields, props) = parse_fields(block);
            Some(RawSinkInput {
                index,
                sink_id: fields.get("Sink").and_then(|v| parse_u32(v)),
                mute: fields.get("Mute").map(|v| v == "yes").unwrap_or(false),
                props,
            })
        })
        .collect()
}

fn sample_rate_of(block: &str) -> u32 {
    for line in block.lines() {
        if let Some(rest) = line.strip_prefix("\tSample Specification:") {
            let spec = rest.trim();
            return spec
                .split_whitespace()
                .last()
                .and_then(|token| token.strip_suffix("Hz"))
                .and_then(|rate| rate.parse().ok())
                .unwrap_or(0);
        }
    }
    0
}

fn classify(raw: &RawSink) -> DeviceKind {
    let api = raw.props.get("device.api").map(String::as_str);
    let name = raw.name.as_str();
    if api == Some("bluez5")
        || name.starts_with("bluez_output.")
        || raw.props.contains_key("api.bluez5.address")
    {
        DeviceKind::Bluetooth
    } else if api == Some("alsa") || name.starts_with("alsa_output.") {
        DeviceKind::Wired
    } else {
        DeviceKind::Other
    }
}

/// Turn `pactl list sinks` + `pactl list cards` output into the real output
/// devices Duet can play to (Bluetooth and ALSA outputs; virtual sinks are
/// ignored).
pub fn parse_devices(sinks_text: &str, cards_text: &str) -> Vec<DeviceInfo> {
    let card_profiles: HashMap<String, String> = parse_cards(cards_text)
        .into_iter()
        .filter_map(|card| card.active_profile.map(|profile| (card.name, profile)))
        .collect();

    let mut out = Vec::new();
    for block in &blocks(sinks_text, "Sink") {
        let block = block.as_str();
        let Some(id) = header_id(block) else { continue };
        let (fields, props) = parse_fields(block);
        let raw = RawSink {
            id,
            state: fields.get("State").cloned().unwrap_or_default(),
            name: fields
                .get("Name")
                .cloned()
                .or_else(|| props.get("node.name").cloned())
                .unwrap_or_default(),
            description: fields
                .get("Description")
                .cloned()
                .or_else(|| props.get("device.description").cloned())
                .unwrap_or_default(),
            props,
        };
        let kind = classify(&raw);
        if kind == DeviceKind::Other {
            continue;
        }
        // Our own mix sink and other virtual nodes are never selectable devices.
        if raw.name.starts_with("duet_") {
            continue;
        }
        let card_name = raw.props.get("device.name").cloned();
        let card_profile = card_name
            .as_ref()
            .and_then(|name| card_profiles.get(name).cloned());
        let rate_hz = sample_rate_of(block);
        out.push(DeviceInfo {
            sink_name: raw.name,
            description: raw.description,
            state: raw.state,
            kind,
            codec: raw.props.get("api.bluez5.codec").cloned(),
            profile: raw.props.get("api.bluez5.profile").cloned(),
            card_profile,
            rate_hz,
            address: raw.props.get("api.bluez5.address").cloned(),
            card_name,
            is_default: false,
            transport_delay_ms: None,
        });
    }
    // Present headphones first in pickers and listings; wired outputs follow.
    out.sort_by_key(|device| match device.kind {
        DeviceKind::Bluetooth => 0,
        DeviceKind::Wired => 1,
        DeviceKind::Other => 2,
    });
    out
}

/// Percentage shown on the `Volume:` line of a sink block, e.g.
/// `Volume: front-left: 65536 / 100% / 0.00 dB, …` → 100.
pub fn parse_volume_percent(block: &str) -> Option<u8> {
    for line in block.lines() {
        if let Some(rest) = line.strip_prefix("\tVolume:") {
            let part = rest.split('/').nth(1)?.trim().strip_suffix('%')?;
            return part.parse::<u8>().ok().map(|v| v.min(100));
        }
    }
    None
}

/// Current volume percentage of `sink_name` from `pactl list sinks` output.
pub fn sink_volume_percent(sinks_text: &str, sink_name: &str) -> Option<u8> {
    blocks(sinks_text, "Sink").iter().find_map(|block| {
        let (fields, _) = parse_fields(block);
        if fields.get("Name").map(String::as_str) != Some(sink_name) {
            return None;
        }
        parse_volume_percent(block)
    })
}

/// Parse the text output of `pw-link -l` into directed port links
/// (`source_port -> destination_port`). Both directions printed by pw-link
/// are normalised into the same orientation.
pub fn parse_pw_link_list(text: &str) -> Vec<(String, String)> {
    let mut edges = Vec::new();
    let mut current: Option<String> = None;
    for raw in text.lines() {
        if raw.trim().is_empty() {
            continue;
        }
        if !raw.starts_with(' ') && !raw.starts_with('\t') {
            current = Some(raw.trim().to_string());
            continue;
        }
        let trimmed = raw.trim();
        if let Some(rest) = trimmed.strip_prefix("|<-") {
            if let (Some(destination), source) = (current.as_ref(), rest.trim()) {
                if !source.is_empty() {
                    edges.push((source.to_string(), destination.clone()));
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("|->") {
            if let (Some(source), destination) = (current.as_ref(), rest.trim()) {
                if !destination.is_empty() {
                    edges.push((source.clone(), destination.to_string()));
                }
            }
        }
    }
    edges
}

/// True when `edges` contains the directed link `from -> to`.
pub fn has_link(edges: &[(String, String)], from: &str, to: &str) -> bool {
    edges
        .iter()
        .any(|(source, dest)| source == from && dest == to)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SINKS: &str = r#"Sink #58
	State: SUSPENDED
	Name: alsa_output.pci-0000_01_00.1.hdmi-stereo-extra5
	Description: Ellesmere HDMI Audio Digital Stereo (HDMI 6)
	Driver: PipeWire
	Sample Specification: s32le 2ch 48000Hz
	Channel Map: front-left,front-right
	Owner Module: 4294967295
	Mute: no
	Volume: front-left: 26214 /  40% / -23.88 dB,   front-right: 26214 /  40% / -23.88 dB
	        balance 0.00
	Properties:
		device.api = "alsa"
		device.description = "Ellesmere HDMI Audio"
		device.class = "sound"
		node.name = "alsa_output.pci-0000_01_00.1.hdmi-stereo-extra5"
		device.icon_name = "audio-card-analog"

Sink #74
	State: SUSPENDED
	Name: bluez_output.AA_BB_CC_DD_EE_01.1
	Description: soundcore Space One
	Driver: PipeWire
	Sample Specification: float32le 2ch 48000Hz
	Channel Map: front-left,front-right
	Owner Module: 4294967295
	Mute: no
	Volume: front-left: 40767 /  62% / -12.37 dB,   front-right: 40767 /  62% / -12.37 dB
	Properties:
		api.bluez5.profile = "a2dp-sink"
		api.bluez5.codec = "ldac"
		api.bluez5.address = "AA:BB:CC:DD:EE:01"
		device.description = "soundcore Space One"
		node.name = "bluez_output.AA_BB_CC_DD_EE_01.1"
		device.api = "bluez5"
		device.name = "bluez_card.AA_BB_CC_DD_EE_01"
		device.bus = "bluetooth"
		bluez5.profile = "off"

Sink #90
	State: SUSPENDED
	Name: bluez_output.11_22_33_44_55_66.1
	Description: Soundcore Life Note 3i
	Driver: PipeWire
	Sample Specification: float32le 2ch 44100Hz
	Mute: no
	Properties:
		api.bluez5.profile = "headset-head-unit"
		api.bluez5.codec = "msbc"
		api.bluez5.address = "11:22:33:44:55:66"
		device.description = "Soundcore Life Note 3i"
		node.name = "bluez_output.11_22_33_44_55_66.1"
		device.api = "bluez5"
		device.name = "bluez_card.11_22_33_44_55_66"

Sink #251
	State: SUSPENDED
	Name: duet_probe
	Description: Duet Movie Night
	Driver: PipeWire
	Sample Specification: float32le 2ch 48000Hz
	Mute: no
	Properties:
		factory.name = "support.null-audio-sink"
		node.name = "duet_probe"
		device.description = "Duet Movie Night"
		media.class = "Audio/Sink"
		object.linger = "true"

"#;

    const CARDS: &str = r#"Card #73
	Name: bluez_card.AA_BB_CC_DD_EE_01
	Driver: module-bluez5-device.c
	Owner Module: 4294967295
	Properties:
		api.bluez5.address = "AA:BB:CC:DD:EE:01"
		device.name = "bluez_card.AA_BB_CC_DD_EE_01"
	Profiles:
		a2dp-sink: High Fidelity Playback (A2DP Sink, codec LDAC) (sinks: 1, sources: 0, priority: 134, available: yes)
		headset-head-unit: Headset Head Unit (HSP/HFP, codec MSBC) (sinks: 1, sources: 1, priority: 7, available: yes)
	Active Profile: a2dp-sink
	Ports:
		headset-output: Headphones (type: Headset, priority: 0, latency offset: 0 usec, available)
			Part of profile(s): a2dp-sink, headset-head-unit

Card #74
	Name: bluez_card.11_22_33_44_55_66
	Driver: module-bluez5-device.c
	Profiles:
		a2dp-sink: High Fidelity Playback (A2DP Sink, codec SBC) (sinks: 1, sources: 0, priority: 132, available: yes)
		headset-head-unit: Headset Head Unit (HSP/HFP, codec MSBC) (sinks: 1, sources: 1, priority: 7, available: yes)
	Active Profile: headset-head-unit

"#;

    const SINK_INPUTS: &str = r#"Sink Input #233
	Driver: PipeWire
	Owner Module: n/a
	Client: n/a
	Sink: 74
	Sample Specification: float32le 2ch 48000Hz
	Channel Map: front-left,front-right
	Corked: no
	Mute: no
	Volume: front-left: 65536 / 100% / 0.00 dB,   front-right: 65536 / 100% / 0.00 dB
	        balance 0.00
	Properties:
		target.object = "bluez_output.AA_BB_CC_DD_EE_01.1"
		node.name = "output.duet_a"
		media.name = "duet_a output"
		media.class = "Stream/Output/Audio"
		object.serial = "233"

Sink Input #240
	Driver: PipeWire
	Sink: 59
	Mute: yes
	Properties:
		application.name = "Firefox"
		media.name = "AudioStream"
		node.name = "firefox"

"#;

    #[test]
    fn parses_sinks() {
        let sinks = parse_sinks(SINKS);
        assert_eq!(sinks.len(), 4);
        assert_eq!(sinks[0].id, 58);
        assert_eq!(sinks[1].name, "bluez_output.AA_BB_CC_DD_EE_01.1");
        assert_eq!(sinks[1].description, "soundcore Space One");
        assert_eq!(
            sinks[1].props.get("api.bluez5.codec").map(String::as_str),
            Some("ldac")
        );
        assert_eq!(
            sinks[1].props.get("device.description").map(String::as_str),
            Some("soundcore Space One")
        );
        assert_eq!(
            sinks[3].props.get("factory.name").unwrap(),
            "support.null-audio-sink"
        );
    }

    #[test]
    fn parses_sample_rate() {
        let sinks = parse_sinks(SINKS);
        let cards = parse_cards(CARDS);
        let devices = parse_devices(SINKS, CARDS);
        assert_eq!(devices.len(), 3, "virtual duet sink must be filtered out");
        // Bluetooth outputs are listed before wired outputs.
        assert_eq!(devices[0].kind, DeviceKind::Bluetooth);
        assert_eq!(devices[1].kind, DeviceKind::Bluetooth);
        assert_eq!(devices[2].kind, DeviceKind::Wired);

        let space_one = devices
            .iter()
            .find(|d| d.sink_name == "bluez_output.AA_BB_CC_DD_EE_01.1")
            .unwrap();
        assert_eq!(space_one.codec.as_deref(), Some("ldac"));
        assert_eq!(space_one.card_profile.as_deref(), Some("a2dp-sink"));
        assert!(!space_one.is_headset_mode());
        assert_eq!(space_one.rate_hz, 48_000);

        let note = devices
            .iter()
            .find(|d| d.sink_name == "bluez_output.11_22_33_44_55_66.1")
            .unwrap();
        assert_eq!(note.rate_hz, 44_100);
        assert_eq!(note.card_profile.as_deref(), Some("headset-head-unit"));
        assert!(note.is_headset_mode());

        let hdmi = devices
            .iter()
            .find(|d| d.sink_name == "alsa_output.pci-0000_01_00.1.hdmi-stereo-extra5")
            .unwrap();
        assert_eq!(hdmi.kind, DeviceKind::Wired);
        assert_eq!(hdmi.rate_hz, 48_000);

        assert_eq!(cards.len(), 2);
        assert!(cards[0].active_profile.as_deref() == Some("a2dp-sink"));
        let _ = sinks.len();
    }

    #[test]
    fn parses_sink_inputs() {
        let inputs = parse_sink_inputs(SINK_INPUTS);
        assert_eq!(inputs.len(), 2);
        assert_eq!(inputs[0].index, 233);
        assert_eq!(inputs[0].sink_id, Some(74));
        assert!(!inputs[0].mute);
        assert_eq!(inputs[0].node_name(), Some("output.duet_a"));
        assert_eq!(inputs[0].media_name(), Some("duet_a output"));
        assert_eq!(inputs[1].index, 240);
        assert_eq!(inputs[1].sink_id, Some(59));
        assert!(inputs[1].mute);
        assert_eq!(inputs[1].app_name(), Some("Firefox"));
    }

    #[test]
    fn parses_microphones_and_monitor_sources() {
        let text = r#"Source #56
	State: SUSPENDED
	Name: alsa_output.pci-0000_00_1f.3.analog-stereo.monitor
	Description: Monitor of Built-in Audio Analog Stereo
	Monitor of Sink: alsa_output.pci-0000_00_1f.3.analog-stereo
	Properties:
		device.class = "monitor"
		node.name = "alsa_output.pci-0000_00_1f.3.analog-stereo"

Source #57
	State: SUSPENDED
	Name: alsa_input.pci-0000_00_1f.3.analog-stereo
	Description: Built-in Audio Analog Stereo
	Monitor of Sink: n/a
	Properties:
		device.description = "Built-in Audio"
		device.class = "sound"

Source #1950
	State: SUSPENDED
	Name: bluez_output.5C_56_A4_6E_FD_6F.1.monitor
	Description: Monitor of Soundcore Life Note 3i
	Monitor of Sink: bluez_output.5C_56_A4_6E_FD_6F.1
"#;
        let sources = parse_sources(text);
        assert_eq!(sources.len(), 3);
        assert!(sources[0].is_monitor);
        assert_eq!(
            sources[0].name,
            "alsa_output.pci-0000_00_1f.3.analog-stereo.monitor"
        );
        assert!(!sources[1].is_monitor);
        assert_eq!(sources[1].description, "Built-in Audio Analog Stereo");
        assert!(sources[2].is_monitor);
        assert_eq!(sources[2].name, "bluez_output.5C_56_A4_6E_FD_6F.1.monitor");
        assert!(parse_sources("").is_empty());
        assert!(parse_sources("Source #9\n\tState: RUNNING\n").is_empty());
    }

    #[test]
    fn reads_sink_volume_percentages() {
        assert_eq!(
            sink_volume_percent(SINKS, "bluez_output.AA_BB_CC_DD_EE_01.1"),
            Some(62)
        );
        assert_eq!(
            sink_volume_percent(SINKS, "alsa_output.pci-0000_01_00.1.hdmi-stereo-extra5"),
            Some(40)
        );
        assert_eq!(sink_volume_percent(SINKS, "missing"), None);
        assert_eq!(sink_volume_percent("", "anything"), None);
        assert_eq!(parse_volume_percent("\tVolume: weird"), None);
    }

    #[test]
    fn parses_pw_link_list_in_both_directions() {
        let text = "probe_mix:monitor_FL\n  |-> input.probevol:input_FL\ninput.probevol:input_FL\n  |<- probe_mix:monitor_FL\noutput.probevol:output_FL\n  |-> probe_out:playback_FL\nprobe_out:playback_FL\n  |<- output.probevol:output_FL\n";
        let edges = parse_pw_link_list(text);
        assert!(has_link(
            &edges,
            "probe_mix:monitor_FL",
            "input.probevol:input_FL"
        ));
        assert!(has_link(
            &edges,
            "output.probevol:output_FL",
            "probe_out:playback_FL"
        ));
        assert!(!has_link(
            &edges,
            "input.probevol:input_FL",
            "probe_mix:monitor_FL"
        ));
        assert!(parse_pw_link_list("").is_empty());
        assert!(parse_pw_link_list("orphan\n  |-> \n  |<- \n").is_empty());
    }

    #[test]
    fn empty_and_garbage_input_is_harmless() {
        assert!(parse_sinks("").is_empty());
        assert!(parse_cards("garbage\n\tmore garbage").is_empty());
        assert!(parse_sink_inputs("").is_empty());
        assert!(parse_devices("", "").is_empty());
    }
}
