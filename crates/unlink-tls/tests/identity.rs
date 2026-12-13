//! Generated server identity: shape checks, a signature check, OpenSSL's view of
//! the certificate, and a full handshake that uses it.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};

use rsa::pkcs1v15::Pkcs1v15Sign;
use rsa::pkcs8::DecodePublicKey;
use sha2::{Digest, Sha256};
use unlink_tls::{Randomness, ServerHandshake, SessionEvent, generate_identity, identity_from_key};
use x509_cert::Certificate;
use x509_cert::der::{Decode, Encode};

const NOW: i64 = 1_700_000_000;

#[test]
fn generated_certificate_is_v1_localhost_and_validly_signed() {
    let g = generate_identity(NOW).unwrap();
    let der = &g.identity.certificate_der;
    let cert = Certificate::from_der(der).unwrap();
    let tbs = cert.tbs_certificate();
    assert_eq!(format!("{:?}", tbs.version()), "V1");
    assert!(
        tbs.extensions().is_none(),
        "no extensions, like the official certificate"
    );
    assert_eq!(tbs.subject().to_string(), "CN=localhost");
    assert_eq!(tbs.issuer(), tbs.subject());
    let secs = |t: x509_cert::time::Time| t.to_unix_duration().as_secs() as i64;
    let (nb, na) = (
        secs(tbs.validity().not_before),
        secs(tbs.validity().not_after),
    );
    assert_eq!(nb, NOW - 86_400);
    assert_eq!(na - nb, 366 * 86_400);

    // The signature verifies under the certificate's own public key.
    let spki = tbs.subject_public_key_info().to_der().unwrap();
    let public = rsa::PublicKey::from_public_key_der(&spki).unwrap();
    let signature = cert.signature().as_bytes().unwrap();
    let tbs_der = tbs.to_der().unwrap();
    public
        .verify(
            Pkcs1v15Sign::new::<Sha256>(),
            &Sha256::digest(&tbs_der),
            signature,
        )
        .unwrap();

    // The stored key regenerates an identical-shaped certificate for the same key.
    let again = identity_from_key(&g.private_key_pkcs8_der, NOW).unwrap();
    assert_eq!(
        &again.certificate_der, der,
        "deterministic for a fixed key and time (PKCS#1 v1.5)"
    );
    assert!(identity_from_key(&[1, 2, 3], NOW).is_err());
    assert_eq!(format!("{g:?}"), "GeneratedIdentity(<redacted>)");
}

#[test]
fn openssl_reads_the_certificate_and_completes_a_handshake_with_it() {
    let Ok(v) = Command::new("openssl").arg("version").output() else {
        eprintln!("SKIPPED: openssl not available");
        return;
    };
    assert!(v.status.success());
    let g = generate_identity(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64,
    )
    .unwrap();
    let dir = std::env::temp_dir().join(format!("unlink-tls-identity-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = |n: &str| dir.join(n).to_string_lossy().into_owned();
    std::fs::write(p("server.der"), &g.identity.certificate_der).unwrap();

    let text = Command::new("openssl")
        .args([
            "x509",
            "-inform",
            "DER",
            "-in",
            &p("server.der"),
            "-noout",
            "-text",
        ])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&text.stdout).to_string();
    assert!(text.contains("Version: 1 (0x0)"), "{text}");
    assert!(
        text.contains("Subject: CN=localhost") || text.contains("Subject: CN = localhost"),
        "{text}"
    );
    assert!(
        text.contains("sha256WithRSAEncryption") && text.contains("Public-Key: (2048 bit)"),
        "{text}"
    );
    assert!(!text.contains("X509v3 extensions"));

    // A client certificate for the other side of the handshake.
    let (key_path, cert_path) = (p("c.key"), p("c.pem"));
    let args = [
        "req",
        "-x509",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-keyout",
        &key_path,
        "-out",
        &cert_path,
        "-subj",
        "/CN=client",
        "-days",
        "2",
    ];
    assert!(
        Command::new("openssl")
            .args(args)
            .output()
            .unwrap()
            .status
            .success()
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut child = Command::new("openssl")
        .args([
            "s_client",
            "-connect",
            &format!("127.0.0.1:{}", listener.local_addr().unwrap().port()),
            "-tls1_2",
            "-cipher",
            "AES256-GCM-SHA384:@SECLEVEL=0",
            "-quiet",
            "-cert",
            &p("c.pem"),
            "-key",
            &p("c.key"),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let (mut sock, _) = listener.accept().unwrap();
    sock.set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    let mut hs = ServerHandshake::new(g.identity, Randomness::generate().unwrap());
    let mut buf = [0u8; 8192];
    while !hs.is_established() {
        let n = sock.read(&mut buf).unwrap();
        assert!(n > 0);
        sock.write_all(&hs.feed(&buf[..n]).unwrap()).unwrap();
    }
    let (mut session, _) = hs.into_session().unwrap();
    child.stdin.as_mut().unwrap().write_all(b"ping\n").unwrap();
    let n = sock.read(&mut buf).unwrap();
    session.push(&buf[..n]);
    assert_eq!(
        session.next_event().unwrap(),
        Some(SessionEvent::Data(b"ping\n".to_vec()))
    );
    sock.write_all(&session.seal(b"pong\n")).unwrap();
    sock.write_all(&session.close_notify()).unwrap();
    drop(child.stdin.take());
    let mut out = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    let _ = child.wait();
    assert_eq!(out, "pong\n");
    let _ = std::fs::remove_dir_all(dir);
}
