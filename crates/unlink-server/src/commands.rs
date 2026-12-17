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
use crate::trust::{SecretStore, StoreError, open_default_store};

/// Exit code for command-line usage errors.
pub const EXIT_USAGE: u8 = 2;
/// Exit code for features that this build does not provide yet.
pub const EXIT_NOT_IMPLEMENTED: u8 = 3;
/// Exit code for invalid input to an implemented command.
pub const EXIT_INVALID_INPUT: u8 = 4;
/// Exit code for runtime failures (network, interrupt handler).
pub const EXIT_RUNTIME: u8 = 5;

/// Opens the credential store on demand, so commands that do not need it never touch it.
pub type StoreOpener<'a> = &'a dyn Fn() -> Result<Box<dyn SecretStore>, StoreError>;

pub fn run(command: &Command, out: &mut impl Write, err: &mut impl Write) -> ExitCode {
    ExitCode::from(execute(command, &open_default_store, out, err))
}

fn execute(
    command: &Command,
    open: StoreOpener<'_>,
    out: &mut impl Write,
    err: &mut impl Write,
) -> u8 {
    match command {
        Command::Pair { session } => crate::pair_cmd::pair(session, out, err),
        Command::Run { session } => crate::pair_cmd::run(session, out, err),
        Command::Status => status(open, out, err),
        Command::Forget => forget(open, out, err),
        Command::Doctor => {
            let stored = open()
                .and_then(|s| s.load())
                .map(|r| r.is_some())
                .map_err(|e| e.to_string());
            crate::setup::doctor_command(stored, out, err)
        }
        Command::UsbAudio {
            no_mic,
            keep_default_devices,
            tone,
            seconds,
        } => crate::usb_audio_cmd::run(
            crate::audio_system::Options {
                microphone: !no_mic,
                switch_defaults: !keep_default_devices,
            },
            *tone,
            *seconds,
            out,
            err,
        ),
        Command::Setup { driver_dir } => {
            crate::setup::setup_command(driver_dir.as_deref(), out, err)
        }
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
                Command::Pair { .. }
                | Command::Run { .. }
                | Command::Status
                | Command::Forget
                | Command::Doctor
                | Command::Setup { .. }
                | Command::UsbAudio { .. }
                | Command::InspectFrames { .. }
                | Command::Advertise { .. } => {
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

fn status(open: StoreOpener<'_>, out: &mut impl Write, err: &mut impl Write) -> u8 {
    let loaded = open().and_then(|s| s.load());
    match loaded {
        Ok(Some(rec)) => {
            let _ = writeln!(out, "Paired headset: yes (id {})", rec.short_fingerprint());
        }
        Ok(None) => {
            let _ = writeln!(out, "Paired headset: none");
        }
        Err(e) => {
            let _ = writeln!(err, "error: {e}");
            return EXIT_RUNTIME;
        }
    }
    let _ = writeln!(
        out,
        "Connection: not running (this command reports stored pairing only; live connection status arrives with the server loop)"
    );
    0
}

fn forget(open: StoreOpener<'_>, out: &mut impl Write, err: &mut impl Write) -> u8 {
    match open().and_then(|s| s.delete()) {
        Ok(true) => {
            let _ = writeln!(
                out,
                "Pairing removed. Pair again from the headset to reconnect."
            );
            0
        }
        Ok(false) => {
            let _ = writeln!(out, "No pairing was stored; nothing to remove.");
            0
        }
        Err(e) => {
            let _ = writeln!(err, "error: could not remove the pairing: {e}");
            EXIT_RUNTIME
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trust::MemoryStore;

    fn run_cmd(c: Command) -> (u8, String, String) {
        let (mut o, mut e) = (Vec::new(), Vec::new());
        let code = execute(&c, &|| Ok(Box::new(MemoryStore::default())), &mut o, &mut e);
        (
            code,
            String::from_utf8(o).unwrap(),
            String::from_utf8(e).unwrap(),
        )
    }

    #[test]
    fn unimplemented_commands_fail_loudly_without_success_text() {
        let (code, out, err) = run_cmd(Command::Devices);
        assert_eq!(code, EXIT_NOT_IMPLEMENTED);
        assert!(out.is_empty());
        assert!(err.contains("not implemented"));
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

#[cfg(test)]
mod store_command_tests {
    use super::*;
    use crate::pairing_machine::Secret64;
    use crate::trust::{MemoryStore, TrustRecord};
    use std::sync::Arc;

    fn rec() -> TrustRecord {
        TrustRecord {
            client_fingerprint: [0xcd; 32],
            streaming_secret: Secret64([1; 64]),
            paired_at_unix: 5,
        }
    }

    fn run_with(store: &Arc<MemoryStore>, c: Command) -> (u8, String, String) {
        struct Shared(Arc<MemoryStore>);
        impl SecretStore for Shared {
            fn load(&self) -> Result<Option<TrustRecord>, StoreError> {
                self.0.load()
            }
            fn save(&self, r: &TrustRecord) -> Result<(), StoreError> {
                self.0.save(r)
            }
            fn delete(&self) -> Result<bool, StoreError> {
                self.0.delete()
            }
        }
        let s = Arc::clone(store);
        let (mut o, mut e) = (Vec::new(), Vec::new());
        let code = execute(
            &c,
            &move || Ok(Box::new(Shared(Arc::clone(&s)))),
            &mut o,
            &mut e,
        );
        (
            code,
            String::from_utf8(o).unwrap(),
            String::from_utf8(e).unwrap(),
        )
    }

    #[test]
    fn status_and_forget_follow_the_stored_state() {
        let store = Arc::new(MemoryStore::default());
        let (code, out, _) = run_with(&store, Command::Status);
        assert_eq!(code, 0);
        assert!(out.contains("Paired headset: none") && out.contains("not running"));
        assert!(
            run_with(&store, Command::Forget)
                .1
                .contains("nothing to remove")
        );

        store.save(&rec()).unwrap();
        let (code, out, _) = run_with(&store, Command::Status);
        assert_eq!(code, 0);
        assert!(out.contains("yes (id cdcdcdcd)"));
        assert!(
            !out.contains(&"cd".repeat(8)),
            "full fingerprint is never printed"
        );

        assert!(
            run_with(&store, Command::Forget)
                .1
                .contains("Pairing removed")
        );
        assert!(run_with(&store, Command::Status).1.contains("none"));
    }

    #[test]
    fn corrupt_or_unavailable_storage_is_an_error_not_success() {
        let store = Arc::new(MemoryStore::default());
        store.put_raw(vec![0; 3]);
        let (code, out, err) = run_with(&store, Command::Status);
        assert_eq!(code, EXIT_RUNTIME);
        assert!(out.is_empty() && err.contains("unlink forget"));
        // Forget clears the corrupt record.
        assert_eq!(run_with(&store, Command::Forget).0, 0);

        let (mut o, mut e) = (Vec::new(), Vec::new());
        let code = execute(
            &Command::Forget,
            &|| Err(StoreError::Unavailable("no keyring".into())),
            &mut o,
            &mut e,
        );
        assert_eq!(code, EXIT_RUNTIME);
        assert!(o.is_empty() && String::from_utf8(e).unwrap().contains("no keyring"));
    }
}
