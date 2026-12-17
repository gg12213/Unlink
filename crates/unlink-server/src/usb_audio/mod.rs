//! A virtual USB headset for Windows, served over USB/IP on loopback and attached with
//! usbip-win2, so Windows drives it with its own `usbaudio.sys`.
//!
//! `descriptors` and `device` are pure; this module has the TCP server and the `usbip.exe` calls.

pub mod descriptors;
pub mod device;
mod meter;
pub mod windows;

use meter::Meter;

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

pub use descriptors::Layout;
pub use device::Audio;
use device::{Device, HEADER_LEN, Header};

pub const DEFAULT_PORT: u16 = 3240;
const BUS_ID: &str = "1-1";

const VERSION: u16 = 0x0111;
const OP_REQ_DEVLIST: u16 = 0x8005;
const OP_REP_DEVLIST: u16 = 0x0005;
const OP_REQ_IMPORT: u16 = 0x8003;
const OP_REP_IMPORT: u16 = 0x0003;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The 312-byte device record of the list and import replies.
fn device_record(layout: Layout) -> Vec<u8> {
    let mut out = vec![0; 312];
    let path = b"/unlink/virtual-audio";
    out[..path.len()].copy_from_slice(path);
    out[256..256 + BUS_ID.len()].copy_from_slice(BUS_ID.as_bytes());
    out[288..292].copy_from_slice(&1u32.to_be_bytes()); // bus number
    out[292..296].copy_from_slice(&1u32.to_be_bytes()); // device number
    out[296..300].copy_from_slice(&2u32.to_be_bytes()); // full speed
    out[300..302].copy_from_slice(&descriptors::VENDOR_ID.to_be_bytes());
    out[302..304].copy_from_slice(&descriptors::PRODUCT_ID.to_be_bytes());
    out[304..306].copy_from_slice(&descriptors::DEVICE_VERSION.to_be_bytes());
    out[309] = 1; // configuration value
    out[310] = 1; // number of configurations
    out[311] = layout.interfaces();
    out
}

fn op_header(code: u16, status: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(8);
    out.extend(VERSION.to_be_bytes());
    out.extend(code.to_be_bytes());
    out.extend(status.to_be_bytes());
    out
}

fn device_list(layout: Layout) -> Vec<u8> {
    let mut out = op_header(OP_REP_DEVLIST, 0);
    out.extend(1u32.to_be_bytes());
    out.extend(device_record(layout));
    out.extend([1, 1, 0, 0]); // audio control
    for _ in 1..layout.interfaces() {
        out.extend([1, 2, 0, 0]); // audio streaming
    }
    out
}

