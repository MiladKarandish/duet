//! Duet — movie nights for two (up to four) on Linux, built on PipeWire.

pub mod audio;
pub mod bluez;
pub mod cli;
pub mod config;
pub mod demo;
pub mod engine;
pub mod hands_off;
pub mod measure;
pub mod media;
pub mod model;
pub mod qr;
pub mod remote;
pub mod runtime;
pub mod tone;
pub mod worker;

#[cfg(feature = "gui")]
pub mod ui;

#[cfg(not(feature = "gui"))]
pub mod ui {
    /// GUI stub for builds without the `gui` feature.
    pub fn run(_auto_start: bool, _demo: bool) -> anyhow::Result<()> {
        anyhow::bail!(
            "this build of Duet has no GUI; use the command line (`duet status`, `duet start --headless`, `duet doctor`)"
        )
    }

    pub fn run_background(_demo: bool) -> anyhow::Result<()> {
        run(false, _demo)
    }

    pub fn run_play(_file: std::path::PathBuf) -> anyhow::Result<()> {
        run(false, false)
    }
}
