//! End-to-end pairing over the real listener with a real TLS client.
//!
//! `openssl s_client` plays the headset's TLS stack. A relay splits its single
//! connection the way the headset does: the client's bytes go to one server
//! socket and the server's replies come back from another. The test then
//! scripts the headset's control messages through `s_client`'s stdin/stdout.
//! Skipped when `openssl` is missing. Not a substitute for a headset.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256, Sha512};
use unlink_proto::capnp::Builder;
use unlink_proto::control::{ControlMessage, ControlStream, MessageType};
use unlink_proto::pairing::{parse_code_generation_value, parse_pairing_port};
use unlink_proto::pairing_code::ConfirmationCode;
use unlink_server::listener::{NetEvent, Outcome, run_pairing};
use unlink_server::pairing_driver::{
    DriverConfig, DriverFailure, InviteOkEncoder, Notice, PairingDriver,
};
use unlink_server::pairing_machine::{Failure, Secret64, Timeouts};
use unlink_tls::{Randomness, identity_from_key};

const NOW: i64 = 1_700_000_000;
const SESSION_ID: u64 = 0x5eed_1234;

struct FakeInviteOk;

impl InviteOkEncoder for FakeInviteOk {
    fn encode(
        &self,
        session_type: u16,
        session_id: u64,
        commitment: &[u8; 32],
    ) -> Result<Vec<u8>, String> {
        assert_eq!((session_type, session_id), (1, SESSION_ID));
        assert_eq!(
            commitment,
            &unlink_proto::pairing::server_value_commitment(&[7; 64])
        );
        let mut b = Builder::new(2, 0);
        b.set_u16(0, session_type).set_u64(8, session_id);
        Ok(b.finish())
    }
}

struct Env {
    dir: std::path::PathBuf,
    server_key: Vec<u8>,
}

impl Env {
    fn new(tag: &str) -> Option<Self> {
        Command::new("openssl")
            .arg("version")
            .output()
            .ok()
            .filter(|o| o.status.success())?;
        let dir = std::env::temp_dir().join(format!("unlink-relay-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok()?;
        let p = |n: &str| dir.join(n).to_string_lossy().into_owned();
        let ok = Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                &p("c.key"),
                "-out",
                &p("c.pem"),
                "-subj",
                "/CN=client",
                "-days",
                "2",
            ])
            .output()
            .ok()?
            .status
            .success();
        ok.then(|| Self {
            dir,
            server_key: unlink_tls::generate_identity(NOW)
                .unwrap()
                .private_key_pkcs8_der,
        })
    }

    fn path(&self, n: &str) -> String {
        self.dir.join(n).to_string_lossy().into_owned()
    }

    fn client_fingerprint(&self) -> [u8; 32] {
        let der = Command::new("openssl")
            .args(["x509", "-in", &self.path("c.pem"), "-outform", "DER"])
            .output()
            .unwrap()
            .stdout;
        Sha256::digest(der).into()
    }

    fn driver(
        &self,
        trusted: Option<[u8; 32]>,
    ) -> impl FnMut(u64) -> PairingDriver<FakeInviteOk> + use<> {
        let key = self.server_key.clone();
        move |now| {
            PairingDriver::new(
                DriverConfig {
                    identity: identity_from_key(&key, NOW).unwrap(),
                    randomness: Randomness::generate().unwrap(),
                    server_value: Secret64([7; 64]),
                    trusted_fingerprint: trusted,
                    launch_port: 52161,
                    timeouts: Timeouts::default(),
                    tls_timeout_ms: 10_000,
                },
                FakeInviteOk,
                now,
            )
        }
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The relay turns one client connection into the headset's two sockets.
fn start_relay(server: std::net::SocketAddr) -> u16 {
    let relay = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = relay.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (client, _) = relay.accept().unwrap();
        let server_read = TcpStream::connect(server).unwrap(); // silent socket: server -> client
        std::thread::sleep(Duration::from_millis(30));
        let client_write = TcpStream::connect(server).unwrap(); // carries the client's flight
        let (mut c_in, mut c_out) = (client.try_clone().unwrap(), client);
        let (mut a, mut b) = (server_read, client_write);
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut c_in, &mut b);
            let _ = b.shutdown(std::net::Shutdown::Both);
        });
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut a, &mut c_out);
            let _ = c_out.shutdown(std::net::Shutdown::Both);
        });
    });
    port
}

