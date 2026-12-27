//! The session state machine.
//!
//! `Engine` owns the user's configuration and, when a movie night is active, a
//! live PipeWire session. It is deliberately synchronous and free of UI code:
//! a background worker calls `tick()` periodically and on every change, and
//! the GUI/CLI render snapshots of it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{anyhow, Result};

use crate::audio::{AudioBackend, LoopbackSpec, StreamInfo, MIX_SINK_DESCRIPTION, MIX_SINK_NAME};
use crate::config;
use crate::model::{
    AppConfig, DeviceInfo, DeviceKind, Listener, Profile, MAX_DELAY_MS, MAX_LIP_SYNC_TRIM_MS,
    MAX_LISTENERS,
};
use crate::runtime::{self, SessionRecord};
use crate::tone;

/// How a listener's path is doing right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListenerStatus {
    /// No session is running.
    Stopped,
    /// The session is running, but no headphone is assigned.
    Idle,
    /// A path is being created or is waiting for its stream to appear.
    Connecting,
    /// Audio is flowing through the loopback stream with this index.
    Active { stream_index: u32 },
    /// Waiting for the assigned output device to show up in PipeWire.
    Waiting { reason: String },
    /// Something went wrong for this listener.
    Error { message: String },
}

impl ListenerStatus {
    pub fn is_active(&self) -> bool {
        matches!(self, ListenerStatus::Active { .. })
    }

    /// Short human-readable label for status lines.
    pub fn label(&self) -> String {
        match self {
            ListenerStatus::Stopped => "Stopped".to_string(),
            ListenerStatus::Idle => "No headphone assigned".to_string(),
            ListenerStatus::Connecting => "Connecting…".to_string(),
            ListenerStatus::Active { .. } => "Active".to_string(),
            ListenerStatus::Waiting { reason } => reason.clone(),
            ListenerStatus::Error { message } => message.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ListenerView {
    pub id: String,
    pub name: String,
    pub device: Option<String>,
    pub volume: u8,
    pub muted: bool,
    pub delay_ms: u32,
    pub status: ListenerStatus,
}

#[derive(Debug, Clone, Default)]
pub struct SessionView {
    pub running: bool,
    pub mix_present: bool,
    pub listeners: Vec<ListenerView>,
}

/// Everything a front-end needs to render the current state.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub config: AppConfig,
    pub profile: Profile,
    pub devices: Vec<DeviceInfo>,
    pub default_sink: Option<String>,
    pub session: SessionView,
    pub warnings: Vec<String>,
    pub notice: Option<String>,
    /// Non-Duet apps currently producing audio, with their routing state.
    pub app_streams: Vec<AppStreamView>,
    /// True while the calibration click track is playing into the mix sink.
    pub calibration_playing: bool,
}

/// One app in the per-app routing dialog (aggregated by application name).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppStreamView {
    pub app_name: String,
    /// True when this app is kept out of the Duet mix (plays directly).
    pub excluded: bool,
}

impl Snapshot {
    /// True when a session is running and every assigned listener is active.
    pub fn all_listeners_active(&self) -> bool {
        self.session.running
            && !self.session.listeners.is_empty()
            && self.session.listeners.iter().all(|l| l.status.is_active())
    }

    /// True while at least one path is still connecting, i.e. when the worker
    /// should poll quickly. Missing or disconnected headphones are *not* a
    /// reason to spin: waiting states are picked up by the regular poll.
    pub fn needs_fast_poll(&self) -> bool {
        self.session.running
            && self
                .session
                .listeners
                .iter()
                .any(|l| matches!(l.status, ListenerStatus::Connecting))
    }
}

#[derive(Debug, Default, Clone)]
struct ListenerState {
    loopback_name: Option<String>,
    target_sink: Option<String>,
    delay_ms: u32,
    applied_stream_index: Option<u32>,
    applied_volume: Option<u8>,
    applied_muted: Option<bool>,
    just_restarted: bool,
    restarted_at: Option<Instant>,
    status: Option<ListenerStatus>,
}

impl ListenerState {
    fn reset_applied(&mut self) {
        self.applied_stream_index = None;
        self.applied_volume = None;
        self.applied_muted = None;
    }

    fn status(&self) -> ListenerStatus {
        self.status.clone().unwrap_or(ListenerStatus::Stopped)
    }
}

struct SessionState {
    previous_default: Option<String>,
    take_default: bool,
    master_volume: u8,
    /// Master volume most recently written to the mix sink, if known. `None`
    /// means it must be (re)applied on the next reconcile.
    applied_master: Option<u8>,
    listeners: HashMap<String, ListenerState>,
}

/// The engine. See the module docs for the split of responsibilities.
pub struct Engine {
    backend: Box<dyn AudioBackend>,
    config: AppConfig,
    config_path: Option<PathBuf>,
    runtime_path: Option<PathBuf>,
    devices: Vec<DeviceInfo>,
    default_sink: Option<String>,
    mix_sink_present: bool,
    /// Latest snapshot of non-Duet playback streams (updated while running).
    app_streams: Vec<StreamInfo>,
    /// True while the flash-&-click calibration track is playing.
    calibration_playing: bool,
    session: Option<SessionState>,
    /// Sticky message from the last user action (e.g. a failed start).
    notice: Option<String>,
    /// Transient error from the latest periodic tick; cleared when the next
    /// tick succeeds.
    tick_error: Option<String>,
    config_error: Option<String>,
}

impl Engine {
    pub fn new(
        backend: Box<dyn AudioBackend>,
        mut config: AppConfig,
        config_path: Option<PathBuf>,
        runtime_path: Option<PathBuf>,
    ) -> Self {
        config.normalize();
        Self {
            backend,
            config,
            config_path,
            runtime_path,
            devices: Vec::new(),
            default_sink: None,
            mix_sink_present: false,
            app_streams: Vec::new(),
            calibration_playing: false,
            session: None,
            notice: None,
            tick_error: None,
            config_error: None,
        }
    }

    // ------------------------------------------------------------------
    // Snapshots
    // ------------------------------------------------------------------

    pub fn snapshot(&self) -> Snapshot {
        let profile = self.config.active_profile().clone();
        let running = self.session.is_some();
        let mut warnings = Vec::new();
        let mut listener_views = Vec::new();
        let mut seen_devices: HashMap<&str, &str> = HashMap::new();

        for listener in &profile.listeners {
            let status = self
                .session
                .as_ref()
                .and_then(|s| s.listeners.get(&listener.id))
                .map(ListenerState::status)
                .unwrap_or(ListenerStatus::Stopped);

            if running {
                match listener.device.as_deref() {
                    None => warnings.push(format!("{} has no headphone assigned.", listener.name)),
                    Some(device) => {
                        if let Some(previous) = seen_devices.get(device) {
                            warnings.push(format!(
                                "{} and {} are both using the same output device.",
                                previous, listener.name
                            ));
                        } else {
                            seen_devices.insert(device, &listener.name);
                        }
                        match self.devices.iter().find(|d| d.sink_name == device) {
                            Some(dev) => warnings.extend(dev.warnings()),
                            None => warnings.push(format!(
                                "Waiting for {}'s headphones to connect.",
                                listener.name
                            )),
                        }
                    }
                }
                if let ListenerStatus::Error { message } = &status {
                    warnings.push(format!("{}: {}", listener.name, message));
                }
            }

            listener_views.push(ListenerView {
                id: listener.id.clone(),
                name: listener.name.clone(),
                device: listener.device.clone(),
                volume: listener.volume,
                muted: listener.muted,
                delay_ms: listener.delay_ms,
                status,
            });
        }

        if let Some(session) = &self.session {
            if session.take_default && self.default_sink.as_deref() != Some(MIX_SINK_NAME) {
                warnings.push(
                    "Duet is no longer the default output — new apps will not play through the session."
                        .to_string(),
                );
            }
        }

        let mut app_names: Vec<String> = Vec::new();
        for stream in &self.app_streams {
            let name = stream.app_name.trim().to_string();
            if !name.is_empty()
                && !app_names
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(&name))
            {
                app_names.push(name);
            }
        }
        app_names.sort_by_key(|name| name.to_ascii_lowercase());
        let app_streams = app_names
            .into_iter()
            .map(|app_name| AppStreamView {
                excluded: profile
                    .excluded_apps
                    .iter()
                    .any(|excluded| excluded.eq_ignore_ascii_case(&app_name)),
                app_name,
            })
            .collect();

        Snapshot {
            config: self.config.clone(),
            profile,
            devices: self.devices.clone(),
            default_sink: self.default_sink.clone(),
            session: SessionView {
                running,
                mix_present: self.mix_sink_present,
                listeners: listener_views,
            },
            warnings,
            notice: self
                .notice
                .clone()
                .or_else(|| self.tick_error.clone())
                .or_else(|| self.config_error.clone()),
            app_streams,
            calibration_playing: self.calibration_playing,
        }
    }

    pub fn is_running(&self) -> bool {
        self.session.is_some()
    }

    /// False for throwaway engines (demo mode, tests without paths) that must
    /// not touch real user files such as the login autostart entry.
    pub fn has_config_path(&self) -> bool {
        self.config_path.is_some()
    }

    /// Attach a user-facing message to snapshots until the next user action
    /// (used by the worker for command errors such as a failed `start`).
    pub fn report(&mut self, message: impl Into<String>) {
        self.notice = Some(message.into());
    }

    /// Dismiss the sticky message; called by the worker before a new command.
    pub fn clear_notice(&mut self) {
        self.notice = None;
    }

    // ------------------------------------------------------------------
    // Periodic reconciliation
    // ------------------------------------------------------------------

    /// Refresh device state and make sure the running session is healthy.
    /// Cheap enough to call every ~1.5 s; also called after every change.
    pub fn tick(&mut self) {
        self.tick_error = None;
        if let Err(err) = self.tick_inner() {
            self.tick_error = Some(format!("{err:#}"));
        }
    }

    fn tick_inner(&mut self) -> Result<()> {
        self.devices = self.backend.list_devices()?;
        self.default_sink = self.backend.default_sink()?;
        self.mix_sink_present = self.backend.mix_sink_present(MIX_SINK_NAME)?;

        let Some(mut session) = self.session.take() else {
            self.app_streams.clear();
            return Ok(());
        };
        let result = self.reconcile(&mut session);
        self.session = Some(session);
        result
    }

