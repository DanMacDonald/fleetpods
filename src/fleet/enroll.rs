use crate::types::{valid_name, Address, Code, InvitationId, MonoMs};

use super::members::Proposal;

pub const ATTEMPT_LIMIT: u8 = 5;
pub const TTL_MS: u64 = 120_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Connecting,
    Inviting,
    WaitingOffer,
    Incoming,
    Exchanging,
    WaitingAck,
    WaitingCommit,
    WaitingDone,
    Success,
    Error,
    Expired,
    Cancelled,
}

impl Phase {
    pub fn wire(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Connecting => "connecting",
            Self::Inviting => "inviting",
            Self::WaitingOffer => "waiting_offer",
            Self::Incoming => "incoming",
            Self::Exchanging => "exchanging",
            Self::WaitingAck => "waiting_ack",
            Self::WaitingCommit => "waiting_commit",
            Self::WaitingDone => "waiting_done",
            Self::Success => "success",
            Self::Error => "error",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn active(self) -> bool {
        matches!(
            self,
            Self::Connecting
                | Self::Inviting
                | Self::WaitingOffer
                | Self::Incoming
                | Self::Exchanging
                | Self::WaitingAck
                | Self::WaitingCommit
                | Self::WaitingDone
        )
    }
}

struct Exchange {
    id: InvitationId,
    initiator: bool,
    peer: Address,
    peer_name: String,
    code: Option<Code>,
    expiry: MonoMs,
    code_attempt: u8,
    phase: Phase,
    error: String,
    proposal: Option<Proposal>,
}

#[derive(Default)]
pub struct Enrollment {
    current: Option<Exchange>,
}

impl Enrollment {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn phase(&self) -> Phase {
        self.current.as_ref().map_or(Phase::Idle, |e| e.phase)
    }
    pub fn id(&self) -> Option<InvitationId> {
        self.current.as_ref().map(|e| e.id)
    }
    pub fn initiator(&self) -> bool {
        self.current.as_ref().is_some_and(|e| e.initiator)
    }
    pub fn peer(&self) -> Option<(Address, &str)> {
        self.current.as_ref().map(|e| (e.peer, e.peer_name.as_str()))
    }
    pub fn code_attempt(&self) -> u8 {
        self.current.as_ref().map_or(0, |e| e.code_attempt)
    }
    pub fn error(&self) -> &str {
        self.current.as_ref().map_or("", |e| e.error.as_str())
    }
    pub fn expiry(&self) -> Option<MonoMs> {
        self.current.as_ref().filter(|e| e.phase.active()).map(|e| e.expiry)
    }
    pub fn proposal(&self) -> Option<&Proposal> {
        self.current.as_ref().and_then(|e| e.proposal.as_ref())
    }
    pub fn password(&self) -> Option<Code> {
        self.current.as_ref().and_then(|e| e.code.clone())
    }

    pub fn displayed_code(&self) -> Option<String> {
        let e = self.current.as_ref()?;
        (e.initiator && matches!(e.phase, Phase::Connecting | Phase::Inviting))
            .then(|| e.code.as_ref().map(Code::display))
            .flatten()
    }

    fn early(&self) -> bool {
        matches!(
            self.phase(),
            Phase::Connecting
                | Phase::Inviting
                | Phase::WaitingOffer
                | Phase::Incoming
                | Phase::Exchanging
        )
    }

    fn current_mut(&mut self, id: InvitationId) -> Option<&mut Exchange> {
        self.current.as_mut().filter(|e| e.id == id)
    }

    fn start(
        &mut self,
        id: InvitationId,
        peer: Address,
        name: &str,
        code: Option<Code>,
        now: MonoMs,
    ) {
        let initiator = code.is_some();
        self.current = Some(Exchange {
            id,
            initiator,
            peer,
            peer_name: name.to_string(),
            code,
            expiry: now.saturating_add(TTL_MS),
            code_attempt: 0,
            phase: if initiator { Phase::Connecting } else { Phase::WaitingOffer },
            error: String::new(),
            proposal: None,
        });
    }

    pub fn begin_invite(
        &mut self,
        local: Address,
        peer: Address,
        name: &str,
        code: Code,
        id: InvitationId,
        now: MonoMs,
    ) -> bool {
        if peer == local || !valid_name(name) || (self.phase().active() && !self.early()) {
            return false;
        }
        self.start(id, peer, name, Some(code), now);
        true
    }

    pub fn mark_delivered(&mut self, id: InvitationId) -> bool {
        let Some(e) = self.current_mut(id).filter(|e| e.initiator && e.phase == Phase::Connecting)
        else {
            return false;
        };
        e.phase = Phase::Inviting;
        true
    }

