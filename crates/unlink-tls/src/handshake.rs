//! Handshake message parsing and building for the single supported suite.

use crate::TlsError;

pub const CLIENT_HELLO: u8 = 1;
pub const SERVER_HELLO: u8 = 2;
pub const NEW_SESSION_TICKET: u8 = 4;
pub const CERTIFICATE: u8 = 11;
pub const CERTIFICATE_REQUEST: u8 = 13;
pub const SERVER_HELLO_DONE: u8 = 14;
pub const CERTIFICATE_VERIFY: u8 = 15;
pub const CLIENT_KEY_EXCHANGE: u8 = 16;
pub const FINISHED: u8 = 20;

pub const SUITE_RSA_AES256_GCM_SHA384: u16 = 0x009d;
pub const EXT_EXTENDED_MASTER_SECRET: u16 = 0x0017;

pub fn name_of(t: u8) -> &'static str {
    match t {
        CLIENT_HELLO => "ClientHello",
        SERVER_HELLO => "ServerHello",
        NEW_SESSION_TICKET => "NewSessionTicket",
        CERTIFICATE => "Certificate",
        CERTIFICATE_REQUEST => "CertificateRequest",
        SERVER_HELLO_DONE => "ServerHelloDone",
        CERTIFICATE_VERIFY => "CertificateVerify",
        CLIENT_KEY_EXCHANGE => "ClientKeyExchange",
        FINISHED => "Finished",
        _ => "handshake message",
    }
}

/// Wrap a body in the 4-byte handshake header.
pub fn message(t: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![
        t,
        (body.len() >> 16) as u8,
        (body.len() >> 8) as u8,
        body.len() as u8,
    ];
    out.extend_from_slice(body);
    out
}

/// Reassembles handshake messages from (possibly coalesced or fragmented) records.
#[derive(Debug, Default)]
pub struct MessageBuf {
    buf: Vec<u8>,
}

const MAX_MESSAGE: usize = 64 * 1024;

impl MessageBuf {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Returns the next complete message as its raw bytes (header included).
    pub fn next(&mut self) -> Result<Option<Vec<u8>>, TlsError> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let len = usize::from(self.buf[1]) << 16
            | usize::from(self.buf[2]) << 8
            | usize::from(self.buf[3]);
        if len > MAX_MESSAGE {
            return Err(TlsError::Malformed("handshake length"));
        }
        if self.buf.len() < 4 + len {
            return Ok(None);
        }
        Ok(Some(self.buf.drain(..4 + len).collect()))
    }
}

/// Bounds-checked big-endian reader.
pub struct Reader<'a> {
    data: &'a [u8],
    what: &'static str,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8], what: &'static str) -> Self {
        Self { data, what }
    }

    pub fn take(&mut self, n: usize) -> Result<&'a [u8], TlsError> {
        if self.data.len() < n {
            return Err(TlsError::Malformed(self.what));
        }
        let (a, b) = self.data.split_at(n);
        self.data = b;
        Ok(a)
    }

    pub fn u8(&mut self) -> Result<u8, TlsError> {
        Ok(self.take(1)?[0])
    }

    pub fn u16(&mut self) -> Result<u16, TlsError> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    pub fn u24(&mut self) -> Result<usize, TlsError> {
        let b = self.take(3)?;
        Ok(usize::from(b[0]) << 16 | usize::from(b[1]) << 8 | usize::from(b[2]))
    }

    /// Length-prefixed vectors.
    pub fn vec8(&mut self) -> Result<&'a [u8], TlsError> {
        let n = usize::from(self.u8()?);
        self.take(n)
    }

    pub fn vec16(&mut self) -> Result<&'a [u8], TlsError> {
        let n = usize::from(self.u16()?);
        self.take(n)
    }

    pub fn vec24(&mut self) -> Result<&'a [u8], TlsError> {
        let n = self.u24()?;
        self.take(n)
    }

    pub fn finish(&self) -> Result<(), TlsError> {
        if self.data.is_empty() {
            Ok(())
        } else {
            Err(TlsError::Malformed(self.what))
        }
    }
}

