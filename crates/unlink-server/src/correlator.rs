//! Pairs the headset's two TCP connections into one session (protocol note 08).
//!
//! The headset opens two sockets back to back. On the *client* socket it sends
//! its TLS flight first (first byte `0x16`, a handshake record); the *server*
//! socket stays silent and is where the server's flight goes. Pure logic: the
//! caller reports accepts, first bytes, closes and time; this decides roles.

use std::net::IpAddr;

/// First byte of a TLS handshake record: what the headset's client socket sends first on the
/// pairing port.
pub const TLS_HANDSHAKE_RECORD: u8 = 0x16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// Accepted; nothing received yet (a candidate server socket).
    Silent,
    /// First byte was a TLS handshake record.
    Client,
    /// Already assigned to a session.
    Claimed,
}

#[derive(Debug)]
struct Entry {
    id: u64,
    ip: IpAddr,
    accepted_ms: u64,
    role: Role,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Keep waiting (for the other socket, or for more bytes).
    Pending,
    /// The first byte was not a TLS handshake; close this socket.
    Reject,
    /// Both sockets known: read from `client`, write to `server`.
    Paired { client: u64, server: u64 },
}

#[derive(Debug)]
pub struct Correlator {
    entries: Vec<Entry>,
    timeout_ms: u64,
    client_first_byte: u8,
}

impl Correlator {
    /// `timeout_ms` bounds how long an unpaired socket may wait.
    pub fn new(timeout_ms: u64) -> Self {
        Self::expecting(timeout_ms, TLS_HANDSHAKE_RECORD)
    }

    /// A correlator whose client socket is the one whose first byte is `client_first_byte`
    /// (`0x10`, the built-in frame class, on the raw launch connection).
    pub fn expecting(timeout_ms: u64, client_first_byte: u8) -> Self {
        Self {
            entries: Vec::new(),
            timeout_ms,
            client_first_byte,
        }
    }

    /// A socket was accepted. It may complete a pair if its peer's client
    /// socket already sent its flight.
    pub fn accepted(&mut self, id: u64, ip: IpAddr, now_ms: u64) -> Verdict {
        self.entries.push(Entry {
            id,
            ip,
            accepted_ms: now_ms,
            role: Role::Silent,
        });
        self.try_pair(id, ip)
    }

    /// The first byte received on `id`.
    pub fn first_byte(&mut self, id: u64, byte: u8) -> Verdict {
        let Some(e) = self
            .entries
            .iter_mut()
            .find(|e| e.id == id && e.role == Role::Silent)
        else {
            return Verdict::Pending;
        };
        if byte != self.client_first_byte {
            self.entries.retain(|e| e.id != id);
            return Verdict::Reject;
        }
        e.role = Role::Client;
        let ip = e.ip;
        self.try_pair(id, ip)
    }

    pub fn closed(&mut self, id: u64) {
        self.entries.retain(|e| e.id != id);
    }

    /// Ids of unpaired sockets that waited too long; they are removed.
    pub fn expire(&mut self, now_ms: u64) -> Vec<u64> {
        let limit = self.timeout_ms;
        let dead: Vec<u64> = self
            .entries
            .iter()
            .filter(|e| e.role != Role::Claimed && now_ms.saturating_sub(e.accepted_ms) >= limit)
            .map(|e| e.id)
            .collect();
        self.entries.retain(|e| !dead.contains(&e.id));
        dead
    }

    /// The earliest time at which [`Correlator::expire`] will return something.
    pub fn next_expiry(&self) -> Option<u64> {
        self.entries
            .iter()
            .filter(|e| e.role != Role::Claimed)
            .map(|e| e.accepted_ms + self.timeout_ms)
            .min()
    }

    /// Pair the oldest client-role socket from `ip` with the oldest silent one.
    fn try_pair(&mut self, _trigger: u64, ip: IpAddr) -> Verdict {
        let find = |entries: &[Entry], role: Role| {
            entries
                .iter()
                .filter(|e| e.ip == ip && e.role == role)
                .min_by_key(|e| e.accepted_ms)
                .map(|e| e.id)
        };
        let (Some(client), Some(server)) = (
            find(&self.entries, Role::Client),
            find(&self.entries, Role::Silent),
        ) else {
            return Verdict::Pending;
        };
        for e in &mut self.entries {
            if e.id == client || e.id == server {
                e.role = Role::Claimed;
            }
        }
        Verdict::Paired { client, server }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(n: u8) -> IpAddr {
        IpAddr::from([192, 0, 2, n])
    }

    #[test]
    fn pairs_in_either_arrival_order() {
        // Client flight arrives after both sockets exist.
        let mut c = Correlator::new(5_000);
        assert_eq!(c.accepted(1, ip(20), 0), Verdict::Pending);
        assert_eq!(c.accepted(2, ip(20), 1), Verdict::Pending);
        assert_eq!(
            c.first_byte(2, 0x16),
            Verdict::Paired {
                client: 2,
                server: 1
            }
        );
        // Client flight arrives before the second socket is accepted.
        let mut c = Correlator::new(5_000);
        assert_eq!(c.accepted(1, ip(20), 0), Verdict::Pending);
        assert_eq!(c.first_byte(1, 0x16), Verdict::Pending);
        assert_eq!(
            c.accepted(2, ip(20), 3),
            Verdict::Paired {
                client: 1,
                server: 2
            }
        );
    }

    #[test]
    fn different_peers_never_pair_and_expire_independently() {
        let mut c = Correlator::new(1_000);
        c.accepted(1, ip(20), 0);
        c.accepted(2, ip(21), 10);
        assert_eq!(c.first_byte(1, 0x16), Verdict::Pending);
        assert_eq!(c.next_expiry(), Some(1_000));
        assert_eq!(c.expire(999), Vec::<u64>::new());
        assert_eq!(c.expire(1_000), vec![1]);
        assert_eq!(c.expire(1_010), vec![2]);
        assert_eq!(c.next_expiry(), None);
    }

    #[test]
    fn non_tls_first_byte_is_rejected_and_forgotten() {
        let mut c = Correlator::new(5_000);
        c.accepted(1, ip(20), 0);
        assert_eq!(c.first_byte(1, b'G'), Verdict::Reject);
        assert_eq!(c.first_byte(1, 0x16), Verdict::Pending, "socket is gone");
        assert!(c.expire(100_000).is_empty());
    }

    #[test]
    fn claimed_sockets_do_not_expire_and_closed_ones_vanish() {
        let mut c = Correlator::new(100);
        c.accepted(1, ip(20), 0);
        c.accepted(2, ip(20), 0);
        assert!(matches!(c.first_byte(1, 0x16), Verdict::Paired { .. }));
        assert!(c.expire(10_000).is_empty());
        let mut c = Correlator::new(100);
        c.accepted(1, ip(20), 0);
        c.closed(1);
        assert!(c.expire(10_000).is_empty());
    }

    #[test]
    fn rapid_reconnects_pair_oldest_first_and_stay_independent() {
        let mut c = Correlator::new(10_000);
        for (a, b) in [(1, 2), (3, 4)] {
            c.accepted(a, ip(20), a);
            c.accepted(b, ip(20), b);
        }
        assert_eq!(
            c.first_byte(2, 0x16),
            Verdict::Paired {
                client: 2,
                server: 1
            }
        );
        assert_eq!(
            c.first_byte(4, 0x16),
            Verdict::Paired {
                client: 4,
                server: 3
            }
        );
    }
}
