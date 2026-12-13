//! Encrypted video slice envelope (channel `0x0a`, "SLICE0").
//!
//! Payload layout, before transport padding:
//! `u32le topic_sequence | u8 version(=1) | u8 header_len(=22) | u32le crypto_sequence |
//! [u8;16] gcm_tag | ciphertext`. Padding to a 4-byte boundary is applied *after*
//! sealing: `0xde` filler with the pad count in the last byte, and the frame
//! class changes from `0x10` to `0x18`.
//!
//! The 12-byte AES-128-GCM nonce is `u32le crypto_sequence | 0x0a | 7 fixed bytes`
//! with no associated data. Status: layout and nonce follow the prototype; the
//! ciphertext path is covered by round-trip tests only. Cross-checking against
//! a headset-accepted stream still needs real hardware.

use aes_gcm::aead::{AeadInOut, KeyInit};
use aes_gcm::{Aes128Gcm, Nonce, Tag};

use crate::ProtoError;
use crate::transport::Frame;

pub const CHANNEL: u8 = 0x0a;
pub const CLASS_UNPADDED: u8 = 0x10;
pub const CLASS_PADDED: u8 = 0x18;
pub const KEY_LEN: usize = 16;
pub const TAG_LEN: usize = 16;
const ENVELOPE_VERSION: u8 = 1;
const ENVELOPE_LEN: u8 = 22;
const NONCE_SUFFIX: [u8; 7] = [0x81, 0x73, 0xa0, 0xee, 0xd0, 0x66, 0x84];
const PAD_FILLER: u8 = 0xde;
/// topic_sequence (4) + envelope (22)
const PREFIX_LEN: usize = 4 + ENVELOPE_LEN as usize;

/// A video-slice key. Never printed, never cloned implicitly.
pub struct SliceKey([u8; KEY_LEN]);

impl SliceKey {
    pub fn from_slice(bytes: &[u8]) -> Result<Self, ProtoError> {
        let arr: [u8; KEY_LEN] = bytes.try_into().map_err(|_| ProtoError::BadKeyLength {
            expected: KEY_LEN,
            got: bytes.len(),
        })?;
        Ok(Self(arr))
    }

    fn cipher(&self) -> Aes128Gcm {
        Aes128Gcm::new(&self.0.into())
    }
}

impl std::fmt::Debug for SliceKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SliceKey(<redacted>)")
    }
}

impl Drop for SliceKey {
    fn drop(&mut self) {
        // Best-effort scrub of key material (black_box discourages eliding the writes).
        for b in &mut self.0 {
            *b = std::hint::black_box(0);
        }
    }
}

fn nonce(crypto_sequence: u32) -> Nonce<aes_gcm::aead::consts::U12> {
    let mut n = [0u8; 12];
    n[..4].copy_from_slice(&crypto_sequence.to_le_bytes());
    n[4] = CHANNEL;
    n[5..].copy_from_slice(&NONCE_SUFFIX);
    n.into()
}

/// A sealed slice, ready to frame or just parsed from a frame.
#[derive(Clone, PartialEq, Eq)]
pub struct EncryptedSlice {
    pub topic_sequence: u32,
    pub crypto_sequence: u32,
    pub tag: [u8; TAG_LEN],
    pub ciphertext: Vec<u8>,
}

impl std::fmt::Debug for EncryptedSlice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EncryptedSlice")
            .field("topic_sequence", &self.topic_sequence)
            .field("crypto_sequence", &self.crypto_sequence)
            .field("ciphertext_len", &self.ciphertext.len())
            .finish()
    }
}

impl EncryptedSlice {
    /// Encrypt `plaintext`. A `crypto_sequence` must never be reused with the
    /// same key; the caller owns that counter.
    pub fn seal(
        topic_sequence: u32,
        crypto_sequence: u32,
        plaintext: &[u8],
        key: &SliceKey,
    ) -> Self {
        let mut ciphertext = plaintext.to_vec();
        let tag = key
            .cipher()
            .encrypt_inout_detached(
                &nonce(crypto_sequence),
                &[],
                ciphertext.as_mut_slice().into(),
            )
            .expect("slice size is far below the AES-GCM limit");
        Self {
            topic_sequence,
            crypto_sequence,
            tag: tag.into(),
            ciphertext,
        }
    }