    fn reconcile(&mut self, session: &mut SessionState) -> Result<()> {
        let profile = self.config.active_profile().clone();
        session.master_volume = profile.master_volume;

        if !self.mix_sink_present {
            // PipeWire may have restarted or the sink was removed externally.
            self.backend
                .create_mix_sink(MIX_SINK_NAME, MIX_SINK_DESCRIPTION)?;
            self.mix_sink_present = true;
            if session.take_default {
                self.backend.set_default_sink(MIX_SINK_NAME)?;
                self.default_sink = Some(MIX_SINK_NAME.to_string());
            }
            session.applied_master = None;
            for state in session.listeners.values_mut() {
                state.reset_applied();
            }
        }

        // Apply the master volume when it was changed in the UI/profile, or
        // after the mix sink was recreated.
        if session.applied_master != Some(session.master_volume) {
            self.backend
                .set_master_volume(MIX_SINK_NAME, session.master_volume)?;
            session.applied_master = Some(session.master_volume);
        } else if let Ok(Some(actual)) = self.backend.mix_volume(MIX_SINK_NAME) {
            // Follow external volume changes (hardware media keys change the
            // default sink, which is our mix sink while the session runs).
            // A one-percent difference is ignored to avoid fighting rounding.
            let diff = (actual as i16 - session.master_volume as i16).abs();
            if diff >= 2 {
                session.master_volume = actual;
                session.applied_master = Some(actual);
                self.config.active_profile_mut().master_volume = actual;
                self.persist();
                let record = self.build_record(session);
                self.save_record(record);
            }
        }

        let streams = self.backend.list_streams()?;
        self.app_streams = streams
            .iter()
            .filter(|stream| !stream.is_duet)
            .cloned()
            .collect();

        // Keep apps the user excluded out of the Duet mix (move them straight
        // to the output Duet took over, or the fallback output).
        if !profile.excluded_apps.is_empty() {
            if let Some(outside) = self.outside_target(session) {
                let to_move: Vec<u32> = streams
                    .iter()
                    .filter(|stream| {
                        !stream.is_duet
                            && stream.sink_name.as_deref() == Some(MIX_SINK_NAME)
                            && profile
                                .excluded_apps
                                .iter()
                                .any(|app| app.eq_ignore_ascii_case(stream.app_name.trim()))
                    })
                    .map(|stream| stream.index)
                    .collect();
                for index in to_move {
                    let _ = self.backend.move_stream(index, &outside);
                }
            }
        }

        // Forget listeners that were removed from the profile.
        let active_ids: Vec<String> = profile.listeners.iter().map(|l| l.id.clone()).collect();
        session.listeners.retain(|id, st| {
            let keep = active_ids.contains(id);
            if !keep {
                if let Some(name) = &st.loopback_name {
                    let _ = self.backend.stop_loopback(name);
                }
            }
            keep
        });

        let mut errors = Vec::new();
        for listener in &profile.listeners {
            let state = session
                .listeners
                .entry(listener.id.clone())
                .or_insert_with(|| ListenerState {
                    loopback_name: Some(listener.loopback_name()),
                    ..Default::default()
                });
            if let Err(err) =
                reconcile_listener(&mut *self.backend, listener, state, &self.devices, &streams)
            {
                state.status = Some(ListenerStatus::Error {
                    message: first_line(&format!("{err:#}")),
                });
                errors.push(format!("{}: {err:#}", listener.name));
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(anyhow!(errors.join("; ")))
        }
    }

    // ------------------------------------------------------------------
    // Session lifecycle
    // ------------------------------------------------------------------

    /// Begin a session for the active profile.
    pub fn start(&mut self) -> Result<()> {
        if self.session.is_some() {
            return Ok(());
        }
        self.notice = None;
        self.config.normalize();

        // Handle leftovers of a previous crashed session, and refuse to stomp
        // on a session owned by another live Duet process.
        if let Some(path) = self.runtime_path.clone() {
            if let Some(record) = runtime::load_record_from(&path) {
                let owned_by_us = record.owner_pid == std::process::id();
                let owner_alive = record.owner_pid != 0
                    && runtime::pid_alive(record.owner_pid)
                    && runtime::pid_is_duet(record.owner_pid);
                if !owned_by_us && owner_alive {
                    return Err(anyhow!(
                        "a Duet session is already running (pid {}); stop it first",
                        record.owner_pid
                    ));
                }
                let _ = stop_external(&mut *self.backend, Some(record));
                runtime::clear_record_at(&path);
            } else {
                // No record, but maybe orphaned objects from an older run.
                let _ = self.backend.cleanup_stale();
            }
        } else {
            let _ = self.backend.cleanup_stale();
        }

        // Refresh the view after cleanup so previous_default is meaningful.
        self.devices = self.backend.list_devices()?;
        self.auto_assign_initial_devices();
        self.default_sink = self.backend.default_sink()?;
        let existing_default = self
            .default_sink
            .clone()
            .filter(|d| d != MIX_SINK_NAME && !d.is_empty());
        let profile = self.config.active_profile().clone();

        // Refuse to start a session that nobody could hear: taking over the
        // default output with no connected headphone would just swallow all
        // system audio into a mix sink with nowhere to go.
        let any_ready = profile.listeners.iter().any(|listener| {
            listener
                .device
                .as_deref()
                .map(|device| self.devices.iter().any(|d| d.sink_name == device))
                .unwrap_or(false)
        });
        if !any_ready {
            return Err(anyhow!(
                "no headphones are connected — connect a headphone or pick one in the listener card, then press Start Movie Night"
            ));
        }

        self.backend
            .create_mix_sink(MIX_SINK_NAME, MIX_SINK_DESCRIPTION)?;
        self.mix_sink_present = true;

        let start_result = (|| -> Result<()> {
            if profile.use_as_default_sink {
                self.backend.set_default_sink(MIX_SINK_NAME)?;
                // Adopt whatever is already playing so the movie follows us —
                // except apps the user explicitly excluded from the Duet mix.
                let streams = self.backend.list_streams()?;
                for stream in streams.iter().filter(|s| {
                    !s.is_duet
                        && s.sink_name.as_deref() != Some(MIX_SINK_NAME)
                        && !profile
                            .excluded_apps
                            .iter()
                            .any(|app| app.eq_ignore_ascii_case(s.app_name.trim()))
                }) {
                    // A stream that refuses to move is not fatal.
                    let _ = self.backend.move_stream(stream.index, MIX_SINK_NAME);
                }
            }
            Ok(())
        })();

        if let Err(err) = start_result {
            // Hand back any streams we already adopted before tearing down.
            if let Some(prev) = &existing_default {
                if let Ok(streams) = self.backend.list_streams() {
                    for stream in streams
                        .iter()
                        .filter(|s| !s.is_duet && s.sink_name.as_deref() == Some(MIX_SINK_NAME))
                    {
                        let _ = self.backend.move_stream(stream.index, prev);
                    }
                }
                let _ = self.backend.set_default_sink(prev);
            }
            let _ = self.backend.destroy_mix_sink(MIX_SINK_NAME);
            self.mix_sink_present = false;
            return Err(err);
        }

        let listeners = profile
            .listeners
            .iter()
            .map(|l| {
                (
                    l.id.clone(),
                    ListenerState {
                        loopback_name: Some(l.loopback_name()),
                        ..Default::default()
                    },
                )
            })
            .collect();

        self.session = Some(SessionState {
            previous_default: existing_default,
            take_default: profile.use_as_default_sink,
            master_volume: profile.master_volume,
            applied_master: None,
            listeners,
        });

        self.write_record();
        self.tick();
        // Errors during the first tick end up in `notice` and snapshot
        // warnings, while the session itself stays up and keeps retrying.
        Ok(())
    }

    /// On a fresh profile with no headphone chosen yet, pick the connected
    /// Bluetooth outputs so the first click on "Start Movie Night" just works.
    /// Wired outputs are never auto-picked: an ALSA "analog" sink may be a
    /// speaker, and nobody wants the movie to start blasting from the desk.
    /// Only applies when every listener is unassigned, never overriding a
    /// deliberate choice.
    fn auto_assign_initial_devices(&mut self) {
        if !self
            .config
            .active_profile()
            .listeners
            .iter()
            .all(|l| l.device.is_none())
        {
            return;
        }
        let mut candidates: Vec<String> = Vec::new();
        for device in self
            .devices
            .iter()
            .filter(|d| d.kind == DeviceKind::Bluetooth)
        {
            if !candidates.contains(&device.sink_name) {
                candidates.push(device.sink_name.clone());
            }
        }
        if candidates.is_empty() {
            return;
        }
        let mut changed = false;
        for (index, listener) in self
            .config
            .active_profile_mut()
            .listeners
            .iter_mut()
            .enumerate()
        {
            if let Some(choice) = candidates.get(index) {
                listener.device = Some(choice.clone());
                changed = true;
            }
        }
        if changed {
            self.persist();
        }
    }

    /// End the session, restoring the previous default sink and streams.
    pub fn stop(&mut self) -> Result<()> {
        self.stop_calibration_tone();
        let Some(mut session) = self.session.take() else {
            return Ok(());
        };
        let mut errors: Vec<String> = Vec::new();

        // Stop every loopback (by recorded state and by profile, in case a
        // state entry was never created).
        for (id, state) in session.listeners.iter_mut() {
            let name = state
                .loopback_name
                .clone()
                .unwrap_or_else(|| format!("duet_{id}"));
            if let Err(err) = self.backend.stop_loopback(&name) {
                errors.push(format!("{err:#}"));
            }
        }
        for listener in &self.config.active_profile().listeners {
            if !session.listeners.contains_key(&listener.id) {
                let _ = self.backend.stop_loopback(&listener.loopback_name());
            }
        }

        let devices = self.backend.list_devices().unwrap_or_default();
        let current_default = self.backend.default_sink().unwrap_or(None);
        // If the user picked another default output while the session was
        // running, respect it: that is where streams should land too. Only
        // when Duet is still the default do we restore the saved output.
        let target = current_default
            .clone()
            .filter(|d| d != MIX_SINK_NAME && devices.iter().any(|dev| &dev.sink_name == d))
            .or_else(|| {
                session
                    .previous_default
                    .clone()
                    .filter(|p| p != MIX_SINK_NAME && devices.iter().any(|d| &d.sink_name == p))
            })
            .or_else(|| fallback_default(&devices));

        if let Ok(streams) = self.backend.list_streams() {
            for stream in streams
                .iter()
                .filter(|s| !s.is_duet && s.sink_name.as_deref() == Some(MIX_SINK_NAME))
            {
                if let Some(target) = &target {
                    let _ = self.backend.move_stream(stream.index, target);
                }
            }
        }
        if current_default.as_deref() == Some(MIX_SINK_NAME) {
            if let Some(target) = &target {
                if let Err(err) = self.backend.set_default_sink(target) {
                    errors.push(format!("{err:#}"));
                }
            }
        }
        if let Err(err) = self.backend.destroy_mix_sink(MIX_SINK_NAME) {
            errors.push(format!("{err:#}"));
        }
        self.clear_record();
        self.tick();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(anyhow!(errors.join("; ")))
        }
    }

