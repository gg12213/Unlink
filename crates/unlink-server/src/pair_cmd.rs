//! `unlink pair` and `unlink run`: advertise, accept the headset's two sockets, run the pairing
//! driver, then serve the launch connection.
//!
//! `pair` is the first-time flow: the user compares the code and types `y`. `run` needs a stored
//! trust record, requires the headset's certificate to match it (a changed certificate is fatal,
//! not retried), confirms the code on the PC side automatically because that certificate is
//! already trusted, and repeats attempts under a bounded-backoff supervisor until interrupted.
//! Each `run` attempt performs a fresh pairing handshake, which is all this server knows how to
//! do: how a paired headset would reconnect without one is not established in the protocol notes.
//!
//! Verified end to end on one headset for `pair`; `run` is unverified on hardware.

use std::io::{BufRead, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use unlink_tls::Randomness;

use crate::cli::SessionArgs;
use crate::commands::{EXIT_INVALID_INPUT, EXIT_RUNTIME};
use crate::control_session::{Media, Video};
use crate::discovery::{Advertisement, Responder};
use crate::driver_feed::DriverFeed;
use crate::encoder::{EncoderConfig, LiveVideo, default_ffmpeg};
use crate::identity::load_or_create;
use crate::listener::{NetEvent, Outcome, run_pairing_held};
use crate::mdns_io::{MulticastSocket, serve};
use crate::pairing_driver::{DriverConfig, DriverFailure, Notice, OfficialInviteOk, PairingDriver};
use crate::pairing_machine::{Failure as PairFailure, Secret64, Timeouts};
use crate::supervisor::{Attempt, Ending, Policy, supervise};
use crate::trust::{Slot, TrustRecord, TrustStore, open_raw_store};
use unlink_proto::media::Image;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Pair,
    Run,
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// The address to serve on: the one given, else the local address of the interface the OS would use
/// to reach another host. A UDP `connect` only picks a route; nothing is sent.
fn resolve_address(given: Option<std::net::Ipv4Addr>) -> Result<std::net::Ipv4Addr, String> {
    if let Some(a) = given {
        return Ok(a);
    }
    let probe = std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0))
        .and_then(|s| {
            s.connect((std::net::Ipv4Addr::new(192, 0, 2, 1), 9))?;
            s.local_addr()
        })
        .map_err(|e| {
            format!("cannot work out this PC's network address ({e}); pass `--address`")
        })?;
    match probe.ip() {
        std::net::IpAddr::V4(a) if !a.is_unspecified() && !a.is_loopback() => Ok(a),
        _ => Err("cannot work out this PC's network address; pass `--address`".into()),
    }
}

pub fn pair(opts: &SessionArgs, out: &mut impl Write, err: &mut impl Write) -> u8 {
    start(Mode::Pair, opts, out, err)
}

pub fn run(opts: &SessionArgs, out: &mut impl Write, err: &mut impl Write) -> u8 {
    start(Mode::Run, opts, out, err)
}

fn start(mode: Mode, opts: &SessionArgs, out: &mut impl Write, err: &mut impl Write) -> u8 {
    if ![72, 80, 90, 120].contains(&opts.refresh_hz) {
        let _ = writeln!(err, "error: --refresh-hz must be 72, 80, 90 or 120.");
        return EXIT_INVALID_INPUT;
    }
    let address = match resolve_address(opts.address) {
        Ok(a) => a,
        Err(msg) => {
            let _ = writeln!(err, "error: {msg}");
            return EXIT_INVALID_INPUT;
        }
    };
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
    match serve_all(mode, opts, out) {
        Ok(code) => code,
        Err(msg) => {
            let _ = writeln!(err, "error: {msg}");
            EXIT_RUNTIME
        }
    }
}

/// Everything an attempt needs that outlives it.
struct Context {
    listener: TcpListener,
    launch_listener: TcpListener,
    launch_bound: u16,
    tx: mpsc::Sender<NetEvent>,
    rx: mpsc::Receiver<NetEvent>,
    trust: TrustStore,
    trusted: Option<[u8; 32]>,
    /// Set when the headset presented a different certificate than the stored one: the next
    /// attempt asks for the on-screen code instead of confirming automatically.
    relaxed: std::sync::atomic::AtomicBool,
    identity_key: Vec<u8>,
    video: Option<Source>,
    fps: u32,
    refresh_hz: u32,
    floor: bool,
    tone: bool,
    audio: Option<std::sync::Mutex<crate::audio_system::AudioSetup>>,
    show_tracking: bool,
}

