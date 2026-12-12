use crate::types::{valid_name, Address, Code, InvitationId, MonoMs};

use super::crypto::{Dismissal, Pake};
use super::members::{Fleet, Proposal};

pub const ATTEMPT_LIMIT: u8 = 5;
pub const TTL_MS: u64 = 120_000;
const TOO_MANY_CODES: &str = "Too many incorrect codes. Start a new invitation.";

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
        !matches!(self, Self::Idle | Self::Success | Self::Error | Self::Expired | Self::Cancelled)
    }
}

pub struct Exchange {
    pub id: InvitationId,
    pub initiator: bool,
    pub peer: Address,
    pub peer_name: String,
    pub code: Option<Code>,
    pub expiry: MonoMs,
    pub code_attempt: u8,
    pub phase: Phase,
    pub error: String,
    pub proposal: Option<Proposal>,
    pub pake: Option<Pake>,
    pub offer: Option<Vec<u8>>,
    pub confirm: Option<[u8; 32]>,
    pub requested_join: bool,
    dismissal: Option<Dismissal>,
}

#[derive(Default)]
pub struct Enrollment {
    pub current: Option<Exchange>,
}

impl Enrollment {
    pub fn phase(&self) -> Phase {
        self.current.as_ref().map_or(Phase::Idle, |e| e.phase)
    }
    pub fn peer(&self) -> Option<(Address, &str)> {
        self.current.as_ref().map(|e| (e.peer, e.peer_name.as_str()))
    }
    pub fn pake(&self) -> Option<&Pake> {
        self.current.as_ref().and_then(|e| e.pake.as_ref())
    }
    pub fn pending_fleet(&self) -> Option<Fleet> {
        self.current.as_ref().and_then(|e| e.proposal.clone())
    }
    pub fn clear_pake(&mut self) {
        if let Some(e) = self.current.as_mut() {
            (e.pake, e.offer) = (None, None);
        }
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
            pake: None,
            offer: None,
            confirm: None,
            requested_join: false,
            dismissal: None,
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
        if self.current.as_ref().is_some_and(|e| e.initiator && e.peer == peer)
            && peer.bytes() < local.bytes()
            && self.early()
        {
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
        e.pake = None;
        if u16::from(e.code_attempt) + 1 >= u16::from(ATTEMPT_LIMIT) {
            e.fail(TOO_MANY_CODES);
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
        e.fail(TOO_MANY_CODES);
        true
    }
    pub fn auth_accepted(
        &mut self,
        id: InvitationId,
        proposal: Proposal,
        confirm: [u8; 32],
    ) -> bool {
        let Some(e) = self
            .current_mut(id)
            .filter(|e| e.initiator && e.phase == Phase::Inviting && !proposal.members.is_empty())
        else {
            return false;
        };
        e.code = None;
        e.proposal = Some(proposal);
        e.confirm = Some(confirm);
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
    pub fn note_persisted(&mut self, id: InvitationId) -> bool {
        let Some(e) = self.current_mut(id).filter(|e| e.proposal.is_some()) else {
            return false;
        };
        e.phase = match (e.initiator, e.phase) {
            (true, Phase::WaitingAck) => Phase::WaitingDone,
            (false, Phase::Exchanging) => Phase::WaitingCommit,
            _ => return false,
        };
        (e.proposal, e.confirm) = (None, None);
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
        e.dismissal = e.pake.as_ref().and_then(Pake::dismissal);
        e.finish(Phase::Success);
        true
    }
    pub(crate) fn dismiss(&mut self, id: InvitationId) -> Option<(Address, Dismissal)> {
        let e = self.current.take_if(|e| e.id == id && !e.phase.active())?;
        Some((e.peer, e.dismissal?))
    }
    pub(crate) fn peer_dismissed(&mut self, id: InvitationId, proof: [u8; 32]) {
        self.current.take_if(|e| {
            e.id == id
                && e.phase == Phase::Success
                && e.dismissal.as_ref().is_some_and(|d| d.accepts(proof))
        });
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
        (self.code, self.proposal, self.confirm, self.offer) = (None, None, None, None);
        if phase == Phase::Expired {
            self.pake = None;
        }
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

    fn addr(n: u8) -> Address {
        Address::new([n, 9, 8, 7, 6, 5]).unwrap()
    }

    #[test]
    fn five_wrong_codes_stop_and_a_replay_does_not_burn_two_attempts() {
        let mut e = Enrollment::default();
        let id = InvitationId::new([9; 16]);
        assert!(e.begin_invite(
            addr(1),
            addr(2),
            "xps",
            Code::parse("012345").unwrap(),
            id,
            MonoMs(0)
        ));
        assert!(e.mark_delivered(id));
        assert_eq!(e.displayed_code().as_deref(), Some("012345"));
        assert!(e.auth_rejected(id, 0) && !e.auth_rejected(id, 0));
        assert_eq!(e.current.as_ref().unwrap().code_attempt, 1);
        for attempt in 1..4 {
            assert!(e.auth_rejected(id, attempt));
        }
        assert_eq!(e.phase(), Phase::Inviting);
        assert!(e.auth_rejected(id, 4));
        assert_eq!(e.phase(), Phase::Error);
        assert!(e.current.as_ref().unwrap().proposal.is_none() && e.displayed_code().is_none());
    }

    #[test]
    fn third_party_invite_cannot_displace_active_outgoing_invite() {
        let mut e = Enrollment::default();
        let id = InvitationId::new([9; 16]);
        assert!(e.begin_invite(
            addr(5),
            addr(6),
            "gram",
            Code::parse("012345").unwrap(),
            id,
            MonoMs(0)
        ));
        assert!(!e.receive_invite(
            addr(5),
            addr(1),
            "spoof",
            InvitationId::new([2; 16]),
            MonoMs(10)
        ));
        assert_eq!(e.peer(), Some((addr(6), "gram")));
        assert_eq!(e.phase(), Phase::Connecting);
    }
}
