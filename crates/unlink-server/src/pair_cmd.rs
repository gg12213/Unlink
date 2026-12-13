//! `unlink pair`: advertise, accept the headset's two sockets, run the pairing
//! driver, and show the confirmation code for the user to compare.
//!
//! Pairing can complete end to end against a simulated headset (see
//! `tests/split_relay.rs`). Against a real headset it is unverified: the
//! `InviteOk` bytes and the Pairing-after-confirmation ordering are untested on
//! hardware, so a failure there is expected to be informative, not a bug report.

use std::io::{BufRead, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{SystemTime, UNIX_EPOCH};

use unlink_tls::Randomness;

use crate::commands::{EXIT_INVALID_INPUT, EXIT_RUNTIME};
use crate::discovery::{Advertisement, Responder};
use crate::identity::load_or_create;
use crate::listener::{NetEvent, Outcome, run_pairing_held};
use crate::mdns_io::{MulticastSocket, serve};
use crate::pairing_driver::{DriverConfig, Notice, OfficialInviteOk, PairingDriver};
use crate::pairing_machine::{Secret64, Timeouts};
use crate::trust::{Slot, TrustRecord, TrustStore, open_raw_store};
use unlink_proto::media::Image;
use unlink_proto::slice::SliceKey;

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

pub fn pair(
    address: Ipv4Addr,
    port: u16,
    launch_port: u16,
    test_image: Option<&std::path::Path>,
    out: &mut impl Write,
    err: &mut impl Write,
) -> u8 {
    if address.is_unspecified()
        || address.is_loopback()
        || address.is_multicast()
        || address.is_broadcast()
    {
        let _ = writeln!(
            err,
            "error: `--address` must be a unicast LAN address, not {address}"
        );
        return EXIT_INVALID_INPUT;
    }
    match run(address, port, launch_port, test_image, out) {
        Ok(code) => code,
        Err(msg) => {
            let _ = writeln!(err, "error: {msg}");
            EXIT_RUNTIME
        }
    }
}

fn run(
    address: Ipv4Addr,
    port: u16,
    launch_port: u16,
    test_image: Option<&std::path::Path>,
    out: &mut impl Write,
) -> Result<u8, String> {
    let image = test_image
        .map(|p| {
            let bytes = std::fs::read(p).map_err(|e| format!("cannot read the test image: {e}"))?;
            unlink_proto::media::split_annex_b(&bytes).map_err(|e| format!("test image: {e}"))
        })
        .transpose()?;
    if let Some(i) = &image {
        let _ = writeln!(
            out,
            "Test image loaded ({} bytes of picture data); it will be sent after launch.",
            i.video.len()
        );
    }
    let key_store = open_raw_store(Slot::ServerKey).map_err(|e| e.to_string())?;
    let trust = TrustStore(open_raw_store(Slot::Trust).map_err(|e| e.to_string())?);
    let trusted = crate::trust::SecretStore::load(&trust)
        .map_err(|e| e.to_string())?
        .map(|r| r.client_fingerprint);
    let identity_key = {
        // Validate the identity up front so a storage problem fails before anything is advertised.
        let id = load_or_create(key_store.as_ref(), now_unix()).map_err(|e| e.to_string())?;
        drop(id);
        key_store
            .get()
            .map_err(|e| e.to_string())?
            .ok_or("server key missing after creation")?
    };

    let listener = TcpListener::bind(SocketAddr::from((address, port)))
        .map_err(|e| format!("cannot listen on {address}:{port}: {e}"))?;
    let bound = listener.local_addr().map_err(|e| e.to_string())?.port();
    let launch_listener =
        TcpListener::bind(SocketAddr::from((address, launch_port))).map_err(|e| {
            format!("cannot listen for the launch connection on {address}:{launch_port}: {e}")
        })?;
    let launch_bound = launch_listener
        .local_addr()
        .map_err(|e| e.to_string())?
        .port();

    let stop = Arc::new(AtomicBool::new(false));
    let mut mdns = MulticastSocket::open(address).map_err(|e| {
        format!("cannot open the mDNS socket on {address}: {e}\nhint: the address must belong to one of this PC's network adapters, and the firewall must allow UDP 5353.")
    })?;
    let responder = Responder::new(Advertisement::new(address, bound, None));
    let advertiser = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || serve(&mut mdns, &responder, &stop))
    };

    let (tx, rx) = mpsc::channel();
    {
        let tx = tx.clone();
        ctrlc::set_handler(move || {
            let _ = tx.send(NetEvent::Cancel);
        })
        .map_err(|e| format!("cannot install the interrupt handler: {e}"))?;
    }
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                let ev = match line.trim().to_ascii_lowercase().as_str() {
                    "y" | "yes" => NetEvent::UserConfirmed,
                    "n" | "no" => NetEvent::UserRejected,
                    _ => continue,
                };
                if tx.send(ev).is_err() {
                    return;
                }
            }
        });
    }

    let _ = writeln!(
        out,
        "Waiting for a headset. On the headset, open the Link / Air Link screen and choose this PC (\"Unlink\"). Press Ctrl-C to stop."
    );
    let _ = out.flush();

    let make = |now_ms: u64| {
        let identity =
            crate::identity::from_key(&identity_key, now_unix()).expect("key was validated above");
        PairingDriver::new(
            DriverConfig {
                identity,
                randomness: Randomness::generate().expect("system randomness"),
                server_value: {
                    let mut v = [0u8; 64];
                    getrandom::fill(&mut v).expect("system randomness");
                    Secret64(v)
                },
                trusted_fingerprint: trusted,
                launch_port: launch_bound,
                timeouts: Timeouts::default(),
                tls_timeout_ms: 15_000,
            },
            OfficialInviteOk,
            now_ms,
        )
    };

    let mut shown = |n: &Notice| match n {
        Notice::TlsEstablished => {
            let _ = writeln!(out, "Headset connected over a secure channel.");
        }
        Notice::InviteReceived { session_type } => {
            let _ = writeln!(
                out,
                "Headset sent its invitation (session type {session_type})."
            );
        }
        Notice::ShowCode(code) => {
            let _ = writeln!(
                out,
                "Confirm this code matches the one on the headset: {}\nType y and Enter if it matches, n if it does not.",
                code.reveal()
            );
        }
        Notice::Paired(_) | Notice::Failed(_) => {}
    };
    let result = run_pairing_held(listener, tx.clone(), &rx, 10_000, make, &mut shown);

    let code = match result.map_err(|e| format!("listener failed: {e}")) {
        Ok((Outcome::Paired(p), held)) => {
            let record = TrustRecord::from_outcome(&p, now_unix() as u64);
            crate::trust::SecretStore::save(&trust, &record)
                .map_err(|e| format!("paired, but the trust record could not be saved: {e}"))?;
            let _ = writeln!(out, "Paired. Headset id {}.", record.short_fingerprint());
            let _ = writeln!(
                out,
                "Waiting for the headset's launch connection (streaming is not implemented yet). Press Ctrl-C to stop."
            );
            let _ = out.flush();
            let media = image.map(|i| (unlink_proto::media::media_key(&p.streaming_secret.0), i));
            serve_launch(launch_listener, tx, &rx, media, out);
            // Held open until the launch session ends: the headset closes its side as soon as ours
            // does, and then no longer offers Launch.
            for s in &held {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
            Ok(0)
        }
        Ok((Outcome::Failed(f), _)) => Err(f.guidance()),
        Ok((Outcome::Cancelled, _)) => {
            let _ = writeln!(out, "Cancelled. Nothing was paired.");
            Ok(0)
        }
        Err(e) => Err(e),
    };
    stop.store(true, Ordering::Relaxed);
    let _ = advertiser.join();
    code
}

