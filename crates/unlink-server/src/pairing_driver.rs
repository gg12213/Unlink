//! Sans-IO pairing driver: glues TLS, control-message framing and the pairing
//! state machine together for one headset connection.
//!
//! Bytes read from the headset's *client* socket go in through
//! [`PairingDriver::on_bytes`]; bytes to write on the *server* socket come out
//! in [`Output::to_peer`]. The driver performs no I/O, reads no clock (callers
//! pass `now_ms`) and owns no randomness (the caller supplies it), so every
//! path is testable with fakes. After it reports a terminal notice
//! ([`Notice::Paired`] or [`Notice::Failed`]) it ignores further input.

use sha2::{Digest, Sha256};
use unlink_proto::ProtoError;
use unlink_proto::control::{ControlMessage, ControlStream, MessageType};
use unlink_proto::pairing::{
    build_code_generation, build_pairing, build_process_recovered, tls_pairing_channel,
};
use unlink_proto::pairing_code::ConfirmationCode;
use unlink_tls::{
    Randomness, ServerHandshake, ServerIdentity, Session, SessionEvent, TlsError,
    plaintext_fatal_alert,
};

use crate::pairing_machine::{
    Action, Config, Event, Failure, Outgoing, PairedOutcome, PairingMachine, Secret64, Timeouts,
};

/// First field of the outer header, mirrored from what the headset sends (note 11 section 10.2).
const OUTER_FIELD0: u16 = 0x0110;

/// Builds the Cap'n Proto body of `InviteOk`. A trait so tests can inject faults.
pub trait InviteOkEncoder {
    fn encode(
        &self,
        session_type: u16,
        session_id: u64,
        server_value_commitment: &[u8; 32],
    ) -> Result<Vec<u8>, String>;
}

/// The real encoder: [`unlink_proto::pairing::build_invite_ok`].
#[derive(Debug, Default, Clone, Copy)]
pub struct OfficialInviteOk;

impl InviteOkEncoder for OfficialInviteOk {
    fn encode(
        &self,
        session_type: u16,
        session_id: u64,
        commitment: &[u8; 32],
    ) -> Result<Vec<u8>, String> {
        Ok(unlink_proto::pairing::build_invite_ok(
            session_type,
            session_id,
            commitment,
        ))
    }
}

/// Test encoder that always fails, to exercise the failure path.
#[cfg(test)]
#[derive(Debug, Default, Clone, Copy)]
pub struct FailingInviteOk;

#[cfg(test)]
impl InviteOkEncoder for FailingInviteOk {
    fn encode(&self, _: u16, _: u64, _: &[u8; 32]) -> Result<Vec<u8>, String> {
        Err("encoder refused".into())
    }
}

#[derive(Debug)]
pub struct DriverConfig {
    pub identity: ServerIdentity,
    pub randomness: Randomness,
    pub server_value: Secret64,
    pub trusted_fingerprint: Option<[u8; 32]>,
    pub launch_port: u16,
    pub timeouts: Timeouts,
    /// Limit for the TLS handshake, in milliseconds.
    pub tls_timeout_ms: u64,
}

/// Why a connection ended without pairing.
#[derive(Debug, PartialEq, Eq)]
pub enum DriverFailure {
    Tls(TlsError),
    Pairing(Failure),
    TlsTimeout,
    Protocol(String),
    Encode(String),
}

impl DriverFailure {
    /// Actionable text for the CLI.
    pub fn guidance(&self) -> String {
        match self {
            DriverFailure::Tls(e) => format!("The secure connection with the headset failed ({e}). Try again from the headset's Link screen."),
            DriverFailure::TlsTimeout => "The secure connection with the headset timed out. Check that the headset is awake and on the same network.".into(),
            DriverFailure::Pairing(f) => f.guidance(),
            DriverFailure::Protocol(d) => format!("The headset sent data this version cannot read ({d})."),
            DriverFailure::Encode(d) => format!("Cannot continue pairing: {d}."),
        }
    }
}

