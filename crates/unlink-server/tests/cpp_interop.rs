//! The real C++ driver-link client (`driver/`) against the real Rust listener.
//!
//! Opt-in: it needs the C++ test client built (see `driver/README.md`). Run with
//! `UNLINK_CPP_INTEROP_EXE=<path to interop_client.exe> cargo test --test cpp_interop -- --ignored`.

use std::process::Command;
use std::time::{Duration, Instant};

use unlink_proto::driver_link::{
    Controller, Frame, Haptic, LinkState, Message, Pose, StreamConfig, Tracking,
};
use unlink_server::driver_link_io::{DriverLink, LinkEvent};

fn event(link: &DriverLink) -> LinkEvent {
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        if let Some(e) = link.try_event() {
            return e;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("no event from the link");
}

#[test]
#[ignore = "needs the C++ interop client; set UNLINK_CPP_INTEROP_EXE"]
fn the_cpp_client_speaks_the_same_protocol() {
    let exe = std::env::var("UNLINK_CPP_INTEROP_EXE").expect("set UNLINK_CPP_INTEROP_EXE");
    let dir = std::env::temp_dir().join(format!("unlink-cpp-interop-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let link = DriverLink::start(&dir).unwrap();

    let mut child = Command::new(exe)
        .env("UNLINK_LINK_DIR", &dir)
        .spawn()
        .unwrap();

    assert_eq!(event(&link), LinkEvent::Connected);
    assert_eq!(
        event(&link),
        LinkEvent::Config(StreamConfig {
            width: 64,
            height: 32,
            fps_milli: 72_000,
            bitrate_kbps: 1000,
        })
    );
    assert_eq!(
        event(&link),
        LinkEvent::Frame(Frame {
            frame_id: 3,
            keyframe: true,
            render_pose: Some(Pose {
                orientation: [0.0, 0.0, 0.0, 1.0],
                position: [0.0, 1.0, 0.0],
                time_ns: 5,
            }),
            timing: None,
            data: vec![1, 2, 3],
        })
    );
    assert_eq!(
        event(&link),
        LinkEvent::Haptic(Haptic {
            device: 1,
            duration_s: 0.25,
            frequency_hz: 160.0,
            amplitude: 0.5,
        })
    );

    assert!(link.send(Message::Tracking(Tracking {
        velocities: [None; 2],
        sequence: 1,
        age_ns: 1,
        head: Some(Pose {
            orientation: [0.0, 0.0, 0.0, 1.0],
            position: [0.0, 1.0, 0.0],
            time_ns: 5,
        }),
        left: Controller {
            pose: None,
            input: None
        },
        right: Controller {
            pose: None,
            input: None
        },
    })));
    assert!(link.send(Message::Status(LinkState::Streaming)));
    assert!(link.send(Message::KeyframeRequest));

    let end = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if Instant::now() > end {
            let _ = child.kill();
            panic!("the C++ client did not finish");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "C++ client failed: {status}");
}