/// The picture source chosen on the command line, living for the whole run.
enum Source {
    Still(Image),
    Live(LiveVideo),
    /// Frames come from the SteamVR driver over the local link.
    Driver(DriverFeed),
    /// Audio only.
    Silent,
}

impl Source {
    /// This attempt's media: the key comes from this attempt's pairing secret.
    fn media(
        &self,
        secret: &[u8; 64],
        fps: u32,
        refresh_hz: u32,
        tone: bool,
        (audio, mic): (
            Option<crate::control_session::AudioSource>,
            Option<crate::audio_mic::MicSink>,
        ),
        floor: bool,
    ) -> Media {
        let key = unlink_proto::media::media_key(secret);
        match self {
            Source::Still(image) => Media {
                key,
                video: Video::Still(image.clone()),
                fps: 15,
                refresh_hz,
                haptics: None,
                audio,
                mic,
                floor,
                tone,
            },
            Source::Silent => Media {
                key,
                video: Video::None,
                fps,
                refresh_hz,
                haptics: None,
                audio,
                mic,
                floor,
                tone,
            },
            Source::Driver(feed) => Media {
                key,
                video: Video::Stream(feed.source()),
                fps: feed.fps().unwrap_or(fps),
                refresh_hz,
                haptics: Some(crate::control_session::HapticSource(feed.haptic_source())),
                audio,
                mic,
                floor,
                tone,
            },
            Source::Live(live) => Media {
                key,
                video: Video::Live(live.source()),
                fps,
                refresh_hz,
                haptics: None,
                audio,
                mic,
                floor,
                tone,
            },
        }
    }
}

fn load_source(opts: &SessionArgs, out: &mut impl Write) -> Result<Option<Source>, String> {
    if let Some(p) = &opts.test_image {
        let bytes = std::fs::read(p).map_err(|e| format!("cannot read the test image: {e}"))?;
        let image =
            unlink_proto::media::split_annex_b(&bytes).map_err(|e| format!("test image: {e}"))?;
        let _ = writeln!(
            out,
            "Test image loaded ({} bytes of picture data); it will be sent after launch.",
            image.video.len()
        );
        return Ok(Some(Source::Still(image)));
    }
    if opts.test_pattern {
        let config = EncoderConfig {
            ffmpeg: opts.ffmpeg.clone().unwrap_or_else(default_ffmpeg),
            codec: opts.codec.clone(),
            bitrate_mbps: opts.bitrate_mbps,
            fps: opts.fps,
        };
        let live = LiveVideo::start(&config)?;
        let _ = writeln!(
            out,
            "Test pattern: encoding live with {} at {} Mb/s, {} frames/s; it will be sent after launch.",
            config.codec, config.bitrate_mbps, config.fps
        );
        return Ok(Some(Source::Live(live)));
    }
    if opts.driver_link {
        let dir = crate::driver_link_io::default_dir()?;
        let feed = DriverFeed::start(&dir)?;
        let _ = writeln!(
            out,
            "Driver link: listening on 127.0.0.1:{} (credentials in the per-user link directory).",
            feed.port()
        );
        return Ok(Some(Source::Driver(feed)));
    }
    if opts.test_tone {
        return Ok(Some(Source::Silent));
    }
    Ok(None)
}

