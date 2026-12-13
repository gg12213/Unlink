//! Command execution. All output goes through the supplied writers so the
//! behavior is testable without spawning a process.

use std::io::Write;
use std::net::Ipv4Addr;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use unlink_proto::transport::FrameDecoder;

use crate::cli::Command;
use crate::discovery::{Advertisement, INSTANCE, Responder};
use crate::mdns_io::{MulticastSocket, serve};

/// Exit code for command-line usage errors.
pub const EXIT_USAGE: u8 = 2;
/// Exit code for features that this build does not provide yet.
pub const EXIT_NOT_IMPLEMENTED: u8 = 3;
/// Exit code for invalid input to an implemented command.
pub const EXIT_INVALID_INPUT: u8 = 4;
/// Exit code for runtime failures (network, interrupt handler).
pub const EXIT_RUNTIME: u8 = 5;

pub fn run(command: &Command, out: &mut impl Write, err: &mut impl Write) -> ExitCode {
    ExitCode::from(execute(command, out, err))
}

fn execute(command: &Command, out: &mut impl Write, err: &mut impl Write) -> u8 {
    match command {
        Command::Advertise {
            address,
            port,
            legacy_port,
        } => advertise(*address, *port, *legacy_port, out, err),
        Command::InspectFrames { hex } => match decode_hex(hex) {
            Ok(bytes) => inspect_frames(&bytes, out, err),
            Err(msg) => {
                let _ = writeln!(err, "error: {msg}");
                EXIT_INVALID_INPUT
            }
        },
        other => {
            let (name, needs) = match other {
                Command::Devices => (
                    "devices",
                    "the pairing listener, since headsets announce themselves only by connecting",
                ),
                Command::Pair => ("pair", "the pairing handshake"),
                Command::Status => ("status", "pairing storage and the connection state machine"),
                Command::Forget => ("forget", "secure credential storage"),
                Command::Run => ("run", "the streaming session"),
                Command::InspectFrames { .. } | Command::Advertise { .. } => {
                    unreachable!("handled above")
                }
            };
            let _ = writeln!(
                err,
                "error: `unlink {name}` is not implemented yet; it needs {needs}, which a later milestone provides."
            );
            EXIT_NOT_IMPLEMENTED
        }
    }
}

fn inspect_frames(bytes: &[u8], out: &mut impl Write, err: &mut impl Write) -> u8 {
    let mut decoder = FrameDecoder::new();
    decoder.push(bytes);
    let mut count = 0usize;
    while let Some(frame) = decoder.next_frame() {
        count += 1;
        let _ = writeln!(
            out,
            "frame {count}: class={:#04x} channel={:#04x} payload_words={} payload_bytes={}",
            frame.header.class,
            frame.header.channel,
            frame.header.payload_words,
            frame.payload.len()
        );
    }
    match decoder.finish() {
        Ok(()) => {
            let _ = writeln!(out, "{count} complete frame(s)");
            0
        }
        Err(e) => {
            let _ = writeln!(err, "error: {count} complete frame(s) then {e}");
            EXIT_INVALID_INPUT
        }
    }
}

fn decode_hex(s: &str) -> Result<Vec<u8>, String> {
    let digits: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if digits.len() % 2 != 0 {
        return Err("hex input has an odd number of digits".into());
    }
    digits
        .chunks(2)
        .map(|p| {
            let v = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
            match (v(p[0]), v(p[1])) {
                (Some(h), Some(l)) => Ok(h << 4 | l),
                _ => Err("hex input contains a non-hex character".to_string()),
            }
        })
        .collect()
}

/// Validate the advertised address and port; returns a user-facing error.
fn validate_advertisement(
    address: Ipv4Addr,
    port: u16,
    legacy_port: Option<u16>,
) -> Result<Advertisement, String> {
    if address.is_unspecified()
        || address.is_loopback()
        || address.is_multicast()
        || address.is_broadcast()
    {
        return Err(format!(
            "`--address` must be a unicast LAN address, not {address}"
        ));
    }
    if port == 0 || legacy_port == Some(0) {
        return Err("ports must be 1-65535".into());
    }
    if legacy_port == Some(port) {
        return Err("`--legacy-port` must differ from `--port`".into());
    }
    Ok(Advertisement::new(address, port, legacy_port))
}

