//! Calls on a RUNTIMEIPC object and a reader for the headset's messages on that topic.
//!
//! Source: protocol note 12, fourth pass (decoded from official captures; layout checked
//! field by field, values in the tests are invented). Verification status: unit tests against
//! the hand-built example in the note only. No call by this implementation has been tried on a
//! headset, so whether it answers an unsolicited call is unverified.
//!
//! Every message is four frames on tag `0x1f` (announce, offer with header and body sizes, raw
//! header, body padded to four bytes), each starting with the PC's per-topic sequence number.
//! Calls use a 32-byte raw header; the startup messages use an 8-byte one.

use crate::error::ProtoError;
use crate::ripc::RUNTIMEIPC;
use crate::transport::Frame;

const CLASS_CONTROL: u8 = 0x10;
const CLASS_BODY: u8 = 0x18;
const PAD: u8 = 1;
/// Size of the raw header of a call or a reply.
pub const CALL_HEADER: usize = 32;
const CALL_LENGTH_BYTE: u8 = 0x3e;
/// Message kinds of calls and their replies.
pub const KIND_CALL: u32 = 2;
const MAX_BODY: usize = 0xffff * 4 - 4;

/// One RUNTIMEIPC message as four frames, given its raw header and body.
pub fn raw_frames(sequence: u32, header: &[u8], body: &[u8]) -> Result<[Frame; 4], ProtoError> {
    if header.is_empty()
        || header.len() % 4 != 0
        || body.is_empty()
        || body.len() > MAX_BODY
        || sequence > u32::MAX - 3
    {
        return Err(ProtoError::Invalid {
            what: "RUNTIMEIPC message",
            detail: format!(
                "header of {} and body of {} bytes",
                header.len(),
                body.len()
            ),
        });
    }
    let words = |w: &[u32]| -> Vec<u8> { w.iter().flat_map(|x| x.to_le_bytes()).collect() };
    let seq = |n: u32| sequence.wrapping_add(n).to_le_bytes();
    let mut c = seq(2).to_vec();
    c.extend_from_slice(header);
    let mut d = seq(3).to_vec();
    d.extend_from_slice(body);
    d.resize(d.len().next_multiple_of(4), PAD);
    let d_class = if body.len() % 4 == 0 {
        CLASS_CONTROL
    } else {
        CLASS_BODY
    };
    Ok([
        Frame::new(CLASS_CONTROL, RUNTIMEIPC, words(&[sequence, 0, 2]))?,
        Frame::new(
            CLASS_CONTROL,
            RUNTIMEIPC,
            words(&[
                sequence + 1,
                0,
                1,
                header.len() as u32, // bounded: a header is tiny
                body.len() as u32,   // bounded by MAX_BODY above
            ]),
        )?,
        Frame::new(CLASS_CONTROL, RUNTIMEIPC, c)?,
        Frame::new(d_class, RUNTIMEIPC, d)?,
    ])
}

/// The raw header of a call (or, with `reply`, of its answer).
pub fn call_header(
    kind: u32,
    body_len: u32,
    handle: u64,
    counter: u32,
    method: u32,
    reply: bool,
) -> [u8; CALL_HEADER] {
    let mut h = [0u8; CALL_HEADER];
    h[0] = CALL_LENGTH_BYTE;
    h[1..5].copy_from_slice(&kind.to_le_bytes());
    h[5..9].copy_from_slice(&body_len.to_le_bytes());
    h[9..17].copy_from_slice(&handle.to_le_bytes());
    // h[17] is zero.
    h[18..22].copy_from_slice(&counter.to_le_bytes());
    h[22..26].copy_from_slice(&method.to_le_bytes());
    if reply {
        h[27] = 1;
    }
    h
}

/// The body of a call that takes no arguments: `05 00`, the method hash, `60`.
pub fn no_argument_body(method: u32) -> [u8; 7] {
    let m = method.to_le_bytes();
    [0x05, 0x00, m[0], m[1], m[2], m[3], 0x60]
}

