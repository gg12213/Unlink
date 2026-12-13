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
    /// List headsets seen on the local network (not available: headsets do not advertise).
    Devices,
    /// Pair with a headset, confirming the on-screen code.
    Pair {
        /// This PC's IPv4 address on the headset's network.
        #[arg(long)]
        address: std::net::Ipv4Addr,
        /// Port to listen on (default: a free port chosen by the OS, advertised to the headset).
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// Port for the launch connection the headset opens after pairing (default 52161).
        #[arg(long, default_value_t = 52161)]
        launch_port: u16,
        /// After launch, show this HEVC still image (an Annex B `.hevc` file with parameter sets and
        /// an IDR picture) on the headset. Diagnostic; no video encoder is involved.
        #[arg(long)]
        test_image: Option<std::path::PathBuf>,
        /// Print head pose and controller button changes (raw bits) while streaming.
        #[arg(long)]
        show_tracking: bool,
    },
    /// Show the paired headset and the current connection stage.
    Status,
    /// Forget the paired headset and delete its stored credentials.
    Forget,
    /// Wait for the paired headset, confirm it on this PC automatically, and serve its session.
    /// Repeats with bounded backoff until interrupted. Requires `unlink pair` first.
    Run {
        /// This PC's IPv4 address on the headset's network.
        #[arg(long)]
        address: std::net::Ipv4Addr,
        /// Port to listen on (default: a free port chosen by the OS, advertised to the headset).
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// Port for the launch connection the headset opens after pairing (default 52161).
        #[arg(long, default_value_t = 52161)]
        launch_port: u16,
        /// Show this HEVC still image (see `pair --test-image`) once the headset launches.
        #[arg(long)]
        test_image: Option<std::path::PathBuf>,
        /// Print head pose and controller button changes (raw bits) while streaming.
        #[arg(long)]
        show_tracking: bool,
    },
    /// Advertise this PC to headsets over mDNS until interrupted (diagnostic).
    /// Only advertises: nothing accepts connections yet, so a headset that selects it will fail.
    Advertise {
        /// This PC's IPv4 address on the headset's network.
        #[arg(long)]
        address: std::net::Ipv4Addr,
        /// Port for the v2 service (the one this server will listen on).
        #[arg(long)]
        port: u16,
        /// Optional port for the legacy service.
        #[arg(long)]
        legacy_port: Option<u16>,
    },
    /// Developer tool: describe the transport frames in a hex string.
    /// Prints sizes and header fields only, never payload bytes.
    InspectFrames {
        /// Hex bytes; whitespace is ignored.
        hex: String,
    },
}
