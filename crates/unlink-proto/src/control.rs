//! The 16-byte prefix in front of each pairing/control Cap'n Proto message:
//! `[outer 8B][wrapper 8B][capnp single segment]` (protocol note 11, section 10.2).
//!
//! Outer: `u16le field0 | u16le field1 | u32le seq`. The headset sent `0x0110`
//! and `0x0115`; their meaning is unverified, so they are preserved verbatim
//! and a server mirrors what it saw. Wrapper: `word0 = (len << 12) | 0xc80 | type`
//! with `len = 8 + capnp.len()`, `word1 = 1`. Status: layout verified on the
//! prototype; only the message types listed in note 11 are named.

use crate::ProtoError;

pub const PREFIX_LEN: usize = 16;
const WRAPPER_FLAGS: u32 = 0xc80;
/// Wrapper length (wrapper + capnp bytes): bits 12.. of word0 with the low two bits of that
/// field masked off. The headset sets those two bits as flags (seen on `InviteAck`:
/// `0x0008ac83`, 136 bytes, not 138); the prototype notes say `(word0 >> 12) & 0xffffc`.
pub(crate) fn wrapped_len(word0: u32) -> usize {
    ((word0 >> 12) & 0xf_fffc) as usize
}

const MAX_WRAPPED_LEN: usize = 0xf_ffff; // 20 bits above the 12-bit flag/type field

/// The frame header word count for a control message with `capnp_len` body bytes. The header's
/// second u16 is the transport payload length in 4-byte words (everything after the 4-byte
/// frame header): `0x3b` for the 224-byte `InviteOk`, `0x0b` for `Pairing`. Earlier notes called
/// it a per-type channel id; it is the same for every message of equal size. [V by sizes]
pub fn frame_words(capnp_len: usize) -> u16 {
    ((PREFIX_LEN - 4 + capnp_len) / 4) as u16
}

/// Pairing message kinds (low nibble of wrapper word 0).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageType {
    Invite,
    InviteOk,
    InviteAck,
    InviteError,
    Bye,
    /// Clock-sync ping/pong on the raw launch connection (nibble 6).
    Echo,
    Pairing,
    CodeGeneration,
    CodeGenerationAck,
    ProcessRecovered,
    /// A nibble not named in note 11 (including 0 = PairingAck), kept as-is.
    Other(u8),
}

impl MessageType {
    pub fn from_nibble(n: u8) -> Self {
        match n {
            1 => Self::Invite,
            2 => Self::InviteOk,
            3 => Self::InviteAck,
            4 => Self::InviteError,
            5 => Self::Bye,
            6 => Self::Echo,
            7 => Self::Pairing,
            9 => Self::CodeGeneration,
            10 => Self::CodeGenerationAck,
            11 => Self::ProcessRecovered,
            other => Self::Other(other & 0xf),
        }
    }

    pub fn nibble(self) -> u8 {
        match self {
            Self::Invite => 1,
            Self::InviteOk => 2,
            Self::InviteAck => 3,
            Self::InviteError => 4,
            Self::Bye => 5,
            Self::Echo => 6,
            Self::Pairing => 7,
            Self::CodeGeneration => 9,
            Self::CodeGenerationAck => 10,
            Self::ProcessRecovered => 11,
            Self::Other(n) => n & 0xf,
        }
    }
}

/// One pairing/control message: opaque Cap'n Proto bytes plus envelope fields.
#[derive(Clone, PartialEq, Eq)]
pub struct ControlMessage {
    pub field0: u16,
    pub field1: u16,
    pub seq: u32,
    pub message_type: MessageType,
    /// Cap'n Proto segment bytes (parsed by a later milestone).
    pub capnp: Vec<u8>,
}

// Pairing values and fingerprints live inside `capnp`; never print it.
impl std::fmt::Debug for ControlMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlMessage")
            .field("type", &self.message_type)
            .field("seq", &self.seq)
            .field("capnp_len", &self.capnp.len())
            .finish()
    }
}