/// A call to `method` on the object `handle`, with no arguments.
pub fn call_frames(
    sequence: u32,
    handle: u64,
    counter: u32,
    method: u32,
) -> Result<[Frame; 4], ProtoError> {
    let body = no_argument_body(method);
    let header = call_header(KIND_CALL, body.len() as u32, handle, counter, method, false);
    raw_frames(sequence, &header, &body)
}

/// One whole message from the headset.
#[derive(Clone, PartialEq, Eq)]
pub struct Message {
    pub header: Vec<u8>,
    pub body: Vec<u8>,
}

// Handles and payloads stay out of logs.
impl std::fmt::Debug for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Message")
            .field("header_len", &self.header.len())
            .field("body_len", &self.body.len())
            .finish()
    }
}

/// The answer to a call, matched by object handle and counter.
#[derive(Clone, PartialEq, Eq)]
pub struct Reply {
    pub handle: u64,
    pub counter: u32,
    pub method: u32,
    pub body: Vec<u8>,
}

impl std::fmt::Debug for Reply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reply")
            .field("counter", &self.counter)
            .field("method", &format_args!("{:#010x}", self.method))
            .field("body_len", &self.body.len())
            .finish()
    }
}

impl Message {
    /// This message as the answer to a call, if its header says so.
    pub fn as_reply(&self) -> Option<Reply> {
        let h = &self.header;
        if h.len() != CALL_HEADER || h[0] != CALL_LENGTH_BYTE || h[17] != 0 {
            return None;
        }
        let u32_at = |i: usize| u32::from_le_bytes(h[i..i + 4].try_into().expect("4 bytes"));
        if u32_at(1) != KIND_CALL || h[27] != 1 || u32_at(5) as usize != self.body.len() {
            return None;
        }
        Some(Reply {
            handle: u64::from_le_bytes(h[9..17].try_into().expect("8 bytes")),
            counter: u32_at(18),
            method: u32_at(22),
            body: self.body.clone(),
        })
    }
}

/// Reassembles the headset's messages. Feed it every frame received on tag `0x1f`; a frame that
/// does not fit the expected order restarts the search for an announcement, so damage costs one
/// message, not the stream.
#[derive(Debug, Default)]
pub struct MessageReader {
    state: State,
}

#[derive(Debug, Default)]
enum State {
    #[default]
    Announce,
    Offer,
    Header {
        header_len: usize,
        body_len: usize,
    },
    Body {
        header: Vec<u8>,
        body_len: usize,
    },
}

