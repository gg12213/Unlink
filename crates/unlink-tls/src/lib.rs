//! Sans-IO TLS 1.2 server for the Air Link pairing channel.
//!
//! The headset speaks `TLS_RSA_WITH_AES_256_GCM_SHA384` with extended master
//! secret and a client certificate, split across two TCP sockets: it sends its
//! flight on one socket and expects the server's flight on the other (protocol
//! note 08). Standard TLS libraries cannot do that, so this crate implements
//! just that one suite as a pure state machine: feed it the bytes read from the
//! client socket, send the bytes it returns on the server socket. It never
//! touches sockets, clocks or files, and its only entropy is injected through
//! [`Randomness`].
//!
//! Security notes: a handshake without extended master secret is refused; RSA
//! premaster decryption uses the `rsa` crate's blinded, implicit-rejection
//! path and falls back to a random premaster on any malformed value; the
//! client certificate is *not* chain-validated (the protocol is trust on first
//! use) but its CertificateVerify signature is checked, and its SHA-256
//! fingerprint is reported for the caller's trust decision.
//!
//! Status: verified against OpenSSL's `s_client` in `tests/openssl_interop.rs`
//! (when OpenSSL is installed). Not yet verified against a headset.

mod cert;
mod handshake;
mod prf;
mod record;
mod server;

pub use cert::{
    GeneratedIdentity, IdentityError, generate_identity, identity_from_key, self_signed_certificate,
};
pub use record::MAX_PLAINTEXT;
pub use server::{Established, Randomness, ServerHandshake, ServerIdentity, Session, SessionEvent};

use thiserror::Error;

/// Handshake or record-protection failure. Messages contain no key material.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TlsError {
    #[error("malformed {0}")]
    Malformed(&'static str),
    #[error("unsupported: {0}")]
    Unsupported(&'static str),
    #[error("unexpected {got} while waiting for {expected}")]
    Unexpected {
        got: &'static str,
        expected: &'static str,
    },
    #[error("record authentication failed")]
    BadRecordMac,
    #[error("handshake verification failed: {0}")]
    HandshakeFailed(&'static str),
    #[error("peer sent alert {0}")]
    PeerAlert(u8),
    #[error("handshake already failed")]
    Failed,
}

impl TlsError {
    /// TLS alert description to send for this error.
    pub fn alert(&self) -> u8 {
        match self {
            TlsError::Malformed(_) => 50,                    // decode_error
            TlsError::Unsupported(_) => 40,                  // handshake_failure
            TlsError::Unexpected { .. } => 10,               // unexpected_message
            TlsError::BadRecordMac => 20,                    // bad_record_mac
            TlsError::HandshakeFailed(_) => 51,              // decrypt_error
            TlsError::PeerAlert(_) | TlsError::Failed => 80, // internal_error
        }
    }
}

/// A plaintext fatal-alert record, for use before encryption starts.
pub fn plaintext_fatal_alert(description: u8) -> Vec<u8> {
    record::plaintext_record(record::ALERT, &[2, description])
}
