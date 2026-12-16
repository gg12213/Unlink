//! The driver feed with a fake driver on loopback: frames in become session pictures, session
//! tracking and state go back out.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use unlink_proto::driver_link::{
    Controller, Decoder, Frame, FrameTiming, LinkState, Message, Pose, StreamConfig, Tracking,
};
use unlink_server::control_session::{Notice, Stage};
use unlink_server::driver_feed::DriverFeed;

fn nal(kind: u8, fill: u8) -> Vec<u8> {
    let mut v = vec![0, 0, 0, 1, kind << 1, 1];
    v.extend([fill; 6]);
    v
}

fn access_unit() -> Vec<u8> {
    [nal(32, 2), nal(33, 3), nal(34, 4), nal(19, 9)].concat()
}

struct Driver {
    stream: TcpStream,
    decoder: Decoder,
}

impl Driver {
    fn connect(dir: &std::path::Path) -> Self {
        let text = std::fs::read_to_string(dir.join("driver-link.token")).unwrap();
        let get = |k: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(&format!("{k}=")))
                .unwrap()
                .to_string()
        };
        let hex = get("token");
        let mut token = [0u8; 16];
        for (i, b) in token.iter_mut().enumerate() {
            *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
        }
        let mut stream = TcpStream::connect(("127.0.0.1", get("port").parse().unwrap())).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        stream
            .write_all(&Message::Hello { token, pid: 1 }.encode().unwrap())
            .unwrap();
        Self {
            stream,
            decoder: Decoder::new(),
        }
    }

    fn send(&mut self, m: Message) {
        self.stream.write_all(&m.encode().unwrap()).unwrap();
    }

    fn recv_until(&mut self, want: impl Fn(&Message) -> bool) -> Message {
        let end = Instant::now() + Duration::from_secs(5);
        let mut buf = [0u8; 4096];
        while Instant::now() < end {
            while let Some(m) = self.decoder.next_message().unwrap() {
                if want(&m) {
                    return m;
                }
            }
            if let Ok(n) = self.stream.read(&mut buf) {
                assert!(n > 0, "server closed");
                self.decoder.push(&buf[..n]);
            }
        }
        panic!("timed out");
    }
}

