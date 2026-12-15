//! TCP plumbing for one pairing attempt: accepts the headset's two sockets,
//! correlates them, and runs a [`PairingDriver`] over them.
//!
//! One thread accepts, one thread per socket reads, and the calling thread owns
//! all state and writes. Everything the driver decides is in
//! [`crate::pairing_driver`]; this module only moves bytes and time. Only one
//! pairing runs at a time: extra connections are closed immediately.
//!
//! Verified with loopback sockets and a real OpenSSL client behind a split
//! relay (`tests/split_relay.rs`); not yet with a headset.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use crate::correlator::{Correlator, Verdict};
use crate::pairing_driver::{DriverFailure, InviteOkEncoder, Notice, Output, PairingDriver};
use crate::pairing_machine::PairedOutcome;

/// Events the loop consumes. The caller sends `UserConfirmed`, `UserRejected` and `Cancel`.
#[derive(Debug)]
pub enum NetEvent {
    Accepted(TcpStream, SocketAddr),
    Data(u64, Vec<u8>),
    Closed(u64),
    UserConfirmed,
    UserRejected,
    /// A picture is waiting: tick the session now instead of waiting for a timer. Carries
    /// nothing, so a late one is harmless.
    Wake,
    Cancel,
}

#[derive(Debug)]
pub enum Outcome {
    Paired(PairedOutcome),
    Failed(DriverFailure),
    Cancelled,
}

const MAX_POLL: Duration = Duration::from_millis(250);

static NEXT_SOCKET_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// A socket id unique across every pairing and launch attempt in this process, so a late event
/// from an earlier attempt's reader thread can never match a newer socket.
pub(crate) fn next_socket_id() -> u64 {
    NEXT_SOCKET_ID.fetch_add(1, Ordering::Relaxed)
}

pub(crate) struct Conn {
    pub(crate) stream: TcpStream,
    /// Bytes received before the connection was paired into a session.
    pub(crate) pending: Vec<u8>,
    pub(crate) seen_first: bool,
}

struct Active<E: InviteOkEncoder> {
    client: u64,
    server: u64,
    driver: PairingDriver<E>,
}

/// Run one pairing attempt on `listener`. `make_driver(now_ms)` builds a fresh
/// driver when a pair of sockets is ready. Returns when the attempt ends; every socket is
/// closed first.
pub fn run_pairing<E: InviteOkEncoder>(
    listener: TcpListener,
    tx: Sender<NetEvent>,
    rx: &Receiver<NetEvent>,
    correlator_timeout_ms: u64,
    make_driver: impl FnMut(u64) -> PairingDriver<E>,
    on_notice: &mut dyn FnMut(&Notice),
) -> io::Result<Outcome> {
    let (outcome, held) = run_pairing_held(
        listener,
        tx,
        rx,
        correlator_timeout_ms,
        make_driver,
        on_notice,
    )?;
    for s in &held {
        let _ = s.shutdown(Shutdown::Both);
    }
    Ok(outcome)
}

