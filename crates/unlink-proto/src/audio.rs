//! Audio topic (`0x06`) messages.
//!
//! Source: protocol note 13 and the prototype's `audio_probe.py`. Verification: byte layout
//! unit-tested here; the prototype's 440 Hz tone was heard on a Quest 3 (one run), and playback
//! mode, negotiation, clock conversion and latency are otherwise unverified. Microphone decoding
//! follows the capture analysis in note 13 (mono signed 16-bit, 960-byte buffers) and has not
//! been exercised against a live headset by this crate.
//!
//! Each message is two frames on the topic: a 12-byte prefix (`seq u32`, `0 u32`, segment
//! length in 8-byte words `u32`), then `seq + 1` followed by a bare Cap'n Proto segment whose
//! root has one data word (a clock timestamp, ns) and one byte-list pointer (the samples).

use crate::error::ProtoError;
use crate::transport::Frame;

pub const CHANNEL: u8 = 0x06;
/// Playback block: 10 ms of 48 kHz stereo `f32`.
pub const BLOCK_FRAMES: usize = 480;
pub const BLOCK_BYTES: usize = BLOCK_FRAMES * 2 * 4;
pub const SAMPLE_RATE: u32 = 48_000;

fn invalid(detail: impl Into<String>) -> ProtoError {
    ProtoError::Invalid {
        what: "audio message",
        detail: detail.into(),
    }
}

/// The segment for one playback block (3840 bytes of interleaved stereo `f32`).
fn segment(timestamp_ns: u64, samples: &[u8]) -> Vec<u8> {
    let mut s = Vec::with_capacity(24 + samples.len());
    s.extend(((1u64 << 48) | (1u64 << 32)).to_le_bytes()); // root: 1 data word, 1 pointer
    s.extend(timestamp_ns.to_le_bytes());
    s.extend((1u64 | (2u64 << 32) | ((samples.len() as u64) << 35)).to_le_bytes()); // byte list
    s.extend_from_slice(samples);
    s
}

/// The two frames of one playback message; `sequence` and `sequence + 1` are consumed.
pub fn playback_frames(
    sequence: u32,
    timestamp_ns: u64,
    samples: &[u8],
) -> Result<[Frame; 2], ProtoError> {
    if samples.len() != BLOCK_BYTES {
        return Err(invalid(format!(
            "{} sample bytes, expected {BLOCK_BYTES}",
            samples.len()
        )));
    }
    let seg = segment(timestamp_ns, samples);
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

/// One 10 ms block of a sine tone starting at sample index `first`, stereo `f32`.
pub fn tone_block(first: u64, hz: f32, amplitude: f32) -> Vec<u8> {
    let mut out = Vec::with_capacity(BLOCK_BYTES);
    for i in 0..BLOCK_FRAMES as u64 {
        let t = ((first + i) % u64::from(SAMPLE_RATE)) as f32 / SAMPLE_RATE as f32;
        let v = amplitude * (2.0 * std::f32::consts::PI * hz * t).sin();
        out.extend(v.to_le_bytes());
        out.extend(v.to_le_bytes());
    }
    out
}

/// A decoded message: the clock timestamp and the sample bytes.
pub fn decode(segment: &[u8]) -> Result<(u64, &[u8]), ProtoError> {
    if segment.len() < 24 || segment.len() % 8 != 0 {
        return Err(invalid("segment too short"));
    }
    let word = |i: usize| u64::from_le_bytes(segment[i * 8..i * 8 + 8].try_into().expect("8"));
    let root = word(0);
    if root & 3 != 0 || (root >> 32) & 0xffff < 1 || root >> 48 < 1 || (root as u32) >> 2 != 0 {
        return Err(invalid("unexpected root"));
    }
    let list = word(2);
    if list & 3 != 1 || (list >> 32) & 7 != 2 || (list as u32) >> 2 != 0 {
        return Err(invalid("samples are not a byte list"));
    }
    let len = (list >> 35) as usize;
    segment
        .get(24..24usize.saturating_add(len))
        .map(|s| (word(1), s))
        .ok_or_else(|| invalid("sample list extends past the segment"))
}

/// Peak absolute value of little-endian signed 16-bit samples (the microphone format).
pub fn peak_i16(samples: &[u8]) -> u16 {
    samples
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs())
        .max()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tracking::Reassembler;

    #[test]
    fn a_playback_message_has_the_observed_envelope_and_round_trips() {
        let samples = tone_block(0, 440.0, 0.05);
        assert_eq!(samples.len(), 3840);
        let [prefix, body] = playback_frames(10, 123_456, &samples).unwrap();
        assert_eq!((prefix.header.class, prefix.header.channel), (0x10, 6));
        assert_eq!(prefix.payload.len(), 12);
        let words = u32::from_le_bytes(prefix.payload[8..12].try_into().unwrap());
        assert_eq!(words, 483, "the length the official capture shows");
        assert_eq!(body.payload.len(), 4 + 483 * 8);
        assert_eq!(&body.payload[..4], &11u32.to_le_bytes());
        let mut r = Reassembler::new();
        assert_eq!(r.push(&prefix), None);
        let seg = r.push(&body).expect("reassembled");
        let (ts, bytes) = decode(&seg).unwrap();
        assert_eq!((ts, bytes), (123_456, samples.as_slice()));
    }

    #[test]
    fn wrong_sample_sizes_and_hostile_segments_are_errors() {
        assert!(playback_frames(0, 0, &[0; 100]).is_err());
        assert!(decode(&[]).is_err());
        assert!(decode(&[0; 24]).is_err());
        let mut s = segment(1, &[0; 960]);
        assert_eq!(decode(&s).unwrap().1.len(), 960);
        s.truncate(s.len() - 8);
        assert!(decode(&s).is_err(), "list longer than the segment");
        for n in 0..s.len() {
            let _ = decode(&s[..n]);
        }
    }

    #[test]
    fn the_tone_is_continuous_across_blocks_and_quiet() {
        let a = tone_block(0, 440.0, 0.05);
        let b = tone_block(480, 440.0, 0.05);
        let f =
            |blk: &[u8], i: usize| f32::from_le_bytes(blk[i * 8..i * 8 + 4].try_into().unwrap());
        let whole: Vec<f32> = (0..480)
            .map(|i| f(&a, i))
            .chain((0..480).map(|i| f(&b, i)))
            .collect();
        let w = 2.0 * std::f32::consts::PI * 440.0 / 48_000.0;
        for (i, v) in whole.iter().enumerate() {
            assert!((v - 0.05 * (w * i as f32).sin()).abs() < 1e-3, "sample {i}");
        }
        assert!(whole.iter().all(|v| v.abs() <= 0.0501));
    }

    #[test]
    fn microphone_peak_reads_signed_samples() {
        let mut s = Vec::new();
        for v in [0i16, -1605, 1615, 7] {
            s.extend(v.to_le_bytes());
        }
        assert_eq!(peak_i16(&s), 1615);
        assert_eq!(peak_i16(&[]), 0);
        assert_eq!(peak_i16(&i16::MIN.to_le_bytes()), 32768);
    }
}
