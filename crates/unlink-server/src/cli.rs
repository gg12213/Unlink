//! Command-line definition.

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(
    name = "unlink",
    version,
    about = "Open-source PC server for Quest wireless PC VR"
)]
pub struct Cli {
    /// Log verbosity (written to stderr only; never to disk).
    #[arg(long, global = true, value_enum, default_value_t = LogLevel::Warn, env = "UNLINK_LOG")]
    pub log_level: LogLevel,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
}

impl LogLevel {
    pub fn as_tracing(self) -> tracing::Level {
        match self {
            Self::Error => tracing::Level::ERROR,
            Self::Warn => tracing::Level::WARN,
            Self::Info => tracing::Level::INFO,
            Self::Debug => tracing::Level::DEBUG,
        }
    }
}

#[derive(Debug, Subcommand, PartialEq, Eq)]
pub enum Command {
    /// List headsets discoverable on the local network.
    Devices,
    /// Pair with a headset, confirming the on-screen code.
    Pair,
    /// Show the paired headset and the current connection stage.
    Status,
    /// Forget the paired headset and delete its stored credentials.
    Forget,
    /// Run the server and stream to the paired headset.
    Run,
    /// Developer tool: describe the transport frames in a hex string.
    /// Prints sizes and header fields only, never payload bytes.
    InspectFrames {
        /// Hex bytes; whitespace is ignored.
        hex: String,
    },
}
