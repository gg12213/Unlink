//! Air Link service advertisement (protocol note 01): the *PC* advertises
//! `_oculusal_sp_v2._tcp.local` and `_oculusal_sp._tcp.local`; the headset
//! queries and then connects to the advertised port. Headsets do not advertise
//! themselves, so there is no headset list to browse.
//!
//! [`Responder`] is pure: bytes in, bytes out, no sockets or clocks. Response
//! shape (question echo, PTR answer, SRV/TXT/A/NSEC additionals, TTLs, no
//! cache-flush bit) follows the official capture in note 01. Instance and
//! host names are fixed to `Unlink`/`unlink.local`, never the machine's name.

use std::net::Ipv4Addr;

use unlink_proto::mdns::{
    CLASS_IN, FLAGS_RESPONSE, Message, RData, Record, TYPE_AAAA, TYPE_ANY, TYPE_PTR,
};

pub const INSTANCE: &str = "Unlink";
pub const HOST: &str = "unlink.local";
pub const SERVICE_V2: &str = "_oculusal_sp_v2._tcp.local";
pub const SERVICE_V1: &str = "_oculusal_sp._tcp.local";

const TTL_PTR: u32 = 4500;
const TTL_SRV: u32 = 120;
const TTL_TXT: u32 = 4500;
const TTL_HOST: u32 = 60;

/// One advertised service and the port the headset should connect to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    pub name: &'static str,
    pub port: u16,
}

/// What this server advertises.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Advertisement {
    pub address: Ipv4Addr,
    pub services: Vec<Service>,
}

impl Advertisement {
    /// The v2 service on `port`, plus the legacy service when `legacy_port` is given.
    pub fn new(address: Ipv4Addr, port: u16, legacy_port: Option<u16>) -> Self {
        let mut services = vec![Service {
            name: SERVICE_V2,
            port,
        }];
        services.extend(legacy_port.map(|port| Service {
            name: SERVICE_V1,
            port,
        }));
        Self { address, services }
    }
}

#[derive(Debug)]
pub struct Responder {
    ad: Advertisement,
}

impl Responder {
    pub fn new(ad: Advertisement) -> Self {
        Self { ad }
    }

    /// Answer a received datagram. Returns `None` for responses, malformed
    /// packets and queries about other services; never panics on bad input.
    pub fn handle(&self, datagram: &[u8]) -> Option<Vec<u8>> {
        let query = Message::decode(datagram).ok()?;
        if query.is_response() {
            return None;
        }
        let wanted: Vec<_> = query
            .questions
            .iter()
            .filter(|q| matches!(q.qtype, TYPE_PTR | TYPE_ANY))
            .filter_map(|q| {
                self.ad
                    .services
                    .iter()
                    .find(|s| s.name.eq_ignore_ascii_case(&q.name))
            })
            .collect();
        if wanted.is_empty() {
            return None;
        }
        let questions = query
            .questions
            .iter()
            .filter(|q| wanted.iter().any(|s| s.name.eq_ignore_ascii_case(&q.name)))
            .cloned()
            .collect();
        self.build(&wanted, questions, false)
    }

    /// Unsolicited announcement of every service (send when the listener is up).
    pub fn announce(&self) -> Option<Vec<u8>> {
        let all: Vec<_> = self.ad.services.iter().collect();
        self.build(&all, vec![], false)
    }

    /// TTL-0 goodbye so headsets drop a stale port (send on shutdown or port change).
    pub fn goodbye(&self) -> Option<Vec<u8>> {
        let all: Vec<_> = self.ad.services.iter().collect();
        self.build(&all, vec![], true)
    }

