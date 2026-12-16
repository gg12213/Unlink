//! Headset tracking topics: message reassembly and decoding.
//!
//! Source: the prototype's `stream_topics.py`, `head_pose.py` and `controller_inputs.py`
//! (protocol notes 11 §39 and 12). Verification: unit tests against messages built here, plus
//! the prototype's use against a headset; **not yet checked on hardware by this crate**.
//!
//! Topic `0x22` messages carry the head pose and controller poses; topic `0x23` messages carry
//! controller input state. Each message is two frames on the topic: a 12-byte header frame
//! (`seq u32`, `0 u32`, length in 8-byte units `u32`), then a frame holding `seq + 1` followed
//! by a bare Cap'n Proto segment (no segment table) of exactly that length.
//!
//! Wire values are reported as observed. The meaning of the unmapped press bits is unknown; in
//! particular the system ("Meta") button and the menu button are not established (the menu bit
//! `0x0010_0000` on the left controller is a candidate only).

use crate::capnp::{Message, StructReader};
use crate::error::ProtoError;
use crate::transport::Frame;

pub const POSE_TOPIC: u8 = 0x22;
pub const INPUT_TOPIC: u8 = 0x23;

/// Largest message accepted: a frame holds at most 65535 words including the sequence word.
const MAX_BODY: usize = 0xffff * 4 - 4;

/// Rebuilds topic messages from their two-frame form. One per topic.
#[derive(Debug, Default)]
pub struct Reassembler {
    expected: Option<(u32, usize)>,
}

impl Reassembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one frame of the topic. Returns the segment of a completed message. A frame that
    /// fits neither role resets the state, so a lost frame costs one message, not the stream.
    pub fn push(&mut self, frame: &Frame) -> Option<Vec<u8>> {
        let p = &frame.payload;
        if p.len() < 4 {
            self.expected = None;
            return None;
        }
        let seq = u32::from_le_bytes(p[0..4].try_into().expect("4 bytes"));
        if let Some((want_seq, want_len)) = self.expected.take() {
            if seq == want_seq && p.len() - 4 == want_len {
                return Some(p[4..].to_vec());
            }
        }
        if p.len() == 12 {
            let zero = u32::from_le_bytes(p[4..8].try_into().expect("4 bytes"));
            let units = u32::from_le_bytes(p[8..12].try_into().expect("4 bytes")) as usize;
            if zero == 0 && units > 0 && units * 8 <= MAX_BODY {
                self.expected = Some((seq.wrapping_add(1), units * 8));
            }
        }
        None
    }
}

/// A tracked pose as the headset reports it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pose {
    /// Unit quaternion, `x y z w`.
    pub orientation: [f32; 4],
    /// Metres, headset tracking space.
    pub position: [f32; 3],
    /// Headset clock, nanoseconds (subtract the session's clock offset for PC time).
    pub timestamp_ns: i64,
}

/// Poses from one topic-`0x22` message.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Poses {
    pub head: Option<Pose>,
    /// `(device, pose)` with device 0 = left, 1 = right.
    pub controllers: Vec<(u8, Pose)>,
    /// Per hand (left, right): the velocity the headset reports with the pose, as angular x y z
    /// (rad/s) then linear x y z (m/s), both in tracking space. These are the pose struct's first
    /// six floats; in an official-client capture they match the derivative of the poses (angular
    /// correlation 0.998+), while differencing the left controller's positions is far noisier.
    pub velocities: [Option<[f32; 6]>; 2],
}

fn velocity_from(s: StructReader<'_>) -> Option<[f32; 6]> {
    let v = [0, 4, 8, 12, 16, 20].map(|at| s.f32_at(at));
    v.iter()
        .all(|x| x.is_finite() && x.abs() < 200.0)
        .then_some(v)
}

fn pose_from(s: StructReader<'_>) -> Option<Pose> {
    if s.data_words() < 11 {
        return None;
    }
    let o = |i: usize| s.f32_at(48 + 4 * i);
    let orientation = [o(0), o(1), o(2), o(3)];
    let position = [s.f32_at(64), s.f32_at(68), s.f32_at(72)];
    let timestamp_ns = s.i64_at(80);
    if timestamp_ns <= 0 || !orientation.iter().chain(&position).all(|v| v.is_finite()) {
        return None;
    }
    let len = orientation.iter().map(|v| v * v).sum::<f32>().sqrt();
    if !(0.95..=1.05).contains(&len) {
        return None;
    }
    Some(Pose {
        orientation: orientation.map(|v| v / len),
        position,
        timestamp_ns,
    })
}

