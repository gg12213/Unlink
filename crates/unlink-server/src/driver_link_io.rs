//! The server side of the driver link (`docs/driver-link.md`): a loopback listener with a
//! per-run token, one driver connection at a time, and bounded queues in both directions.
//!
//! Threads: one accepts, and each connection has a reader and a writer. The session never blocks
//! on the driver: outgoing messages go through a bounded queue and are dropped (and counted)
//! when the driver is slow. Verified with a loopback test against the codec only; no real driver
//! has connected.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use unlink_proto::driver_link::{
    Decoder, Frame, Haptic, Message, RejectReason, StreamConfig, TOKEN_LEN,
};

const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const QUEUE: usize = 64;
const TOKEN_FILE: &str = "driver-link.token";

/// What the driver sent, as seen by the rest of the server.
#[derive(Debug, PartialEq)]
pub enum LinkEvent {
    Connected,
    Config(StreamConfig),
    Frame(Frame),
    Haptic(Haptic),
    Disconnected,
}

/// Where the token file lives: `UNLINK_LINK_DIR`, else a per-user directory.
pub fn default_dir() -> Result<PathBuf, String> {
    if let Some(d) = std::env::var_os("UNLINK_LINK_DIR") {
        return Ok(PathBuf::from(d));
    }
    if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA")
            .map(|d| PathBuf::from(d).join("Unlink"))
            .ok_or_else(|| "LOCALAPPDATA is not set; set UNLINK_LINK_DIR".into())
    } else {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(|d| PathBuf::from(d).join("unlink"))
            .ok_or_else(|| "XDG_RUNTIME_DIR is not set; set UNLINK_LINK_DIR".into())
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(text.as_bytes())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, text)
    }
}