    /// Verify and decrypt. No plaintext is returned on failure.
    pub fn open(&self, key: &SliceKey) -> Result<Vec<u8>, ProtoError> {
        let mut buf = self.ciphertext.clone();
        key.cipher()
            .decrypt_inout_detached(
                &nonce(self.crypto_sequence),
                &[],
                buf.as_mut_slice().into(),
                &Tag::from(self.tag),
            )
            .map_err(|_| ProtoError::AuthenticationFailed)?;
        Ok(buf)
    }

    /// Wrap into a transport frame, adding trailing padding when needed.
    pub fn to_frame(&self) -> Result<Frame, ProtoError> {
        let mut p = Vec::with_capacity(PREFIX_LEN + self.ciphertext.len() + 3);
        p.extend_from_slice(&self.topic_sequence.to_le_bytes());
        p.push(ENVELOPE_VERSION);
        p.push(ENVELOPE_LEN);
        p.extend_from_slice(&self.crypto_sequence.to_le_bytes());
        p.extend_from_slice(&self.tag);
        p.extend_from_slice(&self.ciphertext);
        let pad = (4 - p.len() % 4) % 4;
        if pad > 0 {
            p.extend(std::iter::repeat_n(PAD_FILLER, pad - 1));
            p.push(pad as u8);
        }
        Frame::new(
            if pad > 0 {
                CLASS_PADDED
            } else {
                CLASS_UNPADDED
            },
            CHANNEL,
            p,
        )
    }