/// Progress reports for the CLI. None contain secrets except `ShowCode`/`Paired`,
/// which the caller must display or persist but never log.
#[derive(Debug, PartialEq, Eq)]
pub enum Notice {
    TlsEstablished,
    InviteReceived { session_type: u16 },
    ShowCode(ConfirmationCode),
    Paired(PairedOutcome),
    Failed(DriverFailure),
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Output {
    /// Bytes for the headset's server-read socket.
    pub to_peer: Vec<u8>,
    pub notices: Vec<Notice>,
}

#[allow(clippy::large_enum_variant)] // one value per connection; boxing buys nothing
enum Phase {
    Tls {
        handshake: ServerHandshake,
        deadline: u64,
    },
    Pairing {
        session: Session,
        machine: PairingMachine,
        stream: ControlStream,
        next_seq: u32,
    },
    Finished,
}

pub struct PairingDriver<E: InviteOkEncoder> {
    cfg: DriverConfigRest,
    encoder: E,
    phase: Phase,
}

impl<E: InviteOkEncoder> std::fmt::Debug for PairingDriver<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PairingDriver")
    }
}

/// Config pieces kept after the identity moves into the TLS handshake.
struct DriverConfigRest {
    server_value: Secret64,
    server_fingerprint: [u8; 32],
    trusted_fingerprint: Option<[u8; 32]>,
    launch_port: u16,
    timeouts: Timeouts,
}