/// Like [`run_pairing`], but after a successful pairing the headset's sockets are returned still
/// open. The official PC keeps the control session up after `ProcessRecovered`; closing it
/// at once made the headset close its side and grey out Launch (hardware-observed). The caller
/// must hold the sockets for as long as the session should look alive, and must not read them.
pub fn run_pairing_held<E: InviteOkEncoder>(
    listener: TcpListener,
    tx: Sender<NetEvent>,
    rx: &Receiver<NetEvent>,
    correlator_timeout_ms: u64,
    mut make_driver: impl FnMut(u64) -> PairingDriver<E>,
    on_notice: &mut dyn FnMut(&Notice),
) -> io::Result<(Outcome, Vec<TcpStream>)> {
    let stop = Arc::new(AtomicBool::new(false));
    let acceptor = spawn_acceptor(listener, tx.clone(), Arc::clone(&stop))?;

    let start = Instant::now();
    let now = || start.elapsed().as_millis() as u64;
    let mut conns: HashMap<u64, Conn> = HashMap::new();
    let mut correlator = Correlator::new(correlator_timeout_ms);
    let mut active: Option<Active<E>> = None;
    let mut outcome: Option<Outcome> = None;

    while outcome.is_none() {
        let wait = [
            correlator.next_expiry(),
            active.as_ref().and_then(|a| a.driver.next_deadline()),
        ]
        .into_iter()
        .flatten()
        .min()
        .map_or(MAX_POLL, |t| {
            Duration::from_millis(t.saturating_sub(now())).min(MAX_POLL)
        });
        let event = match rx.recv_timeout(wait) {
            Ok(e) => Some(e),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => Some(NetEvent::Cancel),
        };
        let t = now();
        let mut out = Output::default();
        let mut for_driver = false;

        match event {
            None => {
                for id in correlator.expire(t) {
                    close(&mut conns, id);
                }
                if let Some(a) = &mut active {
                    out = a.driver.tick(t);
                    for_driver = true;
                }
            }
            Some(NetEvent::Accepted(stream, addr)) => {
                tracing::debug!(active = active.is_some(), "socket accepted");
                if active.is_some() {
                    let _ = stream.shutdown(Shutdown::Both);
                } else {
                    let id = next_socket_id();
                    spawn_reader(id, &stream, tx.clone());
                    conns.insert(
                        id,
                        Conn {
                            stream,
                            pending: Vec::new(),
                            seen_first: false,
                        },
                    );
                    let v = correlator.accepted(id, addr.ip(), t);
                    start_session(
                        v,
                        &mut conns,
                        &mut active,
                        &mut make_driver,
                        t,
                        &mut out,
                        &mut for_driver,
                    );
                }
            }
            Some(NetEvent::Data(id, bytes)) => {
                tracing::debug!(socket = id, len = bytes.len(), "bytes received");
                let is_active_client = active.as_ref().is_some_and(|a| a.client == id);
                if is_active_client {
                    out = active.as_mut().expect("checked").driver.on_bytes(t, &bytes);
                    for_driver = true;
                } else if let Some(c) = conns.get_mut(&id) {
                    if !c.seen_first {
                        c.seen_first = true;
                        c.pending.extend_from_slice(&bytes);
                        let v = correlator.first_byte(id, bytes[0]);
                        if v == Verdict::Reject {
                            close(&mut conns, id);
                        } else {
                            start_session(
                                v,
                                &mut conns,
                                &mut active,
                                &mut make_driver,
                                t,
                                &mut out,
                                &mut for_driver,
                            );
                        }
                    } else if c.pending.len() < 64 * 1024 {
                        c.pending.extend_from_slice(&bytes); // client flight still waiting for its pair
                    }
                    // Anything a silent (server-role) socket sends is ignored.
                }
            }
            Some(NetEvent::Closed(id)) => {
                tracing::debug!(socket = id, "socket closed by peer");
                correlator.closed(id);
                if let Some(a) = &mut active {
                    if id == a.client || id == a.server {
                        out = a.driver.peer_closed(t);
                        for_driver = true;
                    }
                }
                conns.remove(&id);
            }
            Some(NetEvent::UserConfirmed) => {
                if let Some(a) = &mut active {
                    out = a.driver.user_confirmed(t);
                    for_driver = true;
                }
            }
            Some(NetEvent::Wake) => {} // pictures are for the launch loop
            Some(NetEvent::UserRejected) => {
                if let Some(a) = &mut active {
                    out = a.driver.user_rejected(t);
                    for_driver = true;
                }
            }
            Some(NetEvent::Cancel) => {
                outcome = Some(Outcome::Cancelled);
                if let Some(a) = &mut active {
                    out = a.driver.cancel(t);
                    for_driver = true;
                }
            }
        }

        if for_driver {
            if let Some(a) = &mut active {
                if !out.to_peer.is_empty() {
                    let write = conns
                        .get_mut(&a.server)
                        .map(|c| c.stream.write_all(&out.to_peer));
                    tracing::debug!(
                        len = out.to_peer.len(),
                        ok = matches!(write, Some(Ok(()))),
                        "wrote to server socket"
                    );
                    if !matches!(write, Some(Ok(()))) && !a.driver.is_finished() {
                        let more = a.driver.peer_closed(t);
                        out.notices.extend(more.notices);
                    }
                }
            }
            for n in &out.notices {
                on_notice(n);
                match n {
                    Notice::Paired(p) => outcome = Some(Outcome::Paired(p.clone())),
                    Notice::Failed(f) if outcome.is_none() => {
                        outcome = Some(Outcome::Failed(clone_failure(f)))
                    }
                    _ => {}
                }
            }
        }
    }

    stop.store(true, Ordering::Relaxed);
    let _ = acceptor.join();
    let outcome = outcome.expect("loop exits only with an outcome");
    let held = conns.into_values().map(|c| c.stream).collect();
    Ok((outcome, held))
}

