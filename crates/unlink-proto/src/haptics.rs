//! Haptics topic (`0x07`): simple controller vibration messages.
//!
//! Source: the prototype's `haptic_wire.py` and protocol note 12 (RemoteHeadset serializer at
//! `0x2f5d40`, the headset's receiver at `0x22f690`). Verification: byte layout unit-tested
//! here; the prototype's events made both controllers vibrate on one Quest 3 (a 0.6 s, 120 Hz,
//! 0.8 amplitude event). Not verified: other frequencies, the unit of the first scalar (the
//! headset's playback ignores it), the clock the timestamp is read against, and legacy pulses.
//!
//! One message is two frames on the topic: a 12-byte prefix (`seq u32`, `0 u32`, segment length
//! in words `u32`), then `seq + 1` followed by a bare Cap'n Proto segment: a root pointer to a
//! struct with 3 data words and 1 pointer (null here). Data: timestamp ns `u64` at 0, device
//! `u16` at 8 (1 left, 2 right), a simple/buffered discriminator `u16` at 10 (0 = simple),
//! first scalar `f32` at 12 (the PC sends SteamVR's frequency), amplitude `f32` at 16.

use crate::error::ProtoError;
use crate::transport::Frame;

pub const CHANNEL: u8 = 0x07;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hand {
    Left,
    Right,
}

impl Hand {
    fn code(self) -> u16 {
        match self {
            Hand::Left => 1,
            Hand::Right => 2,
        }
    }
}

fn invalid(detail: impl Into<String>) -> ProtoError {
    ProtoError::Invalid {
        what: "haptic message",
        detail: detail.into(),
    }
}

/// The 40-byte segment of a simple haptic message.
pub fn simple_segment(
    timestamp_ns: u64,
    hand: Hand,
    frequency: f32,
    amplitude: f32,
) -> Result<Vec<u8>, ProtoError> {
    if !frequency.is_finite() || frequency < 0.0 {
        return Err(invalid("frequency must be finite and not negative"));
    }
    if !amplitude.is_finite() || !(0.0..=1.0).contains(&amplitude) {
        return Err(invalid("amplitude must be between 0 and 1"));
    }
    let mut s = Vec::with_capacity(40);
    s.extend(((1u64 << 48) | (3u64 << 32)).to_le_bytes()); // root: 3 data words, 1 pointer
    s.extend(timestamp_ns.to_le_bytes());
    s.extend(hand.code().to_le_bytes());
    s.extend(0u16.to_le_bytes()); // simple
    s.extend(frequency.to_le_bytes());
    s.extend(amplitude.to_le_bytes());
    s.extend(0u32.to_le_bytes());
    s.extend(0u64.to_le_bytes()); // null pointer
    Ok(s)
}

/// The two frames of one simple haptic message; `sequence` and `sequence + 1` are consumed.
pub fn simple_frames(
    sequence: u32,
    timestamp_ns: u64,
    hand: Hand,
    frequency: f32,
    amplitude: f32,
) -> Result<[Frame; 2], ProtoError> {
    let seg = simple_segment(timestamp_ns, hand, frequency, amplitude)?;
    let mut prefix = sequence.to_le_bytes().to_vec();
    prefix.extend(0u32.to_le_bytes());
    prefix.extend(((seg.len() / 8) as u32).to_le_bytes());
    let mut body = sequence.wrapping_add(1).to_le_bytes().to_vec();
    body.extend(seg);
    Ok([
        Frame::new(0x10, CHANNEL, prefix)?,
        Frame::new(0x10, CHANNEL, body)?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_segment_has_the_documented_layout() {
        let s = simple_segment(0x0102_0304_0506_0708, Hand::Right, 120.0, 0.5).unwrap();
        assert_eq!(s.len(), 40);
        assert_eq!(
            &s[..8],
            &[0, 0, 0, 0, 3, 0, 1, 0],
            "3 data words, 1 pointer"
        );
        assert_eq!(&s[8..16], &0x0102_0304_0506_0708u64.to_le_bytes());
        assert_eq!(&s[16..18], &[2, 0], "right hand");
        assert_eq!(&s[18..20], &[0, 0], "simple");
        assert_eq!(&s[20..24], &120.0f32.to_le_bytes());
        assert_eq!(&s[24..28], &0.5f32.to_le_bytes());
        assert!(s[28..].iter().all(|b| *b == 0));
    }

    #[test]
    fn frames_carry_a_prefix_then_the_segment() {
        let [a, b] = simple_frames(7, 99, Hand::Left, 0.0, 0.0).unwrap();
        assert_eq!(
            (a.header.class, a.header.channel, b.header.channel),
            (0x10, CHANNEL, CHANNEL)
        );
        assert_eq!(a.payload, vec![7, 0, 0, 0, 0, 0, 0, 0, 5, 0, 0, 0]);
        assert_eq!(&b.payload[..4], &[8, 0, 0, 0]);
        assert_eq!(b.payload.len(), 44);
        assert_eq!(&b.payload[12..20], &99u64.to_le_bytes());
        assert_eq!(&b.payload[20..22], &[1, 0], "left hand");
    }

    #[test]
    fn out_of_range_values_are_errors() {
        assert!(simple_segment(0, Hand::Left, 100.0, 1.5).is_err());
        assert!(simple_segment(0, Hand::Left, 100.0, -0.1).is_err());
        assert!(simple_segment(0, Hand::Left, f32::NAN, 0.5).is_err());
        assert!(simple_segment(0, Hand::Left, -1.0, 0.5).is_err());
        assert!(simple_segment(0, Hand::Left, 100.0, f32::NAN).is_err());
    }
}