/// Fields of a ClientHello this server uses.
#[derive(Debug)]
pub struct ClientHello {
    pub version: u16,
    pub random: [u8; 32],
    pub offers_suite: bool,
    pub offers_extended_master_secret: bool,
}

/// Parse a ClientHello body (without the 4-byte header).
pub fn parse_client_hello(body: &[u8]) -> Result<ClientHello, TlsError> {
    let mut r = Reader::new(body, "ClientHello");
    let version = r.u16()?;
    let random: [u8; 32] = r.take(32)?.try_into().expect("32 bytes");
    r.vec8()?; // session id
    let suites = r.vec16()?;
    if suites.len() % 2 != 0 {
        return Err(TlsError::Malformed("ClientHello"));
    }
    let offers_suite = suites
        .chunks(2)
        .any(|c| u16::from_be_bytes([c[0], c[1]]) == SUITE_RSA_AES256_GCM_SHA384);
    r.vec8()?; // compression methods
    let mut ems = false;
    if !r.data.is_empty() {
        let mut exts = Reader::new(r.vec16()?, "ClientHello extensions");
        while !exts.data.is_empty() {
            let t = exts.u16()?;
            exts.vec16()?;
            ems |= t == EXT_EXTENDED_MASTER_SECRET;
        }
    }
    r.finish()?;
    Ok(ClientHello {
        version,
        random,
        offers_suite,
        offers_extended_master_secret: ems,
    })
}

pub fn build_server_hello(server_random: &[u8; 32]) -> Vec<u8> {
    let mut b = vec![3, 3];
    b.extend_from_slice(server_random);
    b.push(0); // empty session id: no resumption
    b.extend_from_slice(&SUITE_RSA_AES256_GCM_SHA384.to_be_bytes());
    b.push(0); // null compression
    let mut exts = Vec::new();
    exts.extend_from_slice(&[0xff, 0x01, 0, 1, 0]); // renegotiation_info (empty), required by RFC 5746
    exts.extend_from_slice(&[0x00, 0x23, 0, 0]); // session_ticket
    exts.extend_from_slice(&[0x00, 0x17, 0, 0]); // extended_master_secret
    b.extend_from_slice(&(exts.len() as u16).to_be_bytes());
    b.extend_from_slice(&exts);
    message(SERVER_HELLO, &b)
}

pub fn build_certificate(der: &[u8]) -> Vec<u8> {
    let mut list = vec![
        (der.len() >> 16) as u8,
        (der.len() >> 8) as u8,
        der.len() as u8,
    ];
    list.extend_from_slice(der);
    let mut b = vec![
        (list.len() >> 16) as u8,
        (list.len() >> 8) as u8,
        list.len() as u8,
    ];
    b.extend_from_slice(&list);
    message(CERTIFICATE, &b)
}

/// Signature schemes this server can verify in CertificateVerify.
pub const SIGNATURE_SCHEMES: [u16; 6] = [0x0601, 0x0501, 0x0401, 0x0806, 0x0805, 0x0804];

pub fn build_certificate_request() -> Vec<u8> {
    let mut b = vec![3, 1, 2, 0x40]; // rsa_sign, dss_sign, ecdsa_sign
    b.extend_from_slice(&((SIGNATURE_SCHEMES.len() * 2) as u16).to_be_bytes());
    for s in SIGNATURE_SCHEMES {
        b.extend_from_slice(&s.to_be_bytes());
    }
    b.extend_from_slice(&[0, 0]); // no certificate authorities
    message(CERTIFICATE_REQUEST, &b)
}

pub fn build_new_session_ticket(ticket: &[u8]) -> Vec<u8> {
    let mut b = 0u32.to_be_bytes().to_vec(); // lifetime hint: unspecified
    b.extend_from_slice(&(ticket.len() as u16).to_be_bytes());
    b.extend_from_slice(ticket);
    message(NEW_SESSION_TICKET, &b)
}