    // ------------------------------------------------------------------
    // Editing the active profile
    // ------------------------------------------------------------------

    fn after_change(&mut self) {
        self.persist();
        self.write_record();
        self.tick();
    }

    fn persist(&mut self) {
        let Some(path) = self.config_path.clone() else {
            return;
        };
        match config::save_to(&path, &self.config) {
            Ok(()) => self.config_error = None,
            Err(err) => self.config_error = Some(format!("Could not save settings: {err:#}")),
        }
    }

    fn build_record(&self, session: &SessionState) -> SessionRecord {
        SessionRecord::build(
            MIX_SINK_NAME,
            session.previous_default.clone(),
            session.take_default,
            self.config.active_profile().master_volume,
            &self.config.active_profile().listeners,
        )
    }

    fn save_record(&mut self, record: SessionRecord) {
        let Some(path) = self.runtime_path.clone() else {
            return;
        };
        if let Err(err) = runtime::save_record_to(&path, &record) {
            self.config_error = Some(format!("Could not save session state: {err:#}"));
        }
    }

    fn write_record(&mut self) {
        let Some(session) = &self.session else {
            return;
        };
        let record = self.build_record(session);
        self.save_record(record);
    }

    fn clear_record(&mut self) {
        if let Some(path) = &self.runtime_path {
            runtime::clear_record_at(path);
        }
    }

    fn listener_mut(&mut self, id: &str) -> Option<&mut Listener> {
        self.config
            .active_profile_mut()
            .listeners
            .iter_mut()
            .find(|l| l.id == id)
    }

    pub fn set_listener_device(&mut self, id: &str, device: Option<String>) {
        if let Some(listener) = self.listener_mut(id) {
            listener.device = device.filter(|d| !d.is_empty());
            self.after_change();
        }
    }