    pub fn receive_invite(
        &mut self,
        local: Address,
        peer: Address,
        name: &str,
        id: InvitationId,
        now: MonoMs,
    ) -> bool {
        if self.initiator() && peer.bytes() < local.bytes() && self.early() {
            self.current = None;
        }
        if self.phase().active() || peer == local || !valid_name(name) {
            return false;
        }
        self.start(id, peer, name, None, now);
        true
    }

    pub fn offer(&mut self, id: InvitationId, attempt: u8) -> bool {
        let Some(e) = self.current_mut(id).filter(|e| !e.initiator) else { return false };
        if e.phase == Phase::WaitingOffer && attempt == 0 {
            e.phase = Phase::Incoming;
            return true;
        }
        if e.phase == Phase::Exchanging && attempt == e.code_attempt + 1 {
            e.code_attempt = attempt;
            e.error = "Incorrect code. Try again.".to_string();
            e.phase = Phase::Incoming;
            e.proposal = None;
            return true;
        }
        false
    }

    pub fn submit_code(&mut self, id: InvitationId, code: Code) -> bool {
        let Some(e) = self.current_mut(id).filter(|e| !e.initiator && e.phase == Phase::Incoming)
        else {
            return false;
        };
        e.code = Some(code);
        e.error.clear();
        e.phase = Phase::Exchanging;
        true
    }

    pub fn auth_rejected(&mut self, id: InvitationId, attempt: u8) -> bool {
        let Some(e) = self
            .current_mut(id)
            .filter(|e| e.initiator && e.phase == Phase::Inviting && e.code_attempt == attempt)
        else {
            return false;
        };
        if u16::from(e.code_attempt) + 1 >= u16::from(ATTEMPT_LIMIT) {
            e.fail("Too many incorrect codes. Start a new invitation.");
        } else {
            e.code_attempt += 1;
        }
        true
    }

    pub fn code_rejected(&mut self, id: InvitationId, attempt: u8) -> bool {
        let Some(e) = self
            .current_mut(id)
            .filter(|e| !e.initiator && e.phase == Phase::Exchanging && e.code_attempt == attempt)
        else {
            return false;
        };
        e.fail("Too many incorrect codes. Start a new invitation.");
        true
    }

    pub fn auth_accepted(&mut self, id: InvitationId, proposal: Proposal) -> bool {
        let Some(e) = self
            .current_mut(id)
            .filter(|e| e.initiator && e.phase == Phase::Inviting && !proposal.members.is_empty())
        else {
            return false;
        };
        e.code = None;
        e.proposal = Some(proposal);
        e.phase = Phase::WaitingAck;
        true
    }

    pub fn grant_accepted(&mut self, id: InvitationId, proposal: Proposal) -> bool {
        let Some(e) = self
            .current_mut(id)
            .filter(|e| !e.initiator && e.phase == Phase::Exchanging && e.proposal.is_none())
        else {
            return false;
        };
        e.code = None;
        e.proposal = Some(proposal);
        true
    }

    pub fn fail(&mut self, id: InvitationId, message: &str) -> bool {
        let Some(e) = self.current_mut(id).filter(|e| e.phase.active()) else { return false };
        e.fail(message);
        true
    }

    pub fn note_store_failed(&mut self, id: InvitationId) {
        if let Some(e) = self.current_mut(id) {
            e.fail("keyring write failed");
        }
    }

    pub fn note_persisted(&mut self, id: InvitationId) -> bool {
        let Some(e) = self.current_mut(id).filter(|e| e.proposal.is_some()) else {
            return false;
        };
        e.phase = match (e.initiator, e.phase) {
            (true, Phase::WaitingAck) => Phase::WaitingDone,
            (false, Phase::Exchanging) => Phase::WaitingCommit,
            _ => return false,
        };
        e.proposal = None;
        true
    }

    pub fn note_confirmed(&mut self, id: InvitationId) -> bool {
        let Some(e) = self.current_mut(id).filter(|e| {
            matches!(
                (e.initiator, e.phase),
                (true, Phase::WaitingDone) | (false, Phase::WaitingCommit)
            )
        }) else {
            return false;
        };
        e.finish(Phase::Success);
        true
    }

    pub fn cancel(&mut self, id: InvitationId) -> bool {
        let Some(e) = self.current_mut(id).filter(|e| e.phase.active()) else { return false };
        e.finish(Phase::Cancelled);
        true
    }

    pub fn on_tick(&mut self, now: MonoMs) -> bool {
        let Some(e) = self.current.as_mut().filter(|e| e.phase.active() && now.0 >= e.expiry.0)
        else {
            return false;
        };
        e.finish(Phase::Expired);
        true
    }
}

impl Exchange {
    fn finish(&mut self, phase: Phase) {
        self.code = None;
        self.proposal = None;
        self.phase = phase;
    }