/// Extract the single client certificate (DER) from a Certificate body.
pub fn parse_client_certificate(body: &[u8]) -> Result<Vec<u8>, TlsError> {
    let mut r = Reader::new(body, "Certificate");
    let mut list = Reader::new(r.vec24()?, "Certificate");
    r.finish()?;
    if list.data.is_empty() {
        return Err(TlsError::Unsupported("client certificate required"));
    }
    let leaf = list.vec24()?.to_vec();
    Ok(leaf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello(exts: &[u8], suites: &[u8]) -> Vec<u8> {
        let mut b = vec![3, 3];
        b.extend_from_slice(&[7; 32]);
        b.push(0);
        b.extend_from_slice(&(suites.len() as u16).to_be_bytes());
        b.extend_from_slice(suites);
        b.extend_from_slice(&[1, 0]);
        b.extend_from_slice(&(exts.len() as u16).to_be_bytes());
        b.extend_from_slice(exts);
        b
    }

    #[test]
    fn parses_client_hello_flags() {
        let ok = parse_client_hello(&hello(&[0, 0x17, 0, 0], &[0x00, 0x9d, 0x00, 0xff])).unwrap();
        assert!(ok.offers_suite && ok.offers_extended_master_secret);
        assert_eq!(ok.version, 0x0303);
        let none = parse_client_hello(&hello(&[], &[0xc0, 0x2f])).unwrap();
        assert!(!none.offers_suite && !none.offers_extended_master_secret);
    }

    #[test]
    fn rejects_malformed_client_hello_at_every_truncation() {
        let good = hello(&[0, 0x17, 0, 0], &[0x00, 0x9d]);
        for n in 0..good.len() - 1 {
            // A hello that ends right after the compression list (no extensions) is valid TLS.
            let valid_without_extensions = n == 41;
            assert_eq!(
                parse_client_hello(&good[..n]).is_ok(),
                valid_without_extensions,
                "len {n}"
            );
        }
        assert!(parse_client_hello(&[good.clone(), vec![0]].concat()).is_err());
    }

    #[test]
    fn message_buffer_handles_coalescing_and_fragments() {
        let m1 = message(FINISHED, &[1; 12]);
        let m2 = message(SERVER_HELLO_DONE, &[]);
        let all = [m1.clone(), m2.clone()].concat();
        for chunk in 1..=all.len() {
            let mut b = MessageBuf::default();
            let mut out = Vec::new();
            for p in all.chunks(chunk) {
                b.push(p);
                while let Some(m) = b.next().unwrap() {
                    out.push(m);
                }
            }
            assert_eq!(out, vec![m1.clone(), m2.clone()]);
            assert!(b.is_empty());
        }
        let mut b = MessageBuf::default();
        b.push(&[1, 0xff, 0xff, 0xff]);
        assert!(b.next().is_err());
    }

    #[test]
    fn certificate_round_trip_and_empty_list_is_refused() {
        let msg = build_certificate(&[1, 2, 3]);
        assert_eq!(parse_client_certificate(&msg[4..]).unwrap(), vec![1, 2, 3]);
        assert!(matches!(
            parse_client_certificate(&[0, 0, 0]),
            Err(TlsError::Unsupported(_))
        ));
        assert!(parse_client_certificate(&[0, 0, 5, 0]).is_err());
    }

    #[test]
    fn server_hello_echoes_renegotiation_info_and_the_suite() {
        let m = build_server_hello(&[9; 32]);
        assert_eq!(m[0], SERVER_HELLO);
        let hex: String = m.iter().map(|b| format!("{b:02x}")).collect();
        assert!(
            hex.contains("009d00") && hex.ends_with("ff010001000023000000170000"),
            "{hex}"
        );
    }
}
