//! The server handshake state machine and the established session.

use rsa::pkcs1v15::{Pkcs1v15Encrypt, Pkcs1v15Sign};
use rsa::pkcs8::DecodePublicKey;
use rsa::{PrivateKey as RsaPrivateKey, Pss, PublicKey as RsaPublicKey};
use sha2::{Digest, Sha256, Sha384, Sha512};
use x509_cert::der::{Decode, Encode};

use crate::TlsError;
use crate::handshake::{self as hs, MessageBuf, Reader};
use crate::prf::prf;
use crate::record::{
    self, APPLICATION_DATA, CHANGE_CIPHER_SPEC, HANDSHAKE, MAX_PLAINTEXT, Protector, RecordReader,
};

/// The server's certificate and matching key.
pub struct ServerIdentity {
    pub certificate_der: Vec<u8>,
    pub key: RsaPrivateKey,
}

impl std::fmt::Debug for ServerIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ServerIdentity(<redacted>)")
    }
}

/// All entropy the handshake consumes, injected for deterministic tests.
#[derive(Clone)]
pub struct Randomness {
    pub server_random: [u8; 32],
    /// Opaque NewSessionTicket contents (resumption is not supported).
    pub ticket: [u8; 32],
    /// Used instead of the client's premaster when it is malformed.
    pub fallback_premaster: [u8; 48],
}

impl std::fmt::Debug for Randomness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Randomness(<redacted>)")
    }
}

impl Randomness {
    pub fn generate() -> Result<Self, getrandom::Error> {
        let mut r = Self {
            server_random: [0; 32],
            ticket: [0; 32],
            fallback_premaster: [0; 48],
        };
        getrandom::fill(&mut r.server_random)?;
        getrandom::fill(&mut r.ticket)?;
        getrandom::fill(&mut r.fallback_premaster)?;
        Ok(r)
    }
}

/// Reported when the handshake completes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Established {
    /// DER of the certificate the headset presented.
    pub client_certificate_der: Vec<u8>,
    /// SHA-256 of that DER (protocol note 11 section 5.1).
    pub client_fingerprint: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Hello,
    Certificate,
    KeyExchange,
    CertificateVerify,
    ChangeCipherSpec,
    Finished,
    Done,
    Failed,
}

pub struct ServerHandshake {
    identity: ServerIdentity,
    rand: Randomness,
    stage: Stage,
    reader: RecordReader,
    messages: MessageBuf,
    transcript: Vec<u8>,
    client_version: u16,
    client_random: [u8; 32],
    client_cert: Option<(Vec<u8>, RsaPublicKey)>,
    master: Option<Vec<u8>>,
    read: Option<Protector>,
    write: Option<Protector>,
}

impl std::fmt::Debug for ServerHandshake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ServerHandshake({:?})", self.stage)
    }
}

fn stage_name(s: Stage) -> &'static str {
    match s {
        Stage::Hello => "ClientHello",
        Stage::Certificate => "Certificate",
        Stage::KeyExchange => "ClientKeyExchange",
        Stage::CertificateVerify => "CertificateVerify",
        Stage::ChangeCipherSpec => "ChangeCipherSpec",
        Stage::Finished => "Finished",
        Stage::Done | Stage::Failed => "nothing",
    }
}

impl ServerHandshake {
    pub fn new(identity: ServerIdentity, rand: Randomness) -> Self {
        Self {
            identity,
            rand,
            stage: Stage::Hello,
            reader: RecordReader::default(),
            messages: MessageBuf::default(),
            transcript: Vec::new(),
            client_version: 0,
            client_random: [0; 32],
            client_cert: None,
            master: None,
            read: None,
            write: None,
        }
    }

    pub fn is_established(&self) -> bool {
        self.stage == Stage::Done
    }

