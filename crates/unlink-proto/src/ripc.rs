//! Startup of the RUNTIMEIPC and AUDIOCONTROL topics on the raw streaming connection.
//!
//! Source: protocol notes 11 sections 36-40 (decoded from official captures and the headset
//! APK, then re-derived here field by field; no captured bytes are stored). Verification
//! status: round-trip and structure tests only. Whether a headset accepts this exchange is
//! unverified until a hardware run; the meaning of the negotiation words (the capability ids
//! `1` and `2`, the fixed `[0, 1, 8, size]` offer) and of the AUDIOCONTROL startup payloads is
//! unknown, and they are sent as observed.
//!
//! Each RUNTIMEIPC message travels as four frames on tag `0x1f`, each starting with a
//! per-topic little-endian sequence number: an announcement (`class 0x10`), an offer carrying
//! the body size (`0x10`), a raw header with a marker, version and kind (`0x10`), and the
//! body padded to four bytes (`0x18`).

use crate::error::ProtoError;
use crate::transport::Frame;

pub const AUDIOCONTROL: u8 = 0x1a;
pub const RUNTIMEIPC: u8 = 0x1f;

const CLASS_CONTROL: u8 = 0x10;
const CLASS_BODY: u8 = 0x18;
/// Marker word in the raw header of every message, both directions.
pub const MARKER: u32 = 0xff75_3234;
const VERSION: u16 = 2;
/// Message kinds: 1 = PC capabilities offer, 2 = headset's, 3 = PC's confirmation.
pub const KIND_PC_OFFER: u16 = 1;
pub const KIND_HEADSET_OFFER: u16 = 2;
pub const KIND_CONFIRM: u16 = 3;
/// The capability ids the PC offers. Meanings unknown (observed values).
pub const PC_CAPABILITY_IDS: [u32; 2] = [1, 2];
/// Transport name the PC announces.
pub const TRANSPORT_NAME: &[u8] = b"link";
const MAX_BODY: usize = 0xffff * 4 - 4;
/// Padding byte observed after a body that is not a multiple of four.
const PAD: u8 = 1;

/// The two AUDIOCONTROL frames the PC sends once at startup (observed values, meaning unknown).
pub fn audio_control_startup() -> [Frame; 2] {
    let first = [0u32, 0, 3];
    let second = [1u32, 0, 2, 0x0001_0001, 0, 0, 0];
    [first.as_slice(), second.as_slice()].map(|words| {
        let bytes = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        Frame::new(CLASS_CONTROL, AUDIOCONTROL, bytes).expect("aligned and small")
    })
}

/// The identity block both sides exchange: supported capability ids and an endpoint identity.
#[derive(Clone, PartialEq, Eq)]
pub struct Capabilities {
    pub ids: Vec<u32>,
    pub system_id: u64,
    pub process_id: u32,
    pub transport_name: Vec<u8>,
}

// The system id identifies this installation's session to the peer: keep it out of logs.
impl std::fmt::Debug for Capabilities {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Capabilities")
            .field("ids", &self.ids)
            .field("transport_name_len", &self.transport_name.len())
            .finish_non_exhaustive()
    }
}

impl Capabilities {
    /// The confirmation carries only ids; the endpoint identity stays empty.
    pub fn ids_only(ids: Vec<u32>) -> Self {
        Self {
            ids,
            system_id: 0,
            process_id: 0,
            transport_name: Vec::new(),
        }
    }

    pub fn identity(&self) -> (u64, u32, &[u8]) {
        (self.system_id, self.process_id, &self.transport_name)
    }

    /// Serialise: a doubled one-byte length, the id count and ids, system and process id, and a
    /// length-prefixed name. `None` if a list is too long for its one-byte length.
    pub fn encode(&self) -> Option<Vec<u8>> {
        let mut fields = vec![u8::try_from(self.ids.len()).ok()?];
        for id in &self.ids {
            fields.extend_from_slice(&id.to_le_bytes());
        }
        fields.extend_from_slice(&self.system_id.to_le_bytes());
        fields.extend_from_slice(&self.process_id.to_le_bytes());
        fields.push(u8::try_from(self.transport_name.len()).ok()?);
        fields.extend_from_slice(&self.transport_name);
        let doubled = u8::try_from(fields.len() * 2).ok()?;
        let mut out = vec![doubled];
        out.extend(fields);
        Some(out)
    }