#[allow(clippy::too_many_arguments)]
fn start_session<E: InviteOkEncoder>(
    verdict: Verdict,
    conns: &mut HashMap<u64, Conn>,
    active: &mut Option<Active<E>>,
    make_driver: &mut impl FnMut(u64) -> PairingDriver<E>,
    now_ms: u64,
    out: &mut Output,
    for_driver: &mut bool,
) {
    tracing::debug!(
        correlated = matches!(verdict, Verdict::Paired { .. }),
        "socket verdict"
    );
    let Verdict::Paired { client, server } = verdict else {
        return;
    };
    let mut driver = make_driver(now_ms);
    let buffered = conns
        .get_mut(&client)
        .map(|c| std::mem::take(&mut c.pending))
        .unwrap_or_default();
    *out = driver.on_bytes(now_ms, &buffered);
    *for_driver = true;
    *active = Some(Active {
        client,
        server,
        driver,
    });
}

/// Accept connections on a background thread until `stop` is set. Sockets are switched back to
/// blocking mode: some platforms (Windows) hand back sockets that inherit the listener's
/// non-blocking mode.
pub(crate) fn spawn_acceptor(
    listener: TcpListener,
    tx: Sender<NetEvent>,
    stop: Arc<AtomicBool>,
) -> io::Result<std::thread::JoinHandle<()>> {
    listener.set_nonblocking(true)?;
    Ok(std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((s, a)) => {
                    if s.set_nonblocking(false).is_err() {
                        continue;
                    }
                    // Small control frames (tracking, echo, audio) must not wait for Nagle.
                    let _ = s.set_nodelay(true);
                    if tx.send(NetEvent::Accepted(s, a)).is_err() {
                        return;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(_) => return,
            }
        }
    }))
}

pub(crate) fn close(conns: &mut HashMap<u64, Conn>, id: u64) {
    if let Some(c) = conns.remove(&id) {
        let _ = c.stream.shutdown(Shutdown::Both);
    }
}

pub(crate) fn spawn_reader(id: u64, stream: &TcpStream, tx: Sender<NetEvent>) {
    let Ok(mut s) = stream.try_clone() else {
        let _ = tx.send(NetEvent::Closed(id));
        return;
    };
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match s.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(NetEvent::Data(id, buf[..n].to_vec())).is_err() {
                        return;
                    }
                }
            }
        }
        let _ = tx.send(NetEvent::Closed(id));
    });
}

fn clone_failure(f: &DriverFailure) -> DriverFailure {
    match f {
        DriverFailure::Tls(e) => DriverFailure::Tls(e.clone()),
        DriverFailure::Pairing(p) => DriverFailure::Pairing(p.clone()),
        DriverFailure::TlsTimeout => DriverFailure::TlsTimeout,
        DriverFailure::Protocol(s) => DriverFailure::Protocol(s.clone()),
        DriverFailure::Encode(s) => DriverFailure::Encode(s.clone()),
    }
}