    fn fail(&mut self, message: &str) {
        self.error = message.to_string();
        self.finish(Phase::Error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::members::{GroupKey, Member};
    use crate::types::FleetId;

    fn addr(n: u8) -> Address {
        Address::new([n, 9, 8, 7, 6, 5]).unwrap()
    }

    fn proposal() -> Proposal {
        Proposal {
            id: FleetId::new([4; 16]),
            key: GroupKey::new([5; 32]),
            members: vec![
                Member { address: addr(1), label: "gram".into() },
                Member { address: addr(2), label: "xps".into() },
            ],
        }
    }

    #[test]
    fn five_wrong_codes_stop_and_a_replay_does_not_burn_two_attempts() {
        let mut enrollment = Enrollment::new();
        let id = InvitationId::new([9; 16]);
        let code = Code::parse("012345").unwrap();
        assert!(enrollment.begin_invite(addr(1), addr(2), "xps", code, id, MonoMs(0)));
        assert!(enrollment.mark_delivered(id));
        assert_eq!(enrollment.displayed_code().as_deref(), Some("012345"));
        assert!(enrollment.auth_rejected(id, 0));
        assert_eq!(enrollment.code_attempt(), 1);
        assert!(!enrollment.auth_rejected(id, 0));
        assert_eq!(enrollment.code_attempt(), 1);
        assert!(enrollment.auth_rejected(id, 1));
        assert!(enrollment.auth_rejected(id, 2));
        assert!(enrollment.auth_rejected(id, 3));
        assert_eq!(enrollment.phase(), Phase::Inviting);
        assert!(enrollment.auth_rejected(id, 4));
        assert_eq!(enrollment.phase(), Phase::Error);
        assert!(enrollment.proposal().is_none());
        assert!(enrollment.displayed_code().is_none());
    }

    #[test]
    fn a_wrong_code_then_the_right_one_stays_on_the_same_invitation() {
        let mut enrollment = Enrollment::new();
        let id = InvitationId::new([2; 16]);
        assert!(enrollment.receive_invite(addr(2), addr(1), "gram", id, MonoMs(0)));
        assert!(enrollment.offer(id, 0));
        assert_eq!(enrollment.phase(), Phase::Incoming);
        assert!(enrollment.submit_code(id, Code::parse("111111").unwrap()));
        assert_eq!(enrollment.phase(), Phase::Exchanging);
        assert!(enrollment.offer(id, 1));
        assert_eq!(enrollment.phase(), Phase::Incoming);
        assert_eq!(enrollment.code_attempt(), 1);
        assert_eq!(enrollment.error(), "Incorrect code. Try again.");
        assert!(enrollment.submit_code(id, Code::parse("012345").unwrap()));
        assert!(enrollment.grant_accepted(id, proposal()));
        assert_eq!(enrollment.phase(), Phase::Exchanging);
        assert!(!enrollment.note_confirmed(id));
        assert!(enrollment.note_persisted(id));
        assert_eq!(enrollment.phase(), Phase::WaitingCommit);
        assert!(enrollment.note_confirmed(id));
        assert_eq!(enrollment.phase(), Phase::Success);
    }

    #[test]
    fn cancel_drops_tentative_material_and_a_reverse_invite_can_start() {
        let mut enrollment = Enrollment::new();
        let id = InvitationId::new([1; 16]);
        assert!(enrollment.begin_invite(
            addr(1),
            addr(2),
            "xps",
            Code::parse("000001").unwrap(),
            id,
            MonoMs(0)
        ));
        assert!(!enrollment.receive_invite(
            addr(1),
            addr(2),
            "xps",
            InvitationId::new([3; 16]),
            MonoMs(10)
        ));
        assert!(enrollment.cancel(id));
        assert_eq!(enrollment.phase(), Phase::Cancelled);
        assert!(enrollment.proposal().is_none());
        let reverse = InvitationId::new([8; 16]);
        assert!(enrollment.receive_invite(addr(1), addr(2), "xps", reverse, MonoMs(20)));
        assert_eq!(enrollment.phase(), Phase::WaitingOffer);
    }

    #[test]
    fn success_requires_the_confirmation_and_expiry_discards_the_attempt() {
        let mut enrollment = Enrollment::new();
        let id = InvitationId::new([6; 16]);
        assert!(enrollment.begin_invite(
            addr(1),
            addr(2),
            "xps",
            Code::parse("000002").unwrap(),
            id,
            MonoMs(0)
        ));
        assert!(enrollment.mark_delivered(id));
        assert!(enrollment.auth_accepted(id, proposal()));
        assert_eq!(enrollment.phase(), Phase::WaitingAck);
        assert!(!enrollment.note_confirmed(id));
        assert!(enrollment.note_persisted(id));
        assert_eq!(enrollment.phase(), Phase::WaitingDone);
        assert_ne!(enrollment.phase(), Phase::Success);
        enrollment.on_tick(MonoMs(TTL_MS));
        assert_eq!(enrollment.phase(), Phase::Expired);
        assert!(enrollment.proposal().is_none());
    }
}
