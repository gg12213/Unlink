//! Error type shared by all protocol codecs.

use thiserror::Error;

/// A malformed or unsupported wire message. Variants carry sizes and field
/// names only, never payload bytes, so they are safe to log.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProtoError {
    #[error("payload length {len} is not a multiple of 4 bytes")]
    UnalignedPayload { len: usize },
    #[error("payload of {len} bytes exceeds the {max}-byte frame limit")]
    PayloadTooLarge { len: usize, max: usize },
    #[error("truncated {what}: need {needed} bytes, have {have}")]
    Truncated {
        what: &'static str,
        needed: usize,
        have: usize,
    },
    #[error("unsupported {what}: {detail}")]
    Unsupported { what: &'static str, detail: String },
    #[error("invalid {what}: {detail}")]
    Invalid { what: &'static str, detail: String },
    #[error("authentication failed")]
    AuthenticationFailed,
    #[error("key must be {expected} bytes, got {got}")]
    BadKeyLength { expected: usize, got: usize },
}