impl MessageReader {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn receive(&mut self, frame: &Frame) -> Option<Message> {
        if frame.header.channel != RUNTIMEIPC {
            return None;
        }
        let class = frame.header.class;
        let p = &frame.payload;
        let word = |i: usize| u32::from_le_bytes(p[i * 4..i * 4 + 4].try_into().expect("4 bytes"));
        let is_announce = class == CLASS_CONTROL && p.len() == 12 && (word(1), word(2)) == (0, 2);
        match std::mem::take(&mut self.state) {
            State::Announce => {
                if is_announce {
                    self.state = State::Offer;
                }
                None
            }
            State::Offer => {
                if class == CLASS_CONTROL
                    && p.len() == 20
                    && (word(1), word(2)) == (0, 1)
                    && (4..=64).contains(&word(3))
                    && word(3) % 4 == 0
                    && (1..=MAX_BODY as u32).contains(&word(4))
                {
                    self.state = State::Header {
                        header_len: word(3) as usize,
                        body_len: word(4) as usize,
                    };
                } else if is_announce {
                    self.state = State::Offer;
                }
                None
            }
            State::Header {
                header_len,
                body_len,
            } => {
                if class == CLASS_CONTROL && p.len() == 4 + header_len {
                    self.state = State::Body {
                        header: p[4..].to_vec(),
                        body_len,
                    };
                } else if is_announce {
                    self.state = State::Offer;
                }
                None
            }
            State::Body { header, body_len } => {
                if matches!(class, CLASS_CONTROL | CLASS_BODY)
                    && p.len() == 4 + body_len.next_multiple_of(4)
                {
                    return Some(Message {
                        header,
                        body: p[4..4 + body_len].to_vec(),
                    });
                }
                if is_announce {
                    self.state = State::Offer;
                }
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HANDLE: u64 = 0x0000_0008_a1b2_c3d4;

    #[test]
    fn a_call_matches_the_documented_example() {
        let f = call_frames(0x40, HANDLE, 3, 0xbe3b_d83e).unwrap();
        let classes: Vec<_> = f.iter().map(|x| x.header.class).collect();
        assert_eq!(classes, [0x10, 0x10, 0x10, 0x18]);
        let hex = |x: &Frame| -> String { x.payload.iter().map(|b| format!("{b:02x}")).collect() };
        assert_eq!(hex(&f[0]), "400000000000000002000000");
        assert_eq!(
            hex(&f[1]),
            "41000000000000000100000020000000".to_string() + "07000000"
        );
        assert_eq!(
            hex(&f[2]),
            "42000000".to_string()
                + "3e"
                + "02000000"
                + "07000000"
                + "d4c3b2a108000000"
                + "00"
                + "03000000"
                + "3ed83bbe"
                + "000000000000"
        );
        assert_eq!(hex(&f[3]), "43000000050 03ed83bbe6001".replace(' ', ""));
        assert_eq!(f[3].payload.len(), 4 + 8);
    }

    #[test]
    fn a_reply_is_reassembled_and_matched_by_handle_and_counter() {
        // The headset's reply with its own sequence numbers, an invented body of 9 bytes.
        let body = [0x05, 0x00, 0x01, 1, 2, 3, 4, 5, 6];
        let header = call_header(KIND_CALL, 9, HANDLE, 7, 0xbe3b_d83e, true);
        let frames = raw_frames(0x90, &header, &body).unwrap();
        let mut r = MessageReader::new();
        let mut got = None;
        for f in &frames {
            got = r.receive(f).or(got);
        }
        let reply = got.expect("a whole message").as_reply().expect("a reply");
        assert_eq!(
            (reply.handle, reply.counter, reply.method),
            (HANDLE, 7, 0xbe3b_d83e)
        );
        assert_eq!(reply.body, body);
        // The same message again is read again (the reader keeps no history).
        let again: Vec<_> = frames.iter().filter_map(|f| r.receive(f)).collect();
        assert_eq!(again.len(), 1);
    }

    #[test]
    fn a_call_is_not_a_reply_and_damage_costs_one_message() {
        let f = call_frames(0, HANDLE, 1, 5).unwrap();
        let mut r = MessageReader::new();
        let msgs: Vec<_> = f.iter().filter_map(|x| r.receive(x)).collect();
        assert_eq!(msgs.len(), 1);
        assert!(msgs[0].as_reply().is_none(), "flag byte not set");
        // A lost frame: announce, offer, then the next message's announce restarts cleanly.
        let a = call_frames(8, HANDLE, 2, 5).unwrap();
        let b = call_frames(12, HANDLE, 3, 5).unwrap();
        assert!(r.receive(&a[0]).is_none() && r.receive(&a[1]).is_none());
        let got: Vec<_> = b.iter().filter_map(|x| r.receive(x)).collect();
        assert_eq!(got.len(), 1);
        // Junk is ignored.
        let junk = Frame::new(0x10, RUNTIMEIPC, vec![0xff; 8]).unwrap();
        assert!(r.receive(&junk).is_none());
    }

    #[test]
    fn bad_messages_are_refused() {
        assert!(raw_frames(0, &[], &[1]).is_err());
        assert!(raw_frames(0, &[0; 6], &[1]).is_err());
        assert!(raw_frames(0, &[0; 8], &[]).is_err());
        assert!(raw_frames(u32::MAX - 2, &[0; 8], &[1]).is_err());
    }
}
