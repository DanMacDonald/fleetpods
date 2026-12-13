use std::collections::VecDeque;

use zeroize::Zeroizing;

use crate::types::{valid_name, Address, Code, FleetId, InvitationId, MonoMs};

use super::crypto::{Dismissal, Pake};
use super::envelope::{AdminKeybox, AdminSession};

pub const ATTEMPT_LIMIT: u8 = 5;
pub const TTL_MS: u64 = 120_000;
const TOO_MANY_CODES: &str = "Too many incorrect codes. Start a new invitation.";
const UPGRADE_KEY_MISMATCH: &str = "Could not verify your existing fleet key with this computer.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
        match self {
            Self::Idle => "idle",
            Self::AwaitingAdmin => "awaiting_admin",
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
    fn upgrading(&self) -> bool {
        matches!(self, Self::Legacy(_))
    }
    fn displayed_code(&self) -> Option<String> {
        match self {
            Self::Code(c) => Some(c.display()),
            Self::Legacy(_) => None,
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
    // Initiator states
    AwaitingAdmin,
    Connecting {
        auth: AuthKind,
        pake: Option<Pake>,
    },
    Inviting {
        auth: AuthKind,
        attempt: u8,
        pake: Option<Pake>,
    },
    PersistingGrant {
        upgrading: bool,
        confirm: [u8; 16],
        pake: Pake,
    },
    WaitingDone {
        upgrading: bool,
        pake: Option<Pake>,
        peer_saved: bool,
    },
    // Joiner states
    WaitingOffer {
        legacy: Option<Zeroizing<[u8; 32]>>,
        requested_join: bool,
    },
    Incoming {
        attempt: u8,
        offer: Vec<u8>,
        error: String,
    },
    Exchanging {
        auth: AuthKind,
        attempt: u8,
        offer: Vec<u8>,
        pake: Option<Pake>,
    },
    PersistingJoin {
        upgrading: bool,
        pake: Pake,
    },
    WaitingCommit {
        upgrading: bool,
        pake: Option<Pake>,
    },
    // Terminal state
    Finished {
        outcome: Outcome,
        initiator: bool,
        upgrading: bool,
        dismissal: Option<Dismissal>,
        pake: Option<Pake>,
    },
}

pub struct Exchange {
    pub id: InvitationId,
    pub peer: Address,
    pub peer_name: String,
    pub expiry: MonoMs,
    pub pending_admin: Option<(FleetId, AdminSession, AdminKeybox, bool)>,
    pub(crate) state: ExchangeState,
}

impl Exchange {
    fn new(id: InvitationId, peer: Address, name: &str, now: MonoMs, state: ExchangeState) -> Self {
        Self {
            id,
            peer,
            peer_name: name.to_string(),
            expiry: now.saturating_add(TTL_MS),
            pending_admin: None,
            state,
        }
    }
    pub fn phase(&self) -> Phase {
        match &self.state {
            ExchangeState::AwaitingAdmin => Phase::AwaitingAdmin,
            ExchangeState::Connecting { .. } => Phase::Connecting,
            ExchangeState::Inviting { .. } => Phase::Inviting,
            ExchangeState::PersistingGrant { .. } => Phase::WaitingAck,
            ExchangeState::WaitingDone { .. } => Phase::WaitingDone,
            ExchangeState::WaitingOffer { .. } => Phase::WaitingOffer,
            ExchangeState::Incoming { .. } => Phase::Incoming,
            ExchangeState::Exchanging { .. } | ExchangeState::PersistingJoin { .. } => {
                Phase::Exchanging
            }
            ExchangeState::WaitingCommit { .. } => Phase::WaitingCommit,
            ExchangeState::Finished { outcome, .. } => match outcome {
                Outcome::Success => Phase::Success,
                Outcome::Error(_) => Phase::Error,
                Outcome::Expired => Phase::Expired,
                Outcome::Cancelled => Phase::Cancelled,
            },
        }
    }
    pub fn initiator(&self) -> bool {
        match &self.state {
            ExchangeState::AwaitingAdmin
            | ExchangeState::Connecting { .. }
            | ExchangeState::Inviting { .. }
            | ExchangeState::PersistingGrant { .. }
            | ExchangeState::WaitingDone { .. } => true,
            ExchangeState::WaitingOffer { .. }
            | ExchangeState::Incoming { .. }
            | ExchangeState::Exchanging { .. }
            | ExchangeState::PersistingJoin { .. }
            | ExchangeState::WaitingCommit { .. } => false,
            ExchangeState::Finished { initiator, .. } => *initiator,
        }
    }
    pub fn upgrading(&self) -> bool {
        match &self.state {
            ExchangeState::Connecting { auth, .. }
            | ExchangeState::Inviting { auth, .. }
            | ExchangeState::Exchanging { auth, .. } => auth.upgrading(),
            ExchangeState::PersistingGrant { upgrading, .. }
            | ExchangeState::WaitingDone { upgrading, .. }
            | ExchangeState::PersistingJoin { upgrading, .. }
            | ExchangeState::WaitingCommit { upgrading, .. }
            | ExchangeState::Finished { upgrading, .. } => *upgrading,
            ExchangeState::WaitingOffer { legacy, .. } => legacy.is_some(),
            ExchangeState::AwaitingAdmin | ExchangeState::Incoming { .. } => false,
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
            ExchangeState::Incoming { error, .. } => error.as_str(),
            ExchangeState::Finished { outcome: Outcome::Error(msg), .. } => msg.as_str(),
            _ => "",
        }
    }
    pub fn peer_saved(&self) -> bool {
        matches!(self.state, ExchangeState::WaitingDone { peer_saved: true, .. })
    }
    pub fn saving_grant(&self) -> bool {
        matches!(self.state, ExchangeState::PersistingJoin { .. })
    }
    pub fn awaiting_grant(&self) -> bool {
        matches!(self.state, ExchangeState::Exchanging { .. })
    }
    pub fn pake(&self) -> Option<&Pake> {
        match &self.state {
            ExchangeState::Connecting { pake, .. }
            | ExchangeState::Inviting { pake, .. }
            | ExchangeState::WaitingDone { pake, .. }
            | ExchangeState::Exchanging { pake, .. }
            | ExchangeState::WaitingCommit { pake, .. }
            | ExchangeState::Finished { pake, .. } => pake.as_ref(),
            ExchangeState::PersistingGrant { pake, .. }
            | ExchangeState::PersistingJoin { pake, .. } => Some(pake),
            ExchangeState::AwaitingAdmin
            | ExchangeState::WaitingOffer { .. }
            | ExchangeState::Incoming { .. } => None,
        }
    }
    pub fn pake_mut(&mut self) -> Option<&mut Pake> {
        match &mut self.state {
            ExchangeState::Connecting { pake, .. }
            | ExchangeState::Inviting { pake, .. }
            | ExchangeState::WaitingDone { pake, .. }
            | ExchangeState::Exchanging { pake, .. }
            | ExchangeState::WaitingCommit { pake, .. }
            | ExchangeState::Finished { pake, .. } => pake.as_mut(),
            ExchangeState::PersistingGrant { pake, .. }
            | ExchangeState::PersistingJoin { pake, .. } => Some(pake),
            ExchangeState::AwaitingAdmin
            | ExchangeState::WaitingOffer { .. }
            | ExchangeState::Incoming { .. } => None,
        }
    }
    pub fn pake_secret(&self) -> Option<&[u8]> {
        match &self.state {
            ExchangeState::Connecting { auth, .. }
            | ExchangeState::Inviting { auth, .. }
            | ExchangeState::Exchanging { auth, .. } => Some(auth.as_bytes()),
            _ => None,
        }
    }
    pub fn offer_bytes(&self) -> Option<&[u8]> {
        match &self.state {
            ExchangeState::Incoming { offer, .. } | ExchangeState::Exchanging { offer, .. } => {
                Some(offer.as_slice())
            }
            _ => None,
        }
    }
    pub fn set_pake(&mut self, next: Pake) {
        match &mut self.state {
            ExchangeState::Connecting { pake, .. }
            | ExchangeState::Inviting { pake, .. }
            | ExchangeState::Exchanging { pake, .. } => *pake = Some(next),
            _ => {}
        }
    }
    pub fn displayed_code(&self) -> Option<String> {
        match &self.state {
            ExchangeState::Connecting { auth, .. } | ExchangeState::Inviting { auth, .. } => {
                auth.displayed_code()
            }
            _ => None,
        }
    }
    pub fn seal_cancel(&self) -> Option<Vec<u8>> {
        self.pake().and_then(|p| p.seal(b"cancel"))
    }
    fn finish(&mut self, outcome: Outcome) {
        let initiator = self.initiator();
        let upgrading = self.upgrading();
        let dismissal = if matches!(outcome, Outcome::Success) {
            self.pake().and_then(Pake::dismissal)
        } else {
            None
        };
        let keep_pake = matches!(outcome, Outcome::Success);
        let prev = std::mem::replace(
            &mut self.state,
            ExchangeState::Finished { outcome, initiator, upgrading, dismissal, pake: None },
        );
        self.pending_admin = None;
        if keep_pake {
            let old_pake = match prev {
                ExchangeState::Connecting { pake, .. }
                | ExchangeState::Inviting { pake, .. }
                | ExchangeState::WaitingDone { pake, .. }
                | ExchangeState::Exchanging { pake, .. }
                | ExchangeState::WaitingCommit { pake, .. }
                | ExchangeState::Finished { pake, .. } => pake,
                ExchangeState::PersistingGrant { pake, .. }
                | ExchangeState::PersistingJoin { pake, .. } => Some(pake),
                ExchangeState::AwaitingAdmin
                | ExchangeState::WaitingOffer { .. }
                | ExchangeState::Incoming { .. } => None,
            };
            if let ExchangeState::Finished { pake, .. } = &mut self.state {
                *pake = old_pake;
            }
        }
    }
    fn fail(&mut self, message: &str) {
        self.finish(Outcome::Error(message.to_string()));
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
        if self.seen_ids.iter().any(|&seen| seen == id) {
            return false;
        }
        self.seen_ids.push_back(id);
        if self.seen_ids.len() > MAX_SEEN_IDS {
            self.seen_ids.pop_front();
        }
        true
    }
    pub fn has_seen_id(&self, id: InvitationId) -> bool {
        self.seen_ids.iter().any(|&seen| seen == id)
    }
    pub fn phase(&self) -> Phase {
        self.current.as_ref().map_or(Phase::Idle, Exchange::phase)
    }
    pub fn peer(&self) -> Option<(Address, &str)> {
        self.current.as_ref().map(|e| (e.peer, e.peer_name.as_str()))
    }
    pub fn pake(&self) -> Option<&Pake> {
        self.current.as_ref().and_then(Exchange::pake)
    }
    pub fn clear_pake(&mut self) {
        if let Some(e) = self.current.as_mut() {
            if let ExchangeState::Finished { pake, .. } = &mut e.state {
                *pake = None;
            }
        }
    }
    pub fn displayed_code(&self) -> Option<String> {
        self.current.as_ref().and_then(Exchange::displayed_code)
    }
    fn early(&self) -> bool {
        matches!(
            self.phase(),
            Phase::AwaitingAdmin
                | Phase::Connecting
                | Phase::Inviting
                | Phase::WaitingOffer
                | Phase::Incoming
                | Phase::Exchanging
        ) && !self.current.as_ref().is_some_and(Exchange::saving_grant)
    }
    fn current_mut(&mut self, id: InvitationId) -> Option<&mut Exchange> {
        self.current.as_mut().filter(|e| e.id == id)
    }
    pub fn begin_legacy_upgrade(
        &mut self,
        local: Address,
        peer: Address,
        name: &str,
        secret: Zeroizing<[u8; 32]>,
        id: InvitationId,
        now: MonoMs,
    ) -> bool {
        if peer == local || !valid_name(name) || (self.phase().active() && !self.early()) {
            return false;
        }
        let _ = self.remember_id(id);
        self.last_reject_at = None;
        self.current = Some(Exchange::new(
            id,
            peer,
            name,
            now,
            ExchangeState::Connecting { auth: AuthKind::Legacy(secret), pake: None },
        ));
        true
    }
    pub fn receive_legacy_upgrade(
        &mut self,
        local: Address,
        peer: Address,
        name: &str,
        secret: Zeroizing<[u8; 32]>,
        id: InvitationId,
        now: MonoMs,
    ) -> bool {
        if self.has_seen_id(id) {
            return false;
        }
        if self.current.as_ref().is_some_and(|e| e.initiator() && e.peer == peer)
            && peer.bytes() < local.bytes()
            && self.early()
        {
            self.current = None;
        }
        if self.phase().active()
            || self.phase() == Phase::Success
            || peer == local
            || !valid_name(name)
        {
            return false;
        }
        self.remember_id(id);
        self.last_reject_at = None;
        self.current = Some(Exchange::new(
            id,
            peer,
            name,
            now,
            ExchangeState::WaitingOffer { legacy: Some(secret), requested_join: false },
        ));
        true
    }
    pub fn receive_join_needing_admin(
        &mut self,
        local: Address,
        peer: Address,
        name: &str,
        id: InvitationId,
        now: MonoMs,
    ) -> bool {
        if peer == local || !valid_name(name) || self.phase().active() || !self.remember_id(id) {
            return false;
        }
        self.last_reject_at = None;
        self.current = Some(Exchange::new(id, peer, name, now, ExchangeState::AwaitingAdmin));
        true
    }
    pub fn approve_join_after_admin(&mut self, code: Code) -> Option<(InvitationId, Address)> {
        let e = self.current.as_mut()?;
        if !matches!(e.state, ExchangeState::AwaitingAdmin) {
            return None;
        }
        e.state = ExchangeState::Connecting { auth: AuthKind::Code(code), pake: None };
        Some((e.id, e.peer))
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
        let _ = self.remember_id(id);
        self.last_reject_at = None;
        self.current = Some(Exchange::new(
            id,
            peer,
            name,
            now,
            ExchangeState::Connecting { auth: AuthKind::Code(code), pake: None },
        ));
        true
    }
    pub fn mark_delivered(&mut self, id: InvitationId) -> bool {
        let Some(e) = self.current_mut(id) else { return false };
        if !matches!(e.state, ExchangeState::Connecting { .. }) {
            return false;
        }
        let ExchangeState::Connecting { auth, pake } =
            std::mem::replace(&mut e.state, ExchangeState::AwaitingAdmin)
        else {
            unreachable!();
        };
        e.state = ExchangeState::Inviting { auth, attempt: 0, pake };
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
        if self.has_seen_id(id) {
            return false;
        }
        if self.current.as_ref().is_some_and(|e| e.initiator() && !e.upgrading() && e.peer == peer)
            && peer.bytes() < local.bytes()
            && self.early()
        {
            self.current = None;
        }
        if self.phase().active()
            || self.phase() == Phase::Success
            || peer == local
            || !valid_name(name)
        {
            return false;
        }
        self.remember_id(id);
        self.last_reject_at = None;
        self.current = Some(Exchange::new(
            id,
            peer,
            name,
            now,
            ExchangeState::WaitingOffer { legacy: None, requested_join: false },
        ));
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
    /// Accept an `Offer` from the inviter; returns `(ack_offer, auto_upgrade)` on success.
    pub fn offer(
        &mut self,
        id: InvitationId,
        attempt: u8,
        public: Vec<u8>,
    ) -> Option<(bool, bool)> {
        let e = self.current_mut(id)?;
        match &mut e.state {
            ExchangeState::WaitingOffer { .. } if attempt == 0 => {
                let ExchangeState::WaitingOffer { legacy, requested_join } =
                    std::mem::replace(&mut e.state, ExchangeState::AwaitingAdmin)
                else {
                    unreachable!();
                };
                if let Some(secret) = legacy {
                    e.state = ExchangeState::Exchanging {
                        auth: AuthKind::Legacy(secret),
                        attempt: 0,
                        offer: public,
                        pake: None,
                    };
                    Some((false, true))
                } else {
                    e.state =
                        ExchangeState::Incoming { attempt: 0, offer: public, error: String::new() };
                    Some((requested_join, false))
                }
            }
            ExchangeState::Exchanging { auth, attempt: cur, .. }
                if !auth.upgrading() && attempt == *cur + 1 =>
            {
                e.state = ExchangeState::Incoming {
                    attempt,
                    offer: public,
                    error: "Incorrect code. Try again.".to_string(),
                };
                Some((false, false))
            }
            _ => None,
        }
    }
    pub fn submit_code(&mut self, id: InvitationId, code: Code) -> bool {
        let Some(e) = self.current_mut(id) else { return false };
        if !matches!(e.state, ExchangeState::Incoming { .. }) {
            return false;
        }
        let ExchangeState::Incoming { attempt, offer, .. } =
            std::mem::replace(&mut e.state, ExchangeState::AwaitingAdmin)
        else {
            unreachable!();
        };
        e.state =
            ExchangeState::Exchanging { auth: AuthKind::Code(code), attempt, offer, pake: None };
        true
    }
    pub fn auth_rejected(&mut self, id: InvitationId, attempt: u8, now: MonoMs) -> bool {
        if self
            .last_reject_at
            .is_some_and(|prev| now.saturating_since(prev) < AUTH_REJECT_COOLDOWN_MS)
        {
            return false;
        }
        let Some(e) = self.current_mut(id) else { return false };
        let ExchangeState::Inviting { auth, attempt: cur, pake } = &mut e.state else {
            return false;
        };
        if *cur != attempt {
            return false;
        }
        // On legacy v1 upgrade, an unauthenticated forged Response must not abort the upgrade;
        // reset PAKE to re-offer and keep waiting for the genuine peer until TTL.
        if auth.upgrading() {
            *pake = None;
            self.last_reject_at = Some(now);
            return true;
        }
        *pake = None;
        if u16::from(*cur) + 1 >= u16::from(ATTEMPT_LIMIT) {
            e.fail(TOO_MANY_CODES);
        } else {
            *cur += 1;
        }
        self.last_reject_at = Some(now);
        true
    }
    pub fn code_rejected(&mut self, id: InvitationId, attempt: u8, legacy_mac_ok: bool) -> bool {
        let Some(e) = self.current_mut(id) else { return false };
        let ExchangeState::Exchanging { auth, attempt: cur, .. } = &e.state else {
            return false;
        };
        if *cur != attempt {
            return false;
        }
        if auth.upgrading() {
            if !legacy_mac_ok {
                return false;
            }
            e.fail(UPGRADE_KEY_MISMATCH);
            return true;
        }
        // Only accept Rejected on the final code attempt so an unauthenticated spoof on attempt 0
        // cannot abort an active enrollment before Grant arrives.
        if u16::from(attempt) + 1 < u16::from(ATTEMPT_LIMIT) {
            return false;
        }
        e.fail(TOO_MANY_CODES);
        true
    }
    pub fn auth_accepted(&mut self, id: InvitationId, confirm: [u8; 16]) -> bool {
        let Some(e) = self.current_mut(id) else { return false };
        if !matches!(e.state, ExchangeState::Inviting { pake: Some(_), .. }) {
            return false;
        }
        let ExchangeState::Inviting { auth, pake: Some(pake), .. } =
            std::mem::replace(&mut e.state, ExchangeState::AwaitingAdmin)
        else {
            unreachable!();
        };
        e.state = ExchangeState::PersistingGrant { upgrading: auth.upgrading(), confirm, pake };
        true
    }
    pub fn grant_accepted(&mut self, id: InvitationId) -> bool {
        let Some(e) = self.current_mut(id) else { return false };
        if !matches!(e.state, ExchangeState::Exchanging { pake: Some(_), .. }) {
            return false;
        }
        let ExchangeState::Exchanging { auth, pake: Some(pake), .. } =
            std::mem::replace(&mut e.state, ExchangeState::AwaitingAdmin)
        else {
            unreachable!();
        };
        e.state = ExchangeState::PersistingJoin { upgrading: auth.upgrading(), pake };
        true
    }
    pub fn fail(&mut self, id: InvitationId, message: &str) -> bool {
        let Some(e) = self.current_mut(id).filter(|e| e.phase().active()) else { return false };
        e.fail(message);
        true
    }
    /// Transition out of `PersistingGrant` / `PersistingJoin` after keyring persistence succeeds.
    /// Returns `(peer, initiator, confirm)` when the enrollment was still waiting for this write.
    pub fn note_persisted(
        &mut self,
        id: InvitationId,
    ) -> Option<(Address, bool, Option<[u8; 16]>)> {
        let e = self.current_mut(id)?;
        let peer = e.peer;
        match &e.state {
            ExchangeState::PersistingGrant { .. } => {
                let ExchangeState::PersistingGrant { upgrading, confirm, pake } =
                    std::mem::replace(&mut e.state, ExchangeState::AwaitingAdmin)
                else {
                    unreachable!();
                };
                e.state =
                    ExchangeState::WaitingDone { upgrading, pake: Some(pake), peer_saved: false };
                Some((peer, true, Some(confirm)))
            }
            ExchangeState::PersistingJoin { .. } => {
                let ExchangeState::PersistingJoin { upgrading, pake } =
                    std::mem::replace(&mut e.state, ExchangeState::AwaitingAdmin)
                else {
                    unreachable!();
                };
                e.state = ExchangeState::WaitingCommit { upgrading, pake: Some(pake) };
                Some((peer, false, None))
            }
            _ => None,
        }
    }
    pub fn note_peer_saved(&mut self, id: InvitationId) -> bool {
        let Some(e) = self.current_mut(id) else { return false };
        let ExchangeState::WaitingDone { peer_saved, .. } = &mut e.state else {
            return false;
        };
        *peer_saved = true;
        true
    }
    pub fn note_confirmed(&mut self, id: InvitationId) -> bool {
        let Some(e) = self.current_mut(id) else { return false };
        if !matches!(
            e.state,
            ExchangeState::WaitingDone { .. } | ExchangeState::WaitingCommit { .. }
        ) {
            return false;
        }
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
                    ExchangeState::Finished {
                        outcome: Outcome::Success,
                        dismissal: Some(d),
                        ..
                    } if d.accepts(proof)
                )
        });
    }
    pub fn cancel(&mut self, id: InvitationId) -> bool {
        let Some(e) = self.current_mut(id).filter(|e| e.phase().active()) else { return false };
        e.finish(Outcome::Cancelled);
        true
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
        assert!(e.auth_rejected(id, 0, MonoMs(1_000)) && !e.auth_rejected(id, 0, MonoMs(1_000)));
        assert_eq!(e.current.as_ref().unwrap().code_attempt(), 1);
        for attempt in 1..4 {
            assert!(e.auth_rejected(id, attempt, MonoMs(1_000 + u64::from(attempt) * 1_500)));
        }
        assert_eq!(e.phase(), Phase::Inviting);
        assert!(e.auth_rejected(id, 4, MonoMs(10_000)));
        assert_eq!(e.phase(), Phase::Error);
        assert!(e.displayed_code().is_none());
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