fn serve_all(mode: Mode, opts: &SessionArgs, out: &mut impl Write) -> Result<u8, String> {
    let address = resolve_address(opts.address)?;
    let (port, launch_port) = (opts.port, opts.launch_port);
    let video = load_source(opts, out)?;
    let key_store = open_raw_store(Slot::ServerKey).map_err(|e| e.to_string())?;
    let trust = TrustStore(open_raw_store(Slot::Trust).map_err(|e| e.to_string())?);
    let trusted = crate::trust::SecretStore::load(&trust)
        .map_err(|e| e.to_string())?
        .map(|r| r.client_fingerprint);
    if mode == Mode::Run && trusted.is_none() {
        return Err("no headset is paired yet; run `unlink pair` first".into());
    }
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
    tracing::info!(
        pairing_port = bound,
        launch_port = launch_bound,
        "advertising over mDNS; waiting for the headset to connect"
    );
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
        // Also in run mode: a changed headset certificate falls back to the code check.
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

    let audio = if opts.audio {
        match crate::audio_system::AudioSetup::start(crate::audio_system::Options {
            microphone: !opts.no_mic,
            switch_defaults: !opts.keep_default_devices,
        }) {
            Ok(a) => {
                for line in &a.messages {
                    let _ = writeln!(out, "{line}");
                }
                Some(std::sync::Mutex::new(a))
            }
            Err(e) => {
                let _ = writeln!(out, "error: {e}");
                return Ok(EXIT_INVALID_INPUT);
            }
        }
    } else {
        None
    };

    let ctx = Context {
        listener,
        launch_listener,
        launch_bound,
        tx,
        rx,
        trust,
        trusted,
        relaxed: std::sync::atomic::AtomicBool::new(false),
        identity_key,
        video,
        fps: opts.fps,
        refresh_hz: opts.refresh_hz,
        floor: opts.floor,
        audio,
        tone: opts.test_tone,
        show_tracking: opts.show_tracking,
    };
    let result = match mode {
        Mode::Pair => match attempt(&ctx, mode, out)? {
            Attempt::Failed(m) | Attempt::Fatal(m) => Err(m),
            Attempt::Served | Attempt::Cancelled => Ok(0),
        },
        Mode::Run => {
            let out = std::cell::RefCell::new(&mut *out);
            let mut error = None;
            let ending = supervise(
                Policy::default(),
                &mut || match attempt(&ctx, mode, &mut *out.borrow_mut()) {
                    Ok(a) => a,
                    Err(e) => {
                        error = Some(e);
                        Attempt::Cancelled
                    }
                },
                &mut |ms| wait_unless_cancelled(&ctx.rx, ms),
                &mut |m| {
                    let _ = writeln!(out.borrow_mut(), "{m}");
                },
            );
            match (error, ending) {
                (Some(e), _) => Err(e),
                (None, Ending::Cancelled) => {
                    let _ = writeln!(out.borrow_mut(), "Stopped.");
                    Ok(0)
                }
                (None, Ending::Fatal(m)) => Err(m),
                (None, Ending::Exhausted { failures, last }) => Err(format!(
                    "giving up after {failures} failed attempts in a row. Last problem: {last}"
                )),
            }
        }
    };
    stop.store(true, Ordering::Relaxed);
    let _ = advertiser.join();
    result
}