    pub fn decode(body: &[u8]) -> Option<Self> {
        if body.len() < 15 || usize::from(body[0]) != 2 * (body.len() - 1) {
            return None;
        }
        let count = usize::from(body[1]);
        let identity = 2 + count * 4;
        let name_at = identity + 12;
        if name_at >= body.len() || body.len() != name_at + 1 + usize::from(body[name_at]) {
            return None;
        }
        let ids = body[2..identity]
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes(c.try_into().expect("4 bytes")))
            .collect();
        Some(Self {
            ids,
            system_id: u64::from_le_bytes(body[identity..identity + 8].try_into().expect("8")),
            process_id: u32::from_le_bytes(
                body[identity + 8..identity + 12].try_into().expect("4"),
            ),
            transport_name: body[name_at + 1..].to_vec(),
        })
    }
}

/// Capability ids both sides support. When both sides report the same endpoint identity (the
/// same process), id 2 is dropped, as the prototype observed.
pub fn negotiate(local: &Capabilities, peer: &Capabilities) -> Vec<u32> {
    let same = local.identity() == peer.identity();
    local
        .ids
        .iter()
        .copied()
        .filter(|id| peer.ids.contains(id) && !(same && *id == 2))
        .collect()
}

/// The four frames of one RUNTIMEIPC message whose first frame has topic sequence `sequence`.
/// The caller advances its sequence by four afterwards.
pub fn message_frames(sequence: u32, kind: u16, body: &[u8]) -> Result<[Frame; 4], ProtoError> {
    if body.is_empty() || body.len() > MAX_BODY || sequence > u32::MAX - 3 {
        return Err(ProtoError::Invalid {
            what: "RUNTIMEIPC message",
            detail: format!("body of {} bytes at sequence {sequence}", body.len()),
        });
    }
    let words = |w: &[u32]| -> Vec<u8> { w.iter().flat_map(|x| x.to_le_bytes()).collect() };
    let mut raw = sequence.wrapping_add(2).to_le_bytes().to_vec();
    raw.extend(MARKER.to_le_bytes());
    raw.extend(VERSION.to_le_bytes());
    raw.extend(kind.to_le_bytes());
    let mut padded = sequence.wrapping_add(3).to_le_bytes().to_vec();
    padded.extend_from_slice(body);
    padded.resize(padded.len().next_multiple_of(4), PAD);
    let size = body.len() as u32; // bounded by MAX_BODY above
    Ok([
        Frame::new(CLASS_CONTROL, RUNTIMEIPC, words(&[sequence, 0, 2]))?,
        Frame::new(
            CLASS_CONTROL,
            RUNTIMEIPC,
            words(&[sequence + 1, 0, 1, 8, size]),
        )?,
        Frame::new(CLASS_CONTROL, RUNTIMEIPC, raw)?,
        Frame::new(CLASS_BODY, RUNTIMEIPC, padded)?,
    ])
}

/// Follows the headset's RUNTIMEIPC startup message across frames. Feed it every frame on
/// tag `0x1f`; it yields the headset's capabilities once, when the body frame completes.
#[derive(Debug, Default)]
pub struct StartupReceiver {
    announced: bool,
    offered_size: Option<u32>,
    kind: Option<u16>,
    done: bool,
}

impl StartupReceiver {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_complete(&self) -> bool {
        self.done
    }