/// Decode a topic-`0x22` segment. Invalid poses are left out rather than guessed.
pub fn decode_poses(segment: &[u8]) -> Result<Poses, ProtoError> {
    let root = Message::from_segment(segment)?.root_bare()?;
    if root.data_words() < 18 || root.pointer_count() < 2 {
        return Err(ProtoError::Invalid {
            what: "pose message",
            detail: format!(
                "root has {} data and {} pointer words",
                root.data_words(),
                root.pointer_count()
            ),
        });
    }
    let head = root.struct_ptr(1)?.and_then(pose_from);
    let mut controllers = Vec::new();
    let mut velocities = [None; 2];
    if let Some(list) = root.struct_list_ptr(0)? {
        for entry in list {
            let device = entry.u32_at(0);
            if device > 1 || entry.data_words() < 1 {
                continue;
            }
            let Some(s) = entry.struct_ptr(0)? else {
                continue;
            };
            if let Some(pose) = pose_from(s) {
                controllers.push((device as u8, pose));
                velocities[device as usize] = velocity_from(s);
            }
        }
    }
    Ok(Poses {
        head,
        controllers,
        velocities,
    })
}

/// One controller's input state from topic `0x23`, as sent on the wire.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ControllerInput {
    /// 0 = left, 1 = right.
    pub device: u8,
    /// Press bits. Known: left X `0x100`, Y `0x200`, stick `0x400`; right A `1`, B `2`, stick
    /// `4`. Left `0x0010_0000` is a menu *candidate*. The rest are unmapped.
    pub pressed: u32,
    /// Touch bits (unmapped).
    pub touched: u32,
    /// Raw trigger and grip: 1.0 = released, 0.0 = fully pressed (see [`Self::trigger`]).
    pub trigger_raw: f32,
    pub grip_raw: f32,
    pub stick: [f32; 2],
}

impl ControllerInput {
    /// Trigger travel, 0 released to 1 fully pressed. The inversion is the prototype's observed
    /// behaviour, kept by its hardware-verified driver.
    pub fn trigger(&self) -> f32 {
        1.0 - self.trigger_raw
    }

    pub fn grip(&self) -> f32 {
        1.0 - self.grip_raw
    }
}