impl ControlMessage {
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let wrapped = 8 + self.capnp.len();
        if wrapped > MAX_WRAPPED_LEN {
            return Err(ProtoError::PayloadTooLarge {
                len: self.capnp.len(),
                max: MAX_WRAPPED_LEN - 8,
            });
        }
        let word0 =
            ((wrapped as u32) << 12) | WRAPPER_FLAGS | u32::from(self.message_type.nibble());
        let mut out = Vec::with_capacity(PREFIX_LEN + self.capnp.len());
        out.extend_from_slice(&self.field0.to_le_bytes());
        out.extend_from_slice(&self.field1.to_le_bytes());
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&word0.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&self.capnp);
        Ok(out)
    }

    /// Parse exactly one message; `bytes` must contain precisely the prefix and
    /// the declared Cap'n Proto length.
    pub fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        if bytes.len() < PREFIX_LEN {
            return Err(ProtoError::Truncated {
                what: "control prefix",
                needed: PREFIX_LEN,
                have: bytes.len(),
            });
        }
        let u32_at = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().expect("4 bytes"));
        let word0 = u32_at(8);
        if u32_at(12) != 1 {
            return Err(ProtoError::Invalid {
                what: "control wrapper",
                detail: format!("word1 = {}", u32_at(12)),
            });
        }
        let wrapped = wrapped_len(word0);
        if wrapped < 8 {
            return Err(ProtoError::Invalid {
                what: "control wrapper",
                detail: format!("length {wrapped}"),
            });
        }
        let capnp_len = wrapped - 8;
        let have = bytes.len() - PREFIX_LEN;
        if have < capnp_len {
            return Err(ProtoError::Truncated {
                what: "control message",
                needed: capnp_len,
                have,
            });
        }
        if have > capnp_len {
            return Err(ProtoError::Invalid {
                what: "control message",
                detail: format!("{} trailing bytes", have - capnp_len),
            });
        }
        Ok(Self {
            field0: u16::from_le_bytes([bytes[0], bytes[1]]),
            field1: u16::from_le_bytes([bytes[2], bytes[3]]),
            seq: u32_at(4),
            message_type: MessageType::from_nibble((word0 & 0xf) as u8),
            capnp: bytes[PREFIX_LEN..].to_vec(),
        })
    }
}

/// Reassembles control messages from an ordered byte stream (TLS application data).
/// Message boundaries come from the length in the wrapper, so chunking never matters.
#[derive(Debug, Default)]
pub struct ControlStream {
    buf: Vec<u8>,
}

/// Sanity bound on one control message (the largest observed is about 1.2 KB).
const MAX_MESSAGE: usize = 64 * 1024;