struct Quest {
    child: Child,
    out: Receiver<Vec<u8>>,
    stream: ControlStream,
    seq: u32,
}

impl Quest {
    fn start(env: &Env, relay_port: u16) -> Self {
        let mut child = Command::new("openssl")
            .args([
                "s_client",
                "-connect",
                &format!("127.0.0.1:{relay_port}"),
                "-tls1_2",
                "-cipher",
                "AES256-GCM-SHA384:@SECLEVEL=0",
                "-quiet",
                "-cert",
                &env.path("c.pem"),
                "-key",
                &env.path("c.key"),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let (tx, out) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = stdout.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            out,
            stream: ControlStream::default(),
            seq: 0,
        }
    }

    fn send(&mut self, t: MessageType, channel: u16, capnp: Vec<u8>) {
        let bytes = ControlMessage {
            field0: 0x0110,
            field1: channel,
            seq: self.seq,
            message_type: t,
            capnp,
        }
        .encode()
        .unwrap();
        self.seq += 1;
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(&bytes)
            .unwrap();
        self.child.stdin.as_mut().unwrap().flush().unwrap();
    }

    fn expect(&mut self) -> ControlMessage {
        loop {
            if let Some(m) = self.stream.next_message().unwrap() {
                return m;
            }
            let chunk = self
                .out
                .recv_timeout(Duration::from_secs(10))
                .expect("timed out waiting for the server");
            self.stream.push(&chunk);
        }
    }
}

impl Drop for Quest {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

type Notices = Arc<Mutex<Vec<String>>>;
/// Listener address, event sender, server thread, notice log, raw code notices.
type Running = (
    std::net::SocketAddr,
    mpsc::Sender<NetEvent>,
    std::thread::JoinHandle<Outcome>,
    Notices,
    Arc<Mutex<Vec<Notice>>>,
);

fn spawn_server(env: &Env, trusted: Option<[u8; 32]>) -> Running {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    let tx2 = tx.clone();
    let log: Notices = Arc::default();
    let raw: Arc<Mutex<Vec<Notice>>> = Arc::default();
    let (log2, raw2) = (Arc::clone(&log), Arc::clone(&raw));
    let make = env.driver(trusted);
    let handle = std::thread::spawn(move || {
        let mut on = |n: &Notice| {
            log2.lock().unwrap().push(match n {
                Notice::TlsEstablished => "tls".into(),
                Notice::InviteReceived { .. } => "invite".into(),
                Notice::ShowCode(_) => "code".into(),
                Notice::Paired(_) => "paired".into(),
                Notice::Failed(_) => "failed".into(),
            });
            if let Notice::ShowCode(c) = n {
                raw2.lock().unwrap().push(Notice::ShowCode(*c));
            }
        };
        run_pairing(listener, tx2, &rx, 5_000, make, &mut on).unwrap()
    });
    (addr, tx, handle, log, raw)
}

fn invite() -> Vec<u8> {
    let mut b = Builder::new(7, 13);
    b.set_u16(0, 1).set_u64(0x30, SESSION_ID);
    b.finish()
}

#[test]
fn full_pairing_over_split_sockets_with_a_real_tls_client() {
    let Some(env) = Env::new("full") else {
        eprintln!("SKIPPED: openssl not available");
        return;
    };
    let (addr, tx, server, log, raw) = spawn_server(&env, None);
    let mut quest = Quest::start(&env, start_relay(addr));

    quest.send(MessageType::Invite, 0x115, invite());
    let ok = quest.expect();
    assert_eq!(
        (ok.message_type, ok.field1, ok.seq),
        (MessageType::InviteOk, 0x3b, 0)
    );

    let client_value: Vec<u8> = (0..64u8).map(|i| i ^ 0x5a).collect();
    let mut ack = Builder::new(2, 2);
    ack.set_bytes(0, &client_value);
    quest.send(MessageType::InviteAck, 0x23, ack.finish());

    let codegen = quest.expect();
    assert_eq!(
        (codegen.message_type, codegen.field1, codegen.seq),
        (MessageType::CodeGeneration, 0x1d, 1)
    );
    assert_eq!(
        parse_code_generation_value(&codegen.capnp).unwrap(),
        [7; 64]
    );

    quest.send(
        MessageType::CodeGenerationAck,
        0x0b,
        Builder::new(2, 0).finish(),
    );
    // Pairing is withheld until the user confirms the code (assumption documented in the state machine).
    assert!(
        quest.out.recv_timeout(Duration::from_millis(300)).is_err(),
        "Pairing must wait for the user"
    );
    tx.send(NetEvent::UserConfirmed).unwrap();
    let pairing = quest.expect();
    assert_eq!(
        (pairing.message_type, pairing.field1, pairing.seq),
        (MessageType::Pairing, 0x0b, 2)
    );
    assert_eq!(parse_pairing_port(&pairing.capnp).unwrap(), 52161);

    quest.send(MessageType::Other(0), 0x0b, Builder::new(2, 0).finish());
    let recovered = quest.expect();
    assert_eq!(
        (recovered.message_type, recovered.field1, recovered.seq),
        (MessageType::ProcessRecovered, 0x09, 3)
    );

    let Outcome::Paired(p) = server.join().unwrap() else {
        panic!("expected pairing to succeed")
    };
    assert_eq!(p.session_id, SESSION_ID);
    assert_eq!(p.client_fingerprint, env.client_fingerprint());
    let x: Vec<u8> = client_value.iter().map(|b| b ^ 7).collect();
    assert_eq!(
        p.streaming_secret.0.as_slice(),
        Sha512::digest(&x).as_slice()
    );

    // The code shown to the user matches an independent computation.
    let server_fp: [u8; 32] = Sha256::digest(
        &identity_from_key(&env.server_key, NOW)
            .unwrap()
            .certificate_der,
    )
    .into();
    let expected = ConfirmationCode::compute(
        &env.client_fingerprint(),
        &server_fp,
        &client_value,
        &[7; 64],
    )
    .unwrap();
    assert_eq!(
        raw.lock().unwrap().as_slice(),
        &[Notice::ShowCode(expected)]
    );
    assert_eq!(*log.lock().unwrap(), ["tls", "invite", "code", "paired"]);
}

#[test]
fn headset_disappearing_mid_pairing_fails_cleanly() {
    let Some(env) = Env::new("drop") else { return };
    let (addr, _tx, server, log, _) = spawn_server(&env, None);
    let mut quest = Quest::start(&env, start_relay(addr));
    quest.send(MessageType::Invite, 0x115, invite());
    assert_eq!(quest.expect().message_type, MessageType::InviteOk);
    drop(quest); // the headset goes away between InviteOk and InviteAck

    match server.join().unwrap() {
        Outcome::Failed(DriverFailure::Pairing(Failure::ChannelClosed(_))) => {}
        other => panic!("unexpected outcome {other:?}"),
    }
    assert_eq!(
        log.lock().unwrap().last().map(String::as_str),
        Some("failed")
    );
}

#[test]
fn a_different_certificate_than_the_trusted_one_is_rejected() {
    let Some(env) = Env::new("trust") else { return };
    let (addr, _tx, server, _, _) = spawn_server(&env, Some([9; 32]));
    let mut quest = Quest::start(&env, start_relay(addr));
    quest.send(MessageType::Invite, 0x115, invite());
    match server.join().unwrap() {
        Outcome::Failed(DriverFailure::Pairing(Failure::CertificateMismatch)) => {}
        other => panic!("unexpected outcome {other:?}"),
    }
}

#[test]
fn cancel_ends_an_idle_listener_and_junk_connections_are_dropped() {
    let Some(env) = Env::new("cancel") else {
        return;
    };
    let (addr, tx, server, _, _) = spawn_server(&env, None);
    let mut junk = TcpStream::connect(addr).unwrap();
    junk.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let mut buf = [0u8; 8];
    junk.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    assert_eq!(
        junk.read(&mut buf).unwrap_or(0),
        0,
        "non-TLS peer is closed"
    );
    tx.send(NetEvent::Cancel).unwrap();
    assert!(matches!(server.join().unwrap(), Outcome::Cancelled));
}
