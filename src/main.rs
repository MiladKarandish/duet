use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "duet",
    version,
    about = "Movie nights for two or up to four on Linux — one PC, shared audio, separate volume, in sync"
)]
struct Cli {
    /// Preview the interface with two simulated headphones (no audio is touched)
    #[arg(long, global = true)]
    demo: bool,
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
}

fn main() {
    let cli = Cli::parse();
    let result = match cli.command {
        None => duet::ui::run(false, cli.demo),
        Some(Command::Start { headless: false }) => duet::ui::run(true, cli.demo),
        Some(command) => {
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
                }
            }
        }
    };
    if let Err(err) = result {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}