/// Decode a topic-`0x23` segment: at most one entry per hand is kept (the first).
pub fn decode_inputs(segment: &[u8]) -> Result<Vec<ControllerInput>, ProtoError> {
    let root = Message::from_segment(segment)?.root_bare()?;
    let mut out: Vec<ControllerInput> = Vec::new();
    let Some(list) = root.struct_list_ptr(0)? else {
        return Ok(out);
    };
    if list.len() > 16 {
        return Err(ProtoError::Invalid {
            what: "input message",
            detail: format!("{} entries", list.len()),
        });
    }
    for e in list {
        if e.data_words() < 8 {
            continue;
        }
        let device = e.u32_at(0) & 0xff;
        if device > 1 || out.iter().any(|i| u32::from(i.device) == device) {
            continue;
        }
        let finite = |v: f32| if v.is_finite() { v } else { 1.0 };
        out.push(ControllerInput {
            device: device as u8,
            pressed: e.u32_at(0x04),
            touched: e.u32_at(0x08),
            trigger_raw: finite(e.f32_at(0x0c)),
            grip_raw: finite(e.f32_at(0x10)),
            stick: [e.f32_at(0x14), e.f32_at(0x18)],
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(payload: Vec<u8>) -> Frame {
        Frame::new(0x10, POSE_TOPIC, payload).unwrap()
    }

    fn header(seq: u32, units: u32) -> Frame {
        let mut p = seq.to_le_bytes().to_vec();
        p.extend(0u32.to_le_bytes());
        p.extend(units.to_le_bytes());
        frame(p)
    }

    fn body(seq: u32, segment: &[u8]) -> Frame {
        let mut p = seq.to_le_bytes().to_vec();
        p.extend_from_slice(segment);
        frame(p)
    }

    #[test]
    fn two_frames_make_one_message_and_a_lost_header_costs_one_message() {
        let seg = vec![7u8; 32];
        let mut r = Reassembler::new();
        assert_eq!(r.push(&header(10, 4)), None);
        assert_eq!(r.push(&body(11, &seg)), Some(seg.clone()));
        // Body without its header (header lost) is ignored, and the next pair still works.
        assert_eq!(r.push(&body(13, &seg)), None);
        assert_eq!(r.push(&header(14, 4)), None);
        assert_eq!(r.push(&body(15, &seg)), Some(seg.clone()));
        // Wrong sequence or wrong length does not complete a message.
        assert_eq!(r.push(&header(20, 4)), None);
        assert_eq!(r.push(&body(99, &seg)), None);
        assert_eq!(r.push(&header(30, 4)), None);
        assert_eq!(r.push(&body(31, &seg[..24])), None);
    }

    #[test]
    fn a_nonzero_middle_word_or_zero_length_is_not_a_header() {
        let mut r = Reassembler::new();
        let mut p = 1u32.to_le_bytes().to_vec();
        p.extend(5u32.to_le_bytes());
        p.extend(4u32.to_le_bytes());
        assert_eq!(r.push(&frame(p)), None);
        assert_eq!(r.push(&header(1, 0)), None);
        assert_eq!(r.push(&body(2, &[0; 32])), None);
    }

    /// A pose struct (11 data words) laid into a hand-assembled segment is awkward with the
    /// builder, so the tests assemble words directly: root(1) + body.
    fn put(words: &mut [u64], at: usize, byte: usize, bytes: &[u8]) {
        let mut raw: Vec<u8> = words[at..].iter().flat_map(|w| w.to_le_bytes()).collect();
        raw[byte..byte + bytes.len()].copy_from_slice(bytes);
        for (i, c) in raw.chunks(8).enumerate() {
            words[at + i] = u64::from_le_bytes(c.try_into().unwrap());
        }
    }

    fn struct_ptr(offset: i64, data: u64, ptrs: u64) -> u64 {
        ((offset as u64) << 2) & 0xffff_ffff | data << 32 | ptrs << 48
    }

    fn pose_bytes(orientation: [f32; 4], position: [f32; 3], ts: i64) -> Vec<u8> {
        let mut b = vec![0u8; 88];
        for (i, v) in orientation.iter().enumerate() {
            b[48 + 4 * i..52 + 4 * i].copy_from_slice(&v.to_le_bytes());
        }
        for (i, v) in position.iter().enumerate() {
            b[64 + 4 * i..68 + 4 * i].copy_from_slice(&v.to_le_bytes());
        }
        b[80..88].copy_from_slice(&ts.to_le_bytes());
        b
    }

    /// Root(18 data, 2 ptr) with the head pose and a two-entry controller list.
    fn pose_segment(head: Vec<u8>, left: Vec<u8>) -> Vec<u8> {
        // words: 0 root ptr | 1..=18 root data | 19 ptr0 (list) | 20 ptr1 (head) |
        // 21..=31 head pose (11) | 32 list tag | 33..=34 entry0 (1 data+1 ptr) |
        // 35..=36 entry1 | 37..=47 left pose (11)
        let mut w = vec![0u64; 48];
        w[0] = struct_ptr(0, 18, 2);
        // ptr0 at word 19 -> tag at 32: offset 32-19-1 = 12; list = 1 tag + 4 words = 4 words
        w[19] = 1 | (12u64 << 2) | (7u64 << 32) | (4u64 << 35);
        w[20] = struct_ptr(0, 11, 0);
        w[32] = (2u64 << 2) | (1u64 << 32) | (1u64 << 48);
        // entry0: device 0, ptr -> left pose at 37 (ptr word is 34): offset 37-34-1 = 2
        w[33] = 0;
        w[34] = struct_ptr(2, 11, 0);
        // entry1: device 1, null pose
        w[35] = 1;
        w[36] = 0;
        put(&mut w, 21, 0, &head);
        put(&mut w, 37, 0, &left);
        w.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    #[test]
    fn head_and_controller_poses_decode_and_invalid_ones_are_dropped() {
        let q = [0.0, 0.0, 0.0, 1.0];
        let head = pose_bytes(q, [1.0, 2.0, 3.0], 5_000);
        let mut left = pose_bytes([0.0, 0.0, 0.0, 1.04], [0.5, 0.0, 0.0], 6_000);
        for (i, v) in [1.0f32, 2.0, 3.0, -0.5, 0.25, 0.75].iter().enumerate() {
            left[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
        }
        let p = decode_poses(&pose_segment(head, left)).unwrap();
        assert_eq!(p.head.unwrap().position, [1.0, 2.0, 3.0]);
        assert_eq!(p.head.unwrap().timestamp_ns, 5_000);
        assert_eq!(p.controllers.len(), 1, "the right entry has no pose");
        let (dev, pose) = p.controllers[0];
        assert_eq!(dev, 0);
        assert_eq!(pose.orientation, [0.0, 0.0, 0.0, 1.0], "normalised");
        assert_eq!(
            p.velocities,
            [Some([1.0, 2.0, 3.0, -0.5, 0.25, 0.75]), None]
        );

        let bad = pose_bytes([0.0, 0.0, 0.0, 3.0], [f32::NAN, 0.0, 0.0], 0);
        let p = decode_poses(&pose_segment(bad.clone(), bad)).unwrap();
        assert_eq!(p, Poses::default());
    }

    #[test]
    fn short_or_hostile_pose_messages_error_instead_of_panicking() {
        assert!(decode_poses(&[]).is_err());
        assert!(decode_poses(&[0; 8]).is_err());
        let mut seg = pose_segment(vec![0; 88], vec![0; 88]);
        seg.truncate(seg.len() - 16);
        let _ = decode_poses(&seg);
        for n in 0..seg.len() / 8 {
            let _ = decode_poses(&seg[..n * 8]);
            let _ = decode_inputs(&seg[..n * 8]);
        }
    }

    /// Root(2 data, 1 ptr) with a list of `entries` (8 data words each).
    fn input_segment(entries: &[(u32, u32, u32, f32, f32, f32, f32)]) -> Vec<u8> {
        let n = entries.len();
        let mut w = vec![0u64; 1 + 2 + 1 + 1 + 8 * n];
        w[0] = struct_ptr(0, 2, 1);
        // ptr0 at word 3, tag at word 4: offset 0; list words = 1 tag + 8n
        w[3] = 1 | (7u64 << 32) | (((8 * n) as u64) << 35);
        w[4] = ((n as u64) << 2) | (8u64 << 32);
        for (i, e) in entries.iter().enumerate() {
            let base = 5 + 8 * i;
            let mut b = vec![0u8; 64];
            b[0..4].copy_from_slice(&e.0.to_le_bytes());
            b[4..8].copy_from_slice(&e.1.to_le_bytes());
            b[8..12].copy_from_slice(&e.2.to_le_bytes());
            for (k, v) in [e.3, e.4, e.5, e.6].iter().enumerate() {
                b[12 + 4 * k..16 + 4 * k].copy_from_slice(&v.to_le_bytes());
            }
            put(&mut w, base, 0, &b);
        }
        w.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    #[test]
    fn inputs_decode_with_inverted_trigger_and_grip() {
        let seg = input_segment(&[
            (0, 0x100 | 0x0010_0000, 8, 1.0, 0.25, -0.5, 0.75),
            (1, 1, 0, 0.0, 1.0, 0.0, 0.0),
            (1, 2, 0, 0.0, 1.0, 0.0, 0.0), // duplicate hand ignored
        ]);
        let v = decode_inputs(&seg).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(
            (v[0].device, v[0].pressed, v[0].touched),
            (0, 0x0010_0100, 8)
        );
        assert_eq!((v[0].trigger(), v[0].grip()), (0.0, 0.75));
        assert_eq!(v[0].stick, [-0.5, 0.75]);
        assert_eq!((v[1].device, v[1].pressed, v[1].trigger()), (1, 1, 1.0));
    }

    #[test]
    fn a_null_input_list_is_empty_and_non_finite_analogs_read_as_released() {
        let mut w = [0u64; 4];
        w[0] = struct_ptr(0, 2, 1);
        let seg: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
        assert!(decode_inputs(&seg).unwrap().is_empty());
        let seg = input_segment(&[(0, 0, 0, f32::NAN, f32::INFINITY, 0.0, 0.0)]);
        let v = decode_inputs(&seg).unwrap();
        assert_eq!((v[0].trigger(), v[0].grip()), (0.0, 0.0));
    }
}
