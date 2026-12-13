//! Six-digit confirmation code (protocol note 11, section 10.4).
//!
//! `code = u32le(SHA256(client_fp || server_fp || (client_value XOR server_value))[0..4]) % 1_000_000`
//!
//! Status: the formula is verified-by-analysis; the headset-side agreement has
//! not been re-tested against this implementation, so a live pairing run is
//! still needed. The code is a short-lived secret: it may be shown for user
//! confirmation but is never `Debug`/`Display`-formatted into logs by accident.

use sha2::{Digest, Sha256};

use crate::ProtoError;

/// Length in bytes of each pairing value.
pub const VALUE_LEN: usize = 64;

/// A confirmation code. Printing requires an explicit [`ConfirmationCode::reveal`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ConfirmationCode(u32);

impl ConfirmationCode {
    pub fn compute(
        client_fingerprint: &[u8],
        server_fingerprint: &[u8],
        client_value: &[u8],
        server_value: &[u8],
    ) -> Result<Self, ProtoError> {
        if client_value.len() != VALUE_LEN || server_value.len() != VALUE_LEN {
            return Err(ProtoError::Invalid {
                what: "pairing value",
                detail: format!(
                    "expected {VALUE_LEN} bytes each, got {} and {}",
                    client_value.len(),
                    server_value.len()
                ),
            });
        }
        let mut h = Sha256::new();
        h.update(client_fingerprint);
        h.update(server_fingerprint);
        let xored: Vec<u8> = client_value
            .iter()
            .zip(server_value)
            .map(|(a, b)| a ^ b)
            .collect();
        h.update(&xored);
        let d = h.finalize();
        Ok(Self(
            u32::from_le_bytes([d[0], d[1], d[2], d[3]]) % 1_000_000,
        ))
    }

    /// The code as six zero-padded digits, for on-screen confirmation only.
    pub fn reveal(self) -> String {
        format!("{:06}", self.0)
    }
}

impl std::fmt::Debug for ConfirmationCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ConfirmationCode(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_independently_computed_digest() {
        // Digest of the synthetic input below, computed with `sha256sum` over
        // the concatenation: 32x0x01 || 32x0x02 || 64x(0x03^0x05 = 0x06).
        // First four digest bytes, little-endian, modulo 1_000_000.
        let c = ConfirmationCode::compute(&[1; 32], &[2; 32], &[3; 64], &[5; 64]).unwrap();
        assert_eq!(c.reveal(), EXPECTED);
    }

    const EXPECTED: &str = "904960";

    #[test]
    fn is_symmetric_in_the_values_and_zero_padded() {
        let a = ConfirmationCode::compute(&[1; 32], &[2; 32], &[3; 64], &[5; 64]).unwrap();
        let b = ConfirmationCode::compute(&[1; 32], &[2; 32], &[5; 64], &[3; 64]).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.reveal().len(), 6);
    }

    #[test]
    fn rejects_wrong_value_lengths_and_hides_debug() {
        assert!(ConfirmationCode::compute(&[], &[], &[0; 63], &[0; 64]).is_err());
        let c = ConfirmationCode::compute(&[], &[], &[0; 64], &[0; 64]).unwrap();
        assert_eq!(format!("{c:?}"), "ConfirmationCode(<redacted>)");
    }
}
