//! Messages of the raw launch connection that follows pairing (note 11 sections 17-20, 27, 34).
//!
//! After pairing the headset opens two plain TCP connections to the launch port it was given in
//! `Pairing`. They carry the same built-in handshake as the TLS pairing channel, with its own
//! layouts, then switch to topic frames on other channels.
//!
//! Status: layouts decoded from one official capture and rebuilt here field by field with no
//! captured bytes. The raw `OK` is session-independent in the reference. Unverified on a
//! headset; constants whose meaning is unknown are marked [I] and sent as observed.

use crate::ProtoError;
use crate::capnp::{Builder, Message};

/// Session type seen in the raw handshake (the headset's `Invite` carries it too). [I]
pub const STREAM_SESSION_TYPE: u16 = 3;
/// `List(UInt16)` in `OK` pointer 1. Meaning unknown. [I]
pub const STREAM_OK_LIST_A: [u16; 7] = [1, 3, 2, 19, 7, 14, 15];
/// `List(UInt16)` in `OK` pointer 3. Meaning unknown. [I]
pub const STREAM_OK_LIST_B: [u16; 2] = [0, 2];

/// PC -> Quest raw `OK` (root data15/ptr4, 200 bytes with the segment table; 216 framed).
///
/// Observed constants in the data words: u16@0 = 3, u16@2 = 1, u16@4 = 15, u16@6 = 1,
/// u64@8 = 1, u64@16 = the display refresh rate in Hz (72 in two captures, 120 in a 120 Hz one), u64@24 = 1, u16@32 = 1, u16@34 = 2, u32@92 = 1; the rest is zero.
/// ptr1 = `STREAM_OK_LIST_A`, ptr2 = the text `"TCP"`, ptr3 = `STREAM_OK_LIST_B`, ptr0 null.
/// Objects are placed in the reference order (list A, list B, text). [I] for every value.
pub fn build_stream_ok(refresh_hz: u32) -> Vec<u8> {
    let mut b = Builder::new(15, 4);
    b.set_u16(0, 3)
        .set_u16(2, 1)
        .set_u16(4, 15)
        .set_u16(6, 1)
        .set_u64(8, 1)
        .set_u64(16, u64::from(refresh_hz))
        .set_u64(24, 1)
        .set_u16(32, 1)
        .set_u16(34, 2)
        .set_u64(88, 1 << 32)
        .set_u16_list(1, &STREAM_OK_LIST_A)
        .set_u16_list(3, &STREAM_OK_LIST_B)
        .set_bytes(2, b"TCP\0");
    b.finish()
}

/// PC -> Quest raw `CodeGeneration`: compact data2/ptr1 with the pointer null (40-byte body), unlike the TLS one.
/// u16@0 session type and u64@8 session id, copied from the headset's `Invite`. [I]
pub fn build_stream_code_generation(session_type: u16, session_id: u64) -> Vec<u8> {
    let mut b = Builder::new(2, 1);
    b.set_u16(0, session_type).set_u64(8, session_id);
    b.finish()
}

/// Session type and id from the headset's raw `Invite` (u16@0, u64@48 when the root has at
/// least seven data words, else 0).
pub fn read_invite_session(capnp: &[u8]) -> Result<(u16, u64), ProtoError> {
    let root = Message::parse(capnp)?.root()?;
    let id = if root.data_words() >= 7 {
        root.u64_at(48)
    } else {
        0
    };
    Ok((root.u16_at(0), id))
}

/// Body of an `Echo` message: four little-endian i64 values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EchoBody {
    /// Sender's timestamp of the request (ns); echoed back in a reply.
    pub request_timestamp: i64,
    /// When the replier received the request (ns), 0 in a request.
    pub received_at: i64,
    /// When this message was sent (ns).
    pub sent_at: i64,
    /// Sender's clock-offset estimate (ns).
    pub clock_offset: i64,
}

impl EchoBody {
    pub const LEN: usize = 32;

