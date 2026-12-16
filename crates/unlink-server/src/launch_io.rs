//! Sockets for the raw launch connection: accepts the headset's two TCP connections, tells
//! them apart, and runs a [`ControlSession`] over them (see that module for what is spoken).
//!
//! The headset's *client* socket is the one that sends first (a built-in frame, first byte
//! `0x10`); the silent one is where this side writes. One session at a time; further
//! connections are closed. Verified with loopback sockets and a simulated headset only.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::control_session::{
    ControlSession, Failure, Notice, Output, Timeouts, VIDEO_BACKLOG_BYTES,
};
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
const WRITE_STALL: Duration = Duration::from_millis(60);
/// How often a continuing stall is reported (each report drops the waiting pictures).
const STALL_REPORT_EVERY: Duration = Duration::from_millis(250);
/// More than this waiting to be written also counts as a stall.
const BACKLOG_STALL_BYTES: usize = 768 * 1024;
/// More than this waiting means the headset is gone for practical purposes: end the session.
const BACKLOG_LIMIT_BYTES: usize = 32 * 1024 * 1024;
/// Silence from the headset longer than this is reported on stderr.
const SILENCE_REPORT: Duration = Duration::from_secs(2);

/// Writes to the headset on its own thread. A Wi-Fi drop can block a TCP write for tens of
/// seconds; on the session loop that would also stop tracking, clock replies and everything
/// else the loop does.
struct Writer {
    tx: Sender<Vec<u8>>,
    state: Arc<Mutex<WriterState>>,
}

#[derive(Default)]
struct WriterState {
    queued: usize,
    /// When the write now in progress began.
    writing_since: Option<Instant>,
    /// The longest finished write not yet reported.
    slowest: Duration,
    failed: bool,
}

impl Writer {
    fn start(mut stream: TcpStream, wake: Sender<NetEvent>) -> Self {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let state = Arc::new(Mutex::new(WriterState::default()));
        let shared = Arc::clone(&state);
        std::thread::spawn(move || {
            let lock = || shared.lock().unwrap_or_else(|p| p.into_inner());
            while let Ok(bytes) = rx.recv() {
                let started = Instant::now();
                lock().writing_since = Some(started);
                let ok = stream.write_all(&bytes).is_ok();
                let mut s = lock();
                s.writing_since = None;
                let was = s.queued;
                s.queued = s.queued.saturating_sub(bytes.len());
                s.slowest = s.slowest.max(started.elapsed());
                // Pictures were being held back: the session must look again.
                let drained = was >= VIDEO_BACKLOG_BYTES && s.queued < VIDEO_BACKLOG_BYTES;
                if !ok {
                    s.failed = true;
                }
                drop(s);
                if !ok || drained {
                    let _ = wake.send(NetEvent::Wake);
                }
                if !ok {
                    return;
                }
            }
        });
        Self { tx, state }
    }

    /// Queue bytes without blocking. `false` once the socket has failed or is hopelessly behind.
    fn send(&self, bytes: Vec<u8>) -> bool {
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if s.failed || s.queued > BACKLOG_LIMIT_BYTES {
            return false;
        }
        s.queued += bytes.len();
        drop(s);
        self.tx.send(bytes).is_ok()
    }

    fn queued(&self) -> usize {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).queued
    }

    fn failed(&self) -> bool {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).failed
    }

    /// How long writing has been stuck, if it is (or just was) stuck.
    fn stall(&self) -> Option<Duration> {
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let current = s.writing_since.map_or(Duration::ZERO, |t| t.elapsed());
        let worst = current.max(std::mem::take(&mut s.slowest));
        (worst >= WRITE_STALL || s.queued > BACKLOG_STALL_BYTES).then_some(worst)
    }
}

/// Print a diagnostic without risking the session loop: a console can block its writers.
pub(crate) fn report(line: String) {
    std::thread::spawn(move || eprintln!("{line}"));
}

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
    writer: Option<Writer>,
    last_data: Instant,
    silence_reported: bool,
    last_stall_report: Option<Instant>,
    congestion: Congestion,
    gaps: TrackingGaps,
}

/// The driver calls tracking lost after 500 ms without an update; a little less is reported, so
/// every loss it logs has a line here to compare with.
const TRACKING_GAP_REPORT: Duration = Duration::from_millis(450);

