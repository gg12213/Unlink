//! Transport framing: `u8 class | u8 channel | u16le payload_words | payload`.
//!
//! The payload length is counted in 4-byte words, so a frame carries at most
//! 65535 words (262,140 bytes). Callers that need larger access units must
//! split them above this layer; the limit is enforced, never silently clipped.
//!
//! Status: layout verified against prototype captures. Frame class and channel
//! semantics beyond what [`crate::slice`] documents are not interpreted here.

use crate::ProtoError;

/// Size of the frame header in bytes.
pub const HEADER_SIZE: usize = 4;
/// Largest payload a single frame can carry, in bytes.
pub const MAX_PAYLOAD: usize = 0xffff * 4;

/// Decoded frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub class: u8,
    pub channel: u8,
    pub payload_words: u16,
}

impl FrameHeader {
    pub fn payload_len(self) -> usize {
        usize::from(self.payload_words) * 4
    }

    pub fn decode(bytes: [u8; HEADER_SIZE]) -> Self {
        Self {
            class: bytes[0],
            channel: bytes[1],
            payload_words: u16::from_le_bytes([bytes[2], bytes[3]]),
        }
    }

    pub fn encode(self) -> [u8; HEADER_SIZE] {
        let w = self.payload_words.to_le_bytes();
        [self.class, self.channel, w[0], w[1]]
    }
}

/// One complete transport frame.
#[derive(Clone, PartialEq, Eq)]
pub struct Frame {
    pub header: FrameHeader,
    pub payload: Vec<u8>,
}

// Payloads may contain media or key-adjacent data: Debug prints sizes only.
impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Frame")
            .field("class", &self.header.class)
            .field("channel", &self.header.channel)
            .field("payload_len", &self.payload.len())
            .finish()
    }
}

impl Frame {
    /// Build a frame, rejecting payloads that are unaligned or over the limit.
    pub fn new(class: u8, channel: u8, payload: Vec<u8>) -> Result<Self, ProtoError> {
        if payload.len() % 4 != 0 {
            return Err(ProtoError::UnalignedPayload { len: payload.len() });
        }
        if payload.len() > MAX_PAYLOAD {
            return Err(ProtoError::PayloadTooLarge {
                len: payload.len(),
                max: MAX_PAYLOAD,
            });
        }
        let payload_words = (payload.len() / 4) as u16; // bounded by MAX_PAYLOAD above
        Ok(Self {
            header: FrameHeader {
                class,
                channel,
                payload_words,
            },
            payload,
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_SIZE + self.payload.len());
        out.extend_from_slice(&self.header.encode());
        out.extend_from_slice(&self.payload);
        out
    }
}

/// Incremental decoder: feed arbitrary byte chunks (as a socket delivers them)
/// and pull out complete frames. Chunk boundaries never affect the result.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append received bytes.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Bytes buffered but not yet returned as a frame.
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// Return the next complete frame, or `None` if more bytes are needed.
    /// Every possible header is structurally valid, so this cannot fail.
    pub fn next_frame(&mut self) -> Option<Frame> {
        let header_bytes: [u8; HEADER_SIZE] = self.buf.get(..HEADER_SIZE)?.try_into().ok()?;
        let header = FrameHeader::decode(header_bytes);
        let total = HEADER_SIZE + header.payload_len();
        if self.buf.len() < total {
            return None;
        }
        let payload = self.buf[HEADER_SIZE..total].to_vec();
        self.buf.drain(..total);
        Some(Frame { header, payload })
    }

    /// Call when the peer closed the stream: a partial frame is an error.
    pub fn finish(&self) -> Result<(), ProtoError> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let needed = match self.buf.get(..HEADER_SIZE) {
            Some(h) => {
                HEADER_SIZE
                    + FrameHeader::decode(h.try_into().expect("slice is HEADER_SIZE")).payload_len()
            }
            None => HEADER_SIZE,
        };
        Err(ProtoError::Truncated {
            what: "frame",
            needed,
            have: self.buf.len(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_pins_layout() {
        let f = Frame::new(0x10, 0x0a, vec![1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        let bytes = f.encode();
        assert_eq!(bytes, [0x10, 0x0a, 0x02, 0x00, 1, 2, 3, 4, 5, 6, 7, 8]);
        let mut d = FrameDecoder::new();
        d.push(&bytes);
        assert_eq!(d.next_frame(), Some(f));
        assert_eq!(d.next_frame(), None);
        assert!(d.finish().is_ok());
    }

    #[test]
    fn rejects_unaligned_and_oversized_payloads() {
        assert_eq!(
            Frame::new(0, 0, vec![0; 6]).unwrap_err(),
            ProtoError::UnalignedPayload { len: 6 }
        );
        assert!(Frame::new(0, 0, vec![0; MAX_PAYLOAD]).is_ok());
        assert!(matches!(
            Frame::new(0, 0, vec![0; MAX_PAYLOAD + 4]),
            Err(ProtoError::PayloadTooLarge { .. })
        ));
    }

    #[test]
    fn max_payload_matches_documented_limit() {
        assert_eq!(MAX_PAYLOAD, 262_140);
    }

    #[test]
    fn decoding_is_independent_of_chunking() {
        let frames = [
            Frame::new(1, 2, vec![]).unwrap(),
            Frame::new(3, 4, vec![9; 12]).unwrap(),
            Frame::new(5, 6, vec![7; 4]).unwrap(),
        ];
        let stream: Vec<u8> = frames.iter().flat_map(Frame::encode).collect();
        for chunk in 1..=stream.len() {
            let mut d = FrameDecoder::new();
            let mut got = Vec::new();
            for piece in stream.chunks(chunk) {
                d.push(piece);
                while let Some(f) = d.next_frame() {
                    got.push(f);
                }
            }
            assert_eq!(got, frames, "chunk size {chunk}");
            assert!(d.finish().is_ok());
        }
    }

    #[test]
    fn partial_frame_at_eof_is_reported() {
        let mut d = FrameDecoder::new();
        d.push(&[0x10, 0x0a, 0x02, 0x00, 1, 2]);
        assert_eq!(d.next_frame(), None);
        assert_eq!(
            d.finish(),
            Err(ProtoError::Truncated {
                what: "frame",
                needed: 12,
                have: 6
            })
        );
        let mut d = FrameDecoder::new();
        d.push(&[0x10, 0x0a]);
        assert!(matches!(
            d.finish(),
            Err(ProtoError::Truncated { needed: 4, .. })
        ));
    }

    #[test]
    fn debug_does_not_print_payload() {
        let f = Frame::new(0, 0, vec![0xAB; 8]).unwrap();
        let s = format!("{f:?}");
        assert!(!s.contains("171") && !s.to_lowercase().contains("ab"));
    }
}
