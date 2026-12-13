//! TLS 1.2 PRF with HMAC-SHA384 (RFC 5246 section 5).

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha384;

fn hmac(key: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    let mut m =
        <Hmac<Sha384> as KeyInit>::new_from_slice(key).expect("HMAC accepts any key length");
    for p in parts {
        m.update(p);
    }
    m.finalize().into_bytes().to_vec()
}

/// `PRF(secret, label, seed)` truncated to `len` bytes.
pub fn prf(secret: &[u8], label: &str, seed: &[u8], len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 48);
    let mut a = hmac(secret, &[label.as_bytes(), seed]);
    while out.len() < len {
        out.extend(hmac(secret, &[&a, label.as_bytes(), seed]));
        a = hmac(secret, &[&a]);
    }
    out.truncate(len);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Expected bytes generated independently with `openssl kdf ... TLS1-PRF` (digest SHA384,
    /// seed = label || seed).
    #[test]
    fn matches_openssl_sha384_prf() {
        let secret = hex("b80b733d6ceefcdc71566ea48e5567df");
        let seed = hex("cd665cf6a8447dd6ff8b27555edb7465");
        let out = prf(&secret, "test label", &seed, 148);
        assert_eq!(out.len(), 148);
        assert_eq!(
            &out[..16],
            hex("7b0c18e9ced410ed1804f2cfa34a336a").as_slice()
        );
        assert_eq!(
            &out[132..],
            hex("6854308d5eaa3be85e0990703d73e56f").as_slice()
        );
    }

    #[test]
    fn output_is_a_prefix_stable_stream() {
        let a = prf(b"k", "l", b"s", 100);
        let b = prf(b"k", "l", b"s", 37);
        assert_eq!(&a[..37], b.as_slice());
        assert_ne!(prf(b"k", "m", b"s", 16), prf(b"k", "l", b"s", 16));
    }
}