    fn build(
        &self,
        services: &[&Service],
        questions: Vec<unlink_proto::mdns::Question>,
        goodbye: bool,
    ) -> Option<Vec<u8>> {
        let ttl = |t: u32| if goodbye { 0 } else { t };
        let rec = |name: &str, ttl: u32, data: RData| Record {
            name: name.to_string(),
            class: CLASS_IN,
            ttl,
            data,
        };
        let mut m = Message {
            flags: FLAGS_RESPONSE,
            questions,
            ..Message::default()
        };
        for s in services {
            let full = format!("{INSTANCE}.{}", s.name);
            m.answers
                .push(rec(s.name, ttl(TTL_PTR), RData::Ptr(full.clone())));
            m.additionals.push(rec(
                &full,
                ttl(TTL_SRV),
                RData::Srv {
                    priority: 0,
                    weight: 0,
                    port: s.port,
                    target: HOST.into(),
                },
            ));
            m.additionals
                .push(rec(&full, ttl(TTL_TXT), RData::Txt(vec![])));
        }
        m.additionals
            .push(rec(HOST, ttl(TTL_HOST), RData::A(self.ad.address)));
        m.additionals.push(rec(
            HOST,
            ttl(TTL_HOST),
            RData::Nsec {
                next: HOST.into(),
                types: vec![TYPE_AAAA],
            },
        ));
        m.encode().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unlink_proto::mdns::Question;

    fn responder() -> Responder {
        Responder::new(Advertisement::new(
            Ipv4Addr::new(192, 0, 2, 10),
            51359,
            Some(51360),
        ))
    }

    fn query(names: &[(&str, u16)]) -> Vec<u8> {
        Message {
            questions: names
                .iter()
                .map(|(n, t)| Question {
                    name: (*n).into(),
                    qtype: *t,
                    qclass: CLASS_IN,
                })
                .collect(),
            ..Message::default()
        }
        .encode()
        .unwrap()
    }

    #[test]
    fn answers_a_v2_query_like_the_official_capture() {
        let reply = responder()
            .handle(&query(&[(SERVICE_V2, TYPE_PTR)]))
            .expect("reply");
        let m = Message::decode(&reply).unwrap();
        assert_eq!(m.flags, FLAGS_RESPONSE);
        assert_eq!(
            (
                m.questions.len(),
                m.answers.len(),
                m.authorities.len(),
                m.additionals.len()
            ),
            (1, 1, 0, 4)
        );
        assert_eq!(
            m.answers[0].data,
            RData::Ptr("Unlink._oculusal_sp_v2._tcp.local".into())
        );
        assert_eq!(
            m.additionals[0].data,
            RData::Srv {
                priority: 0,
                weight: 0,
                port: 51359,
                target: HOST.into()
            }
        );
        assert_eq!(m.additionals[1].data, RData::Txt(vec![]));
        assert_eq!(
            m.additionals[2].data,
            RData::A(Ipv4Addr::new(192, 0, 2, 10))
        );
        assert!(matches!(m.additionals[3].data, RData::Nsec { .. }));
        assert!(
            m.answers
                .iter()
                .chain(&m.additionals)
                .all(|r| r.class == CLASS_IN),
            "cache-flush bit stays clear"
        );
        assert_eq!(
            [m.answers[0].ttl, m.additionals[0].ttl, m.additionals[2].ttl],
            [4500, 120, 60]
        );
    }

    #[test]
    fn answers_both_services_in_one_reply_and_ignores_case() {
        let m = Message::decode(
            &responder()
                .handle(&query(&[
                    ("_OculusAL_sp._tcp.local", TYPE_PTR),
                    (SERVICE_V2, TYPE_ANY),
                ]))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(m.answers.len(), 2);
        let ports: Vec<_> = m
            .additionals
            .iter()
            .filter_map(|r| {
                if let RData::Srv { port, .. } = r.data {
                    Some(port)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(ports, vec![51360, 51359]); // follows question order
    }

    #[test]
    fn ignores_unrelated_wrong_type_response_and_garbage() {
        let r = responder();
        assert!(
            r.handle(&query(&[("_airplay._tcp.local", TYPE_PTR)]))
                .is_none()
        );
        assert!(r.handle(&query(&[(SERVICE_V2, 1)])).is_none()); // A query, not PTR
        assert!(r.handle(&r.announce().unwrap()).is_none()); // a response, even our own
        assert!(r.handle(&[1, 2, 3]).is_none());
        assert!(r.handle(&[]).is_none());
    }

    #[test]
    fn announcement_and_goodbye_differ_only_in_ttl() {
        let r = responder();
        let a = Message::decode(&r.announce().unwrap()).unwrap();
        let g = Message::decode(&r.goodbye().unwrap()).unwrap();
        assert!(a.questions.is_empty() && a.answers.len() == 2);
        assert!(a.answers.iter().chain(&a.additionals).all(|r| r.ttl > 0));
        assert!(g.answers.iter().chain(&g.additionals).all(|r| r.ttl == 0));
        let strip = |mut m: Message| {
            for r in m.answers.iter_mut().chain(&mut m.additionals) {
                r.ttl = 0;
            }
            m
        };
        assert_eq!(strip(a), g);
    }

    #[test]
    fn advertises_only_fixed_names() {
        let bytes = String::from_utf8_lossy(&responder().announce().unwrap()).to_string();
        assert!(bytes.contains("Unlink") && bytes.contains("unlink"));
    }
}
