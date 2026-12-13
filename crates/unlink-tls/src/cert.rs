//! Server identity generation: a self-signed X.509 **version 1** certificate,
//! `CN=localhost`, serial 1, `sha256WithRSAEncryption`, RSA-2048, one year of
//! validity, no extensions. That matches the official PC server's certificate
//! shape (protocol note 08). The DER is assembled by hand because general X.509
//! builders emit version 3 with extensions.
//!
//! The private key is exported as PKCS#8 DER for the caller to keep in
//! protected storage; this module never writes files.

use rsa::PrivateKey;
use rsa::pkcs1v15::Pkcs1v15Sign;
use rsa::pkcs8::{DecodePrivateKey, EncodePrivateKey, EncodePublicKey};
use sha2::{Digest, Sha256};

use crate::ServerIdentity;

const SHA256_WITH_RSA: [u8; 9] = [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b];
const COMMON_NAME: [u8; 3] = [0x55, 0x04, 0x03];
const DAY: i64 = 86_400;

#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error("key generation failed")]
    KeyGeneration,
    #[error("signing failed")]
    Signing,
    #[error("stored key is invalid")]
    BadKey,
}

fn der(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    match body.len() {
        n if n < 0x80 => out.push(n as u8),
        n if n < 0x100 => out.extend_from_slice(&[0x81, n as u8]),
        n => out.extend_from_slice(&[0x82, (n >> 8) as u8, n as u8]),
    }
    out.extend_from_slice(body);
    out
}

fn sig_alg() -> Vec<u8> {
    der(
        0x30,
        &[der(0x06, &SHA256_WITH_RSA), der(0x05, &[])].concat(),
    )
}

fn name() -> Vec<u8> {
    let atv = der(
        0x30,
        &[der(0x06, &COMMON_NAME), der(0x0c, b"localhost")].concat(),
    );
    der(0x30, &der(0x31, &atv))
}

/// Days since 1970-01-01 to (year, month, day) in the proleptic Gregorian calendar.
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// `YYMMDDHHMMSSZ` (valid for years 1950-2049).
fn utc_time(unix: i64) -> Vec<u8> {
    let (y, m, d) = civil(unix.div_euclid(DAY));
    let s = unix.rem_euclid(DAY);
    let text = format!(
        "{:02}{:02}{:02}{:02}{:02}{:02}Z",
        y % 100,
        m,
        d,
        s / 3600,
        s / 60 % 60,
        s % 60
    );
    der(0x17, text.as_bytes())
}

/// Build and sign the certificate for `key`, valid from one day before `now_unix` for a year.
pub fn self_signed_certificate(key: &PrivateKey, now_unix: i64) -> Result<Vec<u8>, IdentityError> {
    let spki = key
        .to_public_key()
        .to_public_key_der()
        .map_err(|_| IdentityError::BadKey)?;
    let not_before = now_unix - DAY;
    let validity = der(
        0x30,
        &[utc_time(not_before), utc_time(not_before + 366 * DAY)].concat(),
    );
    let tbs = der(
        0x30,
        &[
            der(0x02, &[1]),
            sig_alg(),
            name(),
            validity,
            name(),
            spki.as_bytes().to_vec(),
        ]
        .concat(),
    );
    let signature = key
        .sign(Pkcs1v15Sign::new::<Sha256>(), &Sha256::digest(&tbs))
        .map_err(|_| IdentityError::Signing)?;
    let mut bits = vec![0u8];
    bits.extend_from_slice(&signature);
    Ok(der(0x30, &[tbs, sig_alg(), der(0x03, &bits)].concat()))
}

/// A freshly generated identity plus its PKCS#8 private key for storage.
pub struct GeneratedIdentity {
    pub identity: ServerIdentity,
    pub private_key_pkcs8_der: Vec<u8>,
}

impl std::fmt::Debug for GeneratedIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GeneratedIdentity(<redacted>)")
    }
}

/// Generate an RSA-2048 key and its certificate (slow in debug builds).
pub fn generate_identity(now_unix: i64) -> Result<GeneratedIdentity, IdentityError> {
    let key =
        PrivateKey::new(&mut getrandom::SysRng, 2048).map_err(|_| IdentityError::KeyGeneration)?;
    let certificate_der = self_signed_certificate(&key, now_unix)?;
    let pkcs8 = key
        .to_pkcs8_der()
        .map_err(|_| IdentityError::BadKey)?
        .as_bytes()
        .to_vec();
    Ok(GeneratedIdentity {
        identity: ServerIdentity {
            certificate_der,
            key,
        },
        private_key_pkcs8_der: pkcs8,
    })
}

/// Rebuild an identity from stored key bytes. The certificate is regenerated
/// from the key, so only the key needs protected storage.
pub fn identity_from_key(pkcs8_der: &[u8], now_unix: i64) -> Result<ServerIdentity, IdentityError> {
    let key = PrivateKey::from_pkcs8_der(pkcs8_der).map_err(|_| IdentityError::BadKey)?;
    Ok(ServerIdentity {
        certificate_der: self_signed_certificate(&key, now_unix)?,
        key,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates_are_correct() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(19_723), (2024, 1, 1));
        assert_eq!(civil(11_016), (2000, 2, 29)); // leap day
        assert_eq!(utc_time(1_700_000_000), der(0x17, b"231114221320Z"));
    }

    #[test]
    fn der_lengths_use_minimal_forms() {
        assert_eq!(der(4, &[0; 3])[..2], [4, 3]);
        assert_eq!(der(4, &[0; 200])[..3], [4, 0x81, 200]);
        assert_eq!(der(4, &[0; 300])[..4], [4, 0x82, 1, 44]);
    }
}
