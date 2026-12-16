//! The driver link over real loopback sockets with the real codec, standing in for a driver.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use unlink_proto::driver_link::{
    Controller, Decoder, Frame, LinkState, Message, Pose, RejectReason, StreamConfig, TOKEN_LEN,
    Tracking,
};
use unlink_server::driver_link_io::{DriverLink, LinkEvent};

fn temp_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("unlink-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn credentials(dir: &std::path::Path) -> (u16, [u8; TOKEN_LEN]) {
    let text = std::fs::read_to_string(dir.join("driver-link.token")).unwrap();
    let get = |k: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(&format!("{k}=")))
            .unwrap()
            .to_string()
    };
    let hex = get("token");
    let mut token = [0u8; TOKEN_LEN];
    for (i, b) in token.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
    }
    (get("port").parse().unwrap(), token)
}

struct Driver {
    stream: TcpStream,
    decoder: Decoder,
}

impl Driver {
    fn connect(port: u16) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        Self {
            stream,
            decoder: Decoder::new(),
        }
    }

    fn send(&mut self, m: Message) {
        self.stream.write_all(&m.encode().unwrap()).unwrap();
    }

    /// The next message, or `None` if the server closed the connection.
    fn recv(&mut self) -> Option<Message> {
        let end = Instant::now() + Duration::from_secs(5);
        let mut buf = [0u8; 4096];
        while Instant::now() < end {
            if let Some(m) = self.decoder.next_message().unwrap() {
                return Some(m);
            }
            match self.stream.read(&mut buf) {
                Ok(0) => return None,
                Ok(n) => self.decoder.push(&buf[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return None,
            }
        }
        panic!("timed out waiting for the server");
    }
}

fn event(link: &DriverLink) -> LinkEvent {
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        if let Some(e) = link.try_event() {
            return e;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("no event from the link");
}

fn tracking(sequence: u32) -> Message {
    Message::Tracking(Tracking {
        velocities: [None; 2],
        sequence,
        age_ns: 1,
        head: Some(Pose {
            orientation: [0.0, 0.0, 0.0, 1.0],
            position: [0.0, 1.0, 0.0],
            time_ns: 5,
        }),
        left: Controller {
            pose: None,
            input: None,
        },
        right: Controller {
            pose: None,
            input: None,
        },
    })
}

#[test]
fn a_driver_with_the_token_streams_frames_in_and_tracking_out() {
    let dir = temp_dir("ok");
    let link = DriverLink::start(&dir).unwrap();
    let (port, token) = credentials(&dir);
    assert_eq!(port, link.port());
    let mut d = Driver::connect(port);
    d.send(Message::Hello { token, pid: 1 });
    assert!(matches!(d.recv(), Some(Message::Welcome { .. })));
    assert_eq!(event(&link), LinkEvent::Connected);
    assert!(link.connected());

    let cfg = StreamConfig {
        width: 64,
        height: 32,
        fps_milli: 72_000,
        bitrate_kbps: 1000,
    };
    d.send(Message::StreamConfig(cfg.clone()));
    assert_eq!(event(&link), LinkEvent::Config(cfg));
    let frame = Frame {
        frame_id: 3,
        keyframe: true,
        render_pose: None,
        timing: None,
        data: vec![1, 2, 3],
    };
    d.send(Message::Frame(frame.clone()));
    assert_eq!(event(&link), LinkEvent::Frame(frame));

    assert!(link.send(tracking(1)));
    assert!(link.send(Message::Status(LinkState::Streaming)));
    assert_eq!(d.recv(), Some(tracking(1)));
    assert_eq!(d.recv(), Some(Message::Status(LinkState::Streaming)));

    d.send(Message::Bye);
    assert_eq!(event(&link), LinkEvent::Disconnected);
    assert!(!link.connected());
    assert!(!link.send(tracking(2)), "nobody to send to");
}

#[test]
fn a_wrong_token_is_rejected_and_the_link_stays_usable() {
    let dir = temp_dir("token");
    let link = DriverLink::start(&dir).unwrap();
    let (port, mut token) = credentials(&dir);
    token[0] ^= 0xff;
    let mut bad = Driver::connect(port);
    bad.send(Message::Hello { token, pid: 1 });
    assert_eq!(bad.recv(), Some(Message::Reject(RejectReason::BadToken)));
    assert_eq!(bad.recv(), None, "connection closed");
    assert!(!link.connected());
    assert!(
        link.try_event().is_none(),
        "a rejected driver is not an event"
    );

    let (_, good) = credentials(&dir);
    let mut d = Driver::connect(port);
    d.send(Message::Hello {
        token: good,
        pid: 2,
    });
    assert!(matches!(d.recv(), Some(Message::Welcome { .. })));
}

#[test]
fn a_second_driver_is_told_the_link_is_busy() {
    let dir = temp_dir("busy");
    let link = DriverLink::start(&dir).unwrap();
    let (port, token) = credentials(&dir);
    let mut first = Driver::connect(port);
    first.send(Message::Hello { token, pid: 1 });
    assert!(matches!(first.recv(), Some(Message::Welcome { .. })));
    assert_eq!(event(&link), LinkEvent::Connected);
    let mut second = Driver::connect(port);
    assert_eq!(second.recv(), Some(Message::Reject(RejectReason::Busy)));
    first.send(Message::Bye);
    assert_eq!(event(&link), LinkEvent::Disconnected);
    // After the first leaves, a new driver is accepted.
    let mut third = Driver::connect(port);
    third.send(Message::Hello { token, pid: 3 });
    assert!(matches!(third.recv(), Some(Message::Welcome { .. })));
}

#[test]
fn garbage_and_server_only_messages_close_the_connection() {
    let dir = temp_dir("garbage");
    let link = DriverLink::start(&dir).unwrap();
    let (port, token) = credentials(&dir);
    let mut d = Driver::connect(port);
    d.send(Message::Hello { token, pid: 1 });
    assert!(matches!(d.recv(), Some(Message::Welcome { .. })));
    assert_eq!(event(&link), LinkEvent::Connected);
    d.send(tracking(1)); // only the server may send this
    assert_eq!(event(&link), LinkEvent::Disconnected);
    assert_eq!(d.recv(), None);

    let mut g = Driver::connect(port);
    g.stream.write_all(&[0xff; 32]).unwrap();
    assert_eq!(g.recv(), Some(Message::Reject(RejectReason::BadVersion)));
}

#[test]
fn the_token_file_is_removed_when_the_link_ends() {
    let dir = temp_dir("cleanup");
    let link = DriverLink::start(&dir).unwrap();
    assert!(dir.join("driver-link.token").exists());
    drop(link);
    assert!(!dir.join("driver-link.token").exists());
    let _ = std::fs::remove_dir_all(&dir);
}