fn advertise(
    address: Ipv4Addr,
    port: u16,
    legacy_port: Option<u16>,
    out: &mut impl Write,
    err: &mut impl Write,
) -> u8 {
    let ad = match validate_advertisement(address, port, legacy_port) {
        Ok(ad) => ad,
        Err(msg) => {
            let _ = writeln!(err, "error: {msg}");
            return EXIT_INVALID_INPUT;
        }
    };
    let stop = Arc::new(AtomicBool::new(false));
    let handler_stop = Arc::clone(&stop);
    if let Err(e) = ctrlc::set_handler(move || handler_stop.store(true, Ordering::Relaxed)) {
        let _ = writeln!(err, "error: cannot install the interrupt handler: {e}");
        return EXIT_RUNTIME;
    }
    let mut socket = match MulticastSocket::open(address) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(
                err,
                "error: cannot open the mDNS socket on {address}: {e}\n\
                 hint: the address must belong to one of this PC's network adapters, and the firewall must allow UDP 5353."
            );
            return EXIT_RUNTIME;
        }
    };
    let _ = writeln!(
        out,
        "Advertising as \"{INSTANCE}\" (diagnostic only: nothing accepts connections yet). Press Ctrl-C to stop."
    );
    let result = serve(&mut socket, &Responder::new(ad), &stop);
    match result {
        Ok(stats) => {
            let _ = writeln!(
                out,
                "Stopped after answering {} query(ies); goodbye sent.",
                stats.queries_answered
            );
            0
        }
        Err(e) => {
            let _ = writeln!(err, "error: discovery stopped: {e}");
            EXIT_RUNTIME
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_cmd(c: Command) -> (u8, String, String) {
        let (mut o, mut e) = (Vec::new(), Vec::new());
        let code = execute(&c, &mut o, &mut e);
        (
            code,
            String::from_utf8(o).unwrap(),
            String::from_utf8(e).unwrap(),
        )
    }

    #[test]
    fn unimplemented_commands_fail_loudly_without_success_text() {
        for c in [
            Command::Devices,
            Command::Pair,
            Command::Status,
            Command::Forget,
            Command::Run,
        ] {
            let (code, out, err) = run_cmd(c);
            assert_eq!(code, EXIT_NOT_IMPLEMENTED);
            assert!(out.is_empty());
            assert!(err.contains("not implemented"));
        }
    }

    #[test]
    fn advertise_rejects_bad_arguments_before_touching_the_network() {
        let bad = [
            ("0.0.0.0", 1, None),
            ("127.0.0.1", 1, None),
            ("224.0.0.251", 1, None),
            ("255.255.255.255", 1, None),
            ("192.0.2.10", 0, None),
            ("192.0.2.10", 5, Some(0)),
            ("192.0.2.10", 5, Some(5)),
        ];
        for (a, p, l) in bad {
            let (code, out, err) = run_cmd(Command::Advertise {
                address: a.parse().unwrap(),
                port: p,
                legacy_port: l,
            });
            assert_eq!(code, EXIT_INVALID_INPUT, "{a} {p} {l:?}");
            assert!(out.is_empty() && err.starts_with("error:"));
        }
        assert!(validate_advertisement("192.0.2.10".parse().unwrap(), 51359, Some(51360)).is_ok());
    }

    #[test]
    fn inspect_frames_reports_headers_only() {
        let (code, out, _) = run_cmd(Command::InspectFrames {
            hex: "10 0a 02 00 deadbeef cafebabe 01 02 00 00".into(),
        });
        assert_eq!(code, 0);
        assert!(out.contains("frame 1: class=0x10 channel=0x0a payload_words=2 payload_bytes=8"));
        assert!(out.contains("frame 2:"));
        assert!(out.contains("2 complete frame(s)"));
        assert!(!out.to_lowercase().contains("dead") && !out.to_lowercase().contains("cafe"));
    }

    #[test]
    fn inspect_frames_rejects_truncation_and_bad_hex() {
        assert_eq!(
            run_cmd(Command::InspectFrames {
                hex: "10 0a 02 00 01".into()
            })
            .0,
            EXIT_INVALID_INPUT
        );
        assert_eq!(
            run_cmd(Command::InspectFrames { hex: "abc".into() }).0,
            EXIT_INVALID_INPUT
        );
        assert_eq!(
            run_cmd(Command::InspectFrames { hex: "zz".into() }).0,
            EXIT_INVALID_INPUT
        );
    }
}