    pub fn from_frame(frame: &Frame) -> Result<Self, ProtoError> {
        let h = frame.header;
        if h.channel != CHANNEL || !matches!(h.class, CLASS_UNPADDED | CLASS_PADDED) {
            return Err(ProtoError::Unsupported {
                what: "slice frame",
                detail: format!("class {:#04x} channel {:#04x}", h.class, h.channel),
            });
        }
        let p = &frame.payload;
        if p.len() < PREFIX_LEN {
            return Err(ProtoError::Truncated {
                what: "slice envelope",
                needed: PREFIX_LEN,
                have: p.len(),
            });
        }
        if (p[4], p[5]) != (ENVELOPE_VERSION, ENVELOPE_LEN) {
            return Err(ProtoError::Unsupported {
                what: "slice envelope",
                detail: format!("version {} header length {}", p[4], p[5]),
            });
        }
        let mut body = &p[PREFIX_LEN..];
        if h.class == CLASS_PADDED {
            let pad = usize::from(*body.last().unwrap_or(&0));
            if !(1..=3).contains(&pad) || pad > body.len() {
                return Err(ProtoError::Invalid {
                    what: "slice padding",
                    detail: format!("count {pad}"),
                });
            }
            let (data, filler) = body.split_at(body.len() - pad);
            if filler[..pad - 1].iter().any(|&b| b != PAD_FILLER) {
                return Err(ProtoError::Invalid {
                    what: "slice padding",
                    detail: "bad filler".into(),
                });
            }
            body = data;
        }
        Ok(Self {
            topic_sequence: u32::from_le_bytes(p[0..4].try_into().expect("4 bytes")),
            crypto_sequence: u32::from_le_bytes(p[6..10].try_into().expect("4 bytes")),
            tag: p[10..26].try_into().expect("16 bytes"),
            ciphertext: body.to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> SliceKey {
        SliceKey::from_slice(&(0..16).collect::<Vec<u8>>()).unwrap()
    }

    #[test]
    fn round_trips_for_every_padding_residue() {
        for len in 0..40usize {
            let pt: Vec<u8> = (0..len as u8).collect();
            let s = EncryptedSlice::seal(7, 0x0102_0304, &pt, &key());
            let frame = s.to_frame().unwrap();
            assert_eq!(frame.payload.len() % 4, 0);
            let parsed = EncryptedSlice::from_frame(&frame).unwrap();
            assert_eq!(parsed, s, "len {len}");
            assert_eq!(parsed.open(&key()).unwrap(), pt);
        }
    }

    #[test]
    fn frame_class_tracks_padding_and_layout_is_pinned() {
        // 26-byte prefix + 2 ciphertext bytes = 28: aligned, no padding.
        let f = EncryptedSlice::seal(1, 2, &[0, 0], &key())
            .to_frame()
            .unwrap();
        assert_eq!((f.header.class, f.header.channel), (0x10, 0x0a));
        assert_eq!(&f.payload[..10], &[1, 0, 0, 0, 1, 22, 2, 0, 0, 0]);
        // 1 ciphertext byte -> 27 bytes, 1 pad byte holding the count.
        let f = EncryptedSlice::seal(1, 2, &[0], &key()).to_frame().unwrap();
        assert_eq!(f.header.class, 0x18);
        assert_eq!(*f.payload.last().unwrap(), 1);
        // 3 ciphertext bytes -> 29 bytes, 3 pad bytes: 0xde 0xde 0x03.
        let f = EncryptedSlice::seal(1, 2, &[0, 0, 0], &key())
            .to_frame()
            .unwrap();
        assert_eq!(&f.payload[f.payload.len() - 3..], &[0xde, 0xde, 3]);
    }

    #[test]
    fn nonce_layout_is_pinned() {
        let n = nonce(0x0102_0304);
        assert_eq!(
            n.as_slice(),
            &[4, 3, 2, 1, 0x0a, 0x81, 0x73, 0xa0, 0xee, 0xd0, 0x66, 0x84]
        );
    }

    #[test]
    fn tampering_and_wrong_key_fail_authentication() {
        let s = EncryptedSlice::seal(1, 9, b"slice bytes", &key());
        let mut bad = s.clone();
        bad.ciphertext[0] ^= 1;
        assert_eq!(bad.open(&key()), Err(ProtoError::AuthenticationFailed));
        let mut bad = s.clone();
        bad.crypto_sequence += 1; // stale/replayed nonce
        assert_eq!(bad.open(&key()), Err(ProtoError::AuthenticationFailed));
        let other = SliceKey::from_slice(&[9; 16]).unwrap();
        assert_eq!(s.open(&other), Err(ProtoError::AuthenticationFailed));
    }

    #[test]
    fn malformed_frames_are_rejected() {
        let good = EncryptedSlice::seal(1, 2, &[1, 2, 3], &key())
            .to_frame()
            .unwrap();
        let mut f = good.clone();
        f.header.channel = 0x0b;
        assert!(matches!(
            EncryptedSlice::from_frame(&f),
            Err(ProtoError::Unsupported { .. })
        ));
        let mut f = good.clone();
        f.payload[4] = 2; // version
        assert!(matches!(
            EncryptedSlice::from_frame(&f),
            Err(ProtoError::Unsupported { .. })
        ));
        let mut f = good.clone();
        *f.payload.last_mut().unwrap() = 4; // pad count out of range
        assert!(matches!(
            EncryptedSlice::from_frame(&f),
            Err(ProtoError::Invalid { .. })
        ));
        let f = Frame::new(0x10, 0x0a, vec![0; 8]).unwrap();
        assert!(matches!(
            EncryptedSlice::from_frame(&f),
            Err(ProtoError::Truncated { .. })
        ));
    }

    #[test]
    fn key_length_and_debug_are_safe() {
        assert_eq!(
            SliceKey::from_slice(&[0; 15]).unwrap_err(),
            ProtoError::BadKeyLength {
                expected: 16,
                got: 15
            }
        );
        assert_eq!(format!("{:?}", key()), "SliceKey(<redacted>)");
    }
}
