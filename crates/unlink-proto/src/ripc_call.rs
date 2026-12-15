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

/// The fields of a 32-byte raw header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeaderView {
    pub kind: u32,
    pub handle: u64,
    pub counter: u32,
    pub method: u32,
    /// The headset sets byte 27 on its answers.
    pub is_reply: bool,
}

impl Message {
    /// The raw header's fields, if it is a 32-byte header whose size field matches the body.
    pub fn view(&self) -> Option<HeaderView> {
        let h = &self.header;
        if h.len() != CALL_HEADER || h[0] != CALL_LENGTH_BYTE || h[17] != 0 {
            return None;
        }
        let u32_at = |i: usize| u32::from_le_bytes(h[i..i + 4].try_into().expect("4 bytes"));
        if u32_at(5) as usize != self.body.len() {
            return None;
        }
        Some(HeaderView {
            kind: u32_at(1),
            handle: u64::from_le_bytes(h[9..17].try_into().expect("8 bytes")),
            counter: u32_at(18),
            method: u32_at(22),
            is_reply: h[27] == 1,
        })
    }

    /// This message as the answer to a call, if its header says so.
    pub fn as_reply(&self) -> Option<Reply> {
        let v = self.view()?;
        (v.kind == KIND_CALL && v.is_reply).then(|| Reply {
            handle: v.handle,
            counter: v.counter,
            method: v.method,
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

// ---------------------------------------------------------------------------------------------
// The start burst and the boundary request (note 12, fifth pass).
// ---------------------------------------------------------------------------------------------

const KIND_LOOKUP: u32 = 1;
const KIND_BIND: u32 = 4;
const KIND_STAMP: u32 = 0x11;
/// The method that returns the play-area boundary.
pub const METHOD_BOUNDARY: u32 = 0xbe3b_d83e;
/// The stamp header's field at offset 22, constant within a session (meaning unknown).
const STAMP_FIELD: u32 = 0x0005_03a8;
/// The high half of the handles: the pattern of the newest plugin build seen.
const HANDLE_N: u32 = 8;

fn record(out: &mut Vec<u8>, tag: [u8; 4], value: &[u8]) {
    out.extend((value.len() as u32).to_le_bytes());
    out.extend(tag);
    out.extend(value);
}

fn string(s: &str) -> Vec<u8> {
    let mut v = (s.len() as u32).to_le_bytes().to_vec();
    v.extend(s.as_bytes());
    v
}

/// Body of the bind message: the two service names, then the terminator (95 bytes).
pub fn bind_body() -> Vec<u8> {
    let mut b = Vec::new();
    record(
        &mut b,
        [0x28, 0x9f, 0x04, 0xc1],
        &string("com.oculus.systemdriver"),
    );
    record(
        &mut b,
        [0x00, 0xde, 0xfe, 0x74],
        &string("com.oculus.vrruntimeservice.VrRuntimeService"),
    );
    b.extend([0, 0, 0, 0]);
    b
}

/// Body of both lookups (244 bytes). Records 5 to 11 are opaque constants sent as observed.
pub fn lookup_body() -> Vec<u8> {
    let u32s = |w: &[u32]| -> Vec<u8> { w.iter().flat_map(|x| x.to_le_bytes()).collect() };
    let mut b = Vec::new();
    record(
        &mut b,
        [0x28, 0x9f, 0x04, 0xc1],
        &string("com.oculus.systemdriver"),
    );
    record(
        &mut b,
        [0xfb, 0x18, 0x63, 0x6a],
        &string("com.oculus.vrruntimeservice"),
    );
    record(
        &mut b,
        [0xf3, 0x44, 0x77, 0x98],
        &string("RuntimeServiceServer"),
    );
    record(&mut b, [0xe9, 0xfe, 0xcb, 0x69], &string("link"));
    record(&mut b, [0xed, 0x62, 0x71, 0x7f], &u32s(&[15]));
    record(&mut b, [0xdb, 0x63, 0x69, 0x31], &u32s(&[0]));
    record(&mut b, [0x1b, 0x12, 0x40, 0x72], &[0]);
    record(&mut b, [0x02, 0xbc, 0x41, 0xe7], &u32s(&[5]));
    record(&mut b, [0xac, 0x0f, 0x0a, 0x47], &u32s(&[0]));
    record(&mut b, [0xd0, 0xfd, 0xb0, 0xe5], &u32s(&[0x10, 5, 0, 1, 1]));
    let mut last = u32s(&[0x15]);
    last.extend([
        0x01, 0x03, 0xd7, 0xad, 0x93, 0xec, 0x19, 0xad, 0xb5, 0x02, 0x00, 0x01,
    ]);
    last.extend(u32s(&[8, 0]));
    last.push(0);
    record(&mut b, [0x20, 0xf4, 0x67, 0x8a], &last);
    b.extend([0, 0, 0, 0]);
    b
}

/// Body of a kind-17 stamp: constant bytes and a nanosecond clock value (15 bytes).
pub fn stamp_body(timestamp_ns: i64) -> Vec<u8> {
    let mut b = vec![0x24, 0x00, 0x4e, 0xc1, 0x3f, 0xbd, 0x10];
    b.extend(timestamp_ns.to_le_bytes());
    b
}

/// How the exchange ended.
#[derive(Debug, Clone, PartialEq)]
pub enum FloorOutcome {
    Found(crate::boundary::Boundary),
    /// The boundary reply did not parse; the text says what it looked like (no point data).
    BadReply(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Idle,
    AwaitRoot,
    AwaitSession,
    AwaitBoundary,
    Done,
}

/// Sans-IO exchange that asks the headset for its play-area boundary: bind and lookup #1, then
/// lookup #2 once the root table arrives, then a stamp and the boundary call once the session
/// table arrives. Handles are made from the two random words given at construction.
#[derive(Debug)]
pub struct FloorExchange {
    bind: u64,
    root: u64,
    session: u64,
    counter: u32,
    step: Step,
}

impl FloorExchange {
    /// `bind_low` and `session_low` should be random per session.
    pub fn new(bind_low: u32, session_low: u32) -> Self {
        let handle = |low: u32, high: u32| u64::from(low) | (u64::from(high) << 32);
        Self {
            bind: handle(bind_low, HANDLE_N - 1),
            root: handle(0xf000_0000 | HANDLE_N, HANDLE_N),
            session: handle(session_low, HANDLE_N),
            counter: 1,
            step: Step::Idle,
        }
    }

    pub fn is_done(&self) -> bool {
        self.step == Step::Done
    }

    pub fn is_started(&self) -> bool {
        self.step != Step::Idle
    }

    fn emit(
        out: &mut Vec<u8>,
        seq: &mut u32,
        header: &[u8],
        body: &[u8],
    ) -> Result<(), ProtoError> {
        for f in raw_frames(*seq, header, body)? {
            out.extend(f.encode());
        }
        *seq += 4;
        Ok(())
    }

    /// The bind and the first lookup, to send when the exchange starts.
    pub fn begin(&mut self, seq: &mut u32) -> Result<Vec<u8>, ProtoError> {
        let mut out = Vec::new();
        let b = bind_body();
        let h = call_header(KIND_BIND, b.len() as u32, self.bind, 0, 0, false);
        Self::emit(&mut out, seq, &h, &b)?;
        let l = lookup_body();
        let h = call_header(
            KIND_LOOKUP,
            l.len() as u32,
            self.root,
            self.counter,
            0,
            false,
        );
        Self::emit(&mut out, seq, &h, &l)?;
        self.step = Step::AwaitRoot;
        Ok(out)
    }

    /// Feed a message from the headset. Returns bytes to send and, at the end, the outcome.
    pub fn on_message(
        &mut self,
        msg: &Message,
        stamp_ns: i64,
        seq: &mut u32,
    ) -> Result<(Vec<u8>, Option<FloorOutcome>), ProtoError> {
        let mut out = Vec::new();
        let Some(v) = msg.view().filter(|v| v.is_reply) else {
            return Ok((out, None));
        };
        match self.step {
            Step::AwaitRoot if v.kind == KIND_LOOKUP && v.handle == self.root => {
                let l = lookup_body();
                let h = call_header(
                    KIND_LOOKUP,
                    l.len() as u32,
                    self.session,
                    self.counter + 1,
                    0,
                    false,
                );
                Self::emit(&mut out, seq, &h, &l)?;
                self.step = Step::AwaitSession;
            }
            Step::AwaitSession
                if v.kind == KIND_LOOKUP
                    && v.handle == self.session
                    && v.counter == self.counter + 1 =>
            {
                let s = stamp_body(stamp_ns);
                let h = call_header(
                    KIND_STAMP,
                    s.len() as u32,
                    self.session,
                    0,
                    STAMP_FIELD,
                    false,
                );
                Self::emit(&mut out, seq, &h, &s)?;
                let call = no_argument_body(METHOD_BOUNDARY);
                let h = call_header(
                    KIND_CALL,
                    call.len() as u32,
                    self.session,
                    self.counter + 2,
                    METHOD_BOUNDARY,
                    false,
                );
                Self::emit(&mut out, seq, &h, &call)?;
                self.step = Step::AwaitBoundary;
            }
            Step::AwaitBoundary
                if v.kind == KIND_CALL
                    && v.handle == self.session
                    && v.counter == self.counter + 2
                    && v.method == METHOD_BOUNDARY =>
            {
                self.step = Step::Done;
                let outcome = match crate::boundary::parse_boundary(&msg.body) {
                    Ok(b) => FloorOutcome::Found(b),
                    Err(e) => FloorOutcome::BadReply(format!(
                        "{}; {e}",
                        crate::boundary::describe(&msg.body)
                    )),
                };
                return Ok((out, Some(outcome)));
            }
            _ => {}
        }
        Ok((out, None))
    }
}

#[cfg(test)]
mod burst_tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    const LOOKUP_HEX: &str = "1b000000289f04c117000000636f6d2e6f63756c75732e73797374656d647269766572\
1f000000fb18636a1b000000636f6d2e6f63756c75732e767272756e74696d6573657276696365\
18000000f3447798140000005 2756e74696d6553657276696365536572766572\
08000000e9fecb69040000006c696e6b\
04000000ed62717f0f000000\
04000000db63693100000000\
010000001b12407200\
04000000 02bc41e705000000\
04000000ac0f0a4700000000\
14000000d0fdb0e51000000005000000000000000100000001000000\
19000000 20f4678a150000000103d7ad93ec19adb5020001080000000000000000\
00000000";

    #[test]
    fn bodies_match_the_documented_bytes() {
        assert_eq!(bind_body().len(), 95);
        assert_eq!(lookup_body().len(), 244);
        assert_eq!(
            hex(&lookup_body()),
            LOOKUP_HEX.replace([' ', '\n', '\\'], "")
        );
        assert_eq!(
            hex(&stamp_body(-1_000_000_000)),
            "24004ec13fbd10003665c4ffffffff"
        );
    }

    #[test]
    fn the_bind_matches_the_worked_example() {
        let mut x = FloorExchange::new(0x1122_3344, 0x5a6b_7c8d);
        // The documented example uses bind low 0x11223344 with high 8; ours is N-1 = 7.
        let mut seq = 8;
        let wire = x.begin(&mut seq).unwrap();
        assert_eq!(seq, 16);
        let h = hex(&wire);
        // Frame B and C of the bind, then lookup #1's header with the root handle.
        assert!(
            h.contains(
                "101f050009000000000000000100000020000000 5f000000"
                    .replace(' ', "")
                    .as_str()
            )
        );
        assert!(h.contains(&format!("3e04000000{}", "5f000000")));
        assert!(
            h.contains(
                "3e01000000f4000000080000f008000000 00 01000000 00000000 000000000000"
                    .replace(' ', "")
                    .as_str()
            )
        );
    }

    fn reply(
        handle: u64,
        kind: u32,
        counter: u32,
        method: u32,
        body: &[u8],
        seq: u32,
    ) -> Vec<Frame> {
        let mut h = call_header(kind, body.len() as u32, handle, counter, method, true);
        h[27] = 1;
        raw_frames(seq, &h, body).unwrap().to_vec()
    }

    #[test]
    fn the_exchange_follows_the_observed_order_and_returns_the_floor() {
        let mut x = FloorExchange::new(1, 0x5a6b_7c8d);
        let mut seq = 8;
        x.begin(&mut seq).unwrap();
        let session = 0x5a6b_7c8d | (8u64 << 32);
        let root = 0xf000_0008u64 | (8u64 << 32);
        let mut rd = MessageReader::new();
        let mut feed = |frames: Vec<Frame>| -> Message {
            frames.iter().filter_map(|f| rd.receive(f)).last().unwrap()
        };
        // An unrelated reply does nothing.
        let other = feed(reply(session, 1, 9, 0, &[1, 2, 3, 4], 0x20));
        assert!(x.on_message(&other, 0, &mut seq).unwrap().0.is_empty());
        // The root table arrives: lookup #2 goes out.
        let m = feed(reply(root, 1, 1, 0, &[0; 8], 0x24));
        let (out, done) = x.on_message(&m, 0, &mut seq).unwrap();
        assert!(!out.is_empty() && done.is_none());
        assert_eq!(seq, 20);
        // The session table: a stamp and the call.
        let m = feed(reply(session, 1, 2, 0, &[0; 8], 0x28));
        let (out, done) = x.on_message(&m, -5, &mut seq).unwrap();
        assert!(!out.is_empty() && done.is_none());
        assert_eq!(seq, 28);
        // The boundary answer.
        let mut body = vec![0x05, 0x00, 0x01, 1, 2, 3, 4, 0x86, 0x02, 0x19, 0x00];
        for i in 0..5 {
            for v in [i as f32, -0.9f32, 1.0] {
                body.extend(v.to_le_bytes());
            }
        }
        body.push(1);
        let m = feed(reply(session, 2, 3, METHOD_BOUNDARY, &body, 0x30));
        let (_, done) = x.on_message(&m, 0, &mut seq).unwrap();
        assert!(matches!(done, Some(FloorOutcome::Found(b)) if b.floor_y == -0.9 && b.points == 5));
        assert!(x.is_done());
    }
}
