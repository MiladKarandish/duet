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

            engine.tick();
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
                        handle_command(&mut engine, command);
                        clock.mark();
                        send(&engine);
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        engine.tick();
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
