//! Sans-IO state machine for the raw launch connection that follows pairing.
//!
//! After `Pairing` the headset opens two plain TCP connections to the launch port. This
//! session reads the bytes the headset sends on its *client* socket, and produces the bytes to
//! write on the *server* socket. It performs the built-in handshake
//! `Invite -> OK -> InviteAck -> CodeGeneration -> CodeGenerationAck -> Pairing -> PairingAck ->
//! Echo` (note 11 section 19), then counts the topic frames that follow (section 35). It owns
//! no sockets or clock: callers pass `now_ms`.
//!
//! Status: the handshake follows the prototype and captured layouts; it is verified against a
//! simulated headset only. Topic traffic is counted, not interpreted; no reply to RUNTIMEIPC,
//! pose or audio topics exists yet, so a headset will stay on its loading screen.

use std::collections::BTreeMap;

use unlink_proto::builtin::{self, Builtin};
use unlink_proto::control::MessageType;
use unlink_proto::launch::{
    EchoBody, build_stream_code_generation, build_stream_ok, read_invite_session,
};
use unlink_proto::pairing::build_pairing;
use unlink_proto::ripc::{self, Capabilities, KIND_CONFIRM, KIND_PC_OFFER, StartupReceiver};
use unlink_proto::transport::FrameDecoder;

/// Where the handshake stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    AwaitInvite,
    AwaitInviteAck,
    AwaitCodeGenerationAck,
    AwaitPairingAck,
    AwaitEcho,
    /// Handshake done; topic frames are flowing.
    Established,
}

impl Stage {
    pub fn describe(self) -> &'static str {
        match self {
            Stage::AwaitInvite => "waiting for the headset's launch invitation",
            Stage::AwaitInviteAck => "waiting for the headset to accept the launch reply",
            Stage::AwaitCodeGenerationAck => "waiting for the headset to acknowledge the code step",
            Stage::AwaitPairingAck => "waiting for the headset to finish the launch pairing step",
            Stage::AwaitEcho => "waiting for the headset's first clock-sync message",
            Stage::Established => "established",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    Timeout(Stage),
    PeerClosed(Stage),
    /// The headset sent `InviteError`.
    HeadsetRejected(Stage),
    /// The headset sent `Bye`.
    HeadsetClosed(Stage),
    Unexpected {
        got: MessageType,
        stage: Stage,
    },
    Malformed {
        stage: Stage,
        detail: String,
    },
}

impl Failure {
    pub fn guidance(&self) -> String {
        match self {
            Failure::Timeout(s) => format!("Timed out {}.", s.describe()),
            Failure::PeerClosed(s) => format!("The headset disconnected while {}.", s.describe()),
            Failure::HeadsetRejected(s) => {
                format!("The headset rejected the launch while {}.", s.describe())
            }
            Failure::HeadsetClosed(Stage::Established) => "The headset ended the session.".into(),
            Failure::HeadsetClosed(s) => {
                format!("The headset ended the session while {}.", s.describe())
            }
            Failure::Unexpected { got, stage } => {
                format!("Unexpected {got:?} message while {}.", stage.describe())
            }
            Failure::Malformed { stage, detail } => {
                format!(
                    "Unreadable data from the headset while {}: {detail}.",
                    stage.describe()
                )
            }
        }
    }
}

/// Progress of the RUNTIMEIPC startup exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeIpc {
    OfferSent,
    HeadsetOfferReceived,
    ConfirmSent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    Reached(Stage),
    RuntimeIpc(RuntimeIpc),
    Failed(Failure),
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Output {
    /// Bytes to write on the server socket.
    pub to_peer: Vec<u8>,
    pub notices: Vec<Notice>,
}

/// Per-stage limits in milliseconds.
#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    pub invite_ms: u64,
    pub step_ms: u64,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            invite_ms: 30_000,
            step_ms: 10_000,
        }
    }
}

#[derive(Debug)]
pub struct ControlSession {
    stage: Stage,
    timeouts: Timeouts,
    decoder: FrameDecoder,
    next_seq: u32,
    session: (u16, u64),
    echo_id: u32,
    failure: Option<Failure>,
    deadline: Option<u64>,
    topics: BTreeMap<(u8, u8), u64>,
    local_caps: Capabilities,
    ripc_receiver: StartupReceiver,
    peer_caps: Option<Capabilities>,
    ripc_started: bool,
    ripc_confirmed: bool,
    ripc_seq: u32,
}

