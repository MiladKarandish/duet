//! In-memory audio backend for deterministic engine tests.
//!
//! The mock keeps the same semantics as the real PipeWire backend: loopbacks
//! are processes that own a playback stream, streams live on sinks, volumes
//! and mutes are per stream, and the mix sink is a removable object.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Result};

use super::{AudioBackend, LoopbackSpec, StreamInfo};
use crate::model::DeviceInfo;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MockStream {
    pub index: u32,
    pub sink_name: Option<String>,
    pub node_name: Option<String>,
    pub app_name: String,
    pub is_duet: bool,
    pub volume: Option<u8>,
    pub muted: bool,
}

#[derive(Debug, Default)]
pub struct MockState {
    pub devices: Vec<DeviceInfo>,
    pub default_sink: Option<String>,
    pub mix_sink: Option<String>,
    pub mix_volume: Option<u8>,
    pub streams: Vec<MockStream>,
    pub loopbacks: HashMap<String, LoopbackSpec>,
    /// Loopbacks whose capture side was deliberately linked to the wrong
    /// source (simulates the broken-monitor-link failure mode).
    pub capture_unlinked: std::collections::HashSet<String>,
    /// Reported Bluetooth link latencies keyed by upper-case MAC address.
    pub transport_delays: HashMap<String, u32>,
    pub played_files: Vec<PathBuf>,
    /// When set, the next `create_mix_sink` fails once (simulates audio
    /// stack startup errors for auto-start retry tests).
    fail_next_mix_sink: bool,
    next_stream_index: u32,
}

impl MockState {
    fn next_index(&mut self) -> u32 {
        self.next_stream_index += 1;
        self.next_stream_index
    }

    fn stream_mut(&mut self, index: u32) -> Option<&mut MockStream> {
        self.streams.iter_mut().find(|s| s.index == index)
    }
}

/// Cloneable inspection handle for tests.
#[derive(Debug, Clone)]
pub struct MockHandle {
    state: Arc<Mutex<MockState>>,
}

impl MockHandle {
    fn with<R>(&self, f: impl FnOnce(&MockState) -> R) -> R {
        f(&self.state.lock().unwrap())
    }

    fn with_mut<R>(&self, f: impl FnOnce(&mut MockState) -> R) -> R {
        f(&mut self.state.lock().unwrap())
    }

    pub fn loopbacks(&self) -> HashMap<String, LoopbackSpec> {
        self.with(|s| s.loopbacks.clone())
    }

    pub fn streams(&self) -> Vec<MockStream> {
        self.with(|s| s.streams.clone())
    }

    pub fn duet_stream(&self, loopback_name: &str) -> Option<MockStream> {
        let node = format!("output.{loopback_name}");
        self.with(|s| {
            s.streams
                .iter()
                .find(|st| st.node_name.as_deref() == Some(node.as_str()))
                .cloned()
        })
    }

    pub fn mix_present(&self) -> bool {
        self.with(|s| s.mix_sink.is_some())
    }

    pub fn mix_volume(&self) -> Option<u8> {
        self.with(|s| s.mix_volume)
    }

    /// Simulate an external volume change, e.g. hardware media keys.
    pub fn set_mix_volume_external(&self, volume: u8) {
        self.with_mut(|s| s.mix_volume = Some(volume));
    }

    pub fn default_sink(&self) -> Option<String> {
        self.with(|s| s.default_sink.clone())
    }

    /// Simulate the user picking another output as default in the desktop.
    pub fn set_default_sink_external(&self, sink: &str) {
        self.with_mut(|s| s.default_sink = Some(sink.to_string()));
    }

    /// Set the reported Bluetooth link latency for a device (by MAC/address).
    pub fn set_transport_delay(&self, address: &str, delay_ms: u32) {
        self.with_mut(|s| {
            s.transport_delays
                .insert(address.to_ascii_uppercase(), delay_ms);
        });
    }

    /// Simulate the loopback capture side being linked to the wrong source.
    pub fn break_loopback_capture(&self, loopback_name: &str) {
        self.with_mut(|s| {
            s.capture_unlinked.insert(loopback_name.to_string());
        });
    }

