//! UDP multicast plumbing for the discovery responder.
//!
//! Socket setup follows note 01: bind `0.0.0.0:5353` with address reuse (other
//! system services already hold the port), join `224.0.0.251` on the chosen
//! interface address, TTL 1, multicast loopback off. The serve loop is generic
//! over [`Datagrams`] so it is tested with a fake; the real socket needs a LAN
//! and a headset to verify.

use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use socket2::{Domain, Protocol, Socket, Type};

use crate::discovery::Responder;

pub const MDNS_GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
pub const MDNS_PORT: u16 = 5353;
const POLL: Duration = Duration::from_millis(250);

/// A multicast datagram endpoint.
pub trait Datagrams {
    /// Receive one datagram, or `Ok(None)` after the poll interval with nothing to read.
    fn recv(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>>;
    /// Send to the mDNS multicast group.
    fn send(&mut self, bytes: &[u8]) -> io::Result<()>;
}

/// The real multicast socket.
#[derive(Debug)]
pub struct MulticastSocket {
    socket: UdpSocket,
}

impl MulticastSocket {
    pub fn open(interface: Ipv4Addr) -> io::Result<Self> {
        let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        s.set_reuse_address(true)?;
        #[cfg(all(unix, not(any(target_os = "solaris", target_os = "illumos"))))]
        s.set_reuse_port(true)?;
        s.bind(&SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, MDNS_PORT)).into())?;
        s.join_multicast_v4(&MDNS_GROUP, &interface)?;
        s.set_multicast_if_v4(&interface)?;
        s.set_multicast_ttl_v4(1)?;
        s.set_multicast_loop_v4(false)?;
        s.set_read_timeout(Some(POLL))?;
        Ok(Self { socket: s.into() })
    }
}

impl Datagrams for MulticastSocket {
    fn recv(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        match self.socket.recv_from(buf) {
            Ok((n, _from)) => Ok(Some(n)),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Ok(None)
            }
            // Windows reports ICMP errors from earlier sends as a reset on UDP sockets.
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.socket
            .send_to(bytes, SocketAddrV4::new(MDNS_GROUP, MDNS_PORT))
            .map(|_| ())
    }
}

/// Counters for diagnostics; contain no addresses or packet contents.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ServeStats {
    pub queries_answered: u64,
}

/// Announce, answer queries until `stop` is set, then send a goodbye.
/// The goodbye is attempted even when the loop ends in an error.
pub fn serve(
    net: &mut impl Datagrams,
    responder: &Responder,
    stop: &AtomicBool,
) -> io::Result<ServeStats> {
    let mut stats = ServeStats::default();
    let result = (|| {
        if let Some(a) = responder.announce() {
            net.send(&a)?;
            tracing::debug!("mDNS announcement sent");
        }
        let mut buf = [0u8; 9000];
        while !stop.load(Ordering::Relaxed) {
            if let Some(n) = net.recv(&mut buf)? {
                tracing::debug!(len = n, "mDNS packet received");
                if let Some(reply) = responder.handle(&buf[..n]) {
                    net.send(&reply)?;
                    stats.queries_answered += 1;
                    tracing::debug!("mDNS query answered");
                }
            }
        }
        Ok(())
    })();
    if let Some(g) = responder.goodbye() {
        let _ = net.send(&g);
    }
    result.map(|()| stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::{Advertisement, SERVICE_V2};
    use std::collections::VecDeque;
    use unlink_proto::mdns::{CLASS_IN, Message, Question, TYPE_PTR};

    struct Fake<'a> {
        inbound: VecDeque<io::Result<Option<Vec<u8>>>>,
        sent: Vec<Vec<u8>>,
        stop: &'a AtomicBool,
    }

    impl Datagrams for Fake<'_> {
        fn recv(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
            match self.inbound.pop_front() {
                Some(Ok(Some(d))) => {
                    buf[..d.len()].copy_from_slice(&d);
                    Ok(Some(d.len()))
                }
                Some(Ok(None)) => Ok(None),
                Some(Err(e)) => Err(e),
                None => {
                    self.stop.store(true, Ordering::Relaxed);
                    Ok(None)
                }
            }
        }
        fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
            self.sent.push(bytes.to_vec());
            Ok(())
        }
    }

    fn responder() -> Responder {
        Responder::new(Advertisement::new(
            Ipv4Addr::new(192, 0, 2, 10),
            51359,
            None,
        ))
    }

    fn query() -> Vec<u8> {
        Message {
            questions: vec![Question {
                name: SERVICE_V2.into(),
                qtype: TYPE_PTR,
                qclass: CLASS_IN,
            }],
            ..Message::default()
        }
        .encode()
        .unwrap()
    }

    #[test]
    fn announces_answers_and_says_goodbye() {
        let stop = AtomicBool::new(false);
        let mut net = Fake {
            inbound: VecDeque::from([
                Ok(None),
                Ok(Some(query())),
                Ok(Some(vec![9, 9])),
                Ok(Some(query())),
            ]),
            sent: vec![],
            stop: &stop,
        };
        let stats = serve(&mut net, &responder(), &stop).unwrap();
        assert_eq!(stats.queries_answered, 2);
        assert_eq!(net.sent.len(), 4); // announce + 2 replies + goodbye
        let ttl0 = |b: &[u8]| {
            Message::decode(b)
                .unwrap()
                .answers
                .iter()
                .all(|r| r.ttl == 0)
        };
        assert!(!ttl0(&net.sent[0]) && ttl0(&net.sent[3]));
    }

    #[test]
    fn goodbye_is_sent_even_when_receive_fails() {
        let stop = AtomicBool::new(false);
        let mut net = Fake {
            inbound: VecDeque::from([Err(io::Error::other("network down"))]),
            sent: vec![],
            stop: &stop,
        };
        assert!(serve(&mut net, &responder(), &stop).is_err());
        assert_eq!(net.sent.len(), 2); // announce + goodbye
    }

    #[test]
    fn already_stopped_still_balances_announce_and_goodbye() {
        let stop = AtomicBool::new(true);
        let mut net = Fake {
            inbound: VecDeque::new(),
            sent: vec![],
            stop: &stop,
        };
        assert_eq!(
            serve(&mut net, &responder(), &stop).unwrap(),
            ServeStats::default()
        );
        assert_eq!(net.sent.len(), 2);
    }
}