/// Tells apart the reasons no tracking reached the driver for a while: nothing arrived from the
/// headset, the headset sent other things but no tracking, or this program was not running its
/// loop. If the driver logs a loss and no line appears here, the gap is after this process.
#[derive(Default)]
struct TrackingGaps {
    last_tracking: Option<Instant>,
    last_data: Option<Instant>,
    /// Longest time without bytes from the headset since the last tracking update.
    silence: Duration,
    /// Longest time the loop was late or busy since the last tracking update.
    stall: Duration,
    /// Reads from the headset since the last tracking update.
    reads: u32,
}

impl TrackingGaps {
    fn data(&mut self, now: Instant) {
        if let Some(t) = self.last_data.replace(now) {
            self.silence = self.silence.max(now.saturating_duration_since(t));
        }
        self.reads += 1;
    }

    fn stalled(&mut self, by: Duration) {
        self.stall = self.stall.max(by);
    }

    /// A tracking update is going to the driver. Returns a line if it ends a long gap.
    fn tracking(&mut self, now: Instant) -> Option<String> {
        let gap = self
            .last_tracking
            .replace(now)
            .map(|t| now.saturating_duration_since(t));
        let (silence, stall) = (
            std::mem::take(&mut self.silence),
            std::mem::take(&mut self.stall),
        );
        let reads = std::mem::take(&mut self.reads);
        let gap = gap.filter(|g| *g >= TRACKING_GAP_REPORT)?;
        let cause = if stall >= gap / 2 {
            "this program was stalled"
        } else if silence >= gap / 2 {
            "nothing at all arrived from the headset (Wi-Fi, or the headset paused)"
        } else {
            "the headset kept sending other data, but no tracking"
        };
        Some(format!(
            "Tracking: no update for {} ms: {cause}. (longest silence {} ms, longest stall here {} ms, {reads} reads)",
            gap.as_millis(),
            silence.as_millis(),
            stall.as_millis()
        ))
    }
}

/// Notices when pictures have been held back long enough that the user sees a freeze.
#[derive(Default)]
struct Congestion {
    since: Option<Instant>,
    reported: bool,
}

impl Congestion {
    fn update(&mut self, now: Instant, queued: usize) -> Option<String> {
        if queued < VIDEO_BACKLOG_BYTES {
            let was = std::mem::take(self);
            return was.since.filter(|_| was.reported).map(|t| {
                format!(
                    "Video: resumed after {:.1} s; the headset is accepting data again.",
                    now.duration_since(t).as_secs_f32()
                )
            });
        }
        let since = *self.since.get_or_insert(now);
        if self.reported || now.duration_since(since) < SILENCE_REPORT {
            return None;
        }
        self.reported = true;
        Some(
            "Video: paused, because the headset has not taken the waiting data for 2 s (Wi-Fi). It resumes by itself."
                .into(),
        )
    }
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
        let waiting_since = Instant::now();
        let event = match rx.recv_timeout(wait) {
            Ok(e) => Some(e),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => Some(NetEvent::Cancel),
        };
        let working_since = Instant::now();
        // Waking much later than asked means this thread was not being run.
        let late = working_since
            .duration_since(waiting_since)
            .saturating_sub(wait);
        let t_ns = now_ns();
        let t = t_ns / NS_PER_MS;
        let mut out: Option<Output> = None;
        if let Some(a) = &mut active {
            let queued = a.writer.as_ref().map_or(0, Writer::queued);
            a.session.set_backlog(queued);
            if let Some(line) = a.congestion.update(Instant::now(), queued) {
                report(line);
            }
        }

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
                if let Some(a) = active.as_mut().filter(|a| a.client == id) {
                    if a.silence_reported {
                        report(format!(
                            "Network: the headset is sending again after {:.1} s.",
                            a.last_data.elapsed().as_secs_f32()
                        ));
                        a.silence_reported = false;
                    }
                    a.last_data = Instant::now();
                    a.gaps.data(a.last_data);
                }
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

