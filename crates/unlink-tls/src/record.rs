//! TLS 1.2 record layer: framing, and AES-256-GCM record protection.

use aes_gcm::aead::{AeadInOut, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce, Tag};

use crate::TlsError;

pub const CHANGE_CIPHER_SPEC: u8 = 20;
pub const ALERT: u8 = 21;
pub const HANDSHAKE: u8 = 22;
pub const APPLICATION_DATA: u8 = 23;

/// Largest plaintext fragment per record (RFC 5246).
pub const MAX_PLAINTEXT: usize = 1 << 14;
/// Largest accepted record body: plaintext + explicit nonce + tag + slack for compression/padding fields.
const MAX_BODY: usize = MAX_PLAINTEXT + 2048;
const HEADER: usize = 5;

pub fn plaintext_record(content_type: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER + body.len());
    out.extend_from_slice(&[content_type, 3, 3]);
    out.extend_from_slice(&(body.len() as u16).to_be_bytes());
    out.extend_from_slice(body);
    out
}

/// One record as received.
#[derive(Debug)]
pub struct Record {
    pub content_type: u8,
    pub body: Vec<u8>,
}

/// Reassembles records from arbitrary byte chunks.
#[derive(Debug, Default)]
pub struct RecordReader {
    buf: Vec<u8>,
}

impl RecordReader {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    pub fn next_record(&mut self) -> Result<Option<Record>, TlsError> {
        if self.buf.len() < HEADER {
            return Ok(None);
        }
        let content_type = self.buf[0];
        if !matches!(
            content_type,
            CHANGE_CIPHER_SPEC | ALERT | HANDSHAKE | APPLICATION_DATA
        ) {
            return Err(TlsError::Malformed("record type"));
        }
        if self.buf[1] != 3 {
            return Err(TlsError::Malformed("record version"));
        }
        let len = usize::from(u16::from_be_bytes([self.buf[3], self.buf[4]]));
        if len > MAX_BODY {
            return Err(TlsError::Malformed("record length"));
        }
        if self.buf.len() < HEADER + len {
            return Ok(None);
        }
        let body = self.buf[HEADER..HEADER + len].to_vec();
        self.buf.drain(..HEADER + len);
        Ok(Some(Record { content_type, body }))
    }
}

/// One direction of AES-256-GCM protection (4-byte implicit salt, 8-byte explicit nonce).
pub struct Protector {
    cipher: Aes256Gcm,
    salt: [u8; 4],
    seq: u64,
}

impl std::fmt::Debug for Protector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Protector(<redacted>)")
    }
}

impl Protector {
    pub fn new(key: &[u8], salt: &[u8]) -> Self {
        Self {
            cipher: Aes256Gcm::new_from_slice(key).expect("32-byte key"),
            salt: salt.try_into().expect("4-byte salt"),
            seq: 0,
        }
    }

    fn aad(seq: u64, content_type: u8, plaintext_len: usize) -> [u8; 13] {
        let mut a = [0u8; 13];
        a[..8].copy_from_slice(&seq.to_be_bytes());
        a[8] = content_type;
        a[9] = 3;
        a[10] = 3;
        a[11..].copy_from_slice(&(plaintext_len as u16).to_be_bytes());
        a
    }

    fn nonce(&self, explicit: &[u8; 8]) -> Nonce<aes_gcm::aead::consts::U12> {
        let mut n = [0u8; 12];
        n[..4].copy_from_slice(&self.salt);
        n[4..].copy_from_slice(explicit);
        n.into()
    }

    /// Encrypt one fragment into a complete record.
    pub fn seal(&mut self, content_type: u8, plaintext: &[u8]) -> Vec<u8> {
        debug_assert!(plaintext.len() <= MAX_PLAINTEXT);
        let explicit = self.seq.to_be_bytes();
        let mut buf = plaintext.to_vec();
        let tag = self
            .cipher
            .encrypt_inout_detached(
                &self.nonce(&explicit),
                &Self::aad(self.seq, content_type, plaintext.len()),
                buf.as_mut_slice().into(),
            )
            .expect("fragment is far below the AES-GCM limit");
        self.seq += 1;
        let mut body = Vec::with_capacity(8 + buf.len() + 16);
        body.extend_from_slice(&explicit);
        body.extend_from_slice(&buf);
        body.extend_from_slice(&tag);
        plaintext_record(content_type, &body)
    }