    pub fn set_listener_volume(&mut self, id: &str, volume: u8) {
        let volume = volume.min(100);
        let Some(listener) = self.listener_mut(id) else {
            return;
        };
        if listener.volume == volume {
            return;
        }
        listener.volume = volume;

        // Fast path while a session is live: change just this stream instead of
        // re-scanning the whole graph on every slider step. Fall back to the
        // regular reconcile if the stream is gone or the call fails.
        let applied = if let Some(session) = self.session.as_mut() {
            if let Some(state) = session.listeners.get_mut(id) {
                if let Some(index) = state.applied_stream_index {
                    match self.backend.set_stream_volume(index, volume) {
                        Ok(()) => {
                            state.applied_volume = Some(volume);
                            true
                        }
                        Err(_) => {
                            state.reset_applied();
                            false
                        }
                    }
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };

        if applied {
            self.persist();
            self.write_record();
        } else {
            self.after_change();
        }
    }

    pub fn set_listener_muted(&mut self, id: &str, muted: bool) {
        let Some(listener) = self.listener_mut(id) else {
            return;
        };
        if listener.muted == muted {
            return;
        }
        listener.muted = muted;

        let applied = if let Some(session) = self.session.as_mut() {
            if let Some(state) = session.listeners.get_mut(id) {
                if let Some(index) = state.applied_stream_index {
                    match self.backend.set_stream_mute(index, muted) {
                        Ok(()) => {
                            state.applied_muted = Some(muted);
                            true
                        }
                        Err(_) => {
                            state.reset_applied();
                            false
                        }
                    }
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };

        if applied {
            self.persist();
            self.write_record();
        } else {
            self.after_change();
        }
    }

    pub fn set_listener_delay(&mut self, id: &str, delay_ms: u32) {
        if let Some(listener) = self.listener_mut(id) {
            let delay_ms = delay_ms.min(MAX_DELAY_MS);
            if listener.delay_ms != delay_ms {
                listener.delay_ms = delay_ms;
                self.after_change();
            }
        }
    }

    pub fn rename_listener(&mut self, id: &str, name: &str) {
        let cleaned = crate::model::clean_name(name, "");
        if cleaned.is_empty() {
            return;
        }
        if let Some(listener) = self.listener_mut(id) {
            if listener.name != cleaned {
                listener.name = cleaned;
                self.after_change();
            }
        }
    }

    /// Add another listener card to the active profile (up to
    /// [`MAX_LISTENERS`]). The new listener gets the next free letter id/name
    /// and, when a spare Bluetooth headphone is connected, is assigned to it
    /// automatically. If a session is live its path is created on the next
    /// reconcile; otherwise it waits for the next start.
    pub fn add_listener(&mut self) -> bool {
        if self.config.active_profile().listeners.len() >= MAX_LISTENERS {
            return false;
        }
        // Refresh devices so a headphone connected since the last tick can be
        // picked up for the new listener.
        if let Ok(devices) = self.backend.list_devices() {
            self.devices = devices;
        }
        let assigned: Vec<String> = self
            .config
            .active_profile()
            .listeners
            .iter()
            .filter_map(|listener| listener.device.clone())
            .collect();
        let auto_device = self
            .devices
            .iter()
            .find(|device| {
                device.kind == DeviceKind::Bluetooth && !assigned.contains(&device.sink_name)
            })
            .map(|device| device.sink_name.clone());

        let profile = self.config.active_profile_mut();
        let id = next_listener_id(&profile.listeners);
        let index = profile.listeners.len();
        let default_name = if id.len() == 1 && id.as_bytes()[0].is_ascii_lowercase() {
            format!("Listener {}", id.to_ascii_uppercase())
        } else {
            format!("Listener {}", index + 1)
        };
        let mut listener = Listener::new(&id, &default_name);
        listener.device = auto_device;
        profile.listeners.push(listener);
        self.after_change();
        true
    }

    /// Remove a listener from the active profile. At least one listener must
    /// remain. If a session is live, that listener's loopback is stopped
    /// immediately and the session keeps running for everyone else.
    pub fn remove_listener(&mut self, id: &str) -> bool {
        if self.config.active_profile().listeners.len() <= 1 {
            return false;
        }
        let listeners = &mut self.config.active_profile_mut().listeners;
        let Some(index) = listeners.iter().position(|listener| listener.id == id) else {
            return false;
        };
        listeners.remove(index);

        if let Some(session) = self.session.as_mut() {
            if let Some(state) = session.listeners.remove(id) {
                let name = state.loopback_name.unwrap_or_else(|| format!("duet_{id}"));
                let _ = self.backend.stop_loopback(&name);
            }
        }
        self.after_change();
        true
    }

    pub fn set_master_volume(&mut self, volume: u8) {
        let volume = volume.min(100);
        if self.config.active_profile().master_volume == volume {
            return;
        }
        self.config.active_profile_mut().master_volume = volume;
        if let Some(session) = self.session.as_mut() {
            session.master_volume = volume;
        }
        self.after_change();
    }

    // ------------------------------------------------------------------
    // Profiles
    // ------------------------------------------------------------------

    pub fn set_profile(&mut self, id: &str) {
        if self.config.active_profile == id || !self.config.profiles.iter().any(|p| p.id == id) {
            return;
        }
        self.config.active_profile = id.to_string();
        let profile = self.config.active_profile().clone();
        if let Some(session) = self.session.as_mut() {
            session.master_volume = profile.master_volume;
        }
        self.after_change();
    }

    /// Create a new profile from the current settings and make it active.
    pub fn add_profile(&mut self, name: &str) -> String {
        let name = crate::model::clean_name(name, "New Profile");
        let base = slugify(&name);
        let mut id = base.clone();
        let mut n = 2;
        while self.config.profiles.iter().any(|p| p.id == id) {
            id = format!("{base}-{n}");
            n += 1;
        }
        let current = self.config.active_profile().clone();
        let mut profile = Profile::new(&id, &name);
        profile.listeners = current.listeners;
        profile.master_volume = current.master_volume;
        profile.use_as_default_sink = current.use_as_default_sink;
        self.config.profiles.push(profile);
        self.config.active_profile = id.clone();
        if let Some(session) = self.session.as_mut() {
            session.master_volume = self.config.active_profile().master_volume;
        }
        self.after_change();
        id
    }

    pub fn rename_profile(&mut self, id: &str, name: &str) {
        let cleaned = crate::model::clean_name(name, "");
        if cleaned.is_empty() {
            return;
        }
        if let Some(profile) = self.config.profiles.iter_mut().find(|p| p.id == id) {
            if profile.name != cleaned {
                profile.name = cleaned;
                self.after_change();
            }
        }
    }

    /// Delete a profile. The last remaining profile cannot be deleted.
    /// Returns true when a profile was removed.
    pub fn delete_profile(&mut self, id: &str) -> bool {
        if self.config.profiles.len() <= 1 {
            return false;
        }
        let Some(index) = self.config.profiles.iter().position(|p| p.id == id) else {
            return false;
        };
        self.config.profiles.remove(index);
        if self.config.active_profile == id {
            self.config.active_profile = self.config.profiles[0].id.clone();
            let profile = self.config.active_profile().clone();
            if let Some(session) = self.session.as_mut() {
                session.master_volume = profile.master_volume;
            }
        }
        self.after_change();
        true
    }

    /// Update the app-level hands-off settings and save them. No-op when the
    /// settings did not actually change.
    pub fn set_hands_off(&mut self, update: impl FnOnce(&mut crate::model::HandsOffSettings)) {
        let before = self.config.hands_off;
        update(&mut self.config.hands_off);
        if self.config.hands_off != before {
            self.after_change();
        }
    }

    /// Nudge the active profile's lip-sync fine tuning by `delta_ms`.
    /// Positive values advance audio further (earlier), negative values delay it.
    pub fn adjust_lip_sync_trim(&mut self, delta_ms: i32) {
        let current = self.config.active_profile().lip_sync_trim_ms;
        let next = (current + delta_ms).clamp(-MAX_LIP_SYNC_TRIM_MS, MAX_LIP_SYNC_TRIM_MS);
        if next != current {
            self.config.active_profile_mut().lip_sync_trim_ms = next;
            self.persist();
        }
    }

    /// Final output for streams that should bypass the Duet mix: the output
    /// Duet took over at start, or a sensible fallback.
    fn outside_target(&self, session: &SessionState) -> Option<String> {
        session
            .previous_default
            .clone()
            .filter(|sink| {
                sink != MIX_SINK_NAME && self.devices.iter().any(|device| &device.sink_name == sink)
            })
            .or_else(|| fallback_default(&self.devices))
    }

    /// Include or exclude an application (by PipeWire application name) from
    /// the Duet mix. Excluded apps play directly to the output Duet took over
    /// instead of through all headphones. The rule is saved in the profile
    /// and applied to currently playing streams immediately.
    pub fn set_app_included(&mut self, app_name: &str, included: bool) {
        let app = app_name.trim();
        if app.is_empty() {
            return;
        }
        {
            let profile = self.config.active_profile_mut();
            profile
                .excluded_apps
                .retain(|excluded| !excluded.eq_ignore_ascii_case(app));
            if !included {
                profile.excluded_apps.push(app.to_string());
            }
        }
        self.persist();

        if let Some(session) = self.session.as_ref() {
            let outside = self.outside_target(session);
            if let Ok(streams) = self.backend.list_streams() {
                let matching: Vec<StreamInfo> = streams
                    .iter()
                    .filter(|stream| {
                        !stream.is_duet && stream.app_name.trim().eq_ignore_ascii_case(app)
                    })
                    .cloned()
                    .collect();
                for stream in matching {
                    if included {
                        if stream.sink_name.as_deref() != Some(MIX_SINK_NAME) {
                            let _ = self.backend.move_stream(stream.index, MIX_SINK_NAME);
                        }
                    } else if stream.sink_name.as_deref() == Some(MIX_SINK_NAME) {
                        if let Some(outside) = &outside {
                            let _ = self.backend.move_stream(stream.index, outside);
                        }
                    }
                }
            }
        }
        self.tick();
    }

    /// Restart every loopback of the running session. Useful if audio ever
    /// drifts or a path gets stuck; no-op when no session is running.
    pub fn resync(&mut self) -> Result<()> {
        if self.session.is_none() {
            return Ok(());
        }
        if let Some(session) = self.session.as_mut() {
            for (id, state) in session.listeners.iter_mut() {
                let name = state
                    .loopback_name
                    .clone()
                    .unwrap_or_else(|| format!("duet_{id}"));
                let _ = self.backend.stop_loopback(&name);
                state.target_sink = None;
                state.delay_ms = 0;
                state.reset_applied();
                state.just_restarted = false;
                state.restarted_at = None;
                state.status = Some(ListenerStatus::Connecting);
            }
        }
        self.after_change();
        Ok(())
    }

    // ------------------------------------------------------------------
    // Sound check
    // ------------------------------------------------------------------

    /// Play the sync test tone through the active session.
    pub fn play_test_tone(&mut self) -> Result<()> {
        if self.session.is_none() {
            return Err(anyhow!("start Movie Night before playing the test tone"));
        }
        if !self.mix_sink_present {
            return Err(anyhow!("the Duet mix sink is not available right now"));
        }
        self.stop_calibration_tone();
        let path = config::cache_dir().join("test-tone.wav");
        tone::write_test_tone(&path)?;
        self.backend.play_file(MIX_SINK_NAME, &path)
    }

    /// Start the flash-&-click calibration click track through the running
    /// session's mix sink. The wizard starts a session first if needed.
    pub fn start_calibration_tone(&mut self) -> Result<()> {
        let path = config::cache_dir().join("calibration-track.wav");
        self.start_calibration_tone_from(path)
    }

    fn start_calibration_tone_from(&mut self, path: PathBuf) -> Result<()> {
        if self.session.is_none() {
            return Err(anyhow!(
                "start Movie Night before playing the calibration sound"
            ));
        }
        if !self.mix_sink_present {
            return Err(anyhow!("the Duet mix sink is not available right now"));
        }
        tone::write_calibration_track(&path)?;
        self.backend.start_calibration_track(MIX_SINK_NAME, &path)?;
        self.calibration_playing = true;
        Ok(())
    }

    /// Stop the calibration click track if it is playing.
    pub fn stop_calibration_tone(&mut self) {
        if self.calibration_playing {
            self.backend.stop_calibration_track();
            self.calibration_playing = false;
        }
    }
}

/// Restore the system and remove Duet objects when no engine owns the session
/// (used for crash cleanup and `duet stop`). Returns human-readable notes.
pub fn stop_external(
    backend: &mut dyn AudioBackend,
    record: Option<SessionRecord>,
) -> Result<Vec<String>> {
    let mut notes = Vec::new();
    let devices = backend.list_devices().unwrap_or_default();
    let current_default = backend.default_sink().ok().flatten();

    let target = current_default
        .clone()
        .filter(|d| d != MIX_SINK_NAME && devices.iter().any(|dev| &dev.sink_name == d))
        .or_else(|| {
            record
                .as_ref()
                .and_then(|r| r.previous_default.clone())
                .filter(|p| p != MIX_SINK_NAME && devices.iter().any(|d| &d.sink_name == p))
        })
        .or_else(|| fallback_default(&devices));

    if let Ok(streams) = backend.list_streams() {
        for stream in streams
            .iter()
            .filter(|s| !s.is_duet && s.sink_name.as_deref() == Some(MIX_SINK_NAME))
        {
            if let Some(target) = &target {
                if backend.move_stream(stream.index, target).is_ok() {
                    notes.push(format!("moved `{}` to {target}", stream.app_name));
                }
            }
        }
    }
    if current_default.as_deref() == Some(MIX_SINK_NAME) {
        if let Some(target) = &target {
            if backend.set_default_sink(target).is_ok() {
                notes.push(format!("restored default output to {target}"));
            }
        }
    }
    match backend.cleanup_stale() {
        Ok(mut cleaned) => notes.append(&mut cleaned),
        Err(err) => notes.push(format!("cleanup warning: {err:#}")),
    }
    Ok(notes)
}

/// Next free short listener id: `c`, `d`, … after the built-in `a`/`b`,
/// falling back to `l<n>` when all single letters are taken.
fn next_listener_id(listeners: &[Listener]) -> String {
    for letter in b'a'..=b'z' {
        let candidate = (letter as char).to_string();
        if !listeners.iter().any(|listener| listener.id == candidate) {
            return candidate;
        }
    }
    let mut number = listeners.len() + 1;
    loop {
        let candidate = format!("l{number}");
        if !listeners.iter().any(|listener| listener.id == candidate) {
            return candidate;
        }
        number += 1;
    }
}

/// Pick a sensible fallback default output: prefer wired analog audio, then
/// any wired output, then whatever is listed first.
pub fn fallback_default(devices: &[DeviceInfo]) -> Option<String> {
    devices
        .iter()
        .find(|d| d.kind == DeviceKind::Wired && d.sink_name.contains("analog"))
        .or_else(|| devices.iter().find(|d| d.kind == DeviceKind::Wired))
        .or_else(|| devices.first())
        .map(|d| d.sink_name.clone())
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or(text).to_string()
}

/// Turn a human name into a stable profile id.
pub fn slugify(name: &str) -> String {
    let mut result = String::new();
    let mut last_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            result.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !result.is_empty() && !last_dash {
            result.push('-');
            last_dash = true;
        }
    }
    while result.ends_with('-') {
        result.pop();
    }
    if result.is_empty() {
        "profile".to_string()
    } else {
        result
    }
}

/// Reconcile one listener against the desired state. Free function so that the
/// borrow checker has an easy time and the logic stays focused.
fn reconcile_listener(
    backend: &mut dyn AudioBackend,
    listener: &Listener,
    state: &mut ListenerState,
    devices: &[DeviceInfo],
    streams: &[StreamInfo],
) -> Result<()> {
    let loopback = listener.loopback_name();
    state.loopback_name = Some(loopback.clone());

    // 1. No headphone assigned.
    let Some(device_name) = listener.device.as_deref() else {
        stop_listener(backend, state, &loopback)?;
        state.target_sink = None;
        state.delay_ms = 0;
        state.status = Some(ListenerStatus::Idle);
        return Ok(());
    };

    // 2. Assigned headphone is not connected right now.
    if !devices.iter().any(|d| d.sink_name == device_name) {
        stop_listener(backend, state, &loopback)?;
        state.target_sink = None;
        state.delay_ms = 0;
        state.status = Some(ListenerStatus::Waiting {
            reason: "Waiting for headphones to connect".to_string(),
        });
        return Ok(());
    }

    // 3. (Re)create the loopback when its spec changed or the process died.
    let alive = backend.loopback_process_alive(&loopback);
    let spec_changed =
        state.target_sink.as_deref() != Some(device_name) || state.delay_ms != listener.delay_ms;
    if spec_changed || !alive {
        spawn_and_finish(backend, listener, state, device_name)?;
        return Ok(());
    }

    // 4. Make sure the playback stream exists and is linked to the right sink.
    let expected_node = format!("output.{loopback}");
    let stream = streams
        .iter()
        .find(|s| s.node_name.as_deref() == Some(expected_node.as_str()));

    match stream {
        Some(stream) if stream.sink_name.as_deref() == Some(device_name) => {
            // (Re)apply volume and mute whenever the stream or settings change.
            if state.applied_stream_index != Some(stream.index)
                || state.applied_volume != Some(listener.volume)
                || state.applied_muted != Some(listener.muted)
            {
                apply_stream_settings(backend, listener, state, stream.index)?;
            }
            // The capture side must feed from the Duet mix monitor. If it was
            // linked to another source, self-heal by recreating the loopback.
            if backend.loopback_capture_linked(&loopback, MIX_SINK_NAME)? {
                state.just_restarted = false;
                state.restarted_at = None;
                state.status = Some(ListenerStatus::Active {
                    stream_index: stream.index,
                });
                Ok(())
            } else {
                let settled = state
                    .restarted_at
                    .map(|t| t.elapsed().as_millis() < 1500)
                    .unwrap_or(false);
                if state.just_restarted && settled {
                    state.status = Some(ListenerStatus::Connecting);
                    Ok(())
                } else {
                    spawn_and_finish(backend, listener, state, device_name)
                }
            }
        }
        Some(_wrong_sink) => {
            // Stream exists but is not on the intended sink. Give a freshly
            // spawned loopback a moment to settle, otherwise recreate it.
            let settled = state
                .restarted_at
                .map(|t| t.elapsed().as_millis() < 1500)
                .unwrap_or(false);
            if state.just_restarted && settled {
                state.status = Some(ListenerStatus::Connecting);
                Ok(())
            } else {
                spawn_and_finish(backend, listener, state, device_name)
            }
        }
        None => {
            // Stream has not appeared yet, or the loopback lost it.
            let stuck = state
                .restarted_at
                .map(|t| t.elapsed().as_secs_f32() > 4.0)
                .unwrap_or(true);
            if state.just_restarted && !stuck {
                state.status = Some(ListenerStatus::Connecting);
                Ok(())
            } else {
                spawn_and_finish(backend, listener, state, device_name)
            }
        }
    }
}

fn spawn_listener(
    backend: &mut dyn AudioBackend,
    listener: &Listener,
    state: &mut ListenerState,
    device_name: &str,
) -> Result<()> {
    let loopback = listener.loopback_name();
    let spec = LoopbackSpec {
        name: loopback.clone(),
        source_sink: MIX_SINK_NAME.to_string(),
        target_sink: device_name.to_string(),
        delay_ms: listener.delay_ms,
    };
    if let Err(err) = backend.start_loopback(&spec) {
        state.target_sink = None;
        state.delay_ms = 0;
        state.status = Some(ListenerStatus::Error {
            message: first_line(&format!("{err:#}")),
        });
        return Err(err);
    }
    state.target_sink = Some(device_name.to_string());
    state.delay_ms = listener.delay_ms;
    state.just_restarted = true;
    state.restarted_at = Some(Instant::now());
    state.reset_applied();
    state.status = Some(ListenerStatus::Connecting);
    Ok(())
}

/// Spawn the loopback and give PipeWire a short moment to create its playback
/// stream, applying volume and mute as soon as it exists. This keeps the
/// window in which a fresh stream might still run at its default 100% volume
/// as short as possible when a movie is already playing.
fn spawn_and_finish(
    backend: &mut dyn AudioBackend,
    listener: &Listener,
    state: &mut ListenerState,
    device_name: &str,
) -> Result<()> {
    spawn_listener(backend, listener, state, device_name)?;
    let loopback = listener.loopback_name();
    let expected = format!("output.{loopback}");
    let deadline = Instant::now() + std::time::Duration::from_millis(400);
    loop {
        if let Ok(streams) = backend.list_streams() {
            if let Some(stream) = streams.iter().find(|stream| {
                stream.node_name.as_deref() == Some(expected.as_str())
                    && stream.sink_name.as_deref() == Some(device_name)
            }) {
                let settings_current = state.applied_stream_index == Some(stream.index)
                    && state.applied_volume == Some(listener.volume)
                    && state.applied_muted == Some(listener.muted);
                if !settings_current
                    && apply_stream_settings(backend, listener, state, stream.index).is_err()
                {
                    return Ok(());
                }
                // Only report Active once the capture side is really fed by the
                // Duet mix monitor (not by some other/default source).
                if backend
                    .loopback_capture_linked(&loopback, MIX_SINK_NAME)
                    .unwrap_or(false)
                {
                    state.just_restarted = false;
                    state.restarted_at = None;
                    state.status = Some(ListenerStatus::Active {
                        stream_index: stream.index,
                    });
                    return Ok(());
                }
            }
        }
        if Instant::now() >= deadline {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Write the listener's volume and mute state to `stream_index` and remember
/// what was applied.
fn apply_stream_settings(
    backend: &mut dyn AudioBackend,
    listener: &Listener,
    state: &mut ListenerState,
    stream_index: u32,
) -> Result<()> {
    backend.set_stream_volume(stream_index, listener.volume)?;
    backend.set_stream_mute(stream_index, listener.muted)?;
    state.applied_stream_index = Some(stream_index);
    state.applied_volume = Some(listener.volume);
    state.applied_muted = Some(listener.muted);
    Ok(())
}

fn stop_listener(
    backend: &mut dyn AudioBackend,
    state: &mut ListenerState,
    loopback: &str,
) -> Result<()> {
    let was_alive = backend.loopback_process_alive(loopback);
    if was_alive || state.target_sink.is_some() {
        backend.stop_loopback(loopback)?;
    }
    state.reset_applied();
    state.just_restarted = false;
    state.restarted_at = None;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::mock::{MockBackend, MockHandle};
    use crate::model::DeviceKind;

    fn two_bt_devices() -> Vec<DeviceInfo> {
        vec![
            DeviceInfo {
                sink_name: "bluez_output.AA.1".into(),
                description: "soundcore Space One".into(),
                state: "SUSPENDED".into(),
                kind: DeviceKind::Bluetooth,
                codec: Some("ldac".into()),
                profile: Some("a2dp-sink".into()),
                card_profile: Some("a2dp-sink".into()),
                rate_hz: 48_000,
                address: Some("AA".into()),
                card_name: Some("bluez_card.AA".into()),
                is_default: true,
                transport_delay_ms: None,
            },
            DeviceInfo {
                sink_name: "bluez_output.BB.1".into(),
                description: "Soundcore Life Note 3i".into(),
                state: "SUSPENDED".into(),
                kind: DeviceKind::Bluetooth,
                codec: Some("sbc".into()),
                profile: Some("a2dp-sink".into()),
                card_profile: Some("a2dp-sink".into()),
                rate_hz: 48_000,
                address: Some("BB".into()),
                card_name: Some("bluez_card.BB".into()),
                is_default: false,
                transport_delay_ms: None,
            },
            DeviceInfo {
                sink_name: "alsa_output.builtin.analog-stereo".into(),
                description: "Built-in Audio Analog Stereo".into(),
                state: "SUSPENDED".into(),
                kind: DeviceKind::Wired,
                codec: None,
                profile: None,
                card_profile: None,
                rate_hz: 48_000,
                address: None,
                card_name: None,
                is_default: false,
                transport_delay_ms: None,
            },
        ]
    }

    /// Two built-in Bluetooth headphones plus two more simulated headsets
    /// (and the wired analog output) for multi-listener tests.
    fn four_listener_devices() -> Vec<DeviceInfo> {
        let mut devices = two_bt_devices();
        for (address, description) in [("CC", "Soundcore Q30"), ("DD", "Soundcore Life Q20")] {
            let mut device = devices[0].clone();
            device.sink_name = format!("bluez_output.{address}.1");
            device.description = description.to_string();
            device.address = Some(address.to_string());
            device.card_name = Some(format!("bluez_card.{address}"));
            device.is_default = false;
            devices.push(device);
        }
        devices
    }

    struct Fixture {
        engine: Engine,
        mock: MockHandle,
        config_path: PathBuf,
        runtime_path: PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            if let Some(dir) = self.config_path.parent() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    fn fixture() -> Fixture {
        let tag = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(format!("duet-engine-test-{tag}"));
        let config_path = dir.join("config.json");
        let runtime_path = dir.join("session.json");

        let mut config = AppConfig::default();
        {
            let p = config.active_profile_mut();
            p.listeners[0].device = Some("bluez_output.AA.1".into());
            p.listeners[0].volume = 70;
            p.listeners[1].device = Some("bluez_output.BB.1".into());
            p.listeners[1].volume = 55;
            p.listeners[1].delay_ms = 140;
        }
        let backend = MockBackend::new(two_bt_devices());
        let mock = backend.handle();
        let engine = Engine::new(
            Box::new(backend),
            config,
            Some(config_path.clone()),
            Some(runtime_path.clone()),
        );
        Fixture {
            engine,
            mock,
            config_path,
            runtime_path,
        }
    }

    #[test]
    fn start_spawns_two_paths_and_applies_settings() {
        let mut f = fixture();
        f.engine.start().unwrap();
        f.engine.tick();
        let snap = f.engine.snapshot();
        assert!(snap.session.running);
        assert_eq!(snap.session.listeners.len(), 2);
        for l in &snap.session.listeners {
            assert!(l.status.is_active(), "{:?}", l.status);
        }
        let loopbacks = f.mock.loopbacks();
        assert_eq!(loopbacks["duet_a"].delay_ms, 0);
        assert_eq!(loopbacks["duet_b"].delay_ms, 140);
        assert_eq!(loopbacks["duet_a"].target_sink, "bluez_output.AA.1");
        assert_eq!(loopbacks["duet_b"].target_sink, "bluez_output.BB.1");
        assert_eq!(f.mock.duet_stream("duet_a").unwrap().volume, Some(70));
        assert_eq!(f.mock.duet_stream("duet_b").unwrap().volume, Some(55));
        assert_eq!(f.mock.default_sink().as_deref(), Some("duet_mix"));
        assert!(runtime::load_record_from(&f.runtime_path).is_some());
    }

    #[test]
    fn start_adopts_streams_and_stop_restores_everything() {
        let mut f = fixture();
        f.engine.tick();
        let playing = f.mock.add_stream("mpv", "bluez_output.AA.1");
        f.engine.start().unwrap();
        f.engine.tick();
        assert_eq!(
            f.mock.stream(playing).unwrap().sink_name.as_deref(),
            Some("duet_mix"),
            "an already playing stream should be adopted by the session"
        );

        f.engine.stop().unwrap();
        let snap = f.engine.snapshot();
        assert!(!snap.session.running);
        assert_eq!(snap.default_sink.as_deref(), Some("bluez_output.AA.1"));
        assert_eq!(
            f.mock.stream(playing).unwrap().sink_name.as_deref(),
            Some("bluez_output.AA.1"),
            "adopted stream should be handed back to the previous output"
        );
        assert!(!f.mock.mix_present());
        assert!(f.mock.loopbacks().is_empty());
        assert!(f.mock.duet_stream("duet_a").is_none());
        assert!(runtime::load_record_from(&f.runtime_path).is_none());
        assert_eq!(
            runtime::load_record_from(&f.config_path.with_file_name("session.json")),
            None
        );
    }

    #[test]
    fn delay_change_restarts_only_that_loopback_and_reapplies_volume() {
        let mut f = fixture();
        f.engine.start().unwrap();
        f.engine.tick();
        let a_before = f.mock.duet_stream("duet_a").unwrap();

        f.engine.set_listener_delay("b", 220);
        f.engine.tick();
        let snap = f.engine.snapshot();
        for l in &snap.session.listeners {
            assert!(l.status.is_active(), "{:?}", l.status);
        }
        let loopbacks = f.mock.loopbacks();
        assert_eq!(loopbacks["duet_b"].delay_ms, 220);
        assert_eq!(loopbacks["duet_a"].delay_ms, 0);
        let a_after = f.mock.duet_stream("duet_a").unwrap();
        assert_eq!(
            a_after.index, a_before.index,
            "listener A must not be restarted"
        );
        let b = f.mock.duet_stream("duet_b").unwrap();
        assert_eq!(b.volume, Some(55), "volume must be reapplied after respawn");
    }

    #[test]
    fn volume_and_mute_apply_live_to_one_listener() {
        let mut f = fixture();
        f.engine.start().unwrap();
        f.engine.tick();
        f.engine.set_listener_volume("a", 33);
        assert_eq!(f.mock.duet_stream("duet_a").unwrap().volume, Some(33));
        assert_eq!(f.mock.duet_stream("duet_b").unwrap().volume, Some(55));

        f.engine.set_listener_muted("a", true);
        assert!(f.mock.duet_stream("duet_a").unwrap().muted);
        assert!(!f.mock.duet_stream("duet_b").unwrap().muted);
        f.engine.set_listener_muted("a", false);
        assert!(!f.mock.duet_stream("duet_a").unwrap().muted);
    }

    #[test]
    fn disconnected_headphone_waits_and_recovers() {
        let mut f = fixture();
        f.engine.start().unwrap();
        f.engine.tick();

        f.mock.remove_device("bluez_output.BB.1");
        f.engine.tick();
        let snap = f.engine.snapshot();
        let b = snap.session.listeners.iter().find(|l| l.id == "b").unwrap();
        assert!(
            matches!(b.status, ListenerStatus::Waiting { .. }),
            "{:?}",
            b.status
        );
        assert!(snap.warnings.iter().any(|w| w.contains("Listener B")));
        assert!(!f.mock.loopbacks().contains_key("duet_b"));
        assert!(f.mock.loopbacks().contains_key("duet_a"));

        f.mock.add_device(two_bt_devices().remove(1));
        f.engine.tick(); // respawns
        f.engine.tick(); // sees the stream
        let snap = f.engine.snapshot();
        let b = snap.session.listeners.iter().find(|l| l.id == "b").unwrap();
        assert!(b.status.is_active(), "{:?}", b.status);
        assert_eq!(f.mock.duet_stream("duet_b").unwrap().volume, Some(55));
    }

    #[test]
    fn sound_check_tone_needs_a_running_session() {
        let mut f = fixture();
        assert!(f.engine.play_test_tone().is_err());
        f.engine.start().unwrap();
        f.engine.tick();
        f.engine.play_test_tone().unwrap();
        assert_eq!(f.mock.played_files().len(), 1);
    }

    #[test]
    fn master_volume_applies_to_mix_sink() {
        let mut f = fixture();
        f.engine.start().unwrap();
        f.engine.set_master_volume(80);
        assert_eq!(f.mock.mix_volume(), Some(80));
        assert_eq!(f.engine.snapshot().profile.master_volume, 80);
    }

    #[test]
    fn profiles_duplicate_switch_and_delete() {
        let mut f = fixture();
        f.engine.tick();
        let new_id = f.engine.add_profile("Late Night");
        assert_eq!(new_id, "late-night");
        assert_eq!(f.engine.snapshot().profile.name, "Late Night");
        assert_eq!(f.engine.snapshot().profile.listeners[1].delay_ms, 140);

        f.engine.set_listener_volume("a", 30);
        assert_eq!(
            f.engine.snapshot().config.profiles[0].listeners[0].volume,
            70
        );
        f.engine.set_profile("movie-night");
        assert_eq!(f.engine.snapshot().profile.name, "Movie Night");
        assert_eq!(f.engine.snapshot().profile.listeners[0].volume, 70);

        assert!(f.engine.delete_profile("late-night"));
        assert_eq!(f.engine.snapshot().config.profiles.len(), 1);
        assert!(
            !f.engine.delete_profile("movie-night"),
            "last profile is kept"
        );
    }

    #[test]
    fn switching_profile_while_running_reconciles_paths() {
        let mut f = fixture();
        f.engine.start().unwrap();
        f.engine.tick();
        f.engine.add_profile("Quiet");
        f.engine.set_listener_delay("b", 0);
        f.engine.set_listener_volume("a", 20);
        f.engine.tick();
        assert_eq!(f.mock.loopbacks()["duet_b"].delay_ms, 0);
        assert_eq!(f.mock.duet_stream("duet_a").unwrap().volume, Some(20));

        f.engine.set_profile("movie-night");
        f.engine.tick();
        assert_eq!(f.mock.loopbacks()["duet_b"].delay_ms, 140);
        assert_eq!(f.mock.duet_stream("duet_a").unwrap().volume, Some(70));
    }

    #[test]
    fn pipewire_restart_is_recovered_automatically() {
        let mut f = fixture();
        f.engine.start().unwrap();
        f.engine.tick();

        f.mock.wipe_graph();
        f.engine.tick(); // recreates the mix sink and respawns loopbacks
        assert!(f.mock.mix_present());
        assert_eq!(f.mock.default_sink().as_deref(), Some("duet_mix"));
        assert_eq!(f.mock.mix_volume(), Some(100), "master volume is reapplied");
        f.engine.tick();
        let snap = f.engine.snapshot();
        assert!(snap.session.running);
        for l in &snap.session.listeners {
            assert!(l.status.is_active(), "{:?}", l.status);
        }
    }

    #[test]
    fn external_stop_cleans_up_after_a_crash() {
        let mut f = fixture();
        f.engine.start().unwrap();
        f.engine.tick();
        let record = runtime::load_record_from(&f.runtime_path);
        assert!(record.is_some());

        // Simulate another process (or `duet stop`) cleaning up after a crash.
        let mut backend = f.mock.backend();
        let notes = stop_external(&mut backend, record).unwrap();
        assert!(!notes.is_empty());
        assert_ne!(f.mock.default_sink().as_deref(), Some("duet_mix"));
        assert!(!f.mock.mix_present());
        assert!(f.mock.loopbacks().is_empty());

        let mut fresh = Engine::new(Box::new(backend), AppConfig::default(), None, None);
        fresh.tick();
        let snap = fresh.snapshot();
        assert!(!snap.session.running);
        assert_eq!(snap.default_sink.as_deref(), Some("bluez_output.AA.1"));
    }

    #[test]
    fn already_running_session_is_detected_through_the_record() {
        let mut f = fixture();
        f.engine.start().unwrap();
        let record = runtime::load_record_from(&f.runtime_path).unwrap();
        assert_eq!(record.owner_pid, std::process::id());
        // Same process id is treated as our own; verify the helper directly.
        assert!(runtime::pid_alive(std::process::id()));
        assert!(!runtime::pid_alive(0));
    }

    #[test]
    fn fresh_profile_auto_assigns_connected_headphones_on_start() {
        let backend = MockBackend::new(two_bt_devices());
        let mock = backend.handle();
        let mut engine = Engine::new(Box::new(backend), AppConfig::default(), None, None);
        engine.tick();
        engine.start().unwrap();
        engine.tick();
        let snap = engine.snapshot();
        assert_eq!(
            snap.profile.listeners[0].device.as_deref(),
            Some("bluez_output.AA.1")
        );
        assert_eq!(
            snap.profile.listeners[1].device.as_deref(),
            Some("bluez_output.BB.1")
        );
        assert!(snap.all_listeners_active());
        assert_eq!(mock.loopbacks().len(), 2);
        engine.stop().unwrap();
    }

    #[test]
    fn notices_are_persistent_until_cleared() {
        let mut f = fixture();
        assert!(f.engine.snapshot().notice.is_none());
        f.engine
            .report("Could not start Movie Night: simulated failure");
        // Periodic ticks keep running, but the message stays until a new action.
        f.engine.tick();
        assert_eq!(
            f.engine.snapshot().notice.as_deref(),
            Some("Could not start Movie Night: simulated failure")
        );
        f.engine.clear_notice();
        assert!(f.engine.snapshot().notice.is_none());
    }

    #[test]
    fn every_listener_is_driven_only_by_its_own_volume() {
        let mut f = fixture();
        f.engine.start().unwrap();
        f.engine.tick();
        f.engine.set_listener_volume("a", 10);
        f.engine.set_listener_volume("b", 90);
        assert_eq!(f.mock.duet_stream("duet_a").unwrap().volume, Some(10));
        assert_eq!(f.mock.duet_stream("duet_b").unwrap().volume, Some(90));
        f.engine.set_listener_muted("b", true);
        assert!(!f.mock.duet_stream("duet_a").unwrap().muted);
        assert!(f.mock.duet_stream("duet_b").unwrap().muted);
    }

    #[test]
    fn session_can_leave_the_default_output_alone() {
        let backend = MockBackend::new(two_bt_devices());
        let mock = backend.handle();
        let mut config = AppConfig::default();
        {
            let profile = config.active_profile_mut();
            profile.use_as_default_sink = false;
            profile.listeners[0].device = Some("bluez_output.AA.1".into());
            profile.listeners[1].device = Some("bluez_output.BB.1".into());
        }
        let mut engine = Engine::new(Box::new(backend), config, None, None);
        engine.tick();
        let playing = mock.add_stream("mpv", "bluez_output.AA.1");
        engine.start().unwrap();
        engine.tick();
        assert_eq!(mock.default_sink().as_deref(), Some("bluez_output.AA.1"));
        assert_eq!(
            mock.stream(playing).unwrap().sink_name.as_deref(),
            Some("bluez_output.AA.1"),
            "existing streams stay where they are when Duet does not take over the default"
        );
        assert_eq!(mock.loopbacks().len(), 2);
        engine.stop().unwrap();
        assert_eq!(mock.default_sink().as_deref(), Some("bluez_output.AA.1"));
        assert!(!mock.mix_present());
        assert!(mock.loopbacks().is_empty());
    }

    #[test]
    fn stop_falls_back_to_wired_output_when_previous_default_disappeared() {
        let mut f = fixture();
        f.engine.start().unwrap();
        f.engine.tick();
        let playing = f.mock.add_stream("mpv", "duet_mix");
        f.mock.remove_device("bluez_output.AA.1");
        f.engine.stop().unwrap();
        let snap = f.engine.snapshot();
        assert_eq!(
            snap.default_sink.as_deref(),
            Some("alsa_output.builtin.analog-stereo")
        );
        assert_eq!(
            f.mock.stream(playing).unwrap().sink_name.as_deref(),
            Some("alsa_output.builtin.analog-stereo")
        );
    }

    #[test]
    fn fresh_profile_never_auto_assigns_wired_speakers() {
        // Only a built-in analog output is available: nothing should be picked
        // automatically, and starting a session must be refused instead of
        // taking over the default output silently.
        let backend = MockBackend::new(vec![two_bt_devices().remove(2)]);
        let mock = backend.handle();
        let mut engine = Engine::new(Box::new(backend), AppConfig::default(), None, None);
        engine.tick();
        let err = engine.start().unwrap_err();
        assert!(err.to_string().contains("no headphones are connected"));
        let snap = engine.snapshot();
        assert!(!snap.session.running);
        assert!(snap.profile.listeners.iter().all(|l| l.device.is_none()));
        assert_eq!(mock.loopbacks().len(), 0);
        assert!(!mock.mix_present(), "no mix sink may be created");
        assert!(
            mock.default_sink().is_none(),
            "default output must be untouched"
        );
    }

    #[test]
    fn start_refuses_when_assigned_headphones_are_disconnected() {
        let mut f = fixture();
        f.engine.tick();
        f.mock.remove_device("bluez_output.AA.1");
        f.mock.remove_device("bluez_output.BB.1");
        let err = f.engine.start().unwrap_err();
        assert!(err.to_string().contains("no headphones are connected"));
        assert!(!f.mock.mix_present());
        assert!(f.mock.loopbacks().is_empty());
        assert_eq!(f.mock.default_sink().as_deref(), Some("bluez_output.AA.1"));
        assert!(!f.engine.snapshot().session.running);
    }

    #[test]
    fn warns_when_default_output_is_changed_externally() {
        let mut f = fixture();
        f.engine.start().unwrap();
        f.engine.tick();
        assert!(f
            .engine
            .snapshot()
            .warnings
            .iter()
            .all(|w| !w.contains("no longer the default")));

        // The user picks another output in the desktop sound settings.
        f.mock.set_default_sink_external("bluez_output.AA.1");
        f.engine.tick();
        let snap = f.engine.snapshot();
        assert!(snap
            .warnings
            .iter()
            .any(|w| w.contains("no longer the default")));
        assert_eq!(
            f.mock.default_sink().as_deref(),
            Some("bluez_output.AA.1"),
            "the engine must not fight an explicit default-output change"
        );
    }

    #[test]
    fn idle_listener_does_not_require_fast_polling() {
        let backend = MockBackend::new(two_bt_devices());
        let mut config = AppConfig::default();
        config.active_profile_mut().listeners[0].device = Some("bluez_output.AA.1".into());
        let mut engine = Engine::new(Box::new(backend), config, None, None);
        engine.tick();
        assert!(
            !engine.snapshot().needs_fast_poll(),
            "stopped session never polls fast"
        );
        engine.start().unwrap();
        let snap = engine.snapshot();
        assert!(snap.session.running);
        let b = snap.session.listeners.iter().find(|l| l.id == "b").unwrap();
        assert_eq!(b.status, ListenerStatus::Idle);
        assert!(!snap.all_listeners_active());
        assert!(
            !snap.needs_fast_poll(),
            "an unassigned listener must not keep the worker spinning at 250 ms"
        );
        engine.stop().unwrap();
    }

    #[test]
    fn external_master_volume_changes_are_followed_without_a_fight() {
        let mut f = fixture();
        f.engine.start().unwrap();
        f.engine.tick();
        assert_eq!(f.mock.mix_volume(), Some(100));

        // Hardware media keys change the default sink's volume externally.
        f.mock.set_mix_volume_external(64);
        f.engine.tick();
        assert_eq!(f.engine.snapshot().profile.master_volume, 64);
        assert_eq!(
            f.mock.mix_volume(),
            Some(64),
            "the engine must adopt the external volume instead of overwriting it"
        );
        let record = runtime::load_record_from(&f.runtime_path).unwrap();
        assert_eq!(
            record.master_volume, 64,
            "the runtime record must follow the adopted volume"
        );

        // A one-percent difference is treated as rounding noise and ignored.
        f.mock.set_mix_volume_external(65);
        f.engine.tick();
        assert_eq!(f.engine.snapshot().profile.master_volume, 64);

        // A change from the UI still applies normally.
        f.engine.set_master_volume(30);
        assert_eq!(f.mock.mix_volume(), Some(30));
        f.engine.tick();
        assert_eq!(f.engine.snapshot().profile.master_volume, 30);
    }

    #[test]
    fn stop_lands_streams_on_the_output_the_user_picked_meanwhile() {
        let mut f = fixture();
        f.engine.start().unwrap();
        f.engine.tick();
        f.mock.set_default_sink_external("bluez_output.BB.1");
        let playing = f.mock.add_stream("mpv", "duet_mix");
        f.engine.stop().unwrap();
        assert_eq!(
            f.mock.default_sink().as_deref(),
            Some("bluez_output.BB.1"),
            "the user's choice of default output must be respected"
        );
        assert_eq!(
            f.mock.stream(playing).unwrap().sink_name.as_deref(),
            Some("bluez_output.BB.1")
        );
        assert!(!f.mock.mix_present());
    }

    #[test]
    fn listener_and_profile_names_are_trimmed_and_capped() {
        let mut f = fixture();
        f.engine.rename_listener("a", "  Alice  ");
        assert_eq!(f.engine.snapshot().profile.listeners[0].name, "Alice");
        f.engine.rename_listener("a", &"y".repeat(200));
        assert_eq!(
            f.engine.snapshot().profile.listeners[0]
                .name
                .chars()
                .count(),
            64
        );
        f.engine.rename_listener("a", "   ");
        assert_eq!(
            f.engine.snapshot().profile.listeners[0]
                .name
                .chars()
                .count(),
            64
        );

        let id = f.engine.add_profile(&"P".repeat(200));
        assert_eq!(f.engine.snapshot().profile.name.chars().count(), 64);
        assert!(id.len() <= 64);
        f.engine.rename_profile(&id, "  ");
        assert_eq!(f.engine.snapshot().profile.name.chars().count(), 64);
    }

    #[test]
    fn mislinked_capture_is_detected_and_repaired() {
        let mut f = fixture();
        f.engine.start().unwrap();
        f.engine.tick();
        let before = f.mock.duet_stream("duet_a").unwrap();
        assert!(f.mock.loopback_capture_linked("duet_a"));

        // Simulate the loopback capture stream being linked to the wrong
        // source (the original "no sound in either headphone" failure).
        f.mock.break_loopback_capture("duet_a");
        assert!(!f.mock.loopback_capture_linked("duet_a"));

        f.engine.tick();
        let snap = f.engine.snapshot();
        let a = snap.session.listeners.iter().find(|l| l.id == "a").unwrap();
        assert!(a.status.is_active(), "{:?}", a.status);
        let after = f.mock.duet_stream("duet_a").unwrap();
        assert_ne!(
            after.index, before.index,
            "a mislinked loopback must be recreated instead of reported Active"
        );
        assert!(f.mock.loopback_capture_linked("duet_a"));
        assert_eq!(after.volume, Some(70), "volume must be re-applied");
    }

    #[test]
    fn reported_transport_delay_feeds_devices_and_lip_sync_recommendation() {
        let mut f = fixture();
        f.mock.set_transport_delay("AA", 150);
        f.mock.set_transport_delay("Bb", 150); // case-insensitive MAC lookup
        f.engine.tick();
        let snap = f.engine.snapshot();
        let space_one = snap
            .devices
            .iter()
            .find(|d| d.sink_name == "bluez_output.AA.1")
            .unwrap();
        assert_eq!(space_one.transport_delay_ms, Some(150));
        assert_eq!(
            crate::model::recommended_audio_delay_ms(&snap.profile, &snap.devices),
            Some(290),
            "150 ms reported link + 140 ms sync delay on listener B is the slowest path"
        );
    }

    #[test]
    fn lip_sync_trim_is_clamped_and_persisted() {
        let mut f = fixture();
        f.engine.adjust_lip_sync_trim(40);
        assert_eq!(f.engine.snapshot().profile.lip_sync_trim_ms, 40);
        let saved = config::load_from(&f.config_path).unwrap();
        assert_eq!(saved.active_profile().lip_sync_trim_ms, 40);
        f.engine.adjust_lip_sync_trim(-100);
        assert_eq!(f.engine.snapshot().profile.lip_sync_trim_ms, -60);
        f.engine.adjust_lip_sync_trim(5000);
        assert_eq!(f.engine.snapshot().profile.lip_sync_trim_ms, 1000);
        f.engine.adjust_lip_sync_trim(-99999);
        assert_eq!(f.engine.snapshot().profile.lip_sync_trim_ms, -1000);
    }

    #[test]
    fn resync_restarts_all_loopbacks_and_keeps_the_session_active() {
        let mut f = fixture();
        f.engine.start().unwrap();
        f.engine.tick();
        let before_a = f.mock.duet_stream("duet_a").unwrap().index;
        let before_b = f.mock.duet_stream("duet_b").unwrap().index;
        f.engine.resync().unwrap();
        let snap = f.engine.snapshot();
        assert!(snap.session.running);
        for listener in &snap.session.listeners {
            assert!(listener.status.is_active(), "{:?}", listener.status);
        }
        assert_ne!(f.mock.duet_stream("duet_a").unwrap().index, before_a);
        assert_ne!(f.mock.duet_stream("duet_b").unwrap().index, before_b);
        assert_eq!(f.mock.duet_stream("duet_b").unwrap().volume, Some(55));
        assert_eq!(f.mock.loopbacks()["duet_b"].delay_ms, 140);
    }

    #[test]
    fn per_app_routing_moves_streams_and_persists_the_rule() {
        let mut f = fixture();
        f.engine.start().unwrap();
        f.engine.tick();
        let mpv = f.mock.add_stream("mpv", "duet_mix");
        f.engine.tick();
        assert_eq!(
            f.engine
                .snapshot()
                .app_streams
                .iter()
                .map(|app| (app.app_name.as_str(), app.excluded))
                .collect::<Vec<_>>(),
            vec![("mpv", false)]
        );

        f.engine.set_app_included("mpv", false);
        assert_eq!(
            f.mock.stream(mpv).unwrap().sink_name.as_deref(),
            Some("bluez_output.AA.1")
        );
        let saved = config::load_from(&f.config_path).unwrap();
        assert_eq!(saved.active_profile().excluded_apps, vec!["mpv"]);
        assert!(
            f.engine
                .snapshot()
                .app_streams
                .iter()
                .find(|app| app.app_name == "mpv")
                .unwrap()
                .excluded
        );

        let mpv_again = f.mock.add_stream("mpv", "duet_mix");
        f.engine.tick();
        assert_eq!(
            f.mock.stream(mpv_again).unwrap().sink_name.as_deref(),
            Some("bluez_output.AA.1")
        );

        f.engine.set_app_included("mpv", true);
        assert_eq!(
            f.mock.stream(mpv_again).unwrap().sink_name.as_deref(),
            Some("duet_mix")
        );
        assert!(config::load_from(&f.config_path)
            .unwrap()
            .active_profile()
            .excluded_apps
            .is_empty());
    }

    #[test]
    fn start_does_not_adopt_excluded_apps() {
        let backend = MockBackend::new(two_bt_devices());
        let mock = backend.handle();
        let mut config = AppConfig::default();
        {
            let profile = config.active_profile_mut();
            profile.listeners[0].device = Some("bluez_output.AA.1".into());
            profile.listeners[1].device = Some("bluez_output.BB.1".into());
            profile.excluded_apps.push("mpv".into());
        }
        let mut engine = Engine::new(Box::new(backend), config, None, None);
        engine.tick();
        let mpv = mock.add_stream("mpv", "bluez_output.AA.1");
        let browser = mock.add_stream("Firefox", "bluez_output.AA.1");
        engine.start().unwrap();
        engine.tick();
        assert_eq!(
            mock.stream(mpv).unwrap().sink_name.as_deref(),
            Some("bluez_output.AA.1"),
            "excluded apps keep their original output"
        );
        assert_eq!(
            mock.stream(browser).unwrap().sink_name.as_deref(),
            Some("duet_mix"),
            "other apps are adopted as usual"
        );
        engine.stop().unwrap();
    }

    #[test]
    fn four_listeners_run_independently_and_stop_cleanly() {
        let backend = MockBackend::new(four_listener_devices());
        let mock = backend.handle();
        let mut config = AppConfig::default();
        {
            let profile = config.active_profile_mut();
            profile.listeners[0].device = Some("bluez_output.AA.1".into());
            profile.listeners[0].volume = 70;
            profile.listeners[1].device = Some("bluez_output.BB.1".into());
            profile.listeners[1].volume = 60;
            profile.listeners[1].delay_ms = 20;
            for (id, name, sink, volume, delay) in [
                ("c", "Listener C", "bluez_output.CC.1", 50, 40),
                ("d", "Listener D", "bluez_output.DD.1", 40, 60),
            ] {
                let mut listener = Listener::new(id, name);
                listener.device = Some(sink.into());
                listener.volume = volume;
                listener.delay_ms = delay;
                profile.listeners.push(listener);
            }
        }
        let mut engine = Engine::new(Box::new(backend), config, None, None);
        engine.tick();
        engine.start().unwrap();
        engine.tick();

        let snapshot = engine.snapshot();
        assert_eq!(snapshot.profile.listeners.len(), 4);
        assert_eq!(snapshot.session.listeners.len(), 4);
        assert!(snapshot.all_listeners_active());
        assert_eq!(mock.loopbacks().len(), 4);
        for (loopback, volume, delay) in [
            ("duet_a", 70u8, 0u32),
            ("duet_b", 60, 20),
            ("duet_c", 50, 40),
            ("duet_d", 40, 60),
        ] {
            let spec = mock.loopbacks().get(loopback).unwrap().clone();
            assert_eq!(spec.delay_ms, delay);
            assert_eq!(
                mock.duet_stream(loopback).unwrap().volume,
                Some(volume),
                "{loopback} volume"
            );
        }

        // Live control still targets exactly one of the four paths.
        engine.set_listener_volume("c", 33);
        engine.set_listener_muted("d", true);
        assert_eq!(mock.duet_stream("duet_c").unwrap().volume, Some(33));
        assert_eq!(mock.duet_stream("duet_a").unwrap().volume, Some(70));
        assert!(mock.duet_stream("duet_d").unwrap().muted);
        assert!(!mock.duet_stream("duet_a").unwrap().muted);

        engine.resync().unwrap();
        engine.tick();
        assert!(engine.snapshot().all_listeners_active());
        assert_eq!(mock.loopbacks().len(), 4);
        assert_eq!(mock.duet_stream("duet_c").unwrap().volume, Some(33));
        assert!(mock.duet_stream("duet_d").unwrap().muted);

        engine.stop().unwrap();
        assert!(mock.loopbacks().is_empty());
        assert!(!engine.snapshot().session.running);
    }

    #[test]
    fn add_listener_without_a_spare_headphone_stays_unassigned() {
        let mut f = fixture();
        f.engine.tick();
        // Only the two built-in devices exist and both are already assigned.
        assert!(f.engine.add_listener());
        assert!(f.engine.add_listener());
        let snapshot = f.engine.snapshot();
        let c = snapshot
            .profile
            .listeners
            .iter()
            .find(|l| l.id == "c")
            .unwrap();
        let d = snapshot
            .profile
            .listeners
            .iter()
            .find(|l| l.id == "d")
            .unwrap();
        assert_eq!(c.name, "Listener C");
        assert_eq!(d.name, "Listener D");
        assert!(c.device.is_none());
        assert!(d.device.is_none());
        let saved = config::load_from(&f.config_path).unwrap();
        assert_eq!(saved.active_profile().listeners.len(), MAX_LISTENERS);
        assert!(saved.active_profile().listeners[2].device.is_none());

        // A session still starts for the assigned listeners; unassigned
        // cards are Idle with clear warnings instead of blocking the others.
        f.engine.start().unwrap();
        f.engine.tick();
        let snapshot = f.engine.snapshot();
        assert!(snapshot.session.running);
        assert_eq!(snapshot.session.listeners.len(), 4);
        assert_eq!(f.mock.loopbacks().len(), 2);
        let c = snapshot
            .session
            .listeners
            .iter()
            .find(|l| l.id == "c")
            .unwrap();
        assert_eq!(c.status, ListenerStatus::Idle);
        assert!(snapshot
            .warnings
            .iter()
            .any(|warning| warning.contains("Listener C has no headphone assigned")));
        assert!(!snapshot.all_listeners_active());
        f.engine.stop().unwrap();
        assert!(f.mock.loopbacks().is_empty());
    }

    #[test]
    fn add_and_remove_listeners_live_up_to_the_limit() {
        let tag = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(format!("duet-engine-test-{tag}"));
        let config_path = dir.join("config.json");
        let runtime_path = dir.join("session.json");
        let backend = MockBackend::new(four_listener_devices());
        let mock = backend.handle();
        let mut config = AppConfig::default();
        {
            let profile = config.active_profile_mut();
            profile.listeners[0].device = Some("bluez_output.AA.1".into());
            profile.listeners[1].device = Some("bluez_output.BB.1".into());
        }
        let mut engine = Engine::new(
            Box::new(backend),
            config,
            Some(config_path.clone()),
            Some(runtime_path),
        );
        engine.tick();
        engine.start().unwrap();
        engine.tick();
        assert_eq!(mock.loopbacks().len(), 2);

        // Adding while live auto-picks the next spare connected Bluetooth
        // headphone and starts its path immediately.
        assert!(engine.add_listener());
        let snapshot = engine.snapshot();
        let c = snapshot
            .profile
            .listeners
            .iter()
            .find(|listener| listener.id == "c")
            .unwrap();
        assert_eq!(c.name, "Listener C");
        assert_eq!(c.device.as_deref(), Some("bluez_output.CC.1"));
        assert!(snapshot
            .session
            .listeners
            .iter()
            .find(|view| view.id == "c")
            .unwrap()
            .status
            .is_active());
        assert!(mock.loopbacks().contains_key("duet_c"));

        assert!(engine.add_listener());
        let saved = config::load_from(&config_path).unwrap();
        assert_eq!(saved.active_profile().listeners.len(), MAX_LISTENERS);
        assert_eq!(
            saved.active_profile().listeners[3].device.as_deref(),
            Some("bluez_output.DD.1")
        );
        assert_eq!(mock.loopbacks().len(), 4);
        // The UI/engine limit is four.
        assert!(!engine.add_listener());

        // Removing a live listener stops only that path and persists.
        assert!(engine.remove_listener("c"));
        assert!(!mock.loopbacks().contains_key("duet_c"));
        assert!(mock.loopbacks().contains_key("duet_a"));
        assert!(mock.loopbacks().contains_key("duet_b"));
        assert!(mock.loopbacks().contains_key("duet_d"));
        let saved = config::load_from(&config_path).unwrap();
        assert_eq!(
            saved
                .active_profile()
                .listeners
                .iter()
                .map(|listener| listener.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b", "d"]
        );
        assert!(!engine
            .snapshot()
            .session
            .listeners
            .iter()
            .any(|view| view.id == "c"));

        // Re-adding reuses the freed letter/id, name and spare headphone.
        assert!(engine.add_listener());
        let snapshot = engine.snapshot();
        let readded = snapshot
            .profile
            .listeners
            .iter()
            .find(|listener| listener.id == "c")
            .unwrap();
        assert_eq!(readded.name, "Listener C");
        assert_eq!(readded.device.as_deref(), Some("bluez_output.CC.1"));
        assert!(mock.loopbacks().contains_key("duet_c"));
        assert!(!engine.add_listener());

        assert!(engine.remove_listener("b"));
        assert!(engine.remove_listener("d"));
        assert!(engine.remove_listener("a"));
        // Only the readded listener c remains; the last one is protected.
        let remaining = engine.snapshot();
        assert_eq!(remaining.profile.listeners.len(), 1);
        assert_eq!(remaining.profile.listeners[0].id, "c");
        assert!(!engine.remove_listener("c"));
        assert_eq!(engine.snapshot().profile.listeners.len(), 1);
        assert_eq!(mock.loopbacks().len(), 1);
        assert!(mock.loopbacks().contains_key("duet_c"));

        engine.stop().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn calibration_track_requires_session_and_tracks_playing_state() {
        let mut f = fixture();
        let dir = std::env::temp_dir().join(format!(
            "duet-calibration-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("calibration-track.wav");

        f.engine.tick();
        assert!(!f.engine.snapshot().calibration_playing);
        assert!(f.engine.start_calibration_tone_from(path.clone()).is_err());
        assert!(!path.exists());

        f.engine.start().unwrap();
        f.engine.tick();
        f.engine.start_calibration_tone_from(path.clone()).unwrap();
        assert!(path.is_file());
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            (crate::tone::CALIBRATION_TRACK_DURATION_MS as u64)
                * (crate::tone::SAMPLE_RATE as u64)
                * 4
                / 1000
                + 44
        );
        assert!(f.engine.snapshot().calibration_playing);
        assert!(f.mock.played_files().iter().any(|played| played == &path));
        f.engine.tick();
        assert!(f.engine.snapshot().calibration_playing);

        // Playing the test tone stops the calibration track first.
        f.engine.play_test_tone().unwrap();
        assert!(!f.engine.snapshot().calibration_playing);

        f.engine.start_calibration_tone_from(path.clone()).unwrap();
        f.engine.tick();
        assert!(f.engine.snapshot().calibration_playing);
        f.engine.stop().unwrap();
        assert!(!f.engine.snapshot().calibration_playing);
        assert!(f.mock.loopbacks().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn slugify_examples() {
        assert_eq!(slugify("Late Night"), "late-night");
        assert_eq!(slugify("  Movie   Night!! "), "movie-night");
        assert_eq!(slugify("!!!"), "profile");
        assert_eq!(slugify("Café"), "caf");
    }
}
