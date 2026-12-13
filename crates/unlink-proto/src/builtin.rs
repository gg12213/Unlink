//! Built-in control messages carried inside transport frames (class `0x10`, channel `1`).
//!
//! Layout of the frame payload (after the 4-byte transport header):
//! `[seq u32][word0 u32][word1 u32][body]`, where `word0 = (len << 12) | flags | type` and
//! `len = 8 + body.len()` (the low two bits of the shifted length field are flags and are
//! masked; the headset sets them). `word1` is a message id: `1` for pairing messages, the
//! request id for `Echo`. The same layout is used for the TLS pairing messages
//! ([`crate::control`]) and for the raw launch connection, which switches to topic frames on
//! other channels after the built-in handshake (note 11 sections 19, 35).
//!
//! Status: layout [V] by size agreement with the captured frames and by a live pairing run
//! against a headset (TLS pairing path); the raw launch path is unverified on hardware.

use crate::ProtoError;
use crate::control::{MessageType, wrapped_len};
use crate::transport::Frame;

pub const CLASS: u8 = 0x10;
pub const CHANNEL: u8 = 1;
/// Flags seen on messages the PC sends: bits 4..11 of `word0`.
pub const DEFAULT_FLAGS: u32 = 0xc80;
const MAX_BODY: usize = 64 * 1024;

#[derive(Clone, PartialEq, Eq)]
pub struct Builtin {
    pub seq: u32,
    pub message_type: MessageType,
    /// Bits 4..11 of `word0` (e.g. `0xc80`, or `0x10` on an `Echo` reply).
    pub flags: u32,
    pub id: u32,
    pub body: Vec<u8>,
}

impl std::fmt::Debug for Builtin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Builtin")
            .field("seq", &self.seq)
            .field("type", &self.message_type)
            .field("flags", &format_args!("{:#05x}", self.flags))
            .field("id", &self.id)
            .field("body_len", &self.body.len())
            .finish()
    }
}

impl Builtin {
    /// A pairing-style message: default flags, message id 1.
    pub fn new(seq: u32, message_type: MessageType, body: Vec<u8>) -> Self {
        Self {
            seq,
            message_type,
            flags: DEFAULT_FLAGS,
            id: 1,
            body,
        }
    }

    /// Encode as a complete transport frame. The body length must keep the payload 4-aligned.
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        if self.body.len() > MAX_BODY {
            return Err(ProtoError::PayloadTooLarge {
                len: self.body.len(),
                max: MAX_BODY,
            });
        }
        let wrapped = 8 + self.body.len();
        let word0 =
            ((wrapped as u32) << 12) | (self.flags & 0xff0) | u32::from(self.message_type.nibble());
        let mut payload = Vec::with_capacity(12 + self.body.len());
        payload.extend_from_slice(&self.seq.to_le_bytes());
        payload.extend_from_slice(&word0.to_le_bytes());
        payload.extend_from_slice(&self.id.to_le_bytes());
        payload.extend_from_slice(&self.body);
        Ok(Frame::new(CLASS, CHANNEL, payload)?.encode())
    }

    /// Parse the payload of a class-`0x10`, channel-`1` frame.
    pub fn parse(frame: &Frame) -> Result<Self, ProtoError> {
        let invalid = |detail: String| ProtoError::Invalid {
            what: "builtin message",
            detail,
        };
        if (frame.header.class, frame.header.channel) != (CLASS, CHANNEL) {
            return Err(invalid("not a builtin frame".into()));
        }
        let p = &frame.payload;
        if p.len() < 12 {
            return Err(ProtoError::Truncated {
                what: "builtin message",
                needed: 12,
                have: p.len(),
            });
        }
        let u32_at = |o: usize| u32::from_le_bytes(p[o..o + 4].try_into().expect("4 bytes"));
        let word0 = u32_at(4);
        if wrapped_len(word0) != p.len() - 4 {
            return Err(invalid(format!(
                "length field {} does not match payload {}",
                wrapped_len(word0),
                p.len() - 4
            )));
        }
        Ok(Self {
            seq: u32_at(0),
            message_type: MessageType::from_nibble((word0 & 0xf) as u8),
            flags: word0 & 0xff0,
            id: u32_at(8),
            body: p[12..].to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::FrameDecoder;

    #[test]
    fn round_trips_and_matches_documented_prefixes() {
        // 224-byte InviteOk body: header words 0x3b, wrapper 0x000e8c82 (note 11 section 14).
        let m = Builtin::new(0, MessageType::InviteOk, vec![0; 224]);
        let bytes = m.encode().unwrap();
        assert_eq!(&bytes[..4], &[0x10, 0x01, 0x3b, 0x00]);
        assert_eq!(&bytes[8..12], &0x000e_8c82u32.to_le_bytes());
        let mut d = FrameDecoder::new();
        d.push(&bytes);
        assert_eq!(Builtin::parse(&d.next_frame().unwrap()).unwrap(), m);
    }

    #[test]
    fn echo_keeps_its_flags_and_id() {
        let m = Builtin {
            seq: 3,
            message_type: MessageType::Echo,
            flags: 0x10,
            id: 77,
            body: vec![9; 32],
        };
        let bytes = m.encode().unwrap();
        assert_eq!(bytes.len(), 48);
        let mut d = FrameDecoder::new();
        d.push(&bytes);
        let back = Builtin::parse(&d.next_frame().unwrap()).unwrap();
        assert_eq!(
            (back.flags, back.id, back.message_type),
            (0x10, 77, MessageType::Echo)
        );
    }

    #[test]
    fn accepts_the_headsets_flag_bits_in_the_length_field() {
        // InviteAck as the headset sent it: word0 0x0008ac83, 136 bytes after the header.
        let mut payload = vec![0u8; 140];
        payload[4..8].copy_from_slice(&0x0008_ac83u32.to_le_bytes());
        let f = Frame::new(CLASS, CHANNEL, payload).unwrap();
        let m = Builtin::parse(&f).unwrap();
        assert_eq!(m.message_type, MessageType::InviteAck);
        assert_eq!(m.body.len(), 128);
    }

    #[test]
    fn rejects_inconsistent_or_foreign_frames() {
        let short = Frame::new(CLASS, CHANNEL, vec![0; 8]).unwrap();
        assert!(matches!(
            Builtin::parse(&short),
            Err(ProtoError::Truncated { .. })
        ));
        let mut payload = vec![0u8; 24];
        payload[4..8].copy_from_slice(&(((8 + 4) as u32) << 12 | 0xc81).to_le_bytes());
        let lying = Frame::new(CLASS, CHANNEL, payload).unwrap();
        assert!(Builtin::parse(&lying).is_err());
        let topic = Frame::new(CLASS, 0x1a, vec![0; 16]).unwrap();
        assert!(Builtin::parse(&topic).is_err());
    }
}
