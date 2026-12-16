//! The raw launch connection over real loopback sockets, with a simulated headset.
//! Deterministic and hardware-free; says nothing about what a real Quest accepts.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::Duration;

use unlink_proto::builtin::Builtin;
use unlink_proto::capnp::Builder;
use unlink_proto::control::MessageType;
use unlink_proto::launch::{EchoBody, build_stream_ok};
use unlink_proto::transport::{Frame, FrameDecoder};
use unlink_server::control_session::{Failure, Notice, Stage, Timeouts};
use unlink_server::launch_io::{LaunchOutcome, run_launch};
use unlink_server::listener::NetEvent;

struct Quest {
    server_side: TcpStream, // silent socket: the PC writes here
    client_side: TcpStream, // the headset's sending socket
    decoder: FrameDecoder,
    seq: u32,
}

impl Quest {
    fn connect(addr: std::net::SocketAddr) -> Self {
        let server_side = TcpStream::connect(addr).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        let client_side = TcpStream::connect(addr).unwrap();
        server_side
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        Self {
            server_side,
            client_side,
            decoder: FrameDecoder::new(),
            seq: 0,
        }
    }

    fn send(&mut self, t: MessageType, body: Vec<u8>) {
        let bytes = Builtin::new(self.seq, t, body).encode().unwrap();
        self.seq += 1;
        self.client_side.write_all(&bytes).unwrap();
    }

    fn expect(&mut self) -> Builtin {
        loop {
            if let Some(f) = self.decoder.next_frame() {
                return Builtin::parse(&f).unwrap();
            }
            let mut buf = [0u8; 4096];
            let n = self.server_side.read(&mut buf).expect("server reply");
            assert!(n > 0, "server closed");
            self.decoder.push(&buf[..n]);
        }
    }
}

fn invite() -> Vec<u8> {
    let mut b = Builder::new(7, 13);
    b.set_u16(0, 3).set_u64(48, 0x77);
    b.finish()
}

#[test]
fn simulated_headset_completes_the_launch_handshake_and_leaves() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    let tx2 = tx.clone();
    let server = std::thread::spawn(move || {
        let mut notices = Vec::new();
        let outcome = run_launch(
            listener,
            tx2,
            &rx,
            5_000,
            Timeouts::default(),
            None,
            &mut |n: &Notice| notices.push(n.clone()),
            &mut |_| {},
        )
        .unwrap();
        (outcome, notices)
    });
    let mut q = Quest::connect(addr);

    q.send(MessageType::Invite, invite());
    let ok = q.expect();
    assert_eq!((ok.message_type, ok.seq), (MessageType::InviteOk, 0));
    assert_eq!(ok.body, build_stream_ok(72));
    q.send(MessageType::InviteAck, Builder::new(2, 2).finish());
    let cg = q.expect();
    assert_eq!(
        (cg.message_type, cg.seq, cg.body.len()),
        (MessageType::CodeGeneration, 1, 40)
    );
    q.send(MessageType::CodeGenerationAck, Builder::new(2, 0).finish());
    let pairing = q.expect();
    assert_eq!(
        (pairing.message_type, pairing.seq),
        (MessageType::Pairing, 2)
    );
    q.send(MessageType::Other(0), Builder::new(2, 0).finish());
    let echo = q.expect();
    assert_eq!(
        (echo.message_type, echo.seq, echo.flags & 0x10),
        (MessageType::Echo, 3, 0)
    );

    // The headset pings; the PC answers; then topic frames flow and it leaves.
    let req = EchoBody {
        request_timestamp: 0,
        received_at: 0,
        sent_at: 5,
        clock_offset: 0,
    };
    let ping = Builtin {
        seq: q.seq,
        message_type: MessageType::Echo,
        flags: 0,
        id: 4,
        body: req.encode(),
    };
    q.seq += 1;
    q.client_side.write_all(&ping.encode().unwrap()).unwrap();
    let pong = q.expect();
    assert_eq!(
        (pong.message_type, pong.id, pong.flags & 0x10),
        (MessageType::Echo, 4, 0x10)
    );
    q.client_side
        .write_all(&Frame::new(0x10, 0x1a, vec![0; 16]).unwrap().encode())
        .unwrap();
    q.send(MessageType::Bye, Builder::new(2, 0).finish());

    let (outcome, notices) = server.join().unwrap();
    assert!(matches!(
        outcome,
        LaunchOutcome::Ended(Failure::HeadsetClosed(Stage::Established))
    ));
    let reached: Vec<_> = notices
        .iter()
        .filter_map(|n| match n {
            Notice::Reached(s) => Some(*s),
            _ => None,
        })
        .collect();
    assert_eq!(
        reached,
        [
            Stage::AwaitInviteAck,
            Stage::AwaitCodeGenerationAck,
            Stage::AwaitPairingAck,
            Stage::AwaitEcho,
            Stage::Established
        ]
    );
}