    pub fn loopback_capture_linked(&self, loopback_name: &str) -> bool {
        self.with(|s| {
            s.loopbacks.contains_key(loopback_name) && !s.capture_unlinked.contains(loopback_name)
        })
    }

    pub fn played_files(&self) -> Vec<PathBuf> {
        self.with(|s| s.played_files.clone())
    }

    pub fn add_stream(&self, app: &str, sink: &str) -> u32 {
        self.with_mut(|s| {
            let index = s.next_index();
            s.streams.push(MockStream {
                index,
                sink_name: Some(sink.to_string()),
                node_name: Some(format!("stream.{app}")),
                app_name: app.to_string(),
                is_duet: false,
                volume: None,
                muted: false,
            });
            index
        })
    }

    pub fn stream(&self, index: u32) -> Option<MockStream> {
        self.with(|s| s.streams.iter().find(|st| st.index == index).cloned())
    }

    pub fn remove_device(&self, sink_name: &str) {
        self.with_mut(|s| s.devices.retain(|d| d.sink_name != sink_name));
    }

    pub fn add_device(&self, device: DeviceInfo) {
        self.with_mut(|s| s.devices.push(device));
    }

    /// Simulate a one-shot failure while creating the Duet mix sink.
    pub fn fail_next_mix_sink(&self) {
        self.with_mut(|s| s.fail_next_mix_sink = true);
    }

    /// Simulate PipeWire restarting: everything is gone except devices.
    pub fn wipe_graph(&self) {
        self.with_mut(|s| {
            s.streams.clear();
            s.loopbacks.clear();
            s.mix_sink = None;
            s.mix_volume = None;
            s.default_sink = None;
        });
    }
}

pub struct MockBackend {
    state: Arc<Mutex<MockState>>,
}

impl MockBackend {
    pub fn new(devices: Vec<DeviceInfo>) -> Self {
        let default = devices
            .iter()
            .find(|d| d.is_default)
            .map(|d| d.sink_name.clone());
        Self {
            state: Arc::new(Mutex::new(MockState {
                devices,
                default_sink: default,
                next_stream_index: 100,
                ..Default::default()
            })),
        }
    }

    pub fn handle(&self) -> MockHandle {
        MockHandle {
            state: self.state.clone(),
        }
    }
}

impl MockHandle {
    /// A new backend sharing the same in-memory state (for crash-recovery tests).
    pub fn backend(&self) -> MockBackend {
        MockBackend {
            state: self.state.clone(),
        }
    }
}

impl AudioBackend for MockBackend {
    fn list_devices(&mut self) -> Result<Vec<DeviceInfo>> {
        let state = self.state.lock().unwrap();
        let default = state.default_sink.clone();
        let mut devices = state.devices.clone();
        for device in &mut devices {
            if let Some(address) = device.address.as_deref() {
                if let Some(delay) = state.transport_delays.get(&address.to_ascii_uppercase()) {
                    device.transport_delay_ms = Some(*delay);
                }
            }
            device.is_default = default.as_deref() == Some(device.sink_name.as_str());
        }
        Ok(devices)
    }

    fn default_sink(&mut self) -> Result<Option<String>> {
        Ok(self.state.lock().unwrap().default_sink.clone())
    }

    fn set_default_sink(&mut self, sink: &str) -> Result<()> {
        self.state.lock().unwrap().default_sink = Some(sink.to_string());
        Ok(())
    }

    fn list_streams(&mut self) -> Result<Vec<StreamInfo>> {
        let state = self.state.lock().unwrap();
        Ok(state
            .streams
            .iter()
            .map(|s| StreamInfo {
                index: s.index,
                sink_name: s.sink_name.clone(),
                node_name: s.node_name.clone(),
                app_name: s.app_name.clone(),
                is_duet: s.is_duet,
            })
            .collect())
    }

    fn mix_sink_present(&mut self, name: &str) -> Result<bool> {
        Ok(self.state.lock().unwrap().mix_sink.as_deref() == Some(name))
    }