/// The running server. Dropping it closes the listener and any attached connection.
#[derive(Debug)]
pub struct Server {
    port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    /// Listens on 127.0.0.1 only, on `preferred` if it is free and on any free port otherwise.
    pub fn start<A: Audio + Send + 'static>(
        layout: Layout,
        preferred: u16,
        audio: A,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, preferred))
            .or_else(|_| TcpListener::bind((Ipv4Addr::LOCALHOST, 0)))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let audio = Arc::new(Mutex::new(audio));
        let thread = std::thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    // Each on its own thread: usbip.exe may open another connection while the
                    // driver holds the one that carries the device.
                    Ok((stream, peer)) => {
                        let (audio, flag) = (Arc::clone(&audio), Arc::clone(&flag));
                        std::thread::spawn(move || {
                            if let Err(e) = connection(stream, peer, layout, &audio, &flag) {
                                tracing::debug!("USB/IP connection ended: {e}");
                            }
                        });
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        });
        Ok(Self {
            port,
            stop,
            thread: Some(thread),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn read_exact_until(stream: &mut TcpStream, buf: &mut [u8], stop: &AtomicBool) -> io::Result<()> {
    let mut at = 0;
    while at < buf.len() {
        if stop.load(Ordering::Relaxed) {
            return Err(io::Error::other("stopping"));
        }
        match stream.read(&mut buf[at..]) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => at += n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn connection<A: Audio + Send + 'static>(
    mut stream: TcpStream,
    peer: SocketAddr,
    layout: Layout,
    audio: &Arc<Mutex<A>>,
    stop: &Arc<AtomicBool>,
) -> io::Result<()> {
    if !peer.ip().is_loopback() {
        return Ok(());
    }
    // On Windows an accepted socket inherits the listener's non-blocking mode.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_millis(100)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.set_nodelay(true)?;
    let mut head = [0; 8];
    read_exact_until(&mut stream, &mut head, stop)?;
    match u16::from_be_bytes([head[2], head[3]]) {
        OP_REQ_DEVLIST => return stream.write_all(&device_list(layout)),
        OP_REQ_IMPORT => {
            let mut bus = [0; 32];
            read_exact_until(&mut stream, &mut bus, stop)?;
            let name = bus.split(|b| *b == 0).next().unwrap_or_default();
            if name != BUS_ID.as_bytes() {
                return stream.write_all(&op_header(OP_REP_IMPORT, 1));
            }
            let mut reply = op_header(OP_REP_IMPORT, 0);
            reply.extend(device_record(layout));
            stream.write_all(&reply)?;
        }
        _ => return Ok(()),
    }
    tracing::debug!("USB/IP device imported");

    // One thread reads requests; this one owns the device, the clock and all writes.
    let (tx, rx) = mpsc::channel::<(Header, Vec<u8>)>();
    let mut reader = stream.try_clone()?;
    let reader_stop = Arc::clone(stop);
    let reading = std::thread::spawn(move || -> io::Result<()> {
        loop {
            let mut bytes = [0; HEADER_LEN];
            read_exact_until(&mut reader, &mut bytes, &reader_stop)?;
            let header = Header::parse(&bytes).map_err(io::Error::other)?;
            let mut payload = vec![0; header.payload_len()];
            read_exact_until(&mut reader, &mut payload, &reader_stop)?;
            if tx.send((header, payload)).is_err() {
                return Ok(());
            }
        }
    });
    let clock = Instant::now();
    let mut device = Device::new(layout);
    let result = (|| -> io::Result<()> {
        loop {
            let ready = device.poll(clock.elapsed(), &mut *lock(audio));
            for reply in ready {
                stream.write_all(&reply)?;
            }
            let request = if device.next_due().is_some() {
                // Short sleeps: channel timeouts on Windows can overshoot by a timer tick.
                match rx.try_recv() {
                    Ok(r) => r,
                    Err(mpsc::TryRecvError::Empty) => {
                        std::thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                }
            } else {
                match rx.recv() {
                    Ok(r) => r,
                    Err(_) => return Ok(()),
                }
            };
            let reply = device
                .handle(&request.0, &request.1, clock.elapsed())
                .map_err(io::Error::other)?;
            if let Some(reply) = reply {
                stream.write_all(&reply)?;
            }
        }
    })();
    let _ = stream.shutdown(Shutdown::Both);
    let read_result = reading.join();
    if let (Ok(()), Ok(Err(e))) = (&result, read_result) {
        return Err(e);
    }
    result
}

/// Where usbip-win2 installs its command-line client.
pub fn usbip_exe() -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os("ProgramFiles")?)
        .join("USBip")
        .join("usbip.exe");
    path.is_file().then_some(path)
}

fn usbip(exe: &Path) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        // Its own process group: our Ctrl-C must not interrupt a detach.
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    command
}

/// How long `usbip.exe` gets to attach or detach.
const USBIP_TIMEOUT: Duration = Duration::from_secs(15);

/// Runs `command` to the end, or kills it after [`USBIP_TIMEOUT`]. Its output is a few lines,
/// so reading it after it has exited cannot fill a pipe.
fn output_within(mut command: Command) -> Result<std::process::Output, String> {
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run usbip.exe: {e}"))?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().map_err(|e| e.to_string()),
            Ok(None) if start.elapsed() < USBIP_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("usbip.exe did not answer in time".into());
            }
        }
    }
}

/// The hub port in `usbip attach --terse` output.
fn parse_port(output: &str) -> Option<u8> {
    output.trim().parse().ok().filter(|p| *p >= 1)
}

/// The device plugged into Windows. Dropping it unplugs it.
#[derive(Debug)]
pub struct Attached {
    exe: PathBuf,
    hub_port: u8,
}

