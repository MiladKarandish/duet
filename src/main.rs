use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "duet",
    version,
    about = "Movie nights for two or up to four on Linux — one PC, shared audio, separate volume, in sync",
    subcommand_precedence_over_arg = true
)]
struct Cli {
    /// Preview the interface with two simulated headphones (no audio is touched)
    #[arg(long, global = true)]
    demo: bool,
    /// Start hidden in the background (used by the login autostart entry)
    #[arg(long, global = true)]
    background: bool,
    /// A movie file to play on all headphones (starts Movie Night if needed)
    #[arg(value_name = "FILE")]
    file: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// List the output devices Duet can use
    Devices,
    /// Show the current session and listener status
    Status,
    /// Start a Duet session (opens the window, or runs headless with --headless)
    Start {
        /// Run in the terminal without opening the window (Ctrl+C ends the session)
        #[arg(long)]
        headless: bool,
    },
    /// Stop a running session and clean up after a crash
    Stop,
    /// Check the environment and audio quality
    Doctor,
    /// Play the sync test tone through a running session
    Tone,
    /// Show reported Bluetooth latency and the recommended player lip-sync offset
    LipSync,
    /// Start Movie Night if needed and play a movie in mpv on all headphones
    Play {
        /// Video file to play
        file: PathBuf,
    },
}

fn main() {
    let cli = Cli::parse();
    let result = if cli.background && (cli.command.is_some() || cli.file.is_some()) {
        Err(anyhow::anyhow!(
            "--background can only be used on its own (it is meant for the login autostart entry)"
        ))
    } else {
        match (cli.command, cli.file) {
            (None, Some(file)) => {
                if cli.demo {
                    Err(anyhow::anyhow!("--demo does not play movie files"))
                } else {
                    duet::ui::run_play(file)
                }
            }
            (None, None) => {
                if cli.background {
                    duet::ui::run_background(cli.demo)
                } else {
                    duet::ui::run(false, cli.demo)
                }
            }
            (Some(Command::Start { headless: false }), None) => duet::ui::run(true, cli.demo),
            (Some(Command::Play { file }), None) => {
                if cli.demo {
                    Err(anyhow::anyhow!(
                        "--demo only works with the GUI (`duet --demo` or `duet start --demo`)"
                    ))
                } else {
                    duet::ui::run_play(file)
                }
            }
            (Some(_), Some(_)) => Err(anyhow::anyhow!(
                "pass either a movie file or a subcommand, not both"
            )),
            (Some(command), None) => {
                if cli.demo {
                    Err(anyhow::anyhow!(
                        "--demo only works with the GUI (`duet --demo` or `duet start --demo`)"
                    ))
                } else {
                    match command {
                        Command::Devices => duet::cli::cmd_devices(),
                        Command::Status => duet::cli::cmd_status(),
                        Command::Start { headless: true } => duet::cli::cmd_start_headless(),
                        Command::Start { headless: false } => unreachable!("handled above"),
                        Command::Stop => duet::cli::cmd_stop(),
                        Command::Doctor => duet::cli::cmd_doctor(),
                        Command::Tone => duet::cli::cmd_tone(),
                        Command::LipSync => duet::cli::cmd_lip_sync(),
                        Command::Play { .. } => unreachable!("handled above"),
                    }
                }
            }
        }
    };
    if let Err(err) = result {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}