    pub fn receive(&mut self, frame: &Frame) -> Option<Capabilities> {
        if self.done || frame.header.channel != RUNTIMEIPC {
            return None;
        }
        let p = &frame.payload;
        let word = |i: usize| u32::from_le_bytes(p[i * 4..i * 4 + 4].try_into().expect("4 bytes"));
        match frame.header.class {
            CLASS_CONTROL if !self.announced => {
                // The announcement: sequence 0, segment 0, two words follow.
                self.announced = p.len() == 12 && (word(0), word(1), word(2)) == (0, 0, 2);
                None
            }
            CLASS_CONTROL if self.offered_size.is_none() => {
                if p.len() == 20 && (word(0), word(1), word(2), word(3)) == (1, 0, 1, 8) {
                    let size = word(4);
                    if (1..=MAX_BODY as u32).contains(&size) {
                        self.offered_size = Some(size);
                    }
                }
                None
            }
            CLASS_CONTROL if self.kind.is_none() => {
                if p.len() == 12 && (word(0), word(1)) == (2, MARKER) {
                    let version = u16::from_le_bytes([p[8], p[9]]);
                    let kind = u16::from_le_bytes([p[10], p[11]]);
                    if version == VERSION && kind == KIND_HEADSET_OFFER {
                        self.kind = Some(kind);
                    }
                }
                None
            }
            CLASS_BODY if self.kind.is_some() => {
                let size = self.offered_size? as usize;
                if p.len() != 4 + size.next_multiple_of(4) || word(0) != 3 {
                    return None;
                }
                let caps = Capabilities::decode(&p[4..4 + size])?;
                self.done = true;
                Some(caps)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pc() -> Capabilities {
        Capabilities {
            ids: PC_CAPABILITY_IDS.to_vec(),
            system_id: 0x1122_3344_5566_7788,
            process_id: 42,
            transport_name: TRANSPORT_NAME.to_vec(),
        }
    }

    #[test]
    fn capabilities_round_trip_and_reject_damage() {
        let c = pc();
        let bytes = c.encode().unwrap();
        // 1 count + 8 ids + 12 identity + 1 name len + 4 name = 26 fields, doubled.
        assert_eq!((bytes[0], bytes.len()), (52, 27));
        assert_eq!(Capabilities::decode(&bytes), Some(c));
        let mut bad = bytes.clone();
        bad[0] ^= 2;
        assert_eq!(Capabilities::decode(&bad), None);
        assert_eq!(Capabilities::decode(&bytes[..bytes.len() - 1]), None);
        assert_eq!(Capabilities::decode(&[]), None);
    }

    #[test]
    fn debug_hides_the_system_id() {
        let text = format!("{:?}", pc());
        assert!(
            !text.contains("1234")
                && !text.contains("0x1122")
                && !text.contains("1234605616436508552")
        );
    }

    #[test]
    fn message_has_four_frames_with_consecutive_sequences() {
        let body = pc().encode().unwrap(); // 27 bytes: padded to 28
        let f = message_frames(8, KIND_PC_OFFER, &body).unwrap();
        let classes: Vec<_> = f.iter().map(|x| x.header.class).collect();
        assert_eq!(classes, [0x10, 0x10, 0x10, 0x18]);
        assert!(f.iter().all(|x| x.header.channel == RUNTIMEIPC));
        let seq = |x: &Frame| u32::from_le_bytes(x.payload[..4].try_into().unwrap());
        assert_eq!(f.iter().map(seq).collect::<Vec<_>>(), [8, 9, 10, 11]);
        assert_eq!(f[1].payload.len(), 20);
        assert_eq!(
            u32::from_le_bytes(f[1].payload[16..20].try_into().unwrap()),
            27
        );
        assert_eq!(f[3].payload.len(), 4 + 28);
        assert_eq!(*f[3].payload.last().unwrap(), PAD);
        assert!(message_frames(0, 1, &[]).is_err());
        assert!(message_frames(u32::MAX - 2, 1, &body).is_err());
    }

    #[test]
    fn receiver_accepts_a_headset_startup_split_across_frames() {
        let theirs = Capabilities {
            ids: vec![1, 2],
            system_id: 77,
            process_id: 5,
            transport_name: b"link".to_vec(),
        };
        let frames = message_frames(0, KIND_HEADSET_OFFER, &theirs.encode().unwrap()).unwrap();
        let mut r = StartupReceiver::new();
        let results: Vec<_> = frames.iter().map(|f| r.receive(f)).collect();
        assert_eq!(results[..3], [None, None, None]);
        assert_eq!(results[3], Some(theirs));
        assert!(r.is_complete());
        assert_eq!(r.receive(&frames[3]), None, "only once");
    }

    #[test]
    fn receiver_ignores_the_wrong_kind_other_topics_and_bad_sizes() {
        let body = pc().encode().unwrap();
        let mut r = StartupReceiver::new();
        // A PC-kind (1) message is not a headset offer.
        for f in message_frames(0, KIND_PC_OFFER, &body).unwrap() {
            assert_eq!(r.receive(&f), None);
        }
        assert!(!r.is_complete());
        let mut r = StartupReceiver::new();
        let mut frames = message_frames(0, KIND_HEADSET_OFFER, &body).unwrap();
        frames[1].payload[16] = 99; // offered size disagrees with the body
        for f in &frames {
            assert_eq!(r.receive(f), None);
        }
        let other = Frame::new(0x10, 0x22, vec![0; 12]).unwrap();
        assert_eq!(StartupReceiver::new().receive(&other), None);
    }

    #[test]
    fn negotiation_intersects_and_drops_id_two_for_the_same_endpoint() {
        let local = pc();
        let mut peer = pc();
        peer.system_id = 1;
        assert_eq!(negotiate(&local, &peer), [1, 2]);
        assert_eq!(negotiate(&local, &pc()), [1]);
        peer.ids = vec![2];
        assert_eq!(negotiate(&local, &peer), [2]);
    }

    #[test]
    fn audio_control_startup_frames_are_aligned_control_frames() {
        let [a, b] = audio_control_startup();
        assert_eq!((a.payload.len(), b.payload.len()), (12, 28));
        assert!(a.header.channel == AUDIOCONTROL && b.header.class == 0x10);
    }
}