impl<E: InviteOkEncoder> PairingDriver<E> {
    pub fn new(cfg: DriverConfig, encoder: E, now_ms: u64) -> Self {
        let server_fingerprint: [u8; 32] = Sha256::digest(&cfg.identity.certificate_der).into();
        Self {
            cfg: DriverConfigRest {
                server_value: cfg.server_value,
                server_fingerprint,
                trusted_fingerprint: cfg.trusted_fingerprint,
                launch_port: cfg.launch_port,
                timeouts: cfg.timeouts,
            },
            encoder,
            phase: Phase::Tls {
                handshake: ServerHandshake::new(cfg.identity, cfg.randomness),
                deadline: now_ms.saturating_add(cfg.tls_timeout_ms),
            },
        }
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.phase, Phase::Finished)
    }

    /// When the caller should next call [`PairingDriver::tick`].
    pub fn next_deadline(&self) -> Option<u64> {
        match &self.phase {
            Phase::Tls { deadline, .. } => Some(*deadline),
            Phase::Pairing { machine, .. } => machine.next_deadline(),
            Phase::Finished => None,
        }
    }

    /// Bytes arrived from the headset's client socket.
    pub fn on_bytes(&mut self, now_ms: u64, bytes: &[u8]) -> Output {
        let mut out = Output::default();
        match &mut self.phase {
            Phase::Tls { handshake, .. } => match handshake.feed(bytes) {
                Ok(reply) => {
                    out.to_peer = reply;
                    if handshake.is_established() {
                        self.enter_pairing(now_ms, &mut out);
                    }
                }
                Err(e) => {
                    out.to_peer = plaintext_fatal_alert(e.alert());
                    self.finish_failed(DriverFailure::Tls(e), &mut out);
                }
            },
            Phase::Pairing { session, .. } => {
                session.push(bytes);
                self.pump(now_ms, &mut out);
            }
            Phase::Finished => {}
        }
        out
    }

    pub fn user_confirmed(&mut self, now_ms: u64) -> Output {
        self.machine_event(now_ms, Event::UserConfirmed)
    }

    pub fn user_rejected(&mut self, now_ms: u64) -> Output {
        self.machine_event(now_ms, Event::UserRejected)
    }

    pub fn peer_closed(&mut self, now_ms: u64) -> Output {
        match self.phase {
            Phase::Tls { .. } => self.fail_now(DriverFailure::Tls(TlsError::Failed)),
            _ => self.machine_event(now_ms, Event::PeerClosed),
        }
    }

    pub fn cancel(&mut self, now_ms: u64) -> Output {
        match self.phase {
            Phase::Tls { .. } => self.fail_now(DriverFailure::Pairing(Failure::Cancelled)),
            _ => self.machine_event(now_ms, Event::Cancel),
        }
    }

    pub fn tick(&mut self, now_ms: u64) -> Output {
        match &self.phase {
            Phase::Tls { deadline, .. } if now_ms >= *deadline => {
                self.fail_now(DriverFailure::TlsTimeout)
            }
            Phase::Tls { .. } | Phase::Finished => Output::default(),
            Phase::Pairing { .. } => self.machine_event(now_ms, Event::Tick),
        }
    }

    fn fail_now(&mut self, f: DriverFailure) -> Output {
        let mut out = Output::default();
        self.finish_failed(f, &mut out);
        out
    }

    fn finish_failed(&mut self, f: DriverFailure, out: &mut Output) {
        self.phase = Phase::Finished;
        out.notices.push(Notice::Failed(f));
    }

    fn enter_pairing(&mut self, now_ms: u64, out: &mut Output) {
        let Phase::Tls { handshake, .. } = std::mem::replace(&mut self.phase, Phase::Finished)
        else {
            return;
        };
        let (session, established) = match handshake.into_session() {
            Ok(x) => x,
            Err(e) => return self.finish_failed(DriverFailure::Tls(e), out),
        };
        out.notices.push(Notice::TlsEstablished);
        let machine = PairingMachine::new(
            Config {
                timeouts: self.cfg.timeouts,
                server_value: self.cfg.server_value.clone(),
                server_fingerprint: self.cfg.server_fingerprint,
                client_fingerprint: established.client_fingerprint,
                trusted_fingerprint: self.cfg.trusted_fingerprint,
                launch_port: self.cfg.launch_port,
            },
            now_ms,
        );
        self.phase = Phase::Pairing {
            session,
            machine,
            stream: ControlStream::default(),
            next_seq: 0,
        };
        self.pump(now_ms, out); // bytes may already be buffered behind the client's Finished
    }

    /// Decrypt everything buffered and run each complete message through the machine.
    fn pump(&mut self, now_ms: u64, out: &mut Output) {
        loop {
            let event = match &mut self.phase {
                Phase::Pairing { session, .. } => session.next_event(),
                _ => return,
            };
            match event {
                Ok(Some(SessionEvent::Data(d))) => {
                    tracing::debug!(len = d.len(), "decrypted application data");
                    if let Phase::Pairing { stream, .. } = &mut self.phase {
                        stream.push(&d);
                    }
                }
                Ok(Some(SessionEvent::Closed)) => {
                    return self.apply(now_ms, Event::PeerClosed, out);
                }
                Ok(None) => {
                    tracing::debug!("tls: waiting for more record bytes");
                    return;
                }
                Err(e) => return self.finish_failed(DriverFailure::Tls(e), out),
            }
            loop {
                let next = match &mut self.phase {
                    Phase::Pairing { stream, .. } => stream.next_message(),
                    _ => return,
                };
                match next {
                    Ok(Some(m)) => {
                        tracing::debug!(kind = ?m.message_type, capnp_len = m.capnp.len(), "received control message");
                        if m.message_type == MessageType::InviteError {
                            log_error_fields(&m.capnp);
                        }
                        if m.message_type == MessageType::Invite {
                            if let Ok(inv) = unlink_proto::pairing::Invite::parse(&m.capnp) {
                                out.notices.push(Notice::InviteReceived {
                                    session_type: inv.session_type,
                                });
                            }
                        }
                        self.apply(
                            now_ms,
                            Event::Message {
                                message_type: m.message_type,
                                capnp: m.capnp,
                            },
                            out,
                        );
                        if self.is_finished() {
                            return;
                        }
                    }
                    Ok(None) => {
                        if let Phase::Pairing { stream, .. } = &self.phase {
                            let (buffered, word0) = stream.diagnostics();
                            tracing::debug!(buffered, wrapper_word0 = ?word0.map(|w| format!("{w:#010x}")), "control stream incomplete");
                        }
                        break;
                    }
                    Err(e) => {
                        return self.finish_failed(DriverFailure::Protocol(e.to_string()), out);
                    }
                }
            }
        }
    }

    fn machine_event(&mut self, now_ms: u64, event: Event) -> Output {
        let mut out = Output::default();
        self.apply(now_ms, event, &mut out);
        out
    }

    fn apply(&mut self, now_ms: u64, event: Event, out: &mut Output) {
        let Phase::Pairing { machine, .. } = &mut self.phase else {
            return;
        };
        let actions = machine.handle(now_ms, event);
        let failure = machine.failure().cloned();
        let paired = machine.is_paired();
        for a in actions {
            match a {
                Action::ShowCode(c) => out.notices.push(Notice::ShowCode(c)),
                Action::Paired(p) => out.notices.push(Notice::Paired(p)),
                Action::Send(o) => {
                    if let Err(e) = self.send(o, out) {
                        return self.finish_failed(DriverFailure::Encode(e), out);
                    }
                }
            }
        }
        if let Some(f) = failure {
            self.finish_failed(DriverFailure::Pairing(f), out);
        } else if paired {
            self.phase = Phase::Finished;
        }
    }

    fn send(&mut self, o: Outgoing, out: &mut Output) -> Result<(), String> {
        let (message_type, capnp) = match o {
            Outgoing::InviteOk {
                session_type,
                session_id,
                server_value_commitment,
            } => (
                MessageType::InviteOk,
                self.encoder
                    .encode(session_type, session_id, &server_value_commitment)?,
            ),
            Outgoing::CodeGeneration {
                session_type,
                session_id,
                server_value,
            } => (
                MessageType::CodeGeneration,
                build_code_generation(session_type, session_id, &server_value.0),
            ),
            Outgoing::Pairing {
                session_type,
                session_id,
                launch_port,
            } => (
                MessageType::Pairing,
                build_pairing(session_type, session_id, launch_port),
            ),
            Outgoing::ProcessRecovered { session_id } => (
                MessageType::ProcessRecovered,
                build_process_recovered(session_id),
            ),
        };
        tracing::debug!(kind = ?message_type, capnp_len = capnp.len(), "sending control message");
        let Phase::Pairing {
            session, next_seq, ..
        } = &mut self.phase
        else {
            return Err("session closed".into());
        };
        let field1 = tls_pairing_channel(message_type).ok_or("no channel id for message type")?;
        let bytes = ControlMessage {
            field0: OUTER_FIELD0,
            field1,
            seq: *next_seq,
            message_type,
            capnp,
        }
        .encode()
        .map_err(|e: ProtoError| e.to_string())?;
        *next_seq += 1;
        out.to_peer.extend(session.seal(&bytes));
        Ok(())
    }
}