    fn create_mix_sink(&mut self, name: &str, _description: &str) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.fail_next_mix_sink {
            state.fail_next_mix_sink = false;
            bail!("simulated mix sink failure");
        }
        if state.mix_sink.is_none() {
            state.mix_sink = Some(name.to_string());
        }
        Ok(())
    }

    fn destroy_mix_sink(&mut self, name: &str) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.mix_sink.as_deref() == Some(name) {
            state.mix_sink = None;
        }
        Ok(())
    }

    fn set_master_volume(&mut self, _sink: &str, volume: u8) -> Result<()> {
        self.state.lock().unwrap().mix_volume = Some(volume);
        Ok(())
    }

    fn mix_volume(&mut self, _sink: &str) -> Result<Option<u8>> {
        Ok(self.state.lock().unwrap().mix_volume)
    }

    fn start_loopback(&mut self, spec: &LoopbackSpec) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        // Replace an existing loopback of the same name.
        if let Some(old) = state.loopbacks.remove(&spec.name) {
            let old_node = format!("output.{}", old.name);
            state
                .streams
                .retain(|s| s.node_name.as_deref() != Some(old_node.as_str()));
        }
        let index = state.next_index();
        let node_name = format!("output.{}", spec.name);
        state.streams.push(MockStream {
            index,
            sink_name: Some(spec.target_sink.clone()),
            node_name: Some(node_name),
            app_name: format!("{} output", spec.name),
            is_duet: true,
            volume: Some(100),
            muted: false,
        });
        state.capture_unlinked.remove(&spec.name);
        state.loopbacks.insert(spec.name.clone(), spec.clone());
        Ok(())
    }

    fn stop_loopback(&mut self, name: &str) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        state.loopbacks.remove(name);
        state.capture_unlinked.remove(name);
        let node_name = format!("output.{name}");
        state
            .streams
            .retain(|s| s.node_name.as_deref() != Some(node_name.as_str()));
        Ok(())
    }

    fn loopback_process_alive(&mut self, name: &str) -> bool {
        self.state.lock().unwrap().loopbacks.contains_key(name)
    }

    fn loopback_capture_linked(&mut self, loopback_name: &str, _mix_sink: &str) -> Result<bool> {
        let state = self.state.lock().unwrap();
        Ok(state.loopbacks.contains_key(loopback_name)
            && !state.capture_unlinked.contains(loopback_name))
    }

    fn set_stream_volume(&mut self, stream_index: u32, volume: u8) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let Some(stream) = state.stream_mut(stream_index) else {
            bail!("no such stream {stream_index}");
        };
        stream.volume = Some(volume.min(100));
        Ok(())
    }

    fn set_stream_mute(&mut self, stream_index: u32, muted: bool) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let Some(stream) = state.stream_mut(stream_index) else {
            bail!("no such stream {stream_index}");
        };
        stream.muted = muted;
        Ok(())
    }

    fn move_stream(&mut self, stream_index: u32, sink: &str) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let Some(stream) = state.stream_mut(stream_index) else {
            bail!("no such stream {stream_index}");
        };
        stream.sink_name = Some(sink.to_string());
        Ok(())
    }

    fn play_file(&mut self, _target_sink: &str, path: &Path) -> Result<()> {
        self.state
            .lock()
            .unwrap()
            .played_files
            .push(path.to_path_buf());
        Ok(())
    }

    fn start_calibration_track(&mut self, _target_sink: &str, path: &Path) -> Result<()> {
        self.state
            .lock()
            .unwrap()
            .played_files
            .push(path.to_path_buf());
        Ok(())
    }

    fn stop_calibration_track(&mut self) {}

    fn cleanup_stale(&mut self) -> Result<Vec<String>> {
        let mut state = self.state.lock().unwrap();
        let mut notes = Vec::new();
        let names: Vec<String> = state.loopbacks.keys().cloned().collect();
        for name in names {
            state.loopbacks.remove(&name);
            let node = format!("output.{name}");
            state
                .streams
                .retain(|s| s.node_name.as_deref() != Some(node.as_str()));
            notes.push(format!("stopped loopback {name}"));
        }
        if state.mix_sink.take().is_some() {
            notes.push("removed `duet_mix` sink".to_string());
        }
        Ok(notes)
    }
}
