//! Audio backend abstraction.
//!
//! The engine talks to PipeWire through a small set of operations that map
//! directly onto what the real system can do. `PipeWireBackend` implements
//! them with PipeWire/PulseAudio command-line tools; `MockBackend` implements
//! them in memory for deterministic engine tests.

pub mod mock;
pub mod parse;
pub mod pipewire;

use std::path::Path;

use anyhow::Result;

use crate::model::DeviceInfo;

/// Name of the virtual sink that collects the audio for a Duet session.
pub const MIX_SINK_NAME: &str = "duet_mix";
/// Human-readable description shown for the mix sink in desktop UIs.
pub const MIX_SINK_DESCRIPTION: &str = "Duet Movie Night";
/// Prefix used for every PipeWire object Duet owns.
pub const DUET_PREFIX: &str = "duet_";

/// A playback stream currently visible to PipeWire/PulseAudio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamInfo {
    /// PulseAudio stream index (`pactl set-sink-input-*` takes this).
    pub index: u32,
    /// Sink name the stream is currently linked to.
    pub sink_name: Option<String>,
    /// PipeWire node name, e.g. `output.duet_a` for Duet's loopbacks.
    pub node_name: Option<String>,
    /// Best-effort application name for display.
    pub app_name: String,
    /// True for streams created by Duet itself.
    pub is_duet: bool,
}

/// Everything needed to create one listener's loopback path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopbackSpec {
    /// Loopback node name, e.g. `duet_a` (stream appears as `output.duet_a`).
    pub name: String,
    /// Sink whose monitor is captured (the Duet mix sink).
    pub source_sink: String,
    /// Output sink this listener hears through.
    pub target_sink: String,
    /// Extra delay added to this path, in milliseconds.
    pub delay_ms: u32,
}

impl LoopbackSpec {
    pub fn capture_target(&self) -> String {
        format!("{}.monitor", self.source_sink)
    }

    /// `node.name` of the playback stream created by `pw-loopback`.
    pub fn playback_node_name(&self) -> String {
        format!("output.{}", self.name)
    }
}

/// Operations the engine needs from the audio system.
pub trait AudioBackend: Send {
    /// Real output devices (Bluetooth + wired ALSA outputs), with default flag
    /// filled in from the current default sink.
    fn list_devices(&mut self) -> Result<Vec<DeviceInfo>>;

    fn default_sink(&mut self) -> Result<Option<String>>;
    fn set_default_sink(&mut self, sink: &str) -> Result<()>;

    /// All playback streams, including Duet's own loopbacks.
    fn list_streams(&mut self) -> Result<Vec<StreamInfo>>;

    fn mix_sink_present(&mut self, name: &str) -> Result<bool>;
    fn create_mix_sink(&mut self, name: &str, description: &str) -> Result<()>;
    fn destroy_mix_sink(&mut self, name: &str) -> Result<()>;
    fn set_master_volume(&mut self, sink: &str, volume: u8) -> Result<()>;
    /// Current volume percentage of the mix sink, when it exists.
    fn mix_volume(&mut self, sink: &str) -> Result<Option<u8>>;

    /// Spawn (or replace) the loopback for a listener. Returns immediately;
    /// use `list_streams` to see when the playback stream is ready.
    fn start_loopback(&mut self, spec: &LoopbackSpec) -> Result<()>;
    fn stop_loopback(&mut self, name: &str) -> Result<()>;
    fn loopback_process_alive(&mut self, name: &str) -> bool;
    /// True when both channels of the loopback's capture stream are linked
    /// to the monitor ports of `mix_sink`.
    fn loopback_capture_linked(&mut self, loopback_name: &str, mix_sink: &str) -> Result<bool>;

    fn set_stream_volume(&mut self, stream_index: u32, volume: u8) -> Result<()>;
    fn set_stream_mute(&mut self, stream_index: u32, muted: bool) -> Result<()>;
    fn move_stream(&mut self, stream_index: u32, sink: &str) -> Result<()>;

    /// Play an audio file into `target_sink` without blocking.
    fn play_file(&mut self, target_sink: &str, path: &Path) -> Result<()>;

    /// Start the low-latency calibration click track into `target_sink`,
    /// replacing any calibration track already running.
    fn start_calibration_track(&mut self, target_sink: &str, path: &Path) -> Result<()>;
    /// Stop the calibration click track if one is running.
    fn stop_calibration_track(&mut self);

    /// Remove leftovers of a crashed session: stale `duet_*` loopback
    /// processes and the Duet mix sink. Returns human-readable notes.
    fn cleanup_stale(&mut self) -> Result<Vec<String>>;
}