    /// Verify and decrypt one record body.
    pub fn open(&mut self, content_type: u8, body: &[u8]) -> Result<Vec<u8>, TlsError> {
        if body.len() < 8 + 16 {
            return Err(TlsError::Malformed("encrypted record"));
        }
        let (explicit, rest) = body.split_at(8);
        let (ct, tag) = rest.split_at(rest.len() - 16);
        if ct.len() > MAX_PLAINTEXT {
            return Err(TlsError::Malformed("record length"));
        }
        let mut buf = ct.to_vec();
        self.cipher
            .decrypt_inout_detached(
                &self.nonce(explicit.try_into().expect("8 bytes")),
                &Self::aad(self.seq, content_type, ct.len()),
                buf.as_mut_slice().into(),
                &Tag::try_from(tag).expect("16 bytes"),
            )
            .map_err(|_| TlsError::BadRecordMac)?;
        self.seq += 1;
        Ok(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (Protector, Protector) {
        (
            Protector::new(&[7; 32], &[1; 4]),
            Protector::new(&[7; 32], &[1; 4]),
        )
    }

    #[test]
    fn seal_open_round_trip_tracks_sequence_numbers() {
        let (mut a, mut b) = pair();
        for i in 0..5u8 {
            let rec = a.seal(APPLICATION_DATA, &[i; 100]);
            assert_eq!(rec[0], APPLICATION_DATA);
            assert_eq!(b.open(APPLICATION_DATA, &rec[5..]).unwrap(), vec![i; 100]);
        }
    }

    #[test]
    fn tampering_replay_reorder_and_type_confusion_fail() {
        let (mut a, mut b) = pair();
        let r0 = a.seal(APPLICATION_DATA, b"zero");
        let r1 = a.seal(APPLICATION_DATA, b"one");
        // Reordered: r1 arrives first, sequence number mismatch.
        assert_eq!(
            b.open(APPLICATION_DATA, &r1[5..]),
            Err(TlsError::BadRecordMac)
        );
        assert!(b.open(APPLICATION_DATA, &r0[5..]).is_ok());
        // Replay of r0.
        assert_eq!(
            b.open(APPLICATION_DATA, &r0[5..]),
            Err(TlsError::BadRecordMac)
        );
        // Wrong content type in AAD.
        assert_eq!(b.open(HANDSHAKE, &r1[5..]), Err(TlsError::BadRecordMac));
        // Bit flip.
        let mut bad = r1.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert_eq!(
            b.open(APPLICATION_DATA, &bad[5..]),
            Err(TlsError::BadRecordMac)
        );
        assert!(b.open(APPLICATION_DATA, &r1[5..]).is_ok());
        assert!(b.open(APPLICATION_DATA, &[0; 10]).is_err());
    }

    #[test]
    fn reader_handles_chunking_and_rejects_garbage() {
        let rec = plaintext_record(HANDSHAKE, &[9; 40]);
        for chunk in 1..rec.len() {
            let mut r = RecordReader::default();
            let mut got = None;
            for piece in rec.chunks(chunk) {
                r.push(piece);
                if let Some(x) = r.next_record().unwrap() {
                    got = Some(x);
                }
            }
            assert_eq!(got.unwrap().body, vec![9; 40], "chunk {chunk}");
        }
        for bad in [
            vec![99, 3, 3, 0, 1, 0],
            vec![22, 2, 0, 0, 1, 0],
            vec![22, 3, 3, 0xff, 0xff, 0],
        ] {
            let mut r = RecordReader::default();
            r.push(&bad);
            assert!(r.next_record().is_err());
        }
    }

    #[test]
    fn debug_hides_keys() {
        assert_eq!(format!("{:?}", pair().0), "Protector(<redacted>)");
    }
}