        if let Some(a) = active.as_mut() {
            let silent = a.last_data.elapsed();
            if silent >= SILENCE_REPORT && !a.silence_reported && !a.session.is_finished() {
                a.silence_reported = true;
                report(
                    "Network: nothing has arrived from the headset for 2 s (a Wi-Fi drop, or the headset went to sleep)."
                        .into(),
                );
            }
            let mut out = out.unwrap_or_default();
            if let Some(w) = &a.writer {
                let due = a
                    .last_stall_report
                    .is_none_or(|t| t.elapsed() >= STALL_REPORT_EVERY);
                if let Some(blocked) = due.then(|| w.stall()).flatten() {
                    a.last_stall_report = Some(Instant::now());
                    out.notices.push(Notice::WriteStalled {
                        ms: u32::try_from(blocked.as_millis()).unwrap_or(u32::MAX),
                    });
                }
            }
            if a.writer.is_none() && !out.to_peer.is_empty() {
                a.writer = conns
                    .get(&a.server)
                    .and_then(|c| c.stream.try_clone().ok())
                    .map(|s| Writer::start(s, tx.clone()));
            }
            let ok = match &a.writer {
                Some(w) if !out.to_peer.is_empty() => w.send(std::mem::take(&mut out.to_peer)),
                Some(w) => !w.failed(),
                None => out.to_peer.is_empty(),
            };
            if !ok && !a.session.is_finished() {
                out.notices.extend(a.session.peer_closed(t_ns).notices);
            }
            for n in &out.notices {
                if matches!(n, Notice::Tracking(_)) {
                    if let Some(line) = a.gaps.tracking(Instant::now()) {
                        report(line);
                    }
                }
                on_notice(n);
                if let Notice::Failed(f) = n {
                    outcome.get_or_insert(LaunchOutcome::Ended(f.clone()));
                }
            }
        }
        if let Some(a) = &mut active {
            a.gaps.stalled(late.max(working_since.elapsed()));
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

    // Give bytes already queued for the headset a moment to leave before the sockets close.
    if let Some(w) = active.as_ref().and_then(|a| a.writer.as_ref()) {
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline && !w.failed() {
            if w.state.lock().unwrap_or_else(|p| p.into_inner()).queued == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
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
        writer: None,
        last_data: Instant::now(),
        silence_reported: false,
        last_stall_report: None,
        congestion: Congestion::default(),
        gaps: TrackingGaps::default(),
    });
    Some(out)
}

#[cfg(test)]
mod writer_tests {
    use super::*;

    #[test]
    fn a_tracking_gap_is_attributed_to_the_network_the_headset_or_this_program() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut g = TrackingGaps::default();
        g.data(at(0));
        assert!(g.tracking(at(0)).is_none());
        g.data(at(14));
        assert!(g.tracking(at(14)).is_none(), "ordinary spacing is silent");

        g.data(at(784));
        let line = g.tracking(at(784)).unwrap();
        assert!(line.contains("770 ms: nothing at all arrived"), "{line}");

        for ms in (794..=1554).step_by(10) {
            g.data(at(ms));
        }
        let line = g.tracking(at(1554)).unwrap();
        assert!(line.contains("kept sending other data"), "{line}");

        g.stalled(Duration::from_millis(700));
        g.data(at(2324));
        let line = g.tracking(at(2324)).unwrap();
        assert!(line.contains("this program was stalled"), "{line}");
    }

    #[test]
    fn a_long_hold_is_reported_once_and_so_is_its_end() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut c = Congestion::default();
        let full = VIDEO_BACKLOG_BYTES;
        assert!(c.update(at(0), full).is_none());
        assert!(c.update(at(1_900), full).is_none());
        assert!(c.update(at(2_100), full).unwrap().contains("paused"));
        assert!(c.update(at(9_000), full).is_none());
        assert!(c.update(at(9_500), 0).unwrap().contains("resumed"));
        // A short hold says nothing at all.
        assert!(c.update(at(10_000), full).is_none());
        assert!(c.update(at(10_500), 0).is_none());
    }

    #[test]
    fn draining_below_the_video_limit_wakes_the_session() {
        use std::io::Read;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let out = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        let (wake, events) = mpsc::channel();
        let writer = Writer::start(out, wake);
        let total = VIDEO_BACKLOG_BYTES * 2;
        assert!(writer.send(vec![0u8; total]));
        let mut left = total;
        let mut buf = vec![0u8; 64 * 1024];
        while left > 0 {
            left -= peer.read(&mut buf).unwrap();
        }
        let event = events.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(event, NetEvent::Wake));
        assert_eq!(writer.queued(), 0);
    }

    /// A peer that never reads fills the socket; queuing must still return at once and the
    /// stall must become visible.
    #[test]
    fn a_blocked_socket_does_not_block_the_caller_and_is_reported() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let out = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        let _ = socket2::SockRef::from(&out).set_send_buffer_size(16 * 1024);
        let _ = socket2::SockRef::from(&peer).set_recv_buffer_size(16 * 1024);
        let (wake, _events) = mpsc::channel();
        let writer = Writer::start(out, wake);
        let started = Instant::now();
        for _ in 0..16 {
            assert!(writer.send(vec![0u8; 256 * 1024]));
        }
        assert!(started.elapsed() < Duration::from_secs(1));
        std::thread::sleep(WRITE_STALL * 3);
        assert!(writer.stall().is_some());
        drop(peer);
    }
}