impl ControlSession {
    pub fn new(timeouts: Timeouts, now_ms: u64) -> Self {
        Self {
            stage: Stage::AwaitInvite,
            deadline: Some(now_ms.saturating_add(timeouts.invite_ms)),
            timeouts,
            decoder: FrameDecoder::new(),
            next_seq: 0,
            session: (0, 0),
            echo_id: 1,
            failure: None,
            topics: BTreeMap::new(),
            local_caps: Capabilities {
                ids: ripc::PC_CAPABILITY_IDS.to_vec(),
                system_id: 1,
                process_id: 0,
                transport_name: ripc::TRANSPORT_NAME.to_vec(),
            },
            ripc_receiver: StartupReceiver::new(),
            peer_caps: None,
            ripc_started: false,
            ripc_confirmed: false,
            ripc_seq: 0,
        }
    }

    /// Set the endpoint identity announced to the headset (random per run; never logged).
    pub fn with_runtime_identity(mut self, system_id: u64, process_id: u32) -> Self {
        self.local_caps.system_id = system_id;
        self.local_caps.process_id = process_id;
        self
    }

    pub fn stage(&self) -> Stage {
        self.stage
    }

    pub fn failure(&self) -> Option<&Failure> {
        self.failure.as_ref()
    }

    pub fn is_finished(&self) -> bool {
        self.failure.is_some()
    }

    pub fn next_deadline(&self) -> Option<u64> {
        self.deadline
    }

    /// Frames seen on topic channels (not the built-in channel), by `(class, channel)`.
    pub fn topic_counts(&self) -> &BTreeMap<(u8, u8), u64> {
        &self.topics
    }

    pub fn on_bytes(&mut self, now_ms: u64, bytes: &[u8]) -> Output {
        let mut out = Output::default();
        if self.is_finished() {
            return out;
        }
        self.decoder.push(bytes);
        while let Some(frame) = self.decoder.next_frame() {
            if self.is_finished() {
                break;
            }
            if (frame.header.class, frame.header.channel) != (builtin::CLASS, builtin::CHANNEL) {
                *self
                    .topics
                    .entry((frame.header.class, frame.header.channel))
                    .or_default() += 1;
                if frame.header.channel == ripc::RUNTIMEIPC {
                    if let Some(caps) = self.ripc_receiver.receive(&frame) {
                        self.peer_caps = Some(caps);
                        out.notices
                            .push(Notice::RuntimeIpc(RuntimeIpc::HeadsetOfferReceived));
                        self.finish_ripc(&mut out);
                    }
                }
                continue;
            }
            match Builtin::parse(&frame) {
                Ok(m) => self.on_builtin(now_ms, m, &mut out),
                Err(e) => self.fail(
                    Failure::Malformed {
                        stage: self.stage,
                        detail: e.to_string(),
                    },
                    &mut out,
                ),
            }
        }
        out
    }

    pub fn tick(&mut self, now_ms: u64) -> Output {
        let mut out = Output::default();
        if !self.is_finished() && self.deadline.is_some_and(|d| now_ms >= d) {
            self.fail(Failure::Timeout(self.stage), &mut out);
        }
        out
    }

    pub fn peer_closed(&mut self, _now_ms: u64) -> Output {
        let mut out = Output::default();
        if !self.is_finished() {
            self.fail(Failure::PeerClosed(self.stage), &mut out);
        }
        out
    }

    fn fail(&mut self, f: Failure, out: &mut Output) {
        self.deadline = None;
        out.notices.push(Notice::Failed(f.clone()));
        self.failure = Some(f);
    }

    fn advance(&mut self, now_ms: u64, to: Stage, out: &mut Output) {
        self.stage = to;
        self.deadline =
            (to != Stage::Established).then(|| now_ms.saturating_add(self.timeouts.step_ms));
        out.notices.push(Notice::Reached(to));
    }

    fn send(
        &mut self,
        message_type: MessageType,
        body: Vec<u8>,
        flags: u32,
        id: u32,
        out: &mut Output,
    ) {
        let m = Builtin {
            seq: self.next_seq,
            message_type,
            flags,
            id,
            body,
        };
        self.next_seq += 1;
        out.to_peer
            .extend(m.encode().expect("bodies are small and 4-aligned"));
    }