#[test]
fn junk_connections_are_dropped_and_cancel_ends_the_listener() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    let tx2 = tx.clone();
    let server = std::thread::spawn(move || {
        run_launch(
            listener,
            tx2,
            &rx,
            5_000,
            Timeouts::default(),
            None,
            &mut |_| {},
            &mut |_| {},
        )
        .unwrap()
    });
    let mut junk = TcpStream::connect(addr).unwrap();
    junk.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
    junk.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut buf = [0u8; 4];
    assert_eq!(
        junk.read(&mut buf).unwrap_or(0),
        0,
        "non-protocol peer is closed"
    );
    tx.send(NetEvent::Cancel).unwrap();
    assert!(matches!(server.join().unwrap(), LaunchOutcome::Cancelled));
}

#[test]
fn a_silent_headset_times_out_per_stage() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        run_launch(
            listener,
            tx,
            &rx,
            5_000,
            Timeouts {
                invite_ms: 5_000,
                step_ms: 300,
            },
            None,
            &mut |_| {},
            &mut |_| {},
        )
        .unwrap()
    });
    let mut q = Quest::connect(addr);
    q.send(MessageType::Invite, invite());
    assert_eq!(q.expect().message_type, MessageType::InviteOk);
    // ...and then nothing: the InviteAck never comes.
    assert!(matches!(
        server.join().unwrap(),
        LaunchOutcome::Ended(Failure::Timeout(Stage::AwaitInviteAck))
    ));
}

impl Quest {
    /// Next frame of any class or channel the PC writes.
    fn next_frame(&mut self) -> Frame {
        loop {
            if let Some(f) = self.decoder.next_frame() {
                return f;
            }
            let mut buf = [0u8; 8192];
            let n = self.server_side.read(&mut buf).expect("server frame");
            assert!(n > 0, "server closed");
            self.decoder.push(&buf[..n]);
        }
    }
}

#[test]
fn the_still_image_arrives_decryptable_after_the_headset_completes_startup() {
    use unlink_proto::media::{media_key, split_annex_b};
    use unlink_proto::ripc::{self, Capabilities};
    use unlink_proto::slice::{CHANNEL as SLICE, EncryptedSlice};

    let nal = |k: u8, n: usize| [&[0u8, 0, 0, 1][..], &[k << 1, 1], &vec![0x42; n]].concat();
    let image = split_annex_b(&[nal(32, 2), nal(33, 3), nal(34, 2), nal(19, 9)].concat()).unwrap();
    let secret = [9u8; 64];
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    let tx2 = tx.clone();
    let server = std::thread::spawn(move || {
        run_launch(
            listener,
            tx2,
            &rx,
            5_000,
            Timeouts::default(),
            Some(unlink_server::control_session::Media {
                key: media_key(&secret),
                video: unlink_server::control_session::Video::Still(image),
                fps: 15,
                refresh_hz: 72,
                haptics: None,
                audio: None,
                mic: None,
                floor: false,
                tone: false,
            }),
            &mut |_| {},
            &mut |_| {},
        )
        .unwrap()
    });
    let mut q = Quest::connect(addr);
    q.send(MessageType::Invite, invite());
    assert_eq!(q.expect().message_type, MessageType::InviteOk);
    q.send(MessageType::InviteAck, Builder::new(2, 2).finish());
    assert_eq!(q.expect().message_type, MessageType::CodeGeneration);
    q.send(MessageType::CodeGenerationAck, Builder::new(2, 0).finish());
    assert_eq!(q.expect().message_type, MessageType::Pairing);
    q.send(MessageType::Other(0), Builder::new(2, 0).finish());
    let probe = q.expect();
    assert_eq!(probe.message_type, MessageType::Echo);
    let origin = EchoBody::parse(&probe.body).unwrap().request_timestamp;

    // Answer the clock probe (headset clock one second ahead), then finish startup.
    let theirs = origin + 1_000_000_000;
    let reply = Builtin {
        seq: q.seq,
        message_type: MessageType::Echo,
        flags: 0x10,
        id: probe.id,
        body: EchoBody {
            request_timestamp: origin,
            received_at: theirs,
            sent_at: theirs,
            clock_offset: 0,
        }
        .encode(),
    };
    q.seq += 1;
    q.client_side.write_all(&reply.encode().unwrap()).unwrap();
    q.send(MessageType::Echo, vec![]);
    let caps = Capabilities {
        ids: vec![1, 2],
        system_id: 5,
        process_id: 6,
        transport_name: b"link".to_vec(),
    };
    for f in ripc::message_frames(0, ripc::KIND_HEADSET_OFFER, &caps.encode().unwrap()).unwrap() {
        q.client_side.write_all(&f.encode()).unwrap();
    }

    // The image follows about two seconds later: four slice frames, in order.
    let key = media_key(&secret);
    let mut slices = Vec::new();
    while slices.len() < 4 {
        let f = q.next_frame();
        if f.header.channel == SLICE {
            slices.push(EncryptedSlice::from_frame(&f).unwrap());
        }
    }
    for (i, s) in slices.iter().enumerate() {
        assert_eq!(s.topic_sequence, i as u32);
        s.open(&key).expect("authenticates with the media key");
    }
    q.send(MessageType::Bye, Builder::new(2, 0).finish());
    assert!(matches!(server.join().unwrap(), LaunchOutcome::Ended(_)));
}