    pub fn encode(&self) -> Vec<u8> {
        [
            self.request_timestamp,
            self.received_at,
            self.sent_at,
            self.clock_offset,
        ]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect()
    }

    /// `None` unless exactly 32 bytes (the headset's first `Echo` may be empty).
    pub fn parse(body: &[u8]) -> Option<Self> {
        if body.len() != Self::LEN {
            return None;
        }
        let v = |i: usize| i64::from_le_bytes(body[i * 8..i * 8 + 8].try_into().expect("8 bytes"));
        Some(Self {
            request_timestamp: v(0),
            received_at: v(1),
            sent_at: v(2),
            clock_offset: v(3),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_ok_has_the_reference_shape() {
        let bytes = build_stream_ok(72);
        assert_eq!(bytes.len(), 200, "216 framed");
        let w = |i: usize| u64::from_le_bytes(bytes[8 + i * 8..16 + i * 8].try_into().unwrap());
        assert_eq!(&bytes[..8], &[0, 0, 0, 0, 24, 0, 0, 0]);
        assert_eq!(w(0), 0x0004_000f_0000_0000);
        assert_eq!(w(1), 0x0001_000f_0001_0003);
        assert_eq!((w(2), w(3), w(4)), (1, 72, 1));
        assert_eq!(w(5), 0x0002_0001);
        assert_eq!(w(12), 1 << 32);
        assert_eq!(w(16), 0, "ptr0 null");
        assert_eq!(w(17), 0x0000_003b_0000_0009, "7 x u16 two words on");
        assert_eq!(w(18), 0x0000_0022_0000_0011, "4-byte text, 5 words on");
        assert_eq!(w(19), 0x0000_0013_0000_0009, "2 x u16, 2 words on");
        assert_eq!(w(20), 0x0013_0002_0003_0001);
        assert_eq!(w(21), 0x0000_000f_000e_0007);
        assert_eq!(w(22), 0x0002_0000, "list B");
        assert_eq!(w(23), 0x0050_4354, "\"TCP\\0\"");
    }

    #[test]
    fn stream_ok_carries_the_refresh_rate() {
        let bytes = build_stream_ok(120);
        assert_eq!(
            u64::from_le_bytes(bytes[8 + 24..8 + 32].try_into().unwrap()),
            120
        );
    }

    #[test]
    fn stream_ok_reads_back() {
        let bytes = build_stream_ok(72);
        let root = Message::parse(&bytes).unwrap().root().unwrap();
        assert_eq!((root.data_words(), root.pointer_count()), (15, 4));
        assert_eq!(root.byte_list_ptr(2).unwrap().unwrap(), b"TCP\0");
    }

    #[test]
    fn code_generation_is_forty_bytes_and_carries_the_session() {
        let b = build_stream_code_generation(3, 0x1234_5678_9abc);
        assert_eq!(b.len(), 40, "56 framed");
        assert_eq!(
            read_invite_session(&b).unwrap(),
            (3, 0),
            "too few data words for an id"
        );
        let root = Message::parse(&b).unwrap().root().unwrap();
        assert_eq!((root.u16_at(0), root.u64_at(8)), (3, 0x1234_5678_9abc));
    }

    #[test]
    fn invite_session_is_read_from_the_big_root() {
        let mut b = Builder::new(7, 13);
        b.set_u16(0, 3).set_u64(48, 99);
        assert_eq!(read_invite_session(&b.finish()).unwrap(), (3, 99));
        assert!(read_invite_session(&[1, 2, 3]).is_err());
    }

    #[test]
    fn echo_body_round_trips_and_rejects_other_sizes() {
        let e = EchoBody {
            request_timestamp: -5,
            received_at: 6,
            sent_at: 7,
            clock_offset: 8,
        };
        assert_eq!(EchoBody::parse(&e.encode()), Some(e));
        assert_eq!(EchoBody::parse(&[]), None);
        assert_eq!(EchoBody::parse(&[0; 31]), None);
    }
}