    fn send_plain(&mut self, t: MessageType, body: Vec<u8>, out: &mut Output) {
        self.send(t, body, builtin::DEFAULT_FLAGS, 1, out);
    }

    fn on_builtin(&mut self, now_ms: u64, m: Builtin, out: &mut Output) {
        let stage = self.stage;
        match (stage, m.message_type) {
            (_, MessageType::InviteError) => self.fail(Failure::HeadsetRejected(stage), out),
            (_, MessageType::Bye) => self.fail(Failure::HeadsetClosed(stage), out),
            (Stage::AwaitInvite, MessageType::Invite) => match read_invite_session(&m.body) {
                Ok(s) => {
                    self.session = s;
                    self.send_plain(MessageType::InviteOk, build_stream_ok(), out);
                    self.advance(now_ms, Stage::AwaitInviteAck, out);
                }
                Err(e) => self.fail(
                    Failure::Malformed {
                        stage,
                        detail: e.to_string(),
                    },
                    out,
                ),
            },
            (Stage::AwaitInviteAck, MessageType::InviteAck) => {
                let (t, id) = self.session;
                self.send_plain(
                    MessageType::CodeGeneration,
                    build_stream_code_generation(t, id),
                    out,
                );
                self.advance(now_ms, Stage::AwaitCodeGenerationAck, out);
            }
            (Stage::AwaitCodeGenerationAck, MessageType::CodeGenerationAck) => {
                let (t, id) = self.session;
                // The launch Pairing carries no port: the headset is already connected.
                self.send_plain(MessageType::Pairing, build_pairing(t, id, 0), out);
                self.advance(now_ms, Stage::AwaitPairingAck, out);
            }
            // PairingAck is message nibble 0.
            (Stage::AwaitPairingAck, MessageType::Other(0)) => {
                self.send_echo_request(now_ms, out);
                self.advance(now_ms, Stage::AwaitEcho, out);
            }
            (Stage::AwaitEcho | Stage::Established, MessageType::Echo) => {
                if m.flags & 0x10 == 0 {
                    // A request: answer it. (A headset's first request may have no body.)
                    if let Some(req) = EchoBody::parse(&m.body) {
                        let now_ns = (now_ms as i64).saturating_mul(1_000_000);
                        let reply = EchoBody {
                            request_timestamp: req.sent_at,
                            received_at: now_ns,
                            sent_at: now_ns,
                            clock_offset: 0,
                        };
                        self.send(MessageType::Echo, reply.encode(), 0x10, m.id, out);
                    }
                }
                if stage == Stage::AwaitEcho {
                    self.advance(now_ms, Stage::Established, out);
                    self.start_topics(out);
                }
            }
            (_, got) => self.fail(Failure::Unexpected { got, stage }, out),
        }
    }

    /// Begin the topics once the handshake is done: audio control and our RUNTIMEIPC offer.
    fn start_topics(&mut self, out: &mut Output) {
        for f in ripc::audio_control_startup() {
            out.to_peer.extend(f.encode());
        }
        self.send_ripc(KIND_PC_OFFER, self.local_caps.clone(), out);
        self.ripc_started = true;
        out.notices.push(Notice::RuntimeIpc(RuntimeIpc::OfferSent));
        self.finish_ripc(out);
    }

    fn send_ripc(&mut self, kind: u16, caps: Capabilities, out: &mut Output) {
        let body = caps.encode().expect("capability lists are short");
        let frames = ripc::message_frames(self.ripc_seq, kind, &body).expect("small body");
        self.ripc_seq += 4;
        for f in frames {
            out.to_peer.extend(f.encode());
        }
    }

    /// Confirm once both our offer is out and the headset's has arrived.
    fn finish_ripc(&mut self, out: &mut Output) {
        let (true, false, Some(peer)) = (
            self.ripc_started,
            self.ripc_confirmed,
            self.peer_caps.as_ref(),
        ) else {
            return;
        };
        let ids = ripc::negotiate(&self.local_caps, peer);
        self.ripc_confirmed = true;
        self.send_ripc(KIND_CONFIRM, Capabilities::ids_only(ids), out);
        out.notices
            .push(Notice::RuntimeIpc(RuntimeIpc::ConfirmSent));
    }

