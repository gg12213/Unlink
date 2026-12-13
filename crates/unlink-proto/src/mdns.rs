//! Minimal DNS/mDNS message codec (RFC 1035 wire format, RFC 6762 usage).
//!
//! Supports exactly the record types the Air Link discovery exchange uses
//! (PTR, SRV, TXT, A, NSEC; protocol note 01). Decoding follows name
//! compression pointers with a hop limit and never panics on hostile input;
//! encoding writes uncompressed names, which every resolver must accept.

use std::net::Ipv4Addr;

use crate::ProtoError;

pub const TYPE_A: u16 = 1;
pub const TYPE_PTR: u16 = 12;
pub const TYPE_TXT: u16 = 16;
pub const TYPE_AAAA: u16 = 28;
pub const TYPE_SRV: u16 = 33;
pub const TYPE_NSEC: u16 = 47;
pub const TYPE_ANY: u16 = 255;
pub const CLASS_IN: u16 = 1;
/// Flags of an authoritative mDNS response.
pub const FLAGS_RESPONSE: u16 = 0x8400;

const MAX_NAME: usize = 255;
const MAX_POINTER_HOPS: usize = 16;

fn bad(detail: impl Into<String>) -> ProtoError {
    ProtoError::Invalid {
        what: "dns message",
        detail: detail.into(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub name: String,
    pub qtype: u16,
    /// Class with the unicast-response bit (0x8000) preserved.
    pub qclass: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RData {
    A(Ipv4Addr),
    Ptr(String),
    Srv {
        priority: u16,
        weight: u16,
        port: u16,
        target: String,
    },
    Txt(Vec<u8>),
    Nsec {
        next: String,
        types: Vec<u16>,
    },
    /// Any other type, carried undecoded.
    Other(u16, Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub name: String,
    /// Class with the cache-flush bit (0x8000) preserved.
    pub class: u16,
    pub ttl: u32,
    pub data: RData,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Message {
    pub id: u16,
    pub flags: u16,
    pub questions: Vec<Question>,
    pub answers: Vec<Record>,
    pub authorities: Vec<Record>,
    pub additionals: Vec<Record>,
}

impl Message {
    pub fn is_response(&self) -> bool {
        self.flags & 0x8000 != 0
    }

    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let mut out = Vec::with_capacity(512);
        out.extend_from_slice(&self.id.to_be_bytes());
        out.extend_from_slice(&self.flags.to_be_bytes());
        for n in [
            self.questions.len(),
            self.answers.len(),
            self.authorities.len(),
            self.additionals.len(),
        ] {
            let n = u16::try_from(n).map_err(|_| bad("too many records"))?;
            out.extend_from_slice(&n.to_be_bytes());
        }
        for q in &self.questions {
            write_name(&mut out, &q.name)?;
            out.extend_from_slice(&q.qtype.to_be_bytes());
            out.extend_from_slice(&q.qclass.to_be_bytes());
        }
        for r in self
            .answers
            .iter()
            .chain(&self.authorities)
            .chain(&self.additionals)
        {
            write_record(&mut out, r)?;
        }
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        if bytes.len() < 12 {
            return Err(ProtoError::Truncated {
                what: "dns header",
                needed: 12,
                have: bytes.len(),
            });
        }
        let u16_at = |o: usize| u16::from_be_bytes([bytes[o], bytes[o + 1]]);
        let (qd, an, ns, ar) = (u16_at(4), u16_at(6), u16_at(8), u16_at(10));
        let mut pos = 12;
        // Each question needs >=5 bytes and each record >=11: reject absurd counts before allocating.
        let min_needed =
            usize::from(qd) * 5 + (usize::from(an) + usize::from(ns) + usize::from(ar)) * 11;
        if min_needed > bytes.len() {
            return Err(bad("record counts exceed message size"));
        }
        let mut m = Message {
            id: u16_at(0),
            flags: u16_at(2),
            ..Message::default()
        };
        for _ in 0..qd {
            let name = read_name(bytes, &mut pos)?;
            let tail = take(bytes, &mut pos, 4)?;
            m.questions.push(Question {
                name,
                qtype: u16::from_be_bytes([tail[0], tail[1]]),
                qclass: u16::from_be_bytes([tail[2], tail[3]]),
            });
        }
        for (count, target) in [(an, 0), (ns, 1), (ar, 2)] {
            for _ in 0..count {
                let r = read_record(bytes, &mut pos)?;
                match target {
                    0 => m.answers.push(r),
                    1 => m.authorities.push(r),
                    _ => m.additionals.push(r),
                }
            }
        }
        Ok(m)
    }
}

fn take<'a>(bytes: &'a [u8], pos: &mut usize, n: usize) -> Result<&'a [u8], ProtoError> {
    let end = pos
        .checked_add(n)
        .filter(|&e| e <= bytes.len())
        .ok_or(ProtoError::Truncated {
            what: "dns data",
            needed: n,
            have: bytes.len().saturating_sub(*pos),
        })?;
    let s = &bytes[*pos..end];
    *pos = end;
    Ok(s)
}

fn write_name(out: &mut Vec<u8>, name: &str) -> Result<(), ProtoError> {
    let trimmed = name.trim_end_matches('.');
    if trimmed.len() + 2 > MAX_NAME {
        return Err(bad("name too long"));
    }
    if !trimmed.is_empty() {
        for label in trimmed.split('.') {
            if label.is_empty() || label.len() > 63 {
                return Err(bad(format!("invalid label length {}", label.len())));
            }
            out.push(label.len() as u8);
            out.extend_from_slice(label.as_bytes());
        }
    }
    out.push(0);
    Ok(())
}

fn read_name(bytes: &[u8], pos: &mut usize) -> Result<String, ProtoError> {
    let mut name = String::new();
    let mut cursor = *pos;
    let mut resume: Option<usize> = None;
    let mut hops = 0;
    loop {
        let len = *bytes.get(cursor).ok_or(ProtoError::Truncated {
            what: "dns name",
            needed: 1,
            have: 0,
        })?;
        match len & 0xc0 {
            0 => {
                cursor += 1;
                if len == 0 {
                    break;
                }
                let label =
                    bytes
                        .get(cursor..cursor + usize::from(len))
                        .ok_or(ProtoError::Truncated {
                            what: "dns label",
                            needed: len.into(),
                            have: 0,
                        })?;
                if !name.is_empty() {
                    name.push('.');
                }
                name.push_str(std::str::from_utf8(label).map_err(|_| bad("non-UTF-8 label"))?);
                if name.len() > MAX_NAME {
                    return Err(bad("name too long"));
                }
                cursor += usize::from(len);
            }
            0xc0 => {
                let lo = *bytes.get(cursor + 1).ok_or(ProtoError::Truncated {
                    what: "dns pointer",
                    needed: 2,
                    have: 1,
                })?;
                hops += 1;
                if hops > MAX_POINTER_HOPS {
                    return Err(bad("compression pointer loop"));
                }
                resume.get_or_insert(cursor + 2);
                cursor = usize::from(len & 0x3f) << 8 | usize::from(lo);
            }
            _ => return Err(bad("unsupported label type")),
        }
    }
    *pos = resume.unwrap_or(cursor);
    Ok(name)
}

fn write_record(out: &mut Vec<u8>, r: &Record) -> Result<(), ProtoError> {
    write_name(out, &r.name)?;
    let (rtype, mut rdata) = (rtype_of(&r.data), Vec::new());
    match &r.data {
        RData::A(ip) => rdata.extend_from_slice(&ip.octets()),
        RData::Ptr(n) => write_name(&mut rdata, n)?,
        RData::Srv {
            priority,
            weight,
            port,
            target,
        } => {
            for v in [priority, weight, port] {
                rdata.extend_from_slice(&v.to_be_bytes());
            }
            write_name(&mut rdata, target)?;
        }
        RData::Txt(raw) => rdata.extend_from_slice(raw),
        RData::Nsec { next, types } => {
            write_name(&mut rdata, next)?;
            write_type_bitmap(&mut rdata, types);
        }
        RData::Other(_, raw) => rdata.extend_from_slice(raw),
    }
    out.extend_from_slice(&rtype.to_be_bytes());
    out.extend_from_slice(&r.class.to_be_bytes());
    out.extend_from_slice(&r.ttl.to_be_bytes());
    out.extend_from_slice(
        &u16::try_from(rdata.len())
            .map_err(|_| bad("rdata too long"))?
            .to_be_bytes(),
    );
    out.extend_from_slice(&rdata);
    Ok(())
}

fn rtype_of(d: &RData) -> u16 {
    match d {
        RData::A(_) => TYPE_A,
        RData::Ptr(_) => TYPE_PTR,
        RData::Srv { .. } => TYPE_SRV,
        RData::Txt(_) => TYPE_TXT,
        RData::Nsec { .. } => TYPE_NSEC,
        RData::Other(t, _) => *t,
    }
}

fn write_type_bitmap(out: &mut Vec<u8>, types: &[u16]) {
    let mut windows: std::collections::BTreeMap<u8, [u8; 32]> = Default::default();
    for &t in types {
        let w = windows.entry((t >> 8) as u8).or_insert([0; 32]);
        w[usize::from(t & 0xff) / 8] |= 0x80 >> (t & 7);
    }
    for (window, bits) in windows {
        let len = bits.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
        out.push(window);
        out.push(len as u8);
        out.extend_from_slice(&bits[..len]);
    }
}

fn read_type_bitmap(mut b: &[u8]) -> Result<Vec<u16>, ProtoError> {
    let mut types = Vec::new();
    while !b.is_empty() {
        let [window, len, rest @ ..] = b else {
            return Err(bad("truncated type bitmap"));
        };
        let len = usize::from(*len);
        if len == 0 || len > 32 || rest.len() < len {
            return Err(bad("invalid type bitmap"));
        }
        for (i, byte) in rest[..len].iter().enumerate() {
            for bit in 0..8 {
                if byte & (0x80 >> bit) != 0 {
                    types.push(u16::from(*window) << 8 | (i * 8 + bit) as u16);
                }
            }
        }
        b = &rest[len..];
    }
    Ok(types)
}

fn read_record(bytes: &[u8], pos: &mut usize) -> Result<Record, ProtoError> {
    let name = read_name(bytes, pos)?;
    let h = take(bytes, pos, 10)?;
    let rtype = u16::from_be_bytes([h[0], h[1]]);
    let class = u16::from_be_bytes([h[2], h[3]]);
    let ttl = u32::from_be_bytes([h[4], h[5], h[6], h[7]]);
    let rdlen = usize::from(u16::from_be_bytes([h[8], h[9]]));
    let rdata_start = *pos;
    let raw = take(bytes, pos, rdlen)?;
    // Names inside rdata may point back into the whole message, so decode in place.
    let mut p = rdata_start;
    let data = match rtype {
        TYPE_A => RData::A(Ipv4Addr::from(
            <[u8; 4]>::try_from(raw).map_err(|_| bad("A record is not 4 bytes"))?,
        )),
        TYPE_PTR => RData::Ptr(read_name(bytes, &mut p)?),
        TYPE_SRV => {
            if rdlen < 7 {
                return Err(bad("short SRV record"));
            }
            let v = |o: usize| u16::from_be_bytes([raw[o], raw[o + 1]]);
            p += 6;
            RData::Srv {
                priority: v(0),
                weight: v(2),
                port: v(4),
                target: read_name(bytes, &mut p)?,
            }
        }
        TYPE_TXT => RData::Txt(raw.to_vec()),
        TYPE_NSEC => {
            let next = read_name(bytes, &mut p)?;
            let consumed = p
                .checked_sub(rdata_start)
                .filter(|&c| c <= rdlen)
                .ok_or_else(|| bad("NSEC name overruns record"))?;
            RData::Nsec {
                next,
                types: read_type_bitmap(&raw[consumed..])?,
            }
        }
        other => RData::Other(other, raw.to_vec()),
    };
    Ok(Record {
        name,
        class,
        ttl,
        data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Message {
        Message {
            id: 0,
            flags: FLAGS_RESPONSE,
            questions: vec![Question {
                name: "_x._tcp.local".into(),
                qtype: TYPE_PTR,
                qclass: CLASS_IN,
            }],
            answers: vec![Record {
                name: "_x._tcp.local".into(),
                class: CLASS_IN,
                ttl: 4500,
                data: RData::Ptr("Unlink._x._tcp.local".into()),
            }],
            authorities: vec![],
            additionals: vec![
                Record {
                    name: "Unlink._x._tcp.local".into(),
                    class: CLASS_IN,
                    ttl: 120,
                    data: RData::Srv {
                        priority: 0,
                        weight: 0,
                        port: 51359,
                        target: "unlink.local".into(),
                    },
                },
                Record {
                    name: "Unlink._x._tcp.local".into(),
                    class: CLASS_IN,
                    ttl: 4500,
                    data: RData::Txt(vec![]),
                },
                Record {
                    name: "unlink.local".into(),
                    class: CLASS_IN,
                    ttl: 60,
                    data: RData::A(Ipv4Addr::new(192, 0, 2, 10)),
                },
                Record {
                    name: "unlink.local".into(),
                    class: CLASS_IN,
                    ttl: 60,
                    data: RData::Nsec {
                        next: "unlink.local".into(),
                        types: vec![TYPE_AAAA],
                    },
                },
            ],
        }
    }

    #[test]
    fn round_trips() {
        let m = sample();
        assert_eq!(Message::decode(&m.encode().unwrap()).unwrap(), m);
    }

    #[test]
    fn wire_format_is_pinned() {
        let bytes = sample().encode().unwrap();
        assert_eq!(&bytes[..12], &[0, 0, 0x84, 0, 0, 1, 0, 1, 0, 0, 0, 4]);
        // NSEC type bitmap for AAAA(28): window 0, 4 bytes, bit 28 -> byte 3 = 0x08.
        assert_eq!(&bytes[bytes.len() - 6..], &[0, 4, 0, 0, 0, 0x08]);
        // SRV rdata starts with priority, weight, port (51359 = 0xc89f).
        let pos = bytes
            .windows(6)
            .position(|w| w == [0, 0, 0, 0, 0xc8, 0x9f])
            .expect("srv");
        assert!(pos > 12);
    }

    #[test]
    fn decodes_compressed_names() {
        // Response whose answer name and PTR target use pointers to the question name.
        let mut b = vec![0, 0, 0x84, 0, 0, 1, 0, 1, 0, 0, 0, 0];
        b.extend_from_slice(&[
            2, b'_', b'x', 5, b'l', b'o', b'c', b'a', b'l', 0, 0, 12, 0, 1,
        ]); // question @12
        b.extend_from_slice(&[
            0xc0,
            12,
            0,
            12,
            0,
            1,
            0,
            0,
            0x11,
            0x94,
            0,
            4,
            1,
            b'a',
            0xc0,
            12 + 3,
        ]);
        let m = Message::decode(&b).unwrap();
        assert_eq!(m.questions[0].name, "_x.local");
        assert_eq!(m.answers[0].name, "_x.local");
        assert_eq!(m.answers[0].data, RData::Ptr("a.local".into()));
    }

    #[test]
    fn hostile_input_errors_without_panicking() {
        // Pointer loop.
        let mut b = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        b.extend_from_slice(&[0xc0, 12, 0, 12, 0, 1]);
        assert!(Message::decode(&b).is_err());
        // Absurd counts, truncations at every length, and random-ish bytes.
        assert!(
            Message::decode(&[0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]).is_err()
        );
        let good = sample().encode().unwrap();
        for n in 0..good.len() {
            let _ = Message::decode(&good[..n]);
        }
        let mut x = 0x1234_5678u32;
        for _ in 0..2000 {
            let buf: Vec<u8> = (0..64)
                .map(|_| {
                    x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (x >> 24) as u8
                })
                .collect();
            let _ = Message::decode(&buf);
        }
    }

    #[test]
    fn rejects_unencodable_names() {
        let mut m = sample();
        m.questions[0].name = format!("{}.local", "a".repeat(64));
        assert!(m.encode().is_err());
        m.questions[0].name = "a..local".into();
        assert!(m.encode().is_err());
    }
}
