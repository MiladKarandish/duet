//! Background worker that owns the engine and talks to the UI.
//!
//! The UI sends [`EngineCommand`]s over a standard channel; the worker sends
//! [`Snapshot`]s back over an async channel. Keeping the engine on its own
//! thread means slow `pactl` calls never block the GTK main loop, and the GTK
//! main loop never blocks the periodic health check.

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use async_channel::Sender as AsyncSender;

use crate::engine::{Engine, Snapshot};
use crate::hands_off::AutoSession;

const ACTIVE_POLL: Duration = Duration::from_millis(250);
const IDLE_POLL: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone)]
pub enum EngineCommand {
    Start,
    Stop,
    SetDevice { id: String, device: Option<String> },
    SetVolume { id: String, volume: u8 },
    SetMuted { id: String, muted: bool },
    SetDelay { id: String, delay_ms: u32 },
    RenameListener { id: String, name: String },
    AddListener,
    RemoveListener { id: String },
    SetMasterVolume { volume: u8 },
    SetProfile { id: String },
    AddProfile { name: String },
    RenameProfile { id: String, name: String },
    DeleteProfile { id: String },
    PlayTestTone,
    StartCalibrationTone,
    StopCalibrationTone,
    AdjustLipSyncTrim { delta_ms: i32 },
    SetAppIncluded { app_name: String, included: bool },
    SetStartAtLogin { enabled: bool },
    SetCloseToBackground { enabled: bool },
    SetAutoSession { enabled: bool },
    SetTrayIcon { enabled: bool },
    SetGlobalShortcuts { enabled: bool },
    Resync,
    Refresh,
    Quit,
}

/// Apply one command to the engine. Errors become sticky user-facing notices
/// that stay visible until the next user action.
pub fn handle_command(engine: &mut Engine, command: EngineCommand) {
    if !matches!(command, EngineCommand::Refresh | EngineCommand::Quit) {
        engine.clear_notice();
    }
    match command {
        EngineCommand::Start => {
            if let Err(err) = engine.start() {
                engine.report(format!("Could not start Movie Night: {err:#}"));
            }
        }
        EngineCommand::Stop => {
            if let Err(err) = engine.stop() {
                engine.report(format!("Could not stop cleanly: {err:#}"));
            }
        }
        EngineCommand::SetDevice { id, device } => engine.set_listener_device(&id, device),
        EngineCommand::SetVolume { id, volume } => engine.set_listener_volume(&id, volume),
        EngineCommand::SetMuted { id, muted } => engine.set_listener_muted(&id, muted),
        EngineCommand::SetDelay { id, delay_ms } => engine.set_listener_delay(&id, delay_ms),
        EngineCommand::RenameListener { id, name } => engine.rename_listener(&id, &name),
        EngineCommand::AddListener => {
            if !engine.add_listener() {
                engine.report(format!(
                    "This profile already has the maximum of {} listeners.",
                    crate::model::MAX_LISTENERS
                ));
            }
        }
        EngineCommand::RemoveListener { id } => {
            if !engine.remove_listener(&id) {
                engine.report("At least one listener must remain in this profile.");
            }
        }
        EngineCommand::SetMasterVolume { volume } => engine.set_master_volume(volume),
        EngineCommand::SetProfile { id } => engine.set_profile(&id),
        EngineCommand::AddProfile { name } => {
            engine.add_profile(&name);
        }
        EngineCommand::RenameProfile { id, name } => engine.rename_profile(&id, &name),
        EngineCommand::DeleteProfile { id } => {
            engine.delete_profile(&id);
        }
        EngineCommand::PlayTestTone => {
            if let Err(err) = engine.play_test_tone() {
                engine.report(format!("Could not play the test tone: {err:#}"));
            }
        }
        EngineCommand::StartCalibrationTone => {
            if let Err(err) = engine.start_calibration_tone() {
                engine.report(format!("Could not play the calibration sound: {err:#}"));
            }
        }
        EngineCommand::StopCalibrationTone => engine.stop_calibration_tone(),
        EngineCommand::AdjustLipSyncTrim { delta_ms } => engine.adjust_lip_sync_trim(delta_ms),
        EngineCommand::SetAppIncluded { app_name, included } => {
            engine.set_app_included(&app_name, included);
        }
        EngineCommand::SetStartAtLogin { enabled } => {
            if !engine.has_config_path() {
                // Demo/throwaway engine: remember the toggle without writing
                // a real autostart file for a temporary executable.
                engine.set_hands_off(|settings| settings.start_at_login = enabled);
            } else {
                match crate::hands_off::set_autostart(enabled) {
                    Ok(()) => engine.set_hands_off(|settings| settings.start_at_login = enabled),
                    Err(err) => engine.report(format!(
                        "Could not update the login autostart entry: {err:#}"
                    )),
                }
            }
        }
        EngineCommand::SetCloseToBackground { enabled } => {
            engine.set_hands_off(|settings| settings.close_to_background = enabled);
        }
        EngineCommand::SetAutoSession { enabled } => {
            engine.set_hands_off(|settings| settings.auto_session = enabled);
        }
        EngineCommand::SetTrayIcon { enabled } => {
            engine.set_hands_off(|settings| settings.tray_icon = enabled);
        }
        EngineCommand::SetGlobalShortcuts { enabled } => {
            engine.set_hands_off(|settings| settings.global_shortcuts = enabled);
        }
        EngineCommand::Resync => {
            if let Err(err) = engine.resync() {
                engine.report(format!("Could not re-sync the audio paths: {err:#}"));
            }
        }
        EngineCommand::Refresh => engine.tick(),
        EngineCommand::Quit => {}
    }
}