    fn send_echo_request(&mut self, now_ms: u64, out: &mut Output) {
        let now_ns = (now_ms as i64).saturating_mul(1_000_000);
        let body = EchoBody {
            request_timestamp: now_ns,
            received_at: 0,
            sent_at: now_ns,
            clock_offset: 0,
        };
        let id = self.echo_id;
        self.echo_id += 1;
        self.send(MessageType::Echo, body.encode(), 0, id, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unlink_proto::capnp::Builder;
    use unlink_proto::transport::Frame;

    fn quest(seq: u32, t: MessageType, body: Vec<u8>) -> Vec<u8> {
        Builtin::new(seq, t, body).encode().unwrap()
    }

    fn invite_body(session_type: u16, id: u64) -> Vec<u8> {
        let mut b = Builder::new(7, 13);
        b.set_u16(0, session_type).set_u64(48, id);
        b.finish()
    }

    fn frames(bytes: &[u8]) -> Vec<Builtin> {
        let mut d = FrameDecoder::new();
        d.push(bytes);
        std::iter::from_fn(|| d.next_frame())
            .filter(|f| (f.header.class, f.header.channel) == (builtin::CLASS, builtin::CHANNEL))
            .map(|f| Builtin::parse(&f).unwrap())
            .collect()
    }

    fn handshake(s: &mut ControlSession) -> Vec<Builtin> {
        let mut sent = Vec::new();
        for (seq, t, body) in [
            (0, MessageType::Invite, invite_body(3, 0xabcd)),
            (1, MessageType::InviteAck, Builder::new(2, 2).finish()),
            (
                2,
                MessageType::CodeGenerationAck,
                Builder::new(2, 0).finish(),
            ),
            (3, MessageType::Other(0), Builder::new(2, 0).finish()),
        ] {
            sent.extend(frames(&s.on_bytes(10, &quest(seq, t, body)).to_peer));
        }
        sent
    }

    #[test]
    fn full_handshake_sends_the_documented_sequence() {
        let mut s = ControlSession::new(Timeouts::default(), 0);
        let sent = handshake(&mut s);
        let kinds: Vec<_> = sent.iter().map(|m| (m.seq, m.message_type)).collect();
        assert_eq!(
            kinds,
            [
                (0, MessageType::InviteOk),
                (1, MessageType::CodeGeneration),
                (2, MessageType::Pairing),
                (3, MessageType::Echo)
            ]
        );
        assert_eq!(sent[0].body, build_stream_ok());
        assert_eq!(read_invite_session(&sent[1].body).unwrap().0, 3);
        let root = unlink_proto::capnp::Message::parse(&sent[1].body)
            .unwrap()
            .root()
            .unwrap();
        assert_eq!(root.u64_at(8), 0xabcd, "session id echoed");
        assert_eq!(
            unlink_proto::pairing::parse_pairing_port(&sent[2].body).unwrap(),
            0
        );
        assert_eq!(
            (sent[3].flags & 0x10, sent[3].body.len()),
            (0, 32),
            "request"
        );
        assert_eq!(s.stage(), Stage::AwaitEcho);
        // The first Echo from the headset (a request, even an empty one) completes the handshake.
        let out = s.on_bytes(20, &quest(4, MessageType::Echo, vec![]));
        assert_eq!(
            out.notices,
            [
                Notice::Reached(Stage::Established),
                Notice::RuntimeIpc(RuntimeIpc::OfferSent)
            ]
        );
        assert!(
            frames(&out.to_peer).is_empty(),
            "an unreadable request body is not answered; only topics start"
        );
        assert_eq!(s.next_deadline(), None);
    }

    fn headset_offer(seq: u32) -> Vec<u8> {
        let caps = Capabilities {
            ids: vec![1, 2],
            system_id: 99,
            process_id: 7,
            transport_name: b"link".to_vec(),
        };
        ripc::message_frames(seq, ripc::KIND_HEADSET_OFFER, &caps.encode().unwrap())
            .unwrap()
            .iter()
            .flat_map(Frame::encode)
            .collect()
    }

    fn topic_frames(bytes: &[u8]) -> Vec<Frame> {
        let mut d = FrameDecoder::new();
        d.push(bytes);
        std::iter::from_fn(|| d.next_frame()).collect()
    }

    #[test]
    fn topics_start_when_established_and_confirm_after_the_headset_offer() {
        let mut s = ControlSession::new(Timeouts::default(), 0).with_runtime_identity(5, 6);
        handshake(&mut s);
        let started = s.on_bytes(20, &quest(4, MessageType::Echo, vec![]));
        assert!(
            started
                .notices
                .contains(&Notice::RuntimeIpc(RuntimeIpc::OfferSent))
        );
        let sent = topic_frames(&started.to_peer);
        let tags: Vec<_> = sent.iter().map(|f| f.header.channel).collect();
        assert_eq!(tags, [0x1a, 0x1a, 0x1f, 0x1f, 0x1f, 0x1f]);
        assert_eq!(sent[5].header.class, 0x18, "capabilities body");
        let out = s.on_bytes(30, &headset_offer(0));
        assert_eq!(
            out.notices,
            [
                Notice::RuntimeIpc(RuntimeIpc::HeadsetOfferReceived),
                Notice::RuntimeIpc(RuntimeIpc::ConfirmSent)
            ]
        );
        let confirm = topic_frames(&out.to_peer);
        let seqs: Vec<u32> = confirm
            .iter()
            .map(|f| u32::from_le_bytes(f.payload[..4].try_into().unwrap()))
            .collect();
        assert_eq!(seqs, [4, 5, 6, 7], "continues after our offer");
        let kind = u16::from_le_bytes(confirm[2].payload[10..12].try_into().unwrap());
        assert_eq!(kind, ripc::KIND_CONFIRM);
        // Only once.
        assert!(s.on_bytes(40, &headset_offer(0)).to_peer.is_empty());
    }

    #[test]
    fn a_headset_offer_arriving_with_the_echo_is_confirmed_too() {
        let mut s = ControlSession::new(Timeouts::default(), 0);
        handshake(&mut s);
        let mut wire = quest(4, MessageType::Echo, vec![]);
        wire.extend(headset_offer(0));
        let out = s.on_bytes(20, &wire);
        assert_eq!(
            out.notices.last(),
            Some(&Notice::RuntimeIpc(RuntimeIpc::ConfirmSent))
        );
    }

    #[test]
    fn runtime_ipc_frames_are_still_counted_and_never_panic_on_junk() {
        let mut s = ControlSession::new(Timeouts::default(), 0);
        handshake(&mut s);
        s.on_bytes(20, &quest(4, MessageType::Echo, vec![]));
        let junk = Frame::new(0x18, ripc::RUNTIMEIPC, vec![0xff; 8])
            .unwrap()
            .encode();
        assert!(s.on_bytes(30, &junk).to_peer.is_empty());
        assert_eq!(s.topic_counts().get(&(0x18, 0x1f)), Some(&1));
        assert!(!s.is_finished());
    }

    #[test]
    fn echo_requests_are_answered_and_replies_are_not() {
        let mut s = ControlSession::new(Timeouts::default(), 0);
        handshake(&mut s);
        let req = EchoBody {
            request_timestamp: 0,
            received_at: 0,
            sent_at: 777,
            clock_offset: 0,
        };
        let m = Builtin {
            seq: 4,
            message_type: MessageType::Echo,
            flags: 0,
            id: 9,
            body: req.encode(),
        };
        let out = s.on_bytes(50, &m.encode().unwrap());
        let reply = &frames(&out.to_peer)[0];
        assert_eq!((reply.flags & 0x10, reply.id, reply.seq), (0x10, 9, 4));
        let body = EchoBody::parse(&reply.body).unwrap();
        assert_eq!(
            (body.request_timestamp, body.received_at),
            (777, 50_000_000)
        );
        let as_reply = Builtin { flags: 0x10, ..m };
        assert!(
            s.on_bytes(60, &as_reply.encode().unwrap())
                .to_peer
                .is_empty()
        );
    }

    #[test]
    fn topic_frames_are_counted_not_interpreted() {
        let mut s = ControlSession::new(Timeouts::default(), 0);
        handshake(&mut s);
        s.on_bytes(20, &quest(4, MessageType::Echo, vec![]));
        let mut bytes = Vec::new();
        for (class, tag) in [(0x10, 0x1a), (0x10, 0x1a), (0x18, 0x22)] {
            bytes.extend(Frame::new(class, tag, vec![0; 8]).unwrap().encode());
        }
        let out = s.on_bytes(30, &bytes);
        assert_eq!(out, Output::default());
        assert_eq!(s.topic_counts().get(&(0x10, 0x1a)), Some(&2));
        assert_eq!(s.topic_counts().get(&(0x18, 0x22)), Some(&1));
        assert!(!s.is_finished());
    }

    #[test]
    fn chunking_never_changes_the_result() {
        let mut whole = ControlSession::new(Timeouts::default(), 0);
        let wire: Vec<u8> = [
            quest(0, MessageType::Invite, invite_body(3, 5)),
            quest(1, MessageType::InviteAck, Builder::new(2, 2).finish()),
        ]
        .concat();
        let a = whole.on_bytes(1, &wire);
        let mut split = ControlSession::new(Timeouts::default(), 0);
        let mut b = Output::default();
        for byte in &wire {
            let o = split.on_bytes(1, std::slice::from_ref(byte));
            b.to_peer.extend(o.to_peer);
            b.notices.extend(o.notices);
        }
        assert_eq!(a, b);
    }

    #[test]
    fn every_stage_times_out() {
        let t = Timeouts::default();
        let mut s = ControlSession::new(t, 0);
        assert_eq!(s.next_deadline(), Some(t.invite_ms));
        assert!(s.tick(t.invite_ms - 1).notices.is_empty());
        assert_eq!(
            s.tick(t.invite_ms).notices,
            [Notice::Failed(Failure::Timeout(Stage::AwaitInvite))]
        );
        let mut s = ControlSession::new(t, 0);
        s.on_bytes(5, &quest(0, MessageType::Invite, invite_body(3, 1)));
        assert_eq!(s.next_deadline(), Some(5 + t.step_ms));
        s.tick(5 + t.step_ms);
        assert_eq!(s.failure(), Some(&Failure::Timeout(Stage::AwaitInviteAck)));
        // Terminal: nothing revives it.
        assert_eq!(
            s.on_bytes(6, &quest(1, MessageType::InviteAck, vec![])),
            Output::default()
        );
    }

    #[test]
    fn errors_bye_close_and_disorder_are_reported_with_the_stage() {
        let mut s = ControlSession::new(Timeouts::default(), 0);
        s.on_bytes(1, &quest(0, MessageType::InviteError, vec![]));
        assert_eq!(
            s.failure(),
            Some(&Failure::HeadsetRejected(Stage::AwaitInvite))
        );

        let mut s = ControlSession::new(Timeouts::default(), 0);
        handshake(&mut s);
        s.on_bytes(2, &quest(9, MessageType::Bye, vec![]));
        assert_eq!(s.failure(), Some(&Failure::HeadsetClosed(Stage::AwaitEcho)));

        let mut s = ControlSession::new(Timeouts::default(), 0);
        s.on_bytes(1, &quest(0, MessageType::Pairing, vec![]));
        assert_eq!(
            s.failure(),
            Some(&Failure::Unexpected {
                got: MessageType::Pairing,
                stage: Stage::AwaitInvite
            })
        );

        let mut s = ControlSession::new(Timeouts::default(), 0);
        s.on_bytes(
            1,
            &quest(0, MessageType::Invite, vec![1, 2, 3, 4, 5, 6, 7, 8]),
        );
        assert!(matches!(
            s.failure(),
            Some(Failure::Malformed {
                stage: Stage::AwaitInvite,
                ..
            })
        ));

        let mut s = ControlSession::new(Timeouts::default(), 0);
        s.peer_closed(1);
        assert_eq!(s.failure(), Some(&Failure::PeerClosed(Stage::AwaitInvite)));
        assert!(s.failure().unwrap().guidance().contains("disconnected"));
    }

    #[test]
    fn inconsistent_builtin_framing_is_malformed() {
        let mut s = ControlSession::new(Timeouts::default(), 0);
        let mut payload = vec![0u8; 16];
        payload[4..8].copy_from_slice(&((100u32 << 12) | 0xc81).to_le_bytes());
        s.on_bytes(
            1,
            &Frame::new(builtin::CLASS, builtin::CHANNEL, payload)
                .unwrap()
                .encode(),
        );
        assert!(matches!(s.failure(), Some(Failure::Malformed { .. })));
    }
}