fn same_token(a: &[u8; TOKEN_LEN], b: &[u8; TOKEN_LEN]) -> bool {
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A running link. Dropping it closes the listener and removes the token file.
#[derive(Debug)]
pub struct DriverLink {
    port: u16,
    token_path: PathBuf,
    stop: Arc<AtomicBool>,
    events: Mutex<Receiver<LinkEvent>>,
    out: Arc<Mutex<Option<SyncSender<Message>>>>,
    dropped: Arc<AtomicU64>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl DriverLink {
    pub fn start(dir: &Path) -> Result<Self, String> {
        let mut token = [0u8; TOKEN_LEN];
        let mut session = [0u8; 8];
        getrandom::fill(&mut token).map_err(|e| format!("no system randomness: {e}"))?;
        getrandom::fill(&mut session).map_err(|e| format!("no system randomness: {e}"))?;
        let session = u64::from_le_bytes(session);
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .map_err(|e| format!("cannot open the driver link: {e}"))?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        private_dir(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let token_path = dir.join(TOKEN_FILE);
        write_private(
            &token_path,
            &format!("port={port}\ntoken={}\n", hex(&token)),
        )
        .map_err(|e| format!("cannot write {}: {e}", token_path.display()))?;

        let stop = Arc::new(AtomicBool::new(false));
        let (tx, events) = mpsc::channel();
        let out: Arc<Mutex<Option<SyncSender<Message>>>> = Arc::new(Mutex::new(None));
        let dropped = Arc::new(AtomicU64::new(0));
        let thread = {
            let (stop, out) = (Arc::clone(&stop), Arc::clone(&out));
            std::thread::spawn(move || accept_loop(&listener, &token, session, &stop, &tx, &out))
        };
        Ok(Self {
            port,
            token_path,
            stop,
            events: Mutex::new(events),
            out,
            dropped,
            thread: Some(thread),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The next event from the driver, if any.
    pub fn try_event(&self) -> Option<LinkEvent> {
        self.events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .try_recv()
            .ok()
    }

    /// Wait up to `timeout` for the next event.
    pub fn wait_event(&self, timeout: Duration) -> Option<LinkEvent> {
        self.events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .recv_timeout(timeout)
            .ok()
    }

    /// Queue a message for the driver. `false` if nobody is connected or the queue is full (the
    /// message is dropped; callers send only the latest state, so nothing is retried).
    pub fn send(&self, msg: Message) -> bool {
        let guard = self.out.lock().unwrap_or_else(|p| p.into_inner());
        let Some(queue) = guard.as_ref() else {
            return false;
        };
        if queue.try_send(msg).is_ok() {
            true
        } else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            false
        }
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn connected(&self) -> bool {
        self.out.lock().unwrap_or_else(|p| p.into_inner()).is_some()
    }
}

impl Drop for DriverLink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = std::fs::remove_file(&self.token_path);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn accept_loop(
    listener: &TcpListener,
    token: &[u8; TOKEN_LEN],
    session: u64,
    stop: &Arc<AtomicBool>,
    events: &mpsc::Sender<LinkEvent>,
    out: &Arc<Mutex<Option<SyncSender<Message>>>>,
) {
    let mut conn: Option<std::thread::JoinHandle<()>> = None;
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                if conn.as_ref().is_some_and(|h| !h.is_finished()) {
                    refuse(stream, RejectReason::Busy);
                    continue;
                }
                let _ = stream.set_nonblocking(false);
                let (token, stop, events, out) =
                    (*token, Arc::clone(stop), events.clone(), Arc::clone(out));
                conn = Some(std::thread::spawn(move || {
                    serve(stream, &token, session, &stop, &events, &out);
                }));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    if let Some(h) = conn {
        let _ = h.join();
    }
}

fn refuse(mut stream: TcpStream, why: RejectReason) {
    if let Ok(bytes) = Message::Reject(why).encode() {
        let _ = stream.write_all(&bytes);
    }
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

/// Read until one full message arrives (or the stream ends / errors).
fn read_message(
    stream: &mut TcpStream,
    decoder: &mut Decoder,
    stop: &AtomicBool,
) -> Result<Option<Message>, ()> {
    let mut buf = [0u8; 16 * 1024];
    loop {
        match decoder.next_message() {
            Ok(Some(m)) => return Ok(Some(m)),
            Ok(None) => {}
            Err(_) => return Err(()),
        }
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        match stream.read(&mut buf) {
            Ok(0) => return Ok(None),
            Ok(n) => decoder.push(&buf[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return Err(()),
        }
    }
}

fn serve(
    mut stream: TcpStream,
    token: &[u8; TOKEN_LEN],
    session: u64,
    stop: &Arc<AtomicBool>,
    events: &mpsc::Sender<LinkEvent>,
    out: &Arc<Mutex<Option<SyncSender<Message>>>>,
) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(HELLO_TIMEOUT));
    let mut decoder = Decoder::new();
    let hello = read_message(&mut stream, &mut decoder, stop);
    match hello {
        Ok(Some(Message::Hello { token: t, .. })) if same_token(&t, token) => {}
        Ok(Some(Message::Hello { .. })) => return refuse(stream, RejectReason::BadToken),
        Err(()) => return refuse(stream, RejectReason::BadVersion),
        _ => return,
    }
    // Poll the socket in short slices afterwards so a stop request is noticed.
    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let (queue, rx) = mpsc::sync_channel::<Message>(QUEUE);
    if queue.try_send(Message::Welcome { session }).is_err() {
        return;
    }
    *out.lock().unwrap_or_else(|p| p.into_inner()) = Some(queue);
    let _ = events.send(LinkEvent::Connected);
    let write_thread = std::thread::spawn(move || {
        while let Ok(msg) = rx.recv() {
            let Ok(bytes) = msg.encode() else { continue };
            if writer.write_all(&bytes).is_err() {
                return;
            }
        }
        let _ = writer.shutdown(std::net::Shutdown::Both);
    });
    loop {
        match read_message(&mut stream, &mut decoder, stop) {
            Ok(Some(Message::StreamConfig(c))) => {
                let _ = events.send(LinkEvent::Config(c));
            }
            Ok(Some(Message::Frame(f))) => {
                let _ = events.send(LinkEvent::Frame(f));
            }
            Ok(Some(Message::Haptic(h))) => {
                let _ = events.send(LinkEvent::Haptic(h));
            }
            Ok(Some(Message::Bye)) | Ok(None) | Err(()) => break,
            // Server-to-driver messages from the driver are a protocol violation.
            Ok(Some(_)) => break,
        }
    }
    *out.lock().unwrap_or_else(|p| p.into_inner()) = None; // closes the queue; writer ends
    let _ = write_thread.join();
    let _ = stream.shutdown(std::net::Shutdown::Both);
    let _ = events.send(LinkEvent::Disconnected);
}
