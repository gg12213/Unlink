//! Pairing state machine (protocol note 11 sections 10, 15, 25, 32, 33).
//!
//! Flow: `Invite -> InviteOk -> InviteAck -> CodeGeneration -> CodeGenerationAck
//! -> Pairing -> PairingAck -> Connected (+ ProcessRecovered)`.
//!
//! The machine is pure and single-use: it owns no sockets, clock, randomness or
//! storage. The driver feeds it [`Event`]s with a monotonic millisecond
//! timestamp and performs the returned [`Action`]s. After it reaches a terminal
//! state (`Paired` or `Failed`) it ignores every further event, so late packets
//! cannot revive a finished session; the driver starts a fresh machine for a
//! new attempt.
//!
//! Verified vs assumed: message order and field offsets come from note 11.
//! **Live finding (first headset run):** withholding `Pairing` until the local user
//! typed `y` made the headset answer `InviteError` ("rejected from your PC"). So `Pairing`
//! is sent as soon as `CodeGenerationAck` arrives, as the prototype does. The local user's
//! confirmation of the code now gates only the *commit*: the machine reports `Paired`
//! (which makes the caller store trust) only after both the headset's `PairingAck` and the
//! user's confirmation. `ProcessRecovered` is sent on `PairingAck` regardless, to keep the
//! headset's session alive; nothing is stored unless the user confirms.

use unlink_proto::ProtoError;
use unlink_proto::control::MessageType;
use unlink_proto::pairing::{Bye, Invite, InviteAck};
use unlink_proto::pairing_code::{ConfirmationCode, VALUE_LEN};

use sha2::{Digest, Sha512};

/// A 64-byte secret whose contents never appear in `Debug` output.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret64(pub [u8; 64]);

impl std::fmt::Debug for Secret64 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret64(<redacted>)")
    }
}

/// Per-stage time limits in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// Waiting for the headset's `Invite` after the secure channel is up.
    pub invite_ms: u64,
    /// Waiting for `InviteAck` or `CodeGenerationAck`.
    pub reply_ms: u64,
    /// Waiting for the local user to confirm the code.
    pub user_confirm_ms: u64,
    /// Waiting for the headset's `PairingAck` (includes the user acting on the headset).
    pub pairing_ack_ms: u64,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            invite_ms: 15_000,
            reply_ms: 10_000,
            user_confirm_ms: 120_000,
            pairing_ack_ms: 120_000,
        }
    }
}

/// Inputs to the machine.
#[derive(Debug)]
pub enum Event {
    /// A decoded control message from the headset.
    Message {
        message_type: MessageType,
        capnp: Vec<u8>,
    },
    /// The local user confirmed the displayed code matches the headset's.
    UserConfirmed,
    /// The local user said the codes do not match.
    UserRejected,
    /// Time passed; lets the machine check deadlines.
    Tick,
    /// The secure channel closed or reset.
    PeerClosed,
    /// The operator cancelled (Ctrl-C, shutdown).
    Cancel,
}

/// Messages the driver must send. The driver owns encoding, outer sequence
/// numbers and channel ids (`unlink_proto::pairing::tls_pairing_channel`).
#[derive(Debug, PartialEq, Eq)]
pub enum Outgoing {
    /// Needs the captured-template builder from a later milestone.
    InviteOk {
        session_type: u16,
        session_id: u64,
        server_value_commitment: [u8; 32],
    },
    CodeGeneration {
        session_type: u16,
        session_id: u64,
        server_value: Secret64,
    },
    Pairing {
        session_type: u16,
        session_id: u64,
        launch_port: u16,
    },
    ProcessRecovered {
        session_id: u64,
    },
}

/// Outputs of the machine.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Send(Outgoing),
    /// Show on screen for confirmation. Never log or persist.
    ShowCode(ConfirmationCode),
    /// Pairing succeeded; persist the trust record and install the secret.
    Paired(PairedOutcome),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedOutcome {
    pub session_id: u64,
    pub client_fingerprint: [u8; 32],
    /// `SHA512(clientValue XOR serverValue)` (note 11 section 5.4).
    pub streaming_secret: Secret64,
}