/// Run the raw launch connection after a successful pairing and report what happens.
fn serve_launch(
    listener: TcpListener,
    tx: mpsc::Sender<NetEvent>,
    rx: &mpsc::Receiver<NetEvent>,
    media: Option<(SliceKey, Image)>,
    out: &mut impl Write,
) {
    use crate::control_session::{Failure, Notice, Stage, Timeouts};
    use crate::launch_io::{LaunchOutcome, run_launch};
    let out = std::cell::RefCell::new(out);
    let mut on_notice = |n: &Notice| {
        let mut o = out.borrow_mut();
        match n {
            Notice::Reached(s) => {
                let _ = writeln!(o, "Launch: {}.", s.describe());
            }
            Notice::ClockSynced => {
                let _ = writeln!(o, "Launch: clock synchronised.");
            }
            Notice::StillImageSent => {
                let _ = writeln!(o, "Launch: test image sent.");
            }
            Notice::MeshSent => {
                let _ = writeln!(o, "Launch: mesh sent; repeating the image at 15 frames/s.");
            }
            Notice::RuntimeIpc(r) => {
                let _ = writeln!(o, "Launch: runtime IPC {r:?}.");
            }
            Notice::Failed(Failure::HeadsetClosed(Stage::Established)) => {}
            Notice::Failed(f) => {
                let _ = writeln!(o, "Launch ended: {}", f.guidance());
            }
        }
    };
    let mut on_topics = |counts: &crate::launch_io::TopicCounts| {
        let list: Vec<String> = counts
            .iter()
            .map(|((class, tag), n)| format!("{class:#04x}/{tag:#04x}: {n}"))
            .collect();
        let _ = writeln!(
            out.borrow_mut(),
            "Topic frames received (class/tag: count): {}",
            list.join(", ")
        );
    };
    match run_launch(
        listener,
        tx,
        rx,
        10_000,
        Timeouts::default(),
        media,
        &mut on_notice,
        &mut on_topics,
    ) {
        Ok(LaunchOutcome::Cancelled) => {
            let _ = writeln!(out.borrow_mut(), "Stopped.");
        }
        Ok(LaunchOutcome::Ended(_)) => {}
        Err(e) => {
            let _ = writeln!(out.borrow_mut(), "error: launch listener failed: {e}");
        }
    }
}