    /// Feed bytes read from the client socket. Returns bytes to write to the
    /// server socket (possibly empty). Any error is terminal.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<u8>, TlsError> {
        if self.stage == Stage::Failed {
            return Err(TlsError::Failed);
        }
        let r = self.feed_inner(bytes);
        if r.is_err() {
            self.stage = Stage::Failed;
        }
        r
    }

    /// Convert a finished handshake into the data session. Bytes the client sent
    /// after its Finished stay buffered and are read through `Session::next_event`.
    pub fn into_session(self) -> Result<(Session, Established), TlsError> {
        if self.stage != Stage::Done {
            return Err(TlsError::Failed);
        }
        let (der, _) = self.client_cert.expect("set before Done");
        let fp: [u8; 32] = Sha256::digest(&der).into();
        let session = Session {
            read: self.read.expect("set"),
            write: self.write.expect("set"),
            reader: self.reader,
            closed: false,
        };
        Ok((
            session,
            Established {
                client_certificate_der: der,
                client_fingerprint: fp,
            },
        ))
    }

    fn feed_inner(&mut self, bytes: &[u8]) -> Result<Vec<u8>, TlsError> {
        self.reader.push(bytes);
        let mut out = Vec::new();
        while self.stage != Stage::Done {
            let Some(rec) = self.reader.next_record()? else {
                break;
            };
            match rec.content_type {
                record::ALERT => {
                    return Err(TlsError::PeerAlert(rec.body.get(1).copied().unwrap_or(0)));
                }
                CHANGE_CIPHER_SPEC => {
                    if self.stage != Stage::ChangeCipherSpec
                        || rec.body != [1]
                        || !self.messages.is_empty()
                    {
                        return Err(TlsError::Unexpected {
                            got: "ChangeCipherSpec",
                            expected: stage_name(self.stage),
                        });
                    }
                    self.stage = Stage::Finished;
                }
                HANDSHAKE => {
                    let body = if self.stage == Stage::Finished {
                        self.read
                            .as_mut()
                            .expect("keys derived before CCS")
                            .open(HANDSHAKE, &rec.body)?
                    } else {
                        rec.body
                    };
                    self.messages.push(&body);
                    while self.stage != Stage::Done {
                        let Some(msg) = self.messages.next()? else {
                            break;
                        };
                        self.on_message(&msg, &mut out)?;
                    }
                }
                _ => {
                    return Err(TlsError::Unexpected {
                        got: "application data",
                        expected: stage_name(self.stage),
                    });
                }
            }
        }
        Ok(out)
    }

    fn on_message(&mut self, msg: &[u8], out: &mut Vec<u8>) -> Result<(), TlsError> {
        let (t, body) = (msg[0], &msg[4..]);
        let expected = stage_name(self.stage);
        let want = |ty: u8| -> Result<(), TlsError> {
            if t == ty {
                Ok(())
            } else {
                Err(TlsError::Unexpected {
                    got: hs::name_of(t),
                    expected,
                })
            }
        };
        match self.stage {
            Stage::Hello => {
                want(hs::CLIENT_HELLO)?;
                let ch = hs::parse_client_hello(body)?;
                if ch.version < 0x0303 {
                    return Err(TlsError::Unsupported("client below TLS 1.2"));
                }
                if !ch.offers_suite {
                    return Err(TlsError::Unsupported("cipher suite"));
                }
                if !ch.offers_extended_master_secret {
                    return Err(TlsError::Unsupported("extended master secret required"));
                }
                self.client_version = ch.version;
                self.client_random = ch.random;
                self.transcript.extend_from_slice(msg);
                for m in [
                    hs::build_server_hello(&self.rand.server_random),
                    hs::build_certificate(&self.identity.certificate_der),
                    hs::build_certificate_request(),
                    hs::message(hs::SERVER_HELLO_DONE, &[]),
                ] {
                    self.transcript.extend_from_slice(&m);
                    out.extend(record::plaintext_record(HANDSHAKE, &m));
                }
                self.stage = Stage::Certificate;
            }
            Stage::Certificate => {
                want(hs::CERTIFICATE)?;
                let der = hs::parse_client_certificate(body)?;
                let cert = x509_cert::Certificate::from_der(&der)
                    .map_err(|_| TlsError::Malformed("client certificate"))?;
                let spki = cert
                    .tbs_certificate()
                    .subject_public_key_info()
                    .to_der()
                    .map_err(|_| TlsError::Malformed("client certificate"))?;
                let key = RsaPublicKey::from_public_key_der(&spki)
                    .map_err(|_| TlsError::Unsupported("client key must be RSA"))?;
                self.client_cert = Some((der, key));
                self.transcript.extend_from_slice(msg);
                self.stage = Stage::KeyExchange;
            }
            Stage::KeyExchange => {
                want(hs::CLIENT_KEY_EXCHANGE)?;
                let mut r = Reader::new(body, "ClientKeyExchange");
                let encrypted = r.vec16()?;
                r.finish()?;
                self.transcript.extend_from_slice(msg);
                let premaster = self.recover_premaster(encrypted);
                // Extended master secret: bind to the transcript through ClientKeyExchange.
                let session_hash = Sha384::digest(&self.transcript);
                let master = prf(&premaster, "extended master secret", &session_hash, 48);
                let mut seed = self.rand.server_random.to_vec();
                seed.extend_from_slice(&self.client_random);
                let kb = prf(&master, "key expansion", &seed, 72);
                self.read = Some(Protector::new(&kb[0..32], &kb[64..68])); // client write
                self.write = Some(Protector::new(&kb[32..64], &kb[68..72])); // server write
                self.master = Some(master);
                self.stage = Stage::CertificateVerify;
            }
            Stage::CertificateVerify => {
                want(hs::CERTIFICATE_VERIFY)?;
                let mut r = Reader::new(body, "CertificateVerify");
                let scheme = r.u16()?;
                let sig = r.vec16()?;
                r.finish()?;
                let (_, key) = self.client_cert.as_ref().expect("set at Certificate");
                verify_signature(key, scheme, &self.transcript, sig)?;
                self.transcript.extend_from_slice(msg);
                self.stage = Stage::ChangeCipherSpec;
            }
            Stage::Finished => {
                want(hs::FINISHED)?;
                let master = self.master.as_ref().expect("derived");
                let expected = prf(
                    master,
                    "client finished",
                    &Sha384::digest(&self.transcript),
                    12,
                );
                if !constant_time_eq(&expected, body) {
                    return Err(TlsError::HandshakeFailed("client Finished"));
                }
                self.transcript.extend_from_slice(msg);
                let ticket = hs::build_new_session_ticket(&self.rand.ticket);
                self.transcript.extend_from_slice(&ticket);
                out.extend(record::plaintext_record(HANDSHAKE, &ticket));
                out.extend(record::plaintext_record(CHANGE_CIPHER_SPEC, &[1]));
                let verify = prf(
                    master,
                    "server finished",
                    &Sha384::digest(&self.transcript),
                    12,
                );
                let fin = hs::message(hs::FINISHED, &verify);
                out.extend(self.write.as_mut().expect("derived").seal(HANDSHAKE, &fin));
                self.stage = Stage::Done;
            }
            Stage::ChangeCipherSpec | Stage::Done | Stage::Failed => {
                return Err(TlsError::Unexpected {
                    got: hs::name_of(t),
                    expected,
                });
            }
        }
        Ok(())
    }

    /// RSA-decrypt the premaster. Any failure yields the random fallback, so a
    /// padding-oracle attacker learns nothing (RFC 5246 section 7.4.7.1).
    fn recover_premaster(&self, encrypted: &[u8]) -> [u8; 48] {
        let version = self.client_version.to_be_bytes();
        match self.identity.key.decrypt(Pkcs1v15Encrypt, encrypted) {
            Ok(p) if p.len() == 48 && p[..2] == version => p.try_into().expect("48 bytes"),
            _ => self.rand.fallback_premaster,
        }
    }
}