/// Why a pairing attempt ended without success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The headset's certificate differs from the one trusted earlier.
    CertificateMismatch,
    Timeout(Stage),
    UserRejectedCode,
    HeadsetRejected,
    HeadsetClosed,
    ChannelClosed(Stage),
    Cancelled,
    UnexpectedMessage {
        got: MessageType,
        stage: Stage,
    },
    Malformed {
        stage: Stage,
        detail: String,
    },
    StaleSession,
}

impl Failure {
    /// Only a certificate mismatch may be treated as invalid/rotated trust.
    /// Timeouts and closed channels say nothing about the stored credentials.
    pub fn is_certificate_fault(&self) -> bool {
        matches!(self, Failure::CertificateMismatch)
    }

    /// Actionable text for the CLI.
    pub fn guidance(&self) -> String {
        match self {
            Failure::CertificateMismatch => "The headset presented a different certificate than the one trusted earlier. If you reset the headset or its Link settings, run `unlink forget` and pair again; otherwise treat this as untrusted.".into(),
            Failure::Timeout(s) => format!("Timed out {}. Check that the headset is awake and on the same network, then try again. Stored pairing was not changed.", s.waiting_for()),
            Failure::UserRejectedCode => "You rejected the code. Nothing was paired.".into(),
            Failure::HeadsetRejected => "The headset rejected the pairing. Retry from the headset's Link screen.".into(),
            Failure::HeadsetClosed => "The headset ended the session. Retry from the headset's Link screen.".into(),
            Failure::ChannelClosed(s) => format!("The connection dropped {}. Stored pairing was not changed; try again.", s.waiting_for()),
            Failure::Cancelled => "Pairing was cancelled.".into(),
            Failure::UnexpectedMessage { .. } | Failure::Malformed { .. } => "The headset sent something this version does not understand. Try again; if it repeats, report it without capture files.".into(),
            Failure::StaleSession => "A message from a different session was received and ignored the attempt. Try again.".into(),
        }
    }
}

/// Coarse position in the exchange, used in errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Invite,
    InviteAck,
    CodeAck,
    Confirmation,
    PairingAck,
}

impl Stage {
    fn waiting_for(self) -> &'static str {
        match self {
            Stage::Invite => "waiting for the headset to start pairing",
            Stage::InviteAck => "waiting for the headset to accept the invitation",
            Stage::CodeAck => "waiting for the headset to acknowledge the code",
            Stage::Confirmation => "waiting for code confirmation",
            Stage::PairingAck => "waiting for the headset to finish pairing",
        }
    }
}

#[derive(Debug)]
enum State {
    AwaitInvite,
    AwaitInviteAck(Session),
    /// Waiting for `CodeGenerationAck`; the user may already have confirmed.
    AwaitConfirmations {
        s: Session,
        client_value: [u8; VALUE_LEN],
        user_ok: bool,
    },
    /// `Pairing` sent; waiting for `PairingAck`.
    AwaitPairingAck {
        s: Session,
        client_value: [u8; VALUE_LEN],
        user_ok: bool,
    },
    /// Headset finished; waiting for the local user to confirm the code.
    AwaitUser {
        s: Session,
        client_value: [u8; VALUE_LEN],
    },
    Paired,
    Failed(Failure),
}

#[derive(Debug, Clone, Copy)]
struct Session {
    session_type: u16,
    session_id: u64,
}

/// Fixed inputs for one attempt.
#[derive(Debug)]
pub struct Config {
    pub timeouts: Timeouts,
    pub server_value: Secret64,
    pub server_fingerprint: [u8; 32],
    /// Fingerprint of the certificate the headset presented on the secure channel.
    pub client_fingerprint: [u8; 32],
    /// Fingerprint trusted from an earlier pairing, if any.
    pub trusted_fingerprint: Option<[u8; 32]>,
    /// Port the headset should connect to after pairing.
    pub launch_port: u16,
}

