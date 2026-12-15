//! Sockets for the raw launch connection: accepts the headset's two TCP connections, tells
//! them apart, and runs a [`ControlSession`] over them (see that module for what is spoken).
//!
//! The headset's *client* socket is the one that sends first (a built-in frame, first byte
//! `0x10`); the silent one is where this side writes. One session at a time; further
//! connections are closed. Verified with loopback sockets and a simulated headset only.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::net::{Shutdown, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use crate::control_session::{ControlSession, Failure, Notice, Output, Timeouts};
use crate::correlator::{Correlator, Verdict};
use crate::listener::{Conn, NetEvent, close, next_socket_id, spawn_acceptor, spawn_reader};

/// First byte of the headset's raw client socket: the built-in frame class.
const RAW_FIRST_BYTE: u8 = 0x10;

/// Frames seen on topic channels, keyed by `(class, channel)`.
pub type TopicCounts = BTreeMap<(u8, u8), u64>;
const NS_PER_MS: u64 = 1_000_000;
const MAX_POLL: Duration = Duration::from_millis(250);
const SUMMARY_EVERY_MS: u64 = 5_000;
/// The most data the operating system may hold for the headset before a write blocks. Left to
/// itself Windows buffers megabytes, which at video rates is hundreds of milliseconds of lag the
/// moment the network is slower than the stream; a small buffer makes a slow network show up
/// as a slow write instead, which the session can react to by dropping old pictures.
const SEND_BUFFER_BYTES: usize = 384 * 1024;
/// A write that takes this long means the headset's socket was full.
const WRITE_STALL: Duration = Duration::from_millis(25);

#[derive(Debug)]
pub enum LaunchOutcome {
    /// The session ended; `Failure::HeadsetClosed(Established)` is an ordinary end.
    Ended(Failure),
    Cancelled,
}

struct Active {
    client: u64,
    server: u64,
    session: ControlSession,
}