fn eventually<T>(mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        if let Some(v) = f() {
            return v;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("condition not reached");
}

fn pose(t: i64) -> Pose {
    Pose {
        orientation: [0.0, 0.0, 0.0, 1.0],
        position: [0.5, 1.5, -0.5],
        time_ns: t,
    }
}

fn dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("unlink-feed-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

#[test]
fn driver_frames_become_pictures_only_while_the_headset_is_ready() {
    let d = dir("frames");
    let feed = DriverFeed::start(&d).unwrap();
    let mut driver = Driver::connect(&d);
    driver.recv_until(|m| matches!(m, Message::Welcome { .. }));
    driver.recv_until(|m| *m == Message::Status(LinkState::Idle));
    let mut source = feed.source();
    driver.send(Message::StreamConfig(StreamConfig {
        width: 3664,
        height: 1920,
        fps_milli: 90_000,
        bitrate_kbps: 100_000,
    }));
    eventually(|| feed.fps());
    assert_eq!(feed.fps(), Some(90));

    let frame = |id| Frame {
        frame_id: id,
        keyframe: true,
        render_pose: Some(pose(42)),
        timing: None,
        data: access_unit(),
    };
    // No headset yet: the frame is dropped, not queued for later.
    driver.send(Message::Frame(frame(1)));
    std::thread::sleep(Duration::from_millis(200));
    assert!(source().is_none());

    feed.on_notice(&Notice::Reached(Stage::Established));
    driver.recv_until(|m| *m == Message::Status(LinkState::Starting));
    driver.send(Message::Frame(frame(2)));
    let pic = eventually(&mut source);
    assert_eq!(pic.size, Some((3664, 1920)));
    assert_eq!(pic.pose.unwrap().timestamp_ns, 42);
    assert!(!pic.image.config.is_empty() && !pic.image.video.is_empty());
    assert!(source().is_none(), "each frame is delivered once");

    // A newer frame replaces an unread older one.
    driver.send(Message::Frame(frame(3)));
    driver.send(Message::Frame(frame(4)));
    std::thread::sleep(Duration::from_millis(200));
    assert!(source().is_some());
    assert!(source().is_none());

    // Predicted pictures follow their keyframe, each once and in order.
    let delta = |id, byte| Frame {
        frame_id: id,
        keyframe: false,
        render_pose: None,
        timing: None,
        data: vec![0, 0, 0, 1, 2, 1, byte],
    };
    driver.send(Message::Frame(frame(6)));
    driver.send(Message::Frame(delta(7, 0xa1)));
    driver.send(Message::Frame(delta(8, 0xa2)));
    std::thread::sleep(Duration::from_millis(200));
    assert!(!source().unwrap().image.config.is_empty());
    assert_eq!(source().unwrap().image.video.last(), Some(&0xa1));
    assert_eq!(source().unwrap().image.video.last(), Some(&0xa2));
    assert!(source().is_none());

    // Garbage that is not an access unit is ignored.
    driver.send(Message::Frame(Frame {
        frame_id: 5,
        keyframe: false,
        render_pose: None,
        timing: None,
        data: vec![1, 2, 3],
    }));
    std::thread::sleep(Duration::from_millis(100));
    assert!(source().is_none());
}

#[test]
fn tracking_and_state_reach_the_driver_and_haptics_are_counted() {
    let d = dir("out");
    let feed = DriverFeed::start(&d).unwrap();
    let mut driver = Driver::connect(&d);
    driver.recv_until(|m| matches!(m, Message::Welcome { .. }));
    let snapshot = Tracking {
        velocities: [None; 2],
        sequence: 5,
        age_ns: 3,
        head: Some(pose(7)),
        left: Controller {
            pose: None,
            input: None,
        },
        right: Controller {
            pose: None,
            input: None,
        },
    };
    eventually(|| feed.connected().then_some(()));
    feed.on_notice(&Notice::Tracking(Box::new(snapshot.clone())));
    assert_eq!(
        driver.recv_until(|m| matches!(m, Message::Tracking(_))),
        Message::Tracking(Tracking {
            sequence: 0,
            ..snapshot.clone()
        })
    );
    // A new session counts from zero again; the driver must still see newer numbers.
    for expected in 1..=2 {
        feed.on_notice(&Notice::Tracking(Box::new(Tracking {
            sequence: 0,
            ..snapshot.clone()
        })));
        let got = driver.recv_until(|m| matches!(m, Message::Tracking(_)));
        assert!(matches!(got, Message::Tracking(t) if t.sequence == expected));
    }
    feed.on_notice(&Notice::StillImageSent);
    driver.recv_until(|m| *m == Message::Status(LinkState::Streaming));
    driver.send(Message::Haptic(unlink_proto::driver_link::Haptic {
        device: 0,
        duration_s: 0.6,
        frequency_hz: 120.0,
        amplitude: 0.8,
    }));
    eventually(|| (feed.haptic_requests() == 1).then_some(()));
}

#[test]
fn a_driver_that_connects_late_is_told_the_current_state() {
    let d = dir("late");
    let feed = DriverFeed::start(&d).unwrap();
    feed.on_notice(&Notice::Reached(Stage::Established));
    let mut driver = Driver::connect(&d);
    driver.recv_until(|m| *m == Message::Status(LinkState::Starting));
    drop(feed);
    assert!(!d.join("driver-link.token").exists());
}

#[test]
fn a_queued_picture_wakes_the_session_loop_and_is_timed_end_to_end() {
    use std::sync::mpsc;
    use unlink_server::listener::NetEvent;

    let d = dir("wake");
    let feed = DriverFeed::start(&d).unwrap();
    let (tx, rx) = mpsc::channel();
    feed.set_waker(tx);
    let mut driver = Driver::connect(&d);
    driver.recv_until(|m| matches!(m, Message::Welcome { .. }));
    driver.recv_until(|m| *m == Message::Status(LinkState::Idle));
    feed.on_notice(&Notice::Reached(Stage::Established));
    driver.recv_until(|m| *m == Message::Status(LinkState::Starting));

    let timing = FrameTiming {
        copy_us: 100,
        wait_us: 200,
        encode_us: 3_000,
        age_us: 5_000,
    };
    driver.send(Message::Frame(Frame {
        frame_id: 1,
        keyframe: true,
        render_pose: Some(pose(7)),
        timing: Some(timing),
        data: access_unit(),
    }));
    // The wake arrives by itself: nothing polls.
    let woke = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(woke, NetEvent::Wake));

    let mut source = feed.source();
    let pic = source().expect("the woken session finds the picture");
    let t = pic.timing.expect("every driver picture is timed");
    assert_eq!(t.driver, Some(timing));
    assert!(t.popped_at.unwrap() >= t.received_at);
    // The picture's own pose is kept, not replaced by a newer one.
    assert_eq!(pic.pose.unwrap().timestamp_ns, 7);

    assert!(feed.latency_summary().is_none());
    feed.on_notice(&Notice::PictureSent(t));
    let s = feed.latency_summary().unwrap();
    assert_eq!(s.samples, 1);
    assert_eq!(s.encode, (3_000, 3_000));
    assert!(
        s.total.0 >= 5_000,
        "the driver's 5 ms are part of the total"
    );

    // The panel gets its summary within a second or so of timed pictures.
    std::thread::sleep(Duration::from_millis(1_050));
    feed.on_notice(&Notice::PictureSent(t));
    driver.recv_until(|m| matches!(m, Message::Latency(l) if l.encode_p50_us == 3_000));
}

#[test]
fn pictures_nobody_takes_are_dropped_and_a_fresh_keyframe_is_requested() {
    let d = dir("stall");
    let feed = DriverFeed::start(&d).unwrap();
    let mut driver = Driver::connect(&d);
    driver.recv_until(|m| matches!(m, Message::Welcome { .. }));
    driver.recv_until(|m| *m == Message::Status(LinkState::Idle));
    // Connecting asks for one keyframe by itself.
    driver.recv_until(|m| *m == Message::KeyframeRequest);
    feed.on_notice(&Notice::Reached(Stage::Established));
    driver.recv_until(|m| *m == Message::Status(LinkState::Starting));
    driver.recv_until(|m| *m == Message::KeyframeRequest);
    let mut source = feed.source();
    driver.send(Message::Frame(Frame {
        frame_id: 1,
        keyframe: true,
        render_pose: None,
        timing: None,
        data: access_unit(),
    }));
    // The session takes nothing (its socket is behind) while the driver keeps encoding.
    for id in 2..=7 {
        driver.send(Message::Frame(Frame {
            frame_id: id,
            keyframe: false,
            render_pose: None,
            timing: None,
            data: vec![0, 0, 0, 1, 2, 1, id as u8],
        }));
    }
    driver.recv_until(|m| *m == Message::KeyframeRequest);
    assert!(source().is_none(), "nothing stale is left to send");
}

#[test]
fn a_keyframe_that_never_comes_is_asked_for_again() {
    let d = dir("again");
    let feed = DriverFeed::start(&d).unwrap();
    feed.on_notice(&Notice::Reached(Stage::Established));
    // The request made at `Established` was lost: the driver was not connected yet.
    let mut driver = Driver::connect(&d);
    driver.recv_until(|m| matches!(m, Message::Welcome { .. }));
    for _ in 0..3 {
        driver.recv_until(|m| *m == Message::KeyframeRequest);
    }
}

#[test]
fn a_slow_write_alone_does_not_throw_away_a_waiting_keyframe() {
    let d = dir("slowwrite");
    let feed = DriverFeed::start(&d).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    feed.set_waker(tx);
    let mut driver = Driver::connect(&d);
    driver.recv_until(|m| matches!(m, Message::Welcome { .. }));
    driver.recv_until(|m| *m == Message::Status(LinkState::Idle));
    feed.on_notice(&Notice::Reached(Stage::Established));
    driver.recv_until(|m| *m == Message::Status(LinkState::Starting));
    driver.send(Message::Frame(Frame {
        frame_id: 1,
        keyframe: true,
        render_pose: None,
        timing: None,
        data: access_unit(),
    }));
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    feed.on_notice(&Notice::WriteStalled { ms: 80 });
    assert!(feed.source()().is_some());
}