struct TickClock {
    last: Instant,
}

impl TickClock {
    fn mark(&mut self) {
        self.last = Instant::now();
    }
}

/// Spawn the engine worker thread. The thread exits on `Quit` or when the
/// command channel is dropped, stopping an active session on the way out.
pub fn spawn_worker(
    mut engine: Engine,
    command_rx: Receiver<EngineCommand>,
    snapshot_tx: AsyncSender<Snapshot>,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("duet-engine".to_string())
        .spawn(move || {
            let send = |engine: &Engine| {
                // A full channel means the UI is busy rendering; dropping an
                // intermediate snapshot is fine, the next tick sends a newer one.
                let _ = snapshot_tx.try_send(engine.snapshot());
            };

            let mut auto = AutoSession::new();
            engine.tick();
            // Send the first snapshot before an auto-start can stretch into a
            // slow PipeWire startup, so the window (or hidden background app)
            // becomes responsive immediately and picks up the started session
            // from the next snapshot.
            send(&engine);
            auto.step(&mut engine);
            send(&engine);
            let mut clock = TickClock {
                last: Instant::now(),
            };

            loop {
                let snapshot = engine.snapshot();
                let interval = if snapshot.needs_fast_poll() {
                    ACTIVE_POLL
                } else {
                    IDLE_POLL
                };
                let wait = interval.saturating_sub(clock.last.elapsed());

                match command_rx.recv_timeout(wait) {
                    Ok(EngineCommand::Quit) => {
                        if let Err(err) = engine.stop() {
                            engine.report(format!("Could not stop cleanly: {err:#}"));
                        }
                        send(&engine);
                        break;
                    }
                    Ok(command) => {
                        match &command {
                            EngineCommand::Stop => auto.note_manual_stop(),
                            EngineCommand::Start => auto.note_manual_start(),
                            _ => {}
                        }
                        handle_command(&mut engine, command);
                        auto.step(&mut engine);
                        clock.mark();
                        send(&engine);
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        engine.tick();
                        auto.step(&mut engine);
                        clock.mark();
                        send(&engine);
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        let _ = engine.stop();
                        break;
                    }
                }
            }
        })
        .expect("failed to spawn the Duet engine worker")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::mock::MockBackend;
    use crate::demo;
    use crate::model::AppConfig;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    fn spawn_test_worker(
        mut engine: Engine,
    ) -> (
        std::sync::mpsc::Sender<EngineCommand>,
        async_channel::Receiver<Snapshot>,
        thread::JoinHandle<()>,
    ) {
        engine.tick();
        let (cmd_tx, cmd_rx) = channel();
        let (snapshot_tx, snapshot_rx) = async_channel::unbounded();
        let handle = spawn_worker(engine, cmd_rx, snapshot_tx);
        (cmd_tx, snapshot_rx, handle)
    }

    fn wait_for(
        rx: &async_channel::Receiver<Snapshot>,
        attempts: usize,
        mut predicate: impl FnMut(&Snapshot) -> bool,
    ) -> Snapshot {
        for _ in 0..attempts {
            let snapshot = rx
                .recv_blocking()
                .expect("worker should send snapshots while running");
            if predicate(&snapshot) {
                return snapshot;
            }
        }
        panic!("worker did not reach the expected state within {attempts} snapshots");
    }

    #[test]
    fn worker_saves_background_and_auto_session_settings() {
        let dir = std::env::temp_dir().join(format!(
            "duet-worker-settings-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("config.json");
        std::fs::create_dir_all(&dir).unwrap();
        let backend = MockBackend::new(Vec::new());
        let engine = Engine::new(
            Box::new(backend),
            AppConfig::default(),
            Some(path.clone()),
            None,
        );
        let (cmd_tx, rx, handle) = spawn_test_worker(engine);

        let initial = rx.recv_blocking().unwrap();
        assert!(!initial.config.hands_off.close_to_background);
        assert!(!initial.config.hands_off.auto_session);

        cmd_tx
            .send(EngineCommand::SetCloseToBackground { enabled: true })
            .unwrap();
        wait_for(&rx, 4, |snapshot| {
            snapshot.config.hands_off.close_to_background
        });
        cmd_tx
            .send(EngineCommand::SetAutoSession { enabled: true })
            .unwrap();
        let saved = wait_for(&rx, 4, |snapshot| snapshot.config.hands_off.auto_session);
        assert!(saved.config.hands_off.close_to_background);
        assert!(!saved.session.running, "no listeners are assigned");

        cmd_tx
            .send(EngineCommand::SetTrayIcon { enabled: true })
            .unwrap();
        wait_for(&rx, 4, |snapshot| snapshot.config.hands_off.tray_icon);
        cmd_tx
            .send(EngineCommand::SetGlobalShortcuts { enabled: true })
            .unwrap();
        wait_for(&rx, 4, |snapshot| {
            snapshot.config.hands_off.global_shortcuts
        });

        let on_disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(on_disk["hands_off"]["close_to_background"], true);
        assert_eq!(on_disk["hands_off"]["auto_session"], true);
        assert_eq!(on_disk["hands_off"]["tray_icon"], true);
        assert_eq!(on_disk["hands_off"]["global_shortcuts"], true);

        cmd_tx.send(EngineCommand::Quit).unwrap();
        drop(cmd_tx);
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_auto_starts_and_respects_manual_stop() {
        let mut config = demo::config();
        config.hands_off.auto_session = true;
        let backend = MockBackend::new(demo::devices());
        let engine = Engine::new(Box::new(backend), config, None, None);
        let (cmd_tx, rx, handle) = spawn_test_worker(engine);

        let started = wait_for(&rx, 4, |snapshot| snapshot.session.running);
        assert!(started.all_listeners_active());
        assert!(started.config.hands_off.auto_session);

        // A throwaway engine (no config path) remembers the autostart toggle
        // without writing a real login entry.
        cmd_tx
            .send(EngineCommand::SetStartAtLogin { enabled: true })
            .unwrap();
        wait_for(&rx, 4, |snapshot| snapshot.config.hands_off.start_at_login);

        cmd_tx.send(EngineCommand::Stop).unwrap();
        let stopped = wait_for(&rx, 6, |snapshot| !snapshot.session.running);
        assert!(!stopped.session.running);

        // Further ticks must not restart the session while the headphones
        // stay connected after a manual End Movie Night.
        std::thread::sleep(Duration::from_millis(250));
        cmd_tx.send(EngineCommand::Refresh).unwrap();
        let after = wait_for(&rx, 4, |_| true);
        assert!(!after.session.running);

        cmd_tx.send(EngineCommand::Quit).unwrap();
        drop(cmd_tx);
        handle.join().unwrap();
    }
}
