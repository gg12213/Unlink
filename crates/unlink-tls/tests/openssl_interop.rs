//! Interop with a real third-party TLS client: `openssl s_client` speaking the
//! same suite the headset uses. Skipped (with a message) when `openssl` is not
//! installed. Test keys are generated fresh into a temp directory and deleted.
//! The split-socket routing is not exercised here: the sans-IO machine only
//! sees "bytes in from the client / bytes out to the client".

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rsa::pkcs8::DecodePrivateKey;
use unlink_tls::{Randomness, ServerHandshake, ServerIdentity, SessionEvent, TlsError};

fn openssl(args: &[&str]) -> Option<std::process::Output> {
    Command::new("openssl")
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
}

struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Option<Self> {
        openssl(&["version"])?;
        let dir = std::env::temp_dir().join(format!("unlink-tls-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok()?;
        let f = Self { dir };
        for who in ["server", "client"] {
            let (k, c) = (f.path(&format!("{who}.key")), f.path(&format!("{who}.pem")));
            openssl(&[
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                &k,
                "-out",
                &c,
                "-subj",
                &format!("/CN={who}"),
                "-days",
                "2",
            ])?;
        }
        openssl(&[
            "pkcs8",
            "-topk8",
            "-nocrypt",
            "-in",
            &f.path("server.key"),
            "-outform",
            "DER",
            "-out",
            &f.path("server.der"),
        ])?;
        openssl(&[
            "x509",
            "-in",
            &f.path("server.pem"),
            "-outform",
            "DER",
            "-out",
            &f.path("server.cert.der"),
        ])?;
        openssl(&[
            "x509",
            "-in",
            &f.path("client.pem"),
            "-outform",
            "DER",
            "-out",
            &f.path("client.cert.der"),
        ])?;
        Some(f)
    }

    fn path(&self, name: &str) -> String {
        self.dir.join(name).to_string_lossy().into_owned()
    }

    fn identity(&self) -> ServerIdentity {
        let key =
            rsa::PrivateKey::from_pkcs8_der(&std::fs::read(self.dir.join("server.der")).unwrap())
                .unwrap();
        ServerIdentity {
            certificate_der: std::fs::read(self.dir.join("server.cert.der")).unwrap(),
            key,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(Path::new(&self.dir));
    }
}

fn client(port: u16, f: &Fixture, with_cert: bool, cipher: &str) -> std::process::Child {
    let mut c = Command::new("openssl");
    c.args([
        "s_client",
        "-connect",
        &format!("127.0.0.1:{port}"),
        "-tls1_2",
        "-cipher",
        cipher,
        "-quiet",
    ]);
    if with_cert {
        c.args([
            "-cert",
            &f.path("client.pem"),
            "-key",
            &f.path("client.key"),
        ]);
    }
    c.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn s_client")
}

fn handshake(
    listener: &TcpListener,
    f: &Fixture,
) -> (std::net::TcpStream, Result<ServerHandshake, TlsError>) {
    let (mut sock, _) = listener.accept().unwrap();
    sock.set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    let mut hs = ServerHandshake::new(f.identity(), Randomness::generate().unwrap());
    let mut buf = [0u8; 8192];
    while !hs.is_established() {
        let n = sock.read(&mut buf).unwrap_or(0);
        if n == 0 {
            return (sock, Err(TlsError::Failed));
        }
        match hs.feed(&buf[..n]) {
            Ok(out) => sock.write_all(&out).unwrap(),
            Err(e) => {
                let _ = sock.write_all(&unlink_tls::plaintext_fatal_alert(e.alert()));
                return (sock, Err(e));
            }
        }
    }
    (sock, Ok(hs))
}

#[test]
fn full_handshake_and_data_with_openssl_client() {
    let Some(f) = Fixture::new("ok") else {
        eprintln!("SKIPPED: openssl not available");
        return;
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut child = client(
        listener.local_addr().unwrap().port(),
        &f,
        true,
        "AES256-GCM-SHA384:@SECLEVEL=0",
    );
    let (mut sock, hs) = handshake(&listener, &f);
    let (mut session, est) = hs.expect("handshake").into_session().unwrap();

    // The reported fingerprint is SHA-256 of the client certificate DER.
    let der = std::fs::read(f.dir.join("client.cert.der")).unwrap();
    assert_eq!(est.client_certificate_der, der);
    let expect = openssl(&["dgst", "-sha256", "-binary", &f.path("client.cert.der")])
        .unwrap()
        .stdout;
    assert_eq!(est.client_fingerprint.as_slice(), expect.as_slice());

    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"hello from client\n")
        .unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    while got.len() < 18 {
        let n = sock.read(&mut buf).unwrap();
        assert!(n > 0, "client closed early");
        session.push(&buf[..n]);
        while let Some(ev) = session.next_event().unwrap() {
            if let SessionEvent::Data(d) = ev {
                got.extend(d);
            }
        }
    }
    assert_eq!(got, b"hello from client\n");

    // Server -> client, including a payload larger than one record.
    let big = vec![b'x'; 40_000];
    sock.write_all(&session.seal(b"hello from server\n"))
        .unwrap();
    sock.write_all(&session.seal(&big)).unwrap();
    sock.write_all(&session.close_notify()).unwrap();
    drop(child.stdin.take());
    let mut out = Vec::new();
    child.stdout.take().unwrap().read_to_end(&mut out).unwrap();
    let _ = child.wait();
    assert!(
        out.starts_with(b"hello from server\n"),
        "got {} bytes",
        out.len()
    );
    assert_eq!(out.len(), 18 + 40_000);
}

#[test]
fn client_without_certificate_is_refused() {
    let Some(f) = Fixture::new("nocert") else {
        return;
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut child = client(
        listener.local_addr().unwrap().port(),
        &f,
        false,
        "AES256-GCM-SHA384:@SECLEVEL=0",
    );
    let (_sock, res) = handshake(&listener, &f);
    assert!(matches!(res.unwrap_err(), TlsError::Unsupported(_)));
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn client_offering_only_other_suites_is_refused() {
    let Some(f) = Fixture::new("suite") else {
        return;
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut child = client(
        listener.local_addr().unwrap().port(),
        &f,
        true,
        "ECDHE-RSA-AES256-GCM-SHA384",
    );
    let (_sock, res) = handshake(&listener, &f);
    assert_eq!(res.unwrap_err(), TlsError::Unsupported("cipher suite"));
    let _ = child.kill();
    let _ = child.wait();
}

fn client_hello_record(extensions: &[u8], suites: &[u8]) -> Vec<u8> {
    let mut b = vec![3, 3];
    b.extend_from_slice(&[5; 32]);
    b.push(0);
    b.extend_from_slice(&(suites.len() as u16).to_be_bytes());
    b.extend_from_slice(suites);
    b.extend_from_slice(&[1, 0]);
    b.extend_from_slice(&(extensions.len() as u16).to_be_bytes());
    b.extend_from_slice(extensions);
    let mut msg = vec![1, 0, (b.len() >> 8) as u8, b.len() as u8];
    msg.extend(b);
    let mut rec = vec![22, 3, 1, (msg.len() >> 8) as u8, msg.len() as u8];
    rec.extend(msg);
    rec
}

#[test]
fn malformed_and_out_of_order_input_fails_closed() {
    let Some(f) = Fixture::new("neg") else { return };
    let new = || ServerHandshake::new(f.identity(), Randomness::generate().unwrap());

    // Extended master secret is mandatory.
    let mut hs = new();
    let err = hs
        .feed(&client_hello_record(&[], &[0x00, 0x9d]))
        .unwrap_err();
    assert_eq!(
        err,
        TlsError::Unsupported("extended master secret required")
    );
    assert_eq!(
        hs.feed(&[]).unwrap_err(),
        TlsError::Failed,
        "a failed handshake stays failed"
    );

    // A valid hello is answered with the server flight; then application data is out of order.
    let mut hs = new();
    let flight = hs
        .feed(&client_hello_record(
            &[0, 0x17, 0, 0],
            &[0x00, 0x9d, 0x00, 0xff],
        ))
        .unwrap();
    assert_eq!(
        flight[0], 22,
        "server flight starts with a handshake record"
    );
    let err = hs.feed(&[23, 3, 3, 0, 4, 1, 2, 3, 4]).unwrap_err();
    assert!(matches!(err, TlsError::Unexpected { .. }));

    // Garbage and a ChangeCipherSpec before the hello.
    assert!(matches!(
        new().feed(&[0xde, 0xad, 0xbe, 0xef, 0, 0]).unwrap_err(),
        TlsError::Malformed(_)
    ));
    assert!(matches!(
        new().feed(&[20, 3, 3, 0, 1, 1]).unwrap_err(),
        TlsError::Unexpected { .. }
    ));
    // A peer alert is surfaced.
    assert_eq!(
        new().feed(&[21, 3, 3, 0, 2, 2, 40]).unwrap_err(),
        TlsError::PeerAlert(40)
    );
}