/// Serve launch connections on `listener` until the session ends or `Cancel` arrives.
/// `on_topics` receives the topic-frame counts at most every five seconds, when they change.
#[allow(clippy::too_many_arguments)]
pub fn run_launch(
    listener: TcpListener,
    tx: Sender<NetEvent>,
    rx: &Receiver<NetEvent>,
    correlator_timeout_ms: u64,
    timeouts: Timeouts,
    mut media: Option<crate::control_session::Media>,
    on_notice: &mut dyn FnMut(&Notice),
    on_topics: &mut dyn FnMut(&TopicCounts),
) -> io::Result<LaunchOutcome> {
    let stop = Arc::new(AtomicBool::new(false));
    let acceptor = spawn_acceptor(listener, tx.clone(), Arc::clone(&stop))?;
    let start = Instant::now();
    let now_ns = || start.elapsed().as_nanos() as u64;
    let now = || now_ns() / NS_PER_MS;
    let mut conns: HashMap<u64, Conn> = HashMap::new();
    let mut correlator = Correlator::expecting(correlator_timeout_ms, RAW_FIRST_BYTE);
    let mut active: Option<Active> = None;
    let mut outcome: Option<LaunchOutcome> = None;
    let (mut last_summary, mut last_counts) = (0u64, BTreeMap::new());

    while outcome.is_none() {
        let wait = [
            correlator.next_expiry(),
            active
                .as_ref()
                .and_then(|a| a.session.next_deadline())
                .map(|ns| ns / NS_PER_MS),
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
        let t_ns = now_ns();
        let t = t_ns / NS_PER_MS;
        let mut out: Option<Output> = None;

        match event {
            None => {
                for id in correlator.expire(t) {
                    close(&mut conns, id);
                }
                if let Some(a) = &mut active {
                    out = Some(a.session.tick(t_ns));
                }
            }
            Some(NetEvent::Accepted(stream, addr)) => {
                tracing::debug!(active = active.is_some(), "launch socket accepted");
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
                    out = start_session(v, &mut conns, &mut active, timeouts, &mut media, t_ns);
                }
            }
            Some(NetEvent::Data(id, bytes)) => {
                tracing::trace!(socket = id, len = bytes.len(), "launch bytes received");
                if active.as_ref().is_some_and(|a| a.client == id) {
                    out = active.as_mut().map(|a| a.session.on_bytes(t_ns, &bytes));
                } else if let Some(c) = conns.get_mut(&id) {
                    if !c.seen_first {
                        c.seen_first = true;
                        c.pending.extend_from_slice(&bytes);
                        let v = correlator.first_byte(id, bytes[0]);
                        if v == Verdict::Reject {
                            close(&mut conns, id);
                        } else {
                            out = start_session(
                                v,
                                &mut conns,
                                &mut active,
                                timeouts,
                                &mut media,
                                t_ns,
                            );
                        }
                    } else if c.pending.len() < 64 * 1024 {
                        c.pending.extend_from_slice(&bytes);
                    }
                }
            }
            Some(NetEvent::Closed(id)) => {
                tracing::debug!(socket = id, "launch socket closed by peer");
                correlator.closed(id);
                if let Some(a) = &mut active {
                    if id == a.client || id == a.server {
                        out = Some(a.session.peer_closed(t_ns));
                    }
                }
                conns.remove(&id);
            }
            Some(NetEvent::Wake) => {
                if let Some(a) = &mut active {
                    out = Some(a.session.tick(t_ns));
                }
            }
            Some(NetEvent::UserConfirmed | NetEvent::UserRejected) => {}
            Some(NetEvent::Cancel) => outcome = Some(LaunchOutcome::Cancelled),
        }

        if let (Some(mut out), Some(a)) = (out, active.as_mut()) {
            if !out.to_peer.is_empty() {
                let started = Instant::now();
                let write = conns
                    .get_mut(&a.server)
                    .map(|c| c.stream.write_all(&out.to_peer));
                let blocked = started.elapsed();
                if blocked >= WRITE_STALL && matches!(write, Some(Ok(()))) {
                    out.notices.push(Notice::WriteStalled {
                        ms: u32::try_from(blocked.as_millis()).unwrap_or(u32::MAX),
                    });
                }
                tracing::trace!(
                    len = out.to_peer.len(),
                    ok = matches!(write, Some(Ok(()))),
                    "wrote to launch server socket"
                );
                if !matches!(write, Some(Ok(()))) && !a.session.is_finished() {
                    out.notices.extend(a.session.peer_closed(t_ns).notices);
                }
            }
            for n in &out.notices {
                on_notice(n);
                if let Notice::Failed(f) = n {
                    outcome.get_or_insert(LaunchOutcome::Ended(f.clone()));
                }
            }
        }
        if let Some(a) = &active {
            if t.saturating_sub(last_summary) >= SUMMARY_EVERY_MS
                && a.session.topic_counts() != &last_counts
            {
                last_summary = t;
                last_counts = a.session.topic_counts().clone();
                on_topics(&last_counts);
            }
        }
    }

    stop.store(true, Ordering::Relaxed);
    for c in conns.values() {
        let _ = c.stream.shutdown(Shutdown::Both);
    }
    let _ = acceptor.join();
    Ok(outcome.expect("loop exits only with an outcome"))
}

/// Begin a session when both sockets are known; replay the bytes already received.
fn start_session(
    verdict: Verdict,
    conns: &mut HashMap<u64, Conn>,
    active: &mut Option<Active>,
    timeouts: Timeouts,
    media: &mut Option<crate::control_session::Media>,
    now_ns: u64,
) -> Option<Output> {
    let Verdict::Paired { client, server } = verdict else {
        return None;
    };
    tracing::debug!(client, server, "launch sockets correlated");
    if let Some(c) = conns.get(&server) {
        // Best effort: if the system refuses, writes simply buffer more.
        let _ = socket2::SockRef::from(&c.stream).set_send_buffer_size(SEND_BUFFER_BYTES);
    }
    // A random endpoint identity per session; it is sent to the headset and never logged.
    let mut id = [0u8; 8];
    getrandom::fill(&mut id).expect("system randomness");
    let system_id = u64::from_le_bytes(id).max(1);
    let mut session =
        ControlSession::new(timeouts, now_ns).with_runtime_identity(system_id, std::process::id());
    let buffered = conns
        .get_mut(&client)
        .map(|c| std::mem::take(&mut c.pending))
        .unwrap_or_default();
    if let Some(m) = media.take() {
        session = session.with_media(m);
    }
    let out = session.on_bytes(now_ns, &buffered);
    *active = Some(Active {
        client,
        server,
        session,
    });
    Some(out)
}
