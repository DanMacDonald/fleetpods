use super::crypto::{Dismissal, Pake};
use super::envelope::{AdminKeybox, AdminSession};
use crate::types::{valid_name, Address, Code, FleetId, InvitationId, MonoMs};
use std::collections::VecDeque;
use zeroize::Zeroizing;
pub const ATTEMPT_LIMIT: u8 = 5;
pub const TTL_MS: u64 = 120_000;
const TOO_MANY_CODES: &str = "Too many incorrect codes. Start a new invitation.";
const UPGRADE_KEY_MISMATCH: &str = "Could not verify your existing fleet key with this computer.";
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Phase {
    Idle,
    AwaitingAdmin,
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
        const W: [&str; 14] = [
            "idle",
            "awaiting_admin",
            "connecting",
            "inviting",
            "waiting_offer",
            "incoming",
            "exchanging",
            "waiting_ack",
            "waiting_commit",
            "waiting_done",
            "success",
            "error",
            "expired",
            "cancelled",
        ];
        W[self as usize]
    }
    pub fn active(self) -> bool {
        !matches!(self, Self::Idle | Self::Success | Self::Error | Self::Expired | Self::Cancelled)
    }
}
pub enum AuthKind {
    Code(Code),
    Legacy(Zeroizing<[u8; 32]>),
}
impl AuthKind {
    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Code(c) => c.as_bytes(),
            Self::Legacy(s) => s.as_slice(),
        }
    }
}
pub enum Outcome {
    Success,
    Error(String),
    Expired,
    Cancelled,
}
pub(crate) enum ExchangeState {
    AwaitingAdmin,
    Connecting { auth: AuthKind },
    Inviting { auth: AuthKind, attempt: u8 },
    Persisting { confirm: Option<[u8; 16]> },
    WaitingDone { peer_saved: bool },
    WaitingOffer { legacy: Option<Zeroizing<[u8; 32]>>, requested_join: bool },
    Incoming { attempt: u8, offer: Vec<u8>, error: String },
    Exchanging { auth: AuthKind, attempt: u8, offer: Vec<u8> },
    WaitingCommit,
    Finished { outcome: Outcome, dismissal: Option<Dismissal> },
}
pub struct Exchange {
    pub id: InvitationId,
    pub peer: Address,
    pub peer_name: String,
    pub expiry: MonoMs,
    pub initiator: bool,
    pub upgrading: bool,
    pub pake: Option<Pake>,
    pub pending_admin: Option<(FleetId, AdminSession, AdminKeybox, bool)>,
    pub(crate) state: ExchangeState,
}
impl Exchange {
    fn new(
        id: InvitationId,
        p: Address,
        n: &str,
        now: MonoMs,
        init: bool,
        up: bool,
        state: ExchangeState,
    ) -> Self {
        Self {
            id,
            peer: p,
            peer_name: n.into(),
            expiry: now.saturating_add(TTL_MS),
            initiator: init,
            upgrading: up,
            pake: None,
            pending_admin: None,
            state,
        }
    }
    pub fn phase(&self) -> Phase {
        use ExchangeState::*;
        match &self.state {
            AwaitingAdmin => Phase::AwaitingAdmin,
            Connecting { .. } => Phase::Connecting,
            Inviting { .. } => Phase::Inviting,
            Persisting { confirm: Some(_) } => Phase::WaitingAck,
            WaitingDone { .. } => Phase::WaitingDone,
            WaitingOffer { .. } => Phase::WaitingOffer,
            Incoming { .. } => Phase::Incoming,
            Exchanging { .. } | Persisting { confirm: None } => Phase::Exchanging,
            WaitingCommit => Phase::WaitingCommit,
            Finished { outcome, .. } => match outcome {
                Outcome::Success => Phase::Success,
                Outcome::Error(_) => Phase::Error,
                Outcome::Expired => Phase::Expired,
                Outcome::Cancelled => Phase::Cancelled,
            },
        }
    }
    pub fn code_attempt(&self) -> u8 {
        match &self.state {
            ExchangeState::Inviting { attempt, .. }
            | ExchangeState::Incoming { attempt, .. }
            | ExchangeState::Exchanging { attempt, .. } => *attempt,
            _ => 0,
        }
    }
    pub fn error(&self) -> &str {
        match &self.state {
            ExchangeState::Incoming { error, .. } => error,
            ExchangeState::Finished { outcome: Outcome::Error(msg), .. } => msg,
            _ => "",
        }
    }
    pub fn peer_saved(&self) -> bool {
        matches!(self.state, ExchangeState::WaitingDone { peer_saved: true })
    }
    pub fn saving_grant(&self) -> bool {
        matches!(self.state, ExchangeState::Persisting { confirm: None })
    }
    pub fn awaiting_grant(&self) -> bool {
        matches!(self.state, ExchangeState::Exchanging { .. })
    }
    pub fn pake_secret(&self) -> Option<&[u8]> {
        match &self.state {
            ExchangeState::Connecting { auth }
            | ExchangeState::Inviting { auth, .. }
            | ExchangeState::Exchanging { auth, .. } => Some(auth.as_bytes()),
            _ => None,
        }
    }
    pub fn offer_bytes(&self) -> Option<&[u8]> {
        match &self.state {
            ExchangeState::Incoming { offer, .. } | ExchangeState::Exchanging { offer, .. } => {
                Some(offer)
            }
            _ => None,
        }
    }
    pub fn set_pake(&mut self, next: Pake) {
        if self.pake_secret().is_some() {
            self.pake = Some(next);
        }
    }
    pub fn displayed_code(&self) -> Option<String> {
        match &self.state {
            ExchangeState::Connecting { auth: AuthKind::Code(c) }
            | ExchangeState::Inviting { auth: AuthKind::Code(c), .. } => Some(c.display()),
            _ => None,
        }
    }
    pub fn seal_cancel(&self) -> Option<Vec<u8>> {
        self.pake.as_ref().and_then(|p| p.seal(b"cancel"))
    }
    fn finish(&mut self, outcome: Outcome) {
        let keep = matches!(outcome, Outcome::Success);
        let dismissal = keep.then(|| self.pake.as_ref().and_then(Pake::dismissal)).flatten();
        if !keep {
            self.pake = None;
        }
        self.pending_admin = None;
        self.state = ExchangeState::Finished { outcome, dismissal };
    }
}
const MAX_SEEN_IDS: usize = 64;
const AUTH_REJECT_COOLDOWN_MS: u64 = 1_000;
#[derive(Default)]
pub struct Enrollment {
    pub current: Option<Exchange>,
    seen_ids: VecDeque<InvitationId>,
    last_reject_at: Option<MonoMs>,
}
impl Enrollment {
    fn remember_id(&mut self, id: InvitationId) -> bool {
        ret!(self.seen_ids.contains(&id), false);
        self.seen_ids.push_back(id);
        if self.seen_ids.len() > MAX_SEEN_IDS {
            self.seen_ids.pop_front();
        }
        true
    }
    pub fn has_seen_id(&self, id: InvitationId) -> bool {
        self.seen_ids.contains(&id)
    }
    pub fn phase(&self) -> Phase {
        self.current.as_ref().map_or(Phase::Idle, Exchange::phase)
    }
    pub fn peer(&self) -> Option<(Address, &str)> {
        self.current.as_ref().map(|e| (e.peer, e.peer_name.as_str()))
    }
    pub fn pake(&self) -> Option<&Pake> {
        self.current.as_ref().and_then(|e| e.pake.as_ref())
    }
    pub fn clear_pake(&mut self) {
        if let Some(e) =
            self.current.as_mut().filter(|e| matches!(e.state, ExchangeState::Finished { .. }))
        {
            e.pake = None;
        }
    }
    pub fn displayed_code(&self) -> Option<String> {
        self.current.as_ref().and_then(Exchange::displayed_code)
    }
    fn early(&self) -> bool {
        self.current.as_ref().is_some_and(|e| {
            matches!(
                e.state,
                ExchangeState::AwaitingAdmin
                    | ExchangeState::Connecting { .. }
                    | ExchangeState::Inviting { .. }
                    | ExchangeState::WaitingOffer { .. }
                    | ExchangeState::Incoming { .. }
                    | ExchangeState::Exchanging { .. }
            )
        })
    }
    fn current_mut(&mut self, id: InvitationId) -> Option<&mut Exchange> {
        self.current.as_mut().filter(|e| e.id == id)
    }
    pub fn begin_outgoing(
        &mut self,
        l: Address,
        p: Address,
        n: &str,
        auth: AuthKind,
        id: InvitationId,
        now: MonoMs,
    ) -> bool {
        ret!(p == l || !valid_name(n) || (self.phase().active() && !self.early()), false);
        let up = matches!(auth, AuthKind::Legacy(_));
        let _ = self.remember_id(id);
        self.last_reject_at = None;
        self.current =
            Some(Exchange::new(id, p, n, now, true, up, ExchangeState::Connecting { auth }));
        true
    }
    pub fn receive_incoming(
        &mut self,
        l: Address,
        p: Address,
        n: &str,
        leg: Option<Zeroizing<[u8; 32]>>,
        id: InvitationId,
        now: MonoMs,
    ) -> bool {
        ret!(self.has_seen_id(id), false);
        let up = leg.is_some();
        if self.current.as_ref().is_some_and(|e| e.initiator && (up || !e.upgrading) && e.peer == p)
            && p.bytes() < l.bytes()
            && self.early()
        {
            self.current = None;
        }
        ret!(
            self.phase().active() || self.phase() == Phase::Success || p == l || !valid_name(n),
            false
        );
        self.remember_id(id);
        self.last_reject_at = None;
        self.current = Some(Exchange::new(
            id,
            p,
            n,
            now,
            false,
            up,
            ExchangeState::WaitingOffer { legacy: leg, requested_join: false },
        ));
        true
    }
    pub fn receive_join_needing_admin(
        &mut self,
        l: Address,
        p: Address,
        n: &str,
        id: InvitationId,
        now: MonoMs,
    ) -> bool {
        ret!(p == l || !valid_name(n) || self.phase().active() || !self.remember_id(id), false);
        self.last_reject_at = None;
        self.current =
            Some(Exchange::new(id, p, n, now, true, false, ExchangeState::AwaitingAdmin));
        true
    }
    pub fn approve_join_after_admin(&mut self, code: Code) -> Option<(InvitationId, Address)> {
        let e =
            self.current.as_mut().filter(|e| matches!(e.state, ExchangeState::AwaitingAdmin))?;
        e.state = ExchangeState::Connecting { auth: AuthKind::Code(code) };
        Some((e.id, e.peer))
    }
    pub fn mark_delivered(&mut self, id: InvitationId) -> bool {
        let Some(e) =
            self.current_mut(id).filter(|e| matches!(e.state, ExchangeState::Connecting { .. }))
        else {
            return false;
        };
        let ExchangeState::Connecting { auth } =
            std::mem::replace(&mut e.state, ExchangeState::WaitingCommit)
        else {
            unreachable!();
        };
        e.state = ExchangeState::Inviting { auth, attempt: 0 };
        true
    }
    pub fn mark_requested_join(&mut self) {
        if let Some(Exchange {
            state: ExchangeState::WaitingOffer { requested_join, .. }, ..
        }) = self.current.as_mut()
        {
            *requested_join = true;
        }
    }
    pub fn offer(&mut self, id: InvitationId, att: u8, public: Vec<u8>) -> Option<(bool, bool)> {
        let e = self.current_mut(id)?;
        match &mut e.state {
            ExchangeState::WaitingOffer { legacy, requested_join } if att == 0 => {
                let (legacy, req) = (legacy.take(), *requested_join);
                if let Some(secret) = legacy {
                    e.state = ExchangeState::Exchanging {
                        auth: AuthKind::Legacy(secret),
                        attempt: 0,
                        offer: public,
                    };
                    Some((false, true))
                } else {
                    e.state =
                        ExchangeState::Incoming { attempt: 0, offer: public, error: String::new() };
                    Some((req, false))
                }
            }
            ExchangeState::Exchanging { attempt: cur, .. } if !e.upgrading && att == *cur + 1 => {
                e.pake = None;
                e.state = ExchangeState::Incoming {
                    attempt: att,
                    offer: public,
                    error: "Incorrect code. Try again.".into(),
                };
                Some((false, false))
            }
            _ => None,
        }
    }
    pub fn submit_code(&mut self, id: InvitationId, code: Code) -> bool {
        let Some(e) = self.current_mut(id) else { return false };
        let ExchangeState::Incoming { attempt, offer, .. } = &mut e.state else { return false };
        let (attempt, offer) = (*attempt, std::mem::take(offer));
        e.state = ExchangeState::Exchanging { auth: AuthKind::Code(code), attempt, offer };
        true
    }
    pub fn auth_rejected(&mut self, id: InvitationId, attempt: u8, now: MonoMs) -> bool {
        ret!(
            self.last_reject_at.is_some_and(|p| now.saturating_since(p) < AUTH_REJECT_COOLDOWN_MS),
            false
        );
        let Some(e) = self.current_mut(id) else { return false };
        let ExchangeState::Inviting { attempt: cur, .. } = &mut e.state else { return false };
        ret!(*cur != attempt, false);
        e.pake = None;
        if !e.upgrading {
            if u16::from(*cur) + 1 >= u16::from(ATTEMPT_LIMIT) {
                e.finish(Outcome::Error(TOO_MANY_CODES.into()));
            } else {
                *cur += 1;
            }
        }
        self.last_reject_at = Some(now);
        true
    }
    pub fn code_rejected(&mut self, id: InvitationId, attempt: u8, legacy_mac_ok: bool) -> bool {
        let Some(e) = self.current_mut(id) else { return false };
        ret!(
            !matches!(e.state, ExchangeState::Exchanging { attempt: cur, .. } if cur == attempt),
            false
        );
        let msg = if e.upgrading {
            legacy_mac_ok.then_some(UPGRADE_KEY_MISMATCH)
        } else {
            (u16::from(attempt) + 1 >= u16::from(ATTEMPT_LIMIT)).then_some(TOO_MANY_CODES)
        };
        let Some(msg) = msg else { return false };
        e.finish(Outcome::Error(msg.into()));
        true
    }
    pub fn begin_persisting(&mut self, id: InvitationId, confirm: Option<[u8; 16]>) -> bool {
        let Some(e) = self.current_mut(id) else { return false };
        let ok = if confirm.is_some() {
            matches!(e.state, ExchangeState::Inviting { .. })
        } else {
            matches!(e.state, ExchangeState::Exchanging { .. })
        };
        ret!(!ok || e.pake.is_none(), false);
        e.state = ExchangeState::Persisting { confirm };
        true
    }
    pub fn finish_active(&mut self, id: InvitationId, outcome: Outcome) -> bool {
        let Some(e) = self.current_mut(id).filter(|e| e.phase().active()) else { return false };
        e.finish(outcome);
        true
    }
    pub fn fail(&mut self, id: InvitationId, message: &str) -> bool {
        self.finish_active(id, Outcome::Error(message.into()))
    }
    pub fn cancel(&mut self, id: InvitationId) -> bool {
        self.finish_active(id, Outcome::Cancelled)
    }
    pub fn note_persisted(
        &mut self,
        id: InvitationId,
    ) -> Option<(Address, bool, Option<[u8; 16]>)> {
        let e = self.current_mut(id)?;
        let ExchangeState::Persisting { confirm } = e.state else { return None };
        e.state = if confirm.is_some() {
            ExchangeState::WaitingDone { peer_saved: false }
        } else {
            ExchangeState::WaitingCommit
        };
        Some((e.peer, confirm.is_some(), confirm))
    }
    pub fn note_peer_saved(&mut self, id: InvitationId) -> bool {
        let Some(Exchange { state: ExchangeState::WaitingDone { peer_saved }, .. }) =
            self.current_mut(id)
        else {
            return false;
        };
        *peer_saved = true;
        true
    }
    pub fn note_confirmed(&mut self, id: InvitationId) -> bool {
        let Some(e) = self.current_mut(id).filter(|e| {
            matches!(e.state, ExchangeState::WaitingDone { .. } | ExchangeState::WaitingCommit)
        }) else {
            return false;
        };
        e.finish(Outcome::Success);
        true
    }
    pub(crate) fn dismiss(&mut self, id: InvitationId) -> Option<(Address, Dismissal)> {
        let e = self.current.take_if(|e| e.id == id && !e.phase().active())?;
        let ExchangeState::Finished { dismissal, .. } = e.state else { return None };
        Some((e.peer, dismissal?))
    }
    pub(crate) fn peer_dismissed(&mut self, id: InvitationId, proof: [u8; 32]) {
        self.current.take_if(|e| {
            e.id == id
                && matches!(
                    &e.state,
                    ExchangeState::Finished { outcome: Outcome::Success, dismissal: Some(d) } if d.accepts(proof)
                )
        });
    }
    pub fn on_tick(&mut self, now: MonoMs) -> bool {
        let Some(e) = self.current.as_mut().filter(|e| e.phase().active() && now.0 >= e.expiry.0)
        else {
            return false;
        };
        e.finish(Outcome::Expired);
        true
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
        let (mut e, id) = (Enrollment::default(), InvitationId::new([9; 16]));
        assert!(e.begin_outgoing(
            addr(1),
            addr(2),
            "xps",
            AuthKind::Code(Code::parse("012345").unwrap()),
            id,
            MonoMs(0)
        ));
        assert!(e.mark_delivered(id) && e.displayed_code().as_deref() == Some("012345"));
        assert!(e.auth_rejected(id, 0, MonoMs(1_000)) && !e.auth_rejected(id, 0, MonoMs(1_000)));
        assert_eq!(e.current.as_ref().unwrap().code_attempt(), 1);
        for attempt in 1..4 {
            assert!(e.auth_rejected(id, attempt, MonoMs(1_000 + u64::from(attempt) * 1_500)));
        }
        assert_eq!(e.phase(), Phase::Inviting);
        assert!(e.auth_rejected(id, 4, MonoMs(10_000)));
        assert_eq!((e.phase(), e.displayed_code()), (Phase::Error, None));
    }
    #[test]
    fn third_party_invite_cannot_displace_active_outgoing_invite() {
        let (mut e, id) = (Enrollment::default(), InvitationId::new([9; 16]));
        assert!(e.begin_outgoing(
            addr(5),
            addr(6),
            "gram",
            AuthKind::Code(Code::parse("012345").unwrap()),
            id,
            MonoMs(0)
        ));
        assert!(!e.receive_incoming(
            addr(5),
            addr(1),
            "spoof",
            None,
            InvitationId::new([2; 16]),
            MonoMs(10)
        ));
        assert_eq!((e.peer(), e.phase()), (Some((addr(6), "gram")), Phase::Connecting));
    }
}