/// Debug-log the numeric fields of an `InviteError` from the headset so a rejection can be
/// diagnosed. Only the root's data words and pointer count are logged: no byte lists, so no
/// pairing material or text.
fn log_error_fields(capnp: &[u8]) {
    let Ok(root) = unlink_proto::capnp::Message::parse(capnp).and_then(|m| m.root()) else {
        tracing::debug!("InviteError body did not parse");
        return;
    };
    let words: Vec<String> = (0..root.data_words())
        .map(|i| format!("{:#018x}", root.u64_at(i * 8)))
        .collect();
    tracing::debug!(data_words = ?words, pointers = root.pointer_count(), "InviteError fields");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> DriverConfig {
        let g = unlink_tls::generate_identity(1_700_000_000).unwrap();
        DriverConfig {
            identity: g.identity,
            randomness: Randomness::generate().unwrap(),
            server_value: Secret64([7; 64]),
            trusted_fingerprint: None,
            launch_port: 52161,
            timeouts: Timeouts::default(),
            tls_timeout_ms: 10_000,
        }
    }

    #[test]
    fn tls_stage_times_out_and_then_ignores_input() {
        let mut d = PairingDriver::new(config(), FailingInviteOk, 100);
        assert_eq!(d.next_deadline(), Some(10_100));
        assert!(d.tick(10_099).notices.is_empty());
        let out = d.tick(10_100);
        assert_eq!(out.notices, vec![Notice::Failed(DriverFailure::TlsTimeout)]);
        assert!(d.is_finished());
        assert_eq!(d.on_bytes(10_101, b"anything"), Output::default());
        assert!(d.tick(99_999).notices.is_empty());
    }

    #[test]
    fn garbage_during_tls_fails_with_an_alert() {
        let mut d = PairingDriver::new(config(), FailingInviteOk, 0);
        let out = d.on_bytes(1, &[0xde, 0xad, 0xbe, 0xef, 0, 0]);
        assert_eq!(out.to_peer[0], 21, "a fatal alert record is sent");
        assert!(matches!(
            out.notices.as_slice(),
            [Notice::Failed(DriverFailure::Tls(TlsError::Malformed(_)))]
        ));
        assert!(d.is_finished());
    }

    #[test]
    fn cancel_and_peer_loss_before_tls_completes_are_terminal() {
        let mut d = PairingDriver::new(config(), FailingInviteOk, 0);
        assert_eq!(
            d.cancel(1).notices,
            vec![Notice::Failed(DriverFailure::Pairing(Failure::Cancelled))]
        );
        let mut d = PairingDriver::new(config(), FailingInviteOk, 0);
        assert!(matches!(
            d.peer_closed(1).notices.as_slice(),
            [Notice::Failed(_)]
        ));
        assert!(d.is_finished());
    }

    #[test]
    fn failing_encoder_reports_its_error() {
        assert!(
            FailingInviteOk
                .encode(1, 2, &[0; 32])
                .unwrap_err()
                .contains("refused")
        );
    }
}