impl Attached {
    pub fn new(tcp_port: u16) -> Result<Self, String> {
        let exe = usbip_exe()
            .ok_or("usbip-win2 is not installed; run `unlink setup` for how to install it")?;
        let mut command = usbip(&exe);
        command
            .arg("--tcp-port")
            .arg(tcp_port.to_string())
            .args(["attach", "--remote", "127.0.0.1", "--bus-id", BUS_ID])
            .args(["--once", "--terse", "--receive-mode", "low-latency"]);
        let output = output_within(command)?;
        let text = String::from_utf8_lossy(&output.stdout);
        match parse_port(&text) {
            Some(hub_port) if output.status.success() => Ok(Self { exe, hub_port }),
            _ => Err(format!(
                "usbip.exe could not attach the audio device (exit {}): {}",
                output.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&output.stderr).trim()
            )),
        }
    }

    pub fn hub_port(&self) -> u8 {
        self.hub_port
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        let mut command = usbip(&self.exe);
        command.args(["detach", "--port", &self.hub_port.to_string()]);
        let done = output_within(command);
        match done {
            Ok(o) if o.status.success() => eprintln!("USB audio: detached."),
            _ => eprintln!(
                "USB audio: could not detach; run `usbip detach --port {}`.",
                self.hub_port
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Silent;
    impl Audio for Silent {
        fn speaker(&mut self, _: &[u8]) {}
        fn microphone(&mut self, pcm: &mut [u8]) {
            pcm.fill(0);
        }
    }

    fn connect(server: &Server) -> TcpStream {
        let s = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port())).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s
    }

    #[test]
    fn lists_one_device_over_tcp() {
        let server = Server::start(Layout { microphone: true }, 0, Silent).unwrap();
        let mut s = connect(&server);
        s.write_all(&[0x01, 0x11, 0x80, 0x05, 0, 0, 0, 0]).unwrap();
        let mut reply = [0; 8 + 4 + 312 + 3 * 4];
        s.read_exact(&mut reply).unwrap();
        assert_eq!(reply[..4], [0x01, 0x11, 0x00, 0x05]);
    }

    #[test]
    fn a_second_connection_is_served_while_the_device_is_imported() {
        let server = Server::start(Layout { microphone: true }, 0, Silent).unwrap();
        let mut attached = connect(&server);
        let mut request = vec![0x01, 0x11, 0x80, 0x03, 0, 0, 0, 0];
        let mut bus = [0u8; 32];
        bus[..3].copy_from_slice(b"1-1");
        request.extend(bus);
        attached.write_all(&request).unwrap();
        attached.read_exact(&mut [0; 320]).unwrap();
        let mut second = connect(&server);
        second
            .write_all(&[0x01, 0x11, 0x80, 0x05, 0, 0, 0, 0])
            .unwrap();
        second.read_exact(&mut [0; 8]).unwrap();
    }

    #[test]
    fn imports_and_answers_a_control_request_over_tcp() {
        let server = Server::start(Layout { microphone: false }, 0, Silent).unwrap();
        let mut s = connect(&server);
        let mut request = vec![0x01, 0x11, 0x80, 0x03, 0, 0, 0, 0];
        let mut bus = [0u8; 32];
        bus[..3].copy_from_slice(b"1-1");
        request.extend(bus);
        s.write_all(&request).unwrap();
        let mut reply = [0; 320];
        s.read_exact(&mut reply).unwrap();
        assert_eq!(reply[..8], [0x01, 0x11, 0x00, 0x03, 0, 0, 0, 0]);
        let mut submit = [0u8; 48];
        submit[3] = 1; // CMD_SUBMIT
        submit[7] = 42; // seqnum
        submit[15] = 1; // IN
        submit[27] = 18; // buffer length
        submit[40..48].copy_from_slice(&[0x80, 6, 0, 1, 0, 0, 18, 0]);
        s.write_all(&submit).unwrap();
        let mut answer = [0; 48 + 18];
        s.read_exact(&mut answer).unwrap();
        assert_eq!(answer[..8], [0, 0, 0, 3, 0, 0, 0, 42]);
        assert_eq!(answer[48..], Layout { microphone: false }.device());
    }

    #[test]
    fn terse_attach_output_is_a_port_number() {
        assert_eq!(parse_port("3\r\n"), Some(3));
        assert_eq!(parse_port("error"), None);
        assert_eq!(parse_port("0"), None);
    }
}