impl ControlStream {
    /// Bytes buffered and the first wrapper word, for diagnostics (no payload content).
    pub fn diagnostics(&self) -> (usize, Option<u32>) {
        let word0 = self
            .buf
            .get(8..12)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")));
        (self.buf.len(), word0)
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    pub fn next_message(&mut self) -> Result<Option<ControlMessage>, ProtoError> {
        if self.buf.len() < PREFIX_LEN {
            return Ok(None);
        }
        let word0 = u32::from_le_bytes(self.buf[8..12].try_into().expect("4 bytes"));
        let total = 8 + wrapped_len(word0);
        if !(PREFIX_LEN..=MAX_MESSAGE).contains(&total) {
            return Err(ProtoError::Invalid {
                what: "control wrapper",
                detail: format!("message length {total}"),
            });
        }
        if self.buf.len() < total {
            return Ok(None);
        }
        let msg = ControlMessage::decode(&self.buf[..total])?;
        self.buf.drain(..total);
        Ok(Some(msg))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Note 11 documents an Invite with wrapper word0 `0x00450c81` (wrapped length
    /// 1104 = 8 + 1096 capnp bytes). Only the prefix is pinned here.
    #[test]
    fn invite_prefix_matches_documented_bytes() {
        let m = ControlMessage {
            field0: 0x0110,
            field1: 0x0115,
            seq: 0,
            message_type: MessageType::Invite,
            capnp: vec![0; 1104 - 8],
        };
        let b = m.encode().unwrap();
        assert_eq!(&b[..8], &[0x10, 0x01, 0x15, 0x01, 0, 0, 0, 0]);
        assert_eq!(&b[8..16], &[0x81, 0x0c, 0x45, 0x00, 1, 0, 0, 0]);
        assert_eq!(ControlMessage::decode(&b).unwrap(), m);
    }

    /// Seen on a real headset: `InviteAck` has wrapper word0 `0x0008ac83` and 144 bytes in all.
    /// The two low bits of the length field are flags, so the length is 136, not 138.
    #[test]
    fn length_field_ignores_its_two_flag_bits() {
        let mut msg = vec![0u8; 144];
        msg[8..12].copy_from_slice(&0x0008_ac83u32.to_le_bytes());
        msg[12..16].copy_from_slice(&1u32.to_le_bytes());
        let decoded = ControlMessage::decode(&msg).unwrap();
        assert_eq!(decoded.message_type, MessageType::InviteAck);
        assert_eq!(decoded.capnp.len(), 128);
        let mut stream = ControlStream::default();
        stream.push(&msg);
        assert_eq!(stream.next_message().unwrap().unwrap(), decoded);
        assert_eq!(stream.next_message().unwrap(), None);
    }

    #[test]
    fn every_known_type_round_trips() {
        for n in 0..16u8 {
            let t = MessageType::from_nibble(n);
            assert_eq!(t.nibble(), n);
            let m = ControlMessage {
                field0: 1,
                field1: 2,
                seq: n.into(),
                message_type: t,
                capnp: vec![0xaa; 16],
            };
            assert_eq!(ControlMessage::decode(&m.encode().unwrap()).unwrap(), m);
        }
    }

    #[test]
    fn rejects_bad_wrapper_and_lengths() {
        let good = ControlMessage {
            field0: 0,
            field1: 0,
            seq: 0,
            message_type: MessageType::Bye,
            capnp: vec![0; 8],
        }
        .encode()
        .unwrap();
        assert!(matches!(
            ControlMessage::decode(&good[..15]),
            Err(ProtoError::Truncated { .. })
        ));
        assert!(matches!(
            ControlMessage::decode(&good[..good.len() - 1]),
            Err(ProtoError::Truncated { .. })
        ));
        let mut long = good.clone();
        long.push(0);
        assert!(matches!(
            ControlMessage::decode(&long),
            Err(ProtoError::Invalid { .. })
        ));
        // The flag bits differ per message on a real headset (seen: 0xc80, 0xf40), so they are
        // accepted and ignored; only word1 and the length are checked.
        let mut other_flags = good.clone();
        other_flags[9] = (other_flags[9] & 0xf0) | 0x0f; // flags 0xf80, same length
        other_flags[8] = (other_flags[8] & 0x0f) | 0x40; // ... and 0xf40
        assert_eq!(
            ControlMessage::decode(&other_flags).unwrap(),
            ControlMessage::decode(&good).unwrap()
        );
        let mut bad = good.clone();
        bad[12] = 2; // word1 != 1
        assert!(matches!(
            ControlMessage::decode(&bad),
            Err(ProtoError::Invalid { .. })
        ));
        let mut bad = good;
        bad[10] = 0;
        bad[11] = 0;
        bad[9] &= 0x0f; // wrapped length 0
        bad[9] |= 0xc0;
        assert!(matches!(
            ControlMessage::decode(&bad),
            Err(ProtoError::Invalid { .. })
        ));
    }

    #[test]
    fn debug_hides_body() {
        let m = ControlMessage {
            field0: 0,
            field1: 0,
            seq: 3,
            message_type: MessageType::Pairing,
            capnp: vec![0x5a; 8],
        };
        let s = format!("{m:?}");
        assert!(s.contains("capnp_len") && !s.contains("90"));
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;

    fn msg(seq: u32, body: usize) -> ControlMessage {
        ControlMessage {
            field0: 0x0110,
            field1: 0x23,
            seq,
            message_type: MessageType::InviteAck,
            capnp: vec![seq as u8; body],
        }
    }

    #[test]
    fn splits_a_stream_regardless_of_chunking() {
        let msgs = [msg(0, 8), msg(1, 1096), msg(2, 0), msg(3, 24)];
        let bytes: Vec<u8> = msgs.iter().flat_map(|m| m.encode().unwrap()).collect();
        for chunk in [1, 3, 7, 16, 100, bytes.len()] {
            let mut s = ControlStream::default();
            let mut got = Vec::new();
            for piece in bytes.chunks(chunk) {
                s.push(piece);
                while let Some(m) = s.next_message().unwrap() {
                    got.push(m);
                }
            }
            assert_eq!(got, msgs, "chunk {chunk}");
        }
    }

    #[test]
    fn rejects_garbage_and_absurd_lengths() {
        let mut s = ControlStream::default();
        s.push(&[0; 16]);
        assert!(s.next_message().is_err());
        let mut bad = msg(0, 8).encode().unwrap();
        bad[8..12].copy_from_slice(&((0xf_ffffu32 << 12) | 0xc81).to_le_bytes());
        let mut s = ControlStream::default();
        s.push(&bad);
        assert!(s.next_message().is_err());
    }
}