fn verify_signature(
    key: &RsaPublicKey,
    scheme: u16,
    signed: &[u8],
    sig: &[u8],
) -> Result<(), TlsError> {
    let fail = |_| TlsError::HandshakeFailed("CertificateVerify signature");
    match scheme {
        0x0401 => key
            .verify(Pkcs1v15Sign::new::<Sha256>(), &Sha256::digest(signed), sig)
            .map_err(fail),
        0x0501 => key
            .verify(Pkcs1v15Sign::new::<Sha384>(), &Sha384::digest(signed), sig)
            .map_err(fail),
        0x0601 => key
            .verify(Pkcs1v15Sign::new::<Sha512>(), &Sha512::digest(signed), sig)
            .map_err(fail),
        0x0804 => key
            .verify(Pss::<Sha256>::new(), &Sha256::digest(signed), sig)
            .map_err(fail),
        0x0805 => key
            .verify(Pss::<Sha384>::new(), &Sha384::digest(signed), sig)
            .map_err(fail),
        0x0806 => key
            .verify(Pss::<Sha512>::new(), &Sha512::digest(signed), sig)
            .map_err(fail),
        _ => Err(TlsError::Unsupported("signature scheme")),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// What arrived on an established session.
#[derive(Debug, PartialEq, Eq)]
pub enum SessionEvent {
    Data(Vec<u8>),
    /// The peer sent close_notify or a fatal alert.
    Closed,
}

/// Application-data protection after the handshake.
#[derive(Debug)]
pub struct Session {
    read: Protector,
    write: Protector,
    reader: RecordReader,
    closed: bool,
}

impl Session {
    /// Feed bytes read from the client socket.
    pub fn push(&mut self, bytes: &[u8]) {
        self.reader.push(bytes);
    }

    /// Next decrypted event, or `None` when more bytes are needed.
    pub fn next_event(&mut self) -> Result<Option<SessionEvent>, TlsError> {
        if self.closed {
            return Ok(Some(SessionEvent::Closed));
        }
        let Some(rec) = self.reader.next_record()? else {
            return Ok(None);
        };
        match rec.content_type {
            APPLICATION_DATA => Ok(Some(SessionEvent::Data(
                self.read.open(APPLICATION_DATA, &rec.body)?,
            ))),
            record::ALERT => {
                // Alerts are encrypted after the handshake; either way the session is over.
                let _ = self.read.open(record::ALERT, &rec.body);
                self.closed = true;
                Ok(Some(SessionEvent::Closed))
            }
            _ => Err(TlsError::Unexpected {
                got: "post-handshake message",
                expected: "application data",
            }),
        }
    }

    /// Encrypt application data, splitting into maximum-size records.
    pub fn seal(&mut self, data: &[u8]) -> Vec<u8> {
        data.chunks(MAX_PLAINTEXT)
            .flat_map(|c| self.write.seal(APPLICATION_DATA, c))
            .collect()
    }

    /// Encrypted close_notify alert.
    pub fn close_notify(&mut self) -> Vec<u8> {
        self.write.seal(record::ALERT, &[1, 0])
    }
}