/// Sleep up to `ms`, discarding stale network events; `false` if Ctrl-C arrived.
fn wait_unless_cancelled(rx: &mpsc::Receiver<NetEvent>, ms: u64) -> bool {
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        match rx.recv_timeout(left.min(Duration::from_millis(250))) {
            Ok(NetEvent::Cancel) | Err(mpsc::RecvTimeoutError::Disconnected) => return false,
            Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

/// One pass: wait for a headset, pair, then serve its launch connection until it ends.
fn attempt(ctx: &Context, mode: Mode, out: &mut impl Write) -> Result<Attempt, String> {
    let listener = ctx.listener.try_clone().map_err(|e| e.to_string())?;
    let launch_listener = ctx.launch_listener.try_clone().map_err(|e| e.to_string())?;
    let relaxed = ctx.relaxed.load(std::sync::atomic::Ordering::Relaxed);
    let make = |now_ms: u64| {
        let identity = crate::identity::from_key(&ctx.identity_key, now_unix())
            .expect("key was validated above");
        PairingDriver::new(
            DriverConfig {
                identity,
                randomness: Randomness::generate().expect("system randomness"),
                server_value: {
                    let mut v = [0u8; 64];
                    getrandom::fill(&mut v).expect("system randomness");
                    Secret64(v)
                },
                trusted_fingerprint: if relaxed { None } else { ctx.trusted },
                launch_port: ctx.launch_bound,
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
        Notice::ShowCode(code) if mode == Mode::Run && !relaxed => {
            // The headset's certificate already matched the stored trust record, so the code
            // check (which guards against an unknown party) adds nothing here.
            let _ = writeln!(
                out,
                "Trusted headset: confirming on this PC automatically. Code on the headset: {}",
                code.reveal()
            );
            let _ = ctx.tx.send(NetEvent::UserConfirmed);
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
    let result = run_pairing_held(listener, ctx.tx.clone(), &ctx.rx, 10_000, make, &mut shown);

    match result.map_err(|e| format!("listener failed: {e}"))? {
        (Outcome::Paired(p), held) => {
            let record = TrustRecord::from_outcome(&p, now_unix() as u64);
            if mode == Mode::Pair || relaxed {
                crate::trust::SecretStore::save(&ctx.trust, &record)
                    .map_err(|e| format!("paired, but the trust record could not be saved: {e}"))?;
                let what = if mode == Mode::Pair {
                    "Paired"
                } else {
                    "Confirmed by code; stored pairing updated"
                };
                let _ = writeln!(out, "{what}. Headset id {}.", record.short_fingerprint());
            } else {
                let _ = writeln!(
                    out,
                    "Connected to the trusted headset {}.",
                    record.short_fingerprint()
                );
            }
            let _ = writeln!(
                out,
                "Waiting for the headset's launch connection (streaming is not implemented yet). Press Ctrl-C to stop."
            );
            let _ = out.flush();
            if let Some(Source::Live(live)) = &ctx.video {
                if live.has_failed() {
                    return Ok(Attempt::Fatal(
                        "the video encoder (ffmpeg) stopped. Check that the chosen --codec works on this PC.".into(),
                    ));
                }
            }
            let media = ctx.video.as_ref().map(|v| {
                v.media(
                    &p.streaming_secret.0,
                    ctx.fps,
                    ctx.refresh_hz,
                    ctx.tone,
                    ctx.audio.as_ref().map_or((None, None), |a| {
                        let a = lock_audio(a);
                        (
                            Some(crate::control_session::AudioSource(a.capture.source())),
                            a.mic.as_ref().map(crate::audio_mic::MicOutput::sink),
                        )
                    }),
                    ctx.floor,
                )
            });
            let cancelled = serve_launch(
                launch_listener,
                ctx.tx.clone(),
                &ctx.rx,
                media,
                match &ctx.video {
                    Some(Source::Driver(f)) => Some(f),
                    _ => None,
                },
                ctx.audio.as_ref(),
                ctx.show_tracking,
                out,
            );
            if let Some(a) = &ctx.audio {
                lock_audio(a).disconnected();
            }
            // Held open until the launch session ends: the headset closes its side as soon as
            // ours does, and then no longer offers Launch.
            for s in &held {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
            Ok(if cancelled {
                Attempt::Cancelled
            } else {
                Attempt::Served
            })
        }
        (Outcome::Failed(f), _) => Ok(match f {
            DriverFailure::Pairing(PairFailure::CertificateMismatch) => {
                // The headset does not keep one certificate across connections, so a different
                // one is not proof of a different device. Fall back to the code check.
                ctx.relaxed
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                Attempt::Failed(
                    "the headset's certificate differs from the stored pairing. Trying again; confirm the code on this PC if it matches the headset, and say no if you did not expect this.".into(),
                )
            }
            other => Attempt::Failed(other.guidance()),
        }),
        (Outcome::Cancelled, _) => {
            if mode == Mode::Pair {
                let _ = writeln!(out, "Cancelled. Nothing was paired.");
            }
            Ok(Attempt::Cancelled)
        }
    }
}

fn lock_audio(
    a: &std::sync::Mutex<crate::audio_system::AudioSetup>,
) -> std::sync::MutexGuard<'_, crate::audio_system::AudioSetup> {
    a.lock().unwrap_or_else(|p| p.into_inner())
}

/// Run the raw launch connection after a successful pairing and report what happens. Returns
/// `true` if the user cancelled.
#[allow(clippy::too_many_arguments)]
fn serve_launch(
    listener: TcpListener,
    tx: mpsc::Sender<NetEvent>,
    rx: &mpsc::Receiver<NetEvent>,
    media: Option<Media>,
    feed: Option<&DriverFeed>,
    audio: Option<&std::sync::Mutex<crate::audio_system::AudioSetup>>,
    show_tracking: bool,
    out: &mut impl Write,
) -> bool {
    use crate::control_session::{Failure, Notice, Stage, Timeouts};
    use crate::launch_io::{LaunchOutcome, run_launch};
    if let Some(f) = feed {
        f.set_waker(tx.clone());
    }
    let out = std::cell::RefCell::new(out);
    let stalls = std::cell::Cell::new(0u32);
    let mut on_notice = |n: &Notice| {
        let latency_line = feed.and_then(|f| f.on_notice(n));
        let mut o = out.borrow_mut();
        if let Some(line) = latency_line {
            let _ = writeln!(o, "Latency: {line}");
        }
        match n {
            Notice::WriteStalled { ms } => {
                stalls.set(stalls.get() + 1);
                if stalls.get().is_power_of_two() {
                    let _ = writeln!(
                        o,
                        "Network: sending to the headset blocked for {ms} ms ({} times so far); old pictures were dropped to catch up. The Wi-Fi link is slower than the stream.",
                        stalls.get()
                    );
                }
            }
            Notice::Tracking(_) | Notice::PictureSent(_) => {}
            Notice::Reached(s) => {
                let _ = writeln!(o, "Launch: {}.", s.describe());
                if let (Stage::Established, Some(a)) = (s, audio) {
                    if let Err(e) = lock_audio(a).connected() {
                        let _ = writeln!(
                            o,
                            "Audio: could not switch the default devices ({e}). Pick them in your sound settings."
                        );
                    }
                }
            }
            Notice::ClockSynced => {
                let _ = writeln!(o, "Launch: clock synchronised.");
            }
            Notice::StillImageSent => {
                let _ = writeln!(o, "Launch: first picture sent.");
            }
            Notice::MeshSent => {
                let _ = writeln!(o, "Launch: mesh sent; pictures follow.");
            }
            Notice::FrameTooLarge { len } => {
                let _ = writeln!(
                    o,
                    "Video: a picture of {len} bytes is over the 262140-byte frame limit and was skipped (large frames are not supported yet; lower the bitrate)."
                );
            }
            Notice::Input {
                device,
                pressed,
                touched,
            } if show_tracking => {
                let hand = if *device == 0 { "left" } else { "right" };
                let _ = writeln!(
                    o,
                    "Input: {hand} pressed={pressed:#010x} touched={touched:#010x}"
                );
            }
            Notice::Head {
                position_mm,
                orientation_milli,
            } if show_tracking => {
                let _ = writeln!(
                    o,
                    "Head: position {position_mm:?} mm, orientation {orientation_milli:?} (x y z w, thousandths)"
                );
            }
            Notice::FloorUnavailable(why) => {
                let _ = writeln!(
                    o,
                    "Floor: not available ({why}); the fixed floor offset stays."
                );
            }
            Notice::FloorBadReply(shape) => {
                let _ = writeln!(
                    o,
                    "Floor: the headset answered, but not with a boundary: {shape}. (A very short answer may mean no boundary is set up on the headset.) The fixed floor offset stays."
                );
            }
            Notice::Floor { y_m, points } => {
                let _ = writeln!(
                    o,
                    "Floor: the headset reports it {:.3} m below the tracking origin ({points} boundary points).",
                    y_m
                );
            }
            Notice::HeadsetAudioLog(line) => {
                let _ = writeln!(o, "Headset audio: {line}");
            }
            Notice::ToneStarted => {
                let _ = writeln!(o, "Launch: test tone started (440 Hz, quiet).");
            }
            Notice::Microphone { peak } if show_tracking => {
                let _ = writeln!(o, "Microphone: peak {peak} of 32768");
            }
            Notice::Microphone { .. } => {}
            Notice::Input { .. } | Notice::Head { .. } => {}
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
        Ok(LaunchOutcome::Cancelled) => true,
        Ok(LaunchOutcome::Ended(_)) => false,
        Err(e) => {
            let _ = writeln!(out.borrow_mut(), "error: launch listener failed: {e}");
            false
        }
    }
}
