//! Unlink server: command-line front end.
//!
//! Milestone 1 provides the CLI skeleton and the protocol foundation
//! (`unlink-proto`). Commands whose backing feature does not exist yet fail
//! with an explicit "not implemented" error and a distinct exit code; they
//! never print success.

pub mod audio_capture;
pub mod audio_mic;
pub mod audio_system;
pub mod cli;
pub mod commands;
pub mod console;
pub mod control_session;
pub mod correlator;
pub mod discovery;
pub mod doctor;
pub mod driver_feed;
pub mod driver_link_io;
pub mod encoder;
pub mod identity;
pub mod latency;
pub mod launch_io;
pub mod listener;
pub mod mdns_io;
pub mod pair_cmd;
pub mod pairing_driver;
pub mod pairing_machine;
pub mod setup;
pub mod supervisor;
pub mod trust;
pub mod usb_audio;
pub mod usb_audio_cmd;

use std::process::ExitCode;

use clap::Parser;

/// Process entry point, kept out of `main.rs` so it stays testable.
pub fn main_entry() -> ExitCode {
    let cli = match cli::Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            let _ = e.print();
            return ExitCode::from(if e.use_stderr() {
                commands::EXIT_USAGE
            } else {
                0
            });
        }
    };
    init_logging(cli.log_level);
    let stdout = std::io::stdout();
    let mut out = console::Detached::new(stdout);
    // Not locked: background threads (USB audio) print to stderr while a command runs.
    commands::run(&cli.command, &mut out, &mut std::io::stderr())
}

/// Logs go to stderr only; nothing is written to disk. The default level is
/// `warn`; `RUST_LOG`-style filters are intentionally not honored so a stray
/// environment variable cannot enable verbose output unnoticed.
fn init_logging(level: cli::LogLevel) {
    let _ = tracing_subscriber::fmt()
        .with_max_level(level.as_tracing())
        .with_writer(std::io::stderr)
        .with_target(false)
        .try_init();
}