#[derive(Debug)]
pub struct PairingMachine {
    cfg: Config,
    state: State,
    deadline: Option<u64>,
}

impl PairingMachine {
    /// Start waiting for `Invite`. A trusted-fingerprint mismatch fails immediately.
    pub fn new(cfg: Config, now_ms: u64) -> Self {
        let mismatch = cfg
            .trusted_fingerprint
            .is_some_and(|t| t != cfg.client_fingerprint);
        let deadline = Some(now_ms.saturating_add(cfg.timeouts.invite_ms));
        let mut m = Self {
            cfg,
            state: State::AwaitInvite,
            deadline,
        };
        if mismatch {
            m.fail(Failure::CertificateMismatch);
        }
        m
    }

    /// When the driver should next deliver [`Event::Tick`] (None once finished).
    pub fn next_deadline(&self) -> Option<u64> {
        self.deadline
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.state, State::Paired | State::Failed(_))
    }

    pub fn failure(&self) -> Option<&Failure> {
        match &self.state {
            State::Failed(f) => Some(f),
            _ => None,
        }
    }

    pub fn is_paired(&self) -> bool {
        matches!(self.state, State::Paired)
    }

    fn stage(&self) -> Stage {
        match self.state {
            State::AwaitInvite | State::Paired | State::Failed(_) => Stage::Invite,
            State::AwaitInviteAck(_) => Stage::InviteAck,
            State::AwaitConfirmations { .. } => Stage::CodeAck,
            State::AwaitPairingAck { .. } => Stage::PairingAck,
            State::AwaitUser { .. } => Stage::Confirmation,
        }
    }

    fn fail(&mut self, f: Failure) -> Vec<Action> {
        self.state = State::Failed(f);
        self.deadline = None;
        vec![]
    }

    fn arm(&mut self, now: u64, ms: u64) {
        self.deadline = Some(now.saturating_add(ms));
    }

    pub fn handle(&mut self, now_ms: u64, event: Event) -> Vec<Action> {
        if self.is_finished() {
            return vec![];
        }
        let stage = self.stage();
        match event {
            Event::Tick => {
                if self.deadline.is_some_and(|d| now_ms >= d) {
                    return self.fail(Failure::Timeout(stage));
                }
                vec![]
            }
            Event::Cancel => self.fail(Failure::Cancelled),
            Event::PeerClosed => self.fail(Failure::ChannelClosed(stage)),
            Event::UserRejected => match self.state {
                State::AwaitConfirmations { .. }
                | State::AwaitPairingAck { .. }
                | State::AwaitUser { .. } => self.fail(Failure::UserRejectedCode),
                _ => vec![], // no code is on screen yet; ignore
            },
            Event::UserConfirmed => self.on_user_confirmed(),
            Event::Message {
                message_type,
                capnp,
            } => {
                // A timed-out stage must not be rescued by a late message.
                if self.deadline.is_some_and(|d| now_ms >= d) {
                    return self.fail(Failure::Timeout(stage));
                }
                self.on_message(now_ms, message_type, &capnp)
            }
        }
    }

    fn on_user_confirmed(&mut self) -> Vec<Action> {
        match &mut self.state {
            State::AwaitConfirmations { user_ok, .. } | State::AwaitPairingAck { user_ok, .. } => {
                *user_ok = true;
                vec![]
            }
            State::AwaitUser { s, client_value } => {
                let (s, cv) = (*s, *client_value);
                vec![self.commit(s, cv)]
            }
            _ => vec![],
        }
    }

    /// Both sides are done: derive the streaming secret and report the pairing.
    fn commit(&mut self, s: Session, client_value: [u8; VALUE_LEN]) -> Action {
        let mut x = [0u8; VALUE_LEN];
        for (i, b) in x.iter_mut().enumerate() {
            *b = client_value[i] ^ self.cfg.server_value.0[i];
        }
        let mut secret = [0u8; 64];
        secret.copy_from_slice(&Sha512::digest(x));
        self.state = State::Paired;
        self.deadline = None;
        Action::Paired(PairedOutcome {
            session_id: s.session_id,
            client_fingerprint: self.cfg.client_fingerprint,
            streaming_secret: Secret64(secret),
        })
    }

    fn on_message(&mut self, now: u64, t: MessageType, capnp: &[u8]) -> Vec<Action> {
        let stage = self.stage();
        let malformed = |e: ProtoError| Failure::Malformed {
            stage,
            detail: e.to_string(),
        };
        match (&self.state, t) {
            (_, MessageType::InviteError) => self.fail(Failure::HeadsetRejected),
            (_, MessageType::Bye) => match Bye::parse(capnp) {
                Ok(b) => match self.session_id() {
                    Some(id) if b.session_id != id => self.fail(Failure::StaleSession),
                    _ => self.fail(Failure::HeadsetClosed),
                },
                Err(e) => self.fail(malformed(e)),
            },
            (State::AwaitInvite, MessageType::Invite) => match Invite::parse(capnp) {
                Ok(inv) => {
                    let s = Session {
                        session_type: inv.session_type,
                        session_id: inv.session_id,
                    };
                    self.state = State::AwaitInviteAck(s);
                    self.arm(now, self.cfg.timeouts.reply_ms);
                    let commitment =
                        unlink_proto::pairing::server_value_commitment(&self.cfg.server_value.0);
                    vec![Action::Send(Outgoing::InviteOk {
                        session_type: s.session_type,
                        session_id: s.session_id,
                        server_value_commitment: commitment,
                    })]
                }
                Err(e) => self.fail(malformed(e)),
            },
            (State::AwaitInviteAck(s), MessageType::InviteAck) => {
                let s = *s;
                let ack = match InviteAck::parse(capnp) {
                    Ok(a) => a,
                    Err(e) => return self.fail(malformed(e)),
                };
                let code = match ConfirmationCode::compute(
                    &self.cfg.client_fingerprint,
                    &self.cfg.server_fingerprint,
                    &ack.client_value,
                    &self.cfg.server_value.0,
                ) {
                    Ok(c) => c,
                    Err(e) => return self.fail(malformed(e)),
                };
                self.state = State::AwaitConfirmations {
                    s,
                    client_value: ack.client_value,
                    user_ok: false,
                };
                self.arm(now, self.cfg.timeouts.reply_ms);
                vec![
                    Action::ShowCode(code),
                    Action::Send(Outgoing::CodeGeneration {
                        session_type: s.session_type,
                        session_id: s.session_id,
                        server_value: self.cfg.server_value.clone(),
                    }),
                ]
            }
            (
                State::AwaitConfirmations {
                    s,
                    client_value,
                    user_ok,
                },
                MessageType::CodeGenerationAck,
            ) => {
                let (s, client_value, user_ok) = (*s, *client_value, *user_ok);
                self.state = State::AwaitPairingAck {
                    s,
                    client_value,
                    user_ok,
                };
                self.arm(now, self.cfg.timeouts.pairing_ack_ms);
                vec![Action::Send(Outgoing::Pairing {
                    session_type: s.session_type,
                    session_id: s.session_id,
                    launch_port: self.cfg.launch_port,
                })]
            }
            // PairingAck is message nibble 0.
            (
                State::AwaitPairingAck {
                    s,
                    client_value,
                    user_ok,
                },
                MessageType::Other(0),
            ) => {
                let (s, cv, user_ok) = (*s, *client_value, *user_ok);
                let mut actions = vec![Action::Send(Outgoing::ProcessRecovered {
                    session_id: s.session_id,
                })];
                if user_ok {
                    actions.push(self.commit(s, cv));
                } else {
                    self.state = State::AwaitUser {
                        s,
                        client_value: cv,
                    };
                    self.arm(now, self.cfg.timeouts.user_confirm_ms);
                }
                actions
            }
            (_, got) => self.fail(Failure::UnexpectedMessage { got, stage }),
        }
    }

    fn session_id(&self) -> Option<u64> {
        match &self.state {
            State::AwaitInviteAck(s)
            | State::AwaitConfirmations { s, .. }
            | State::AwaitPairingAck { s, .. }
            | State::AwaitUser { s, .. } => Some(s.session_id),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unlink_proto::capnp::Builder;

    const SID: u64 = 0x1122_3344;

    fn cfg() -> Config {
        Config {
            timeouts: Timeouts::default(),
            server_value: Secret64([7; 64]),
            server_fingerprint: [2; 32],
            client_fingerprint: [1; 32],
            trusted_fingerprint: None,
            launch_port: 52161,
        }
    }

    fn invite(sid: u64) -> Event {
        let mut b = Builder::new(7, 13);
        b.set_u16(0, 1).set_u64(0x30, sid);
        Event::Message {
            message_type: MessageType::Invite,
            capnp: b.finish(),
        }
    }

    fn ack(value: &[u8]) -> Event {
        let mut b = Builder::new(2, 2);
        b.set_bytes(0, value);
        Event::Message {
            message_type: MessageType::InviteAck,
            capnp: b.finish(),
        }
    }

    fn plain(t: MessageType) -> Event {
        Event::Message {
            message_type: t,
            capnp: Builder::new(2, 0).finish(),
        }
    }

    fn bye(sid: u64) -> Event {
        let mut b = Builder::new(2, 0);
        b.set_u16(0, 1).set_u64(8, sid);
        Event::Message {
            message_type: MessageType::Bye,
            capnp: b.finish(),
        }
    }

    /// Drive to `AwaitConfirmations`.
    fn at_confirmation() -> PairingMachine {
        let mut m = PairingMachine::new(cfg(), 0);
        m.handle(10, invite(SID));
        m.handle(20, ack(&[5; 64]));
        m
    }

    #[test]
    fn happy_path_in_documented_order() {
        let mut m = PairingMachine::new(cfg(), 0);
        let a = m.handle(10, invite(SID));
        let commitment = unlink_proto::pairing::server_value_commitment(&[7; 64]);
        assert_eq!(
            a,
            vec![Action::Send(Outgoing::InviteOk {
                session_type: 1,
                session_id: SID,
                server_value_commitment: commitment
            })]
        );

        let a = m.handle(20, ack(&[5; 64]));
        let expected = ConfirmationCode::compute(&[1; 32], &[2; 32], &[5; 64], &[7; 64]).unwrap();
        assert_eq!(a.len(), 2);
        assert_eq!(a[0], Action::ShowCode(expected));
        assert!(matches!(
            &a[1],
            Action::Send(Outgoing::CodeGeneration {
                session_id: SID,
                ..
            })
        ));

        // Pairing goes out as soon as the headset acks the code (live finding), before the user acts.
        let a = m.handle(30, plain(MessageType::CodeGenerationAck));
        assert_eq!(
            a,
            vec![Action::Send(Outgoing::Pairing {
                session_type: 1,
                session_id: SID,
                launch_port: 52161
            })]
        );

        // The headset finishes first: keep its session alive, but store nothing yet.
        let a = m.handle(50, plain(MessageType::Other(0)));
        assert_eq!(
            a,
            vec![Action::Send(Outgoing::ProcessRecovered { session_id: SID })]
        );
        assert!(!m.is_paired() && !m.is_finished());
        let a = m.handle(60, Event::UserConfirmed);
        let [Action::Paired(p)] = a.as_slice() else {
            panic!("expected Paired")
        };
        assert_eq!(p.session_id, SID);
        let x: Vec<u8> = (0..64).map(|_| 5 ^ 7).collect();
        assert_eq!(
            p.streaming_secret.0.as_slice(),
            Sha512::digest(&x).as_slice()
        );
        assert!(m.is_paired() && m.next_deadline().is_none());
    }

    #[test]
    fn user_may_confirm_before_the_headset_acks_code_generation() {
        let mut m = at_confirmation();
        assert!(m.handle(30, Event::UserConfirmed).is_empty());
        let a = m.handle(31, plain(MessageType::CodeGenerationAck));
        assert!(matches!(
            a.as_slice(),
            [Action::Send(Outgoing::Pairing { .. })]
        ));
        // PairingAck after an early confirmation completes at once.
        let a = m.handle(32, plain(MessageType::Other(0)));
        assert!(matches!(
            a.as_slice(),
            [
                Action::Send(Outgoing::ProcessRecovered { .. }),
                Action::Paired(_)
            ]
        ));
        assert!(m.is_paired());
    }

    #[test]
    fn user_rejection_and_cancel_fail_without_pairing() {
        let mut m = at_confirmation();
        m.handle(30, Event::UserRejected);
        assert_eq!(m.failure(), Some(&Failure::UserRejectedCode));
        let mut m = at_confirmation();
        m.handle(30, Event::Cancel);
        assert_eq!(m.failure(), Some(&Failure::Cancelled));
        // Rejection before any code was shown is ignored.
        let mut m = PairingMachine::new(cfg(), 0);
        m.handle(1, Event::UserRejected);
        assert!(!m.is_finished());
    }

    #[test]
    fn rejecting_the_code_after_the_headset_finished_stores_nothing() {
        let mut m = at_confirmation();
        m.handle(30, plain(MessageType::CodeGenerationAck));
        let a = m.handle(31, plain(MessageType::Other(0)));
        assert!(!a.iter().any(|x| matches!(x, Action::Paired(_))));
        assert!(m.handle(32, Event::UserRejected).is_empty());
        assert_eq!(m.failure(), Some(&Failure::UserRejectedCode));
        assert!(!m.is_paired());
    }

    #[test]
    fn every_stage_times_out_and_timeouts_are_not_certificate_faults() {
        let t = Timeouts::default();
        let mut m = PairingMachine::new(cfg(), 0);
        assert_eq!(m.next_deadline(), Some(t.invite_ms));
        m.handle(t.invite_ms - 1, Event::Tick);
        assert!(!m.is_finished());
        m.handle(t.invite_ms, Event::Tick);
        assert_eq!(m.failure(), Some(&Failure::Timeout(Stage::Invite)));

        let mut m = PairingMachine::new(cfg(), 0);
        m.handle(10, invite(SID));
        m.handle(10 + t.reply_ms, Event::Tick);
        assert_eq!(m.failure(), Some(&Failure::Timeout(Stage::InviteAck)));

        let mut m = at_confirmation();
        m.handle(20 + t.reply_ms, Event::Tick);
        assert_eq!(m.failure(), Some(&Failure::Timeout(Stage::CodeAck)));

        // Headset finished but the user never confirmed.
        let mut m = at_confirmation();
        m.handle(30, plain(MessageType::CodeGenerationAck));
        m.handle(31, plain(MessageType::Other(0)));
        m.handle(31 + t.user_confirm_ms, Event::Tick);
        assert_eq!(m.failure(), Some(&Failure::Timeout(Stage::Confirmation)));

        let mut m = at_confirmation();
        m.handle(30, plain(MessageType::CodeGenerationAck));
        m.handle(31, Event::UserConfirmed);
        m.handle(30 + t.pairing_ack_ms, Event::Tick);
        let f = m.failure().unwrap().clone();
        assert_eq!(f, Failure::Timeout(Stage::PairingAck));
        assert!(!f.is_certificate_fault());
        assert!(f.guidance().contains("Stored pairing was not changed"));
    }

    #[test]
    fn late_message_after_deadline_does_not_rescue_the_stage() {
        let mut m = PairingMachine::new(cfg(), 0);
        let a = m.handle(Timeouts::default().invite_ms, invite(SID));
        assert!(a.is_empty());
        assert_eq!(m.failure(), Some(&Failure::Timeout(Stage::Invite)));
    }

    #[test]
    fn certificate_mismatch_fails_before_any_message() {
        let mut c = cfg();
        c.trusted_fingerprint = Some([9; 32]);
        let mut m = PairingMachine::new(c, 0);
        assert_eq!(m.failure(), Some(&Failure::CertificateMismatch));
        assert!(m.failure().unwrap().is_certificate_fault());
        assert!(m.handle(1, invite(SID)).is_empty());
        let mut c = cfg();
        c.trusted_fingerprint = Some([1; 32]);
        assert!(PairingMachine::new(c, 0).failure().is_none());
    }

    #[test]
    fn stale_or_foreign_session_bye_is_distinguished() {
        let mut m = at_confirmation();
        m.handle(30, bye(SID + 1));
        assert_eq!(m.failure(), Some(&Failure::StaleSession));
        let mut m = at_confirmation();
        m.handle(30, bye(SID));
        assert_eq!(m.failure(), Some(&Failure::HeadsetClosed));
    }

    #[test]
    fn terminal_states_ignore_everything() {
        let mut m = at_confirmation();
        m.handle(30, Event::Cancel);
        for e in [
            Event::UserConfirmed,
            plain(MessageType::CodeGenerationAck),
            plain(MessageType::Other(0)),
            invite(SID),
            Event::Tick,
        ] {
            assert!(m.handle(31, e).is_empty());
        }
        assert_eq!(m.failure(), Some(&Failure::Cancelled));
        // A finished success also ignores a duplicate PairingAck.
        let mut m = at_confirmation();
        m.handle(30, plain(MessageType::CodeGenerationAck));
        m.handle(31, Event::UserConfirmed);
        assert_eq!(m.handle(32, plain(MessageType::Other(0))).len(), 2);
        assert!(m.handle(33, plain(MessageType::Other(0))).is_empty());
        assert!(m.is_paired());
    }

    #[test]
    fn out_of_order_and_malformed_messages_fail_with_context() {
        let mut m = PairingMachine::new(cfg(), 0);
        m.handle(1, plain(MessageType::Pairing));
        assert_eq!(
            m.failure(),
            Some(&Failure::UnexpectedMessage {
                got: MessageType::Pairing,
                stage: Stage::Invite
            })
        );
        // PairingAck before the PC sent Pairing (it waits for CodeGenerationAck first).
        let mut m = at_confirmation();
        m.handle(30, plain(MessageType::Other(0)));
        assert!(matches!(
            m.failure(),
            Some(Failure::UnexpectedMessage {
                stage: Stage::CodeAck,
                ..
            })
        ));
        // Short client value.
        let mut m = PairingMachine::new(cfg(), 0);
        m.handle(1, invite(SID));
        m.handle(2, ack(&[5; 63]));
        assert!(matches!(
            m.failure(),
            Some(Failure::Malformed {
                stage: Stage::InviteAck,
                ..
            })
        ));
        // Truncated invite.
        let mut m = PairingMachine::new(cfg(), 0);
        m.handle(
            1,
            Event::Message {
                message_type: MessageType::Invite,
                capnp: vec![1, 2, 3],
            },
        );
        assert!(matches!(m.failure(), Some(Failure::Malformed { .. })));
    }

    #[test]
    fn peer_loss_and_headset_error_are_reported_per_stage() {
        let mut m = at_confirmation();
        m.handle(30, Event::PeerClosed);
        assert_eq!(m.failure(), Some(&Failure::ChannelClosed(Stage::CodeAck)));
        let mut m = at_confirmation();
        m.handle(30, plain(MessageType::InviteError));
        assert_eq!(m.failure(), Some(&Failure::HeadsetRejected));
    }

    #[test]
    fn secrets_do_not_leak_through_debug() {
        let mut m = PairingMachine::new(cfg(), 0);
        let a = m.handle(1, invite(SID));
        let b = m.handle(2, ack(&[5; 64]));
        let text = format!("{a:?}{b:?}{m:?}");
        assert!(text.contains("redacted"));
        assert!(!text.contains(&format!("{:?}", [7u8; 64])));
        assert!(!text.contains("ConfirmationCode(0") && !text.contains("904"));
    }

    #[test]
    fn rapid_repeated_attempts_are_independent() {
        for i in 0..50u64 {
            let mut m = PairingMachine::new(cfg(), i);
            m.handle(i, invite(i));
            m.handle(i, Event::PeerClosed);
            assert!(m.is_finished() && !m.is_paired());
        }
    }
}
