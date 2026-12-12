use std::collections::VecDeque;

use crate::fleet::cppmsg::Letter;
use crate::fleet::crypto::{enrollment_context, AuthenticatedPeerKey, Pake};
use crate::fleet::enroll::{Exchange, ExchangeState, Phase};
use crate::fleet::envelope::{
    open_envelope, seal_envelope, RosterBody, RosterMember, SealedEnvelope,
};
use crate::fleet::members::{Fleet, GroupKey, Member, Proposal, Reject, UnlockedAdmin};
use crate::linux::os;
use crate::types::{Address, Clock, InvitationId};

use crate::daemon::{Daemon, PendingWrite};

impl Daemon {
    /// Single admission + delivery gate for all decoded BLE wire letters.
    /// `note_letter_peer` runs strictly post-admission so unauthenticated or rejected frames
    /// cannot mutate `discovery` or `enrollment`.
    pub(crate) fn deliver_wire(
        &mut self,
        from: Address,
        letter: Letter,
        sender_name: Option<String>,
        now: Clock,
    ) {
        match letter {
            Letter::RosterSync { envelope } => {
                self.apply_roster_sync(from, envelope, now);
            }
            Letter::RosterAck(ack) => {
                self.on_roster_ack(from, ack, now);
            }
            Letter::Revoked(notice) => {
                self.apply_revoked(notice);
            }
            Letter::JoinRequest { id, name } => {
                if !self.accepts_join_request(now.mono) {
                    return;
                }
                self.note_letter_peer(from, sender_name, false, now);
                if self.admin_unlocked() {
                    if let Ok(code) = crate::types::Code::from_os() {
                        if self.invite(from, &name, code, id, now) {
                            self.send_offer();
                        }
                    }
                } else if let Some(local) = self.local_address {
                    self.enrollment.receive_join_needing_admin(local, from, &name, id, now.mono);
                }
            }
            Letter::UpgradeHello { id, name, mac } => {
                let Some(secret) = self.verify_upgrade_hello(from, id, &name, &mac) else {
                    return;
                };
                self.note_letter_peer(from, sender_name, false, now);
                if self.enrollment.receive_legacy_upgrade(
                    self.local_address.unwrap_or(from),
                    from,
                    &name,
                    secret,
                    id,
                    now.mono,
                ) {
                    self.send(from, Letter::Ack { id });
                }
            }
            Letter::Hello { id, name } => {
                let requested = self.enrollment.current.as_ref().is_some_and(|e| {
                    e.id == id
                        && e.peer == from
                        && matches!(e.state, ExchangeState::WaitingOffer { .. })
                });
                let fresh = !requested
                    && self.accepts_unsolicited_invite(now.mono)
                    && self.enrollment.receive_invite(
                        self.local_address.unwrap_or(from),
                        from,
                        &name,
                        id,
                        now.mono,
                    );
                if requested || fresh {
                    self.note_letter_peer(from, sender_name, false, now);
                    self.send(from, Letter::Ack { id });
                }
            }
            other => {
                let Some(id) = other.id() else { return };
                if !self.enrollment.current.as_ref().is_some_and(|e| e.id == id && e.peer == from) {
                    return;
                }
                self.note_letter_peer(from, sender_name, false, now);
                self.deliver_exchange(from, id, other, now);
            }
        }
    }
    fn deliver_exchange(&mut self, from: Address, id: InvitationId, letter: Letter, now: Clock) {
        match letter {
            Letter::Ack { .. } => {
                if self.enrollment.mark_delivered(id) {
                    if self.enrollment.pake().is_none() {
                        self.send_offer();
                    } else {
                        self.outbound.stop_repeat();
                    }
                }
            }
            Letter::Offer { attempt, public, .. } => {
                if let Some((ack_offer, auto_upgrade)) = self.enrollment.offer(id, attempt, public)
                {
                    self.outbound.stop_repeat();
                    if auto_upgrade {
                        self.answer_submit();
                    } else if ack_offer {
                        self.send(from, Letter::Ack { id });
                    }
                }
            }
            Letter::Response { attempt, public, confirm, x25519_pk, .. } => {
                self.on_response(from, id, attempt, &public, confirm, x25519_pk, now);
            }
            Letter::Grant { confirm, envelope, .. } => {
                self.on_grant(id, confirm, envelope);
            }
            Letter::Saved { .. } => {
                if self.enrollment.note_peer_saved(id) {
                    self.send(from, Letter::Commit { id });
                }
            }
            Letter::Commit { .. } => {
                if self
                    .enrollment
                    .current
                    .as_ref()
                    .is_some_and(|e| matches!(e.state, ExchangeState::WaitingCommit { .. }))
                {
                    self.send(from, Letter::Done { id });
                    self.enrollment.note_confirmed(id);
                }
            }
            Letter::Done { .. } if self.enrollment.phase() == Phase::WaitingDone => {
                self.enrollment.note_confirmed(id);
                self.peer_current_epoch_seen.insert(from, now.mono);
                self.queue_roster_sync_others(from, now);
            }
            Letter::Dismiss { proof, sealed_done, .. } => {
                if sealed_done.is_some() && self.enrollment.phase() == Phase::WaitingDone {
                    self.enrollment.note_confirmed(id);
                    self.peer_current_epoch_seen.insert(from, now.mono);
                    self.queue_roster_sync_others(from, now);
                }
                self.enrollment.peer_dismissed(id, proof);
            }
            Letter::Cancel { .. } if self.enrollment.phase().active() => {
                if matches!(
                    self.enrollment.phase(),
                    Phase::Exchanging
                        | Phase::WaitingAck
                        | Phase::WaitingCommit
                        | Phase::WaitingDone
                ) {
                    self.enrollment.fail(id, "The other device could not finish fleet setup. Check its message before trying again.");
                } else {
                    self.enrollment.cancel(id);
                }
            }
            Letter::Rejected { attempt, .. } => {
                self.enrollment.code_rejected(id, attempt);
            }
            _ => {}
        }
    }
    pub(crate) fn answer_submit(&mut self) {
        let context = self.pake_context();
        let x25519_pk = self.device_key.public();
        let Some(e) = self.enrollment.current.as_mut() else { return };
        let (Some(offer), Some(secret)) = (e.offer_bytes(), e.pake_secret()) else { return };
        let (id, peer, attempt) = (e.id, e.peer, e.code_attempt());
        let (mut pake, public) = Pake::start(false, secret, &context);
        if !pake.finish(offer) {
            return;
        }
        let Some(confirm) = pake.confirm_response(&x25519_pk) else { return };
        e.set_pake(pake);
        self.send(peer, Letter::Response { id, attempt, public, confirm, x25519_pk });
    }
    #[allow(clippy::too_many_arguments)]
    fn on_response(
        &mut self,
        from: Address,
        id: InvitationId,
        attempt: u8,
        public: &[u8],
        confirm: [u8; 16],
        raw_peer_x25519_pk: [u8; 32],
        now: Clock,
    ) {
        let verified_key = {
            let Some(e) = self.enrollment.current.as_mut().filter(
                |e| matches!(e.state, ExchangeState::Inviting { attempt: a, .. } if a == attempt),
            ) else {
                return;
            };
            let Some(pake) = e.pake_mut() else { return };
            pake.finish(public)
                .then(|| pake.verify_response_key(raw_peer_x25519_pk, &confirm))
                .flatten()
        };
        let Some(peer_key) = verified_key else {
            if !self.enrollment.auth_rejected(id, attempt) {
                return;
            }
            if self.enrollment.phase() == Phase::Error {
                self.send(from, Letter::Rejected { id, attempt });
            } else {
                self.send_offer();
            }
            return;
        };
        let Some(proposal) =
            self.proposal_for_peer(peer_key, now).and_then(|p| self.prepare_enrollment(id, p))
        else {
            return;
        };
        let Some(tag) =
            self.enrollment.pake().and_then(|p| p.grant_tag(proposal.raw_envelope.as_bytes()))
        else {
            return;
        };
        let pending_admin = self
            .enrollment
            .current
            .as_mut()
            .and_then(|e| e.pending_admin.take())
            .map(|(_, session, _, persisted)| UnlockedAdmin { session, persisted });
        if !self.enrollment.auth_accepted(id, tag) {
            return;
        }
        self.outbound.stop_repeat();
        let write_id = self.next_write_id();
        self.queue_keyring_write(PendingWrite::Enrollment {
            id: write_id,
            invitation: id,
            fleet: proposal,
            admin: pending_admin,
        });
    }
    fn on_grant(&mut self, id: InvitationId, confirm: [u8; 16], envelope: SealedEnvelope) {
        if !self.enrollment.current.as_ref().is_some_and(|e| {
            e.awaiting_grant()
                && e.pake().is_some_and(|p| p.verify_grant_tag(envelope.as_bytes(), &confirm))
        }) {
            return;
        }
        let Ok(opened) = open_envelope(envelope.as_bytes(), &self.device_key) else {
            self.reject_enrollment(id, Reject::InvalidSignature);
            return;
        };
        let proposal = Fleet::from_opened(opened, VecDeque::new());
        if let Some(proposal) = self.prepare_enrollment(id, proposal) {
            if self.enrollment.grant_accepted(id) {
                self.outbound.stop_repeat();
                let write_id = self.next_write_id();
                self.queue_keyring_write(PendingWrite::Enrollment {
                    id: write_id,
                    invitation: id,
                    fleet: proposal,
                    admin: None,
                });
            }
        }
    }
    fn prepare_enrollment(&mut self, id: InvitationId, proposal: Proposal) -> Option<Proposal> {
        self.membership.prepare(proposal).map_err(|r| self.reject_enrollment(id, r)).ok()
    }
    pub(crate) fn reject_enrollment(&mut self, id: InvitationId, reject: Reject) {
        let message = match reject {
            Reject::ForeignFleet | Reject::KeyMismatch | Reject::InvalidSignature => "This device already belongs to a different fleet. Reset its fleet before joining this one. Its saved fleet was not replaced.",
            Reject::Unavailable => "The keyring is unavailable. Unlock it before joining a fleet.",
            _ => "The proposed fleet membership is invalid. Its saved fleet was not replaced.",
        };
        let sealed = self.enrollment.current.as_ref().and_then(Exchange::seal_cancel);
        if self.enrollment.fail(id, message) {
            if let Some((peer, _)) = self.enrollment.peer() {
                self.send(peer, Letter::Cancel { id, sealed });
            }
            eprintln!("fleetpodsd: fleet enrollment rejected: {reject:?}");
        }
    }
    pub(crate) fn send_offer(&mut self) {
        let context = self.pake_context();
        let Some(e) = self.enrollment.current.as_mut() else { return };
        let Some(secret) = e.pake_secret() else { return };
        let (id, peer, attempt) = (e.id, e.peer, e.code_attempt());
        let (pake, public) = Pake::start(true, secret, &context);
        e.set_pake(pake);
        self.send(peer, Letter::Offer { id, attempt, public });
    }
    fn proposal_for_peer(&self, peer_key: AuthenticatedPeerKey, now: Clock) -> Option<Proposal> {
        let ((peer, peer_name), local) = (self.enrollment.peer()?, self.local_address?);
        let local_pk = self.device_key.public();
        let peer_x25519_pk = peer_key.as_bytes();
        if peer_x25519_pk == local_pk {
            return None;
        }
        let fresh_key = GroupKey::new(os::random_array()?);
        let (fleet_id, epoch, prev_hash, admin_key, admin_keybox, admin_key_chain, mut members) =
            match self.membership.fleet() {
                Some(fleet) => {
                    let admin = &self.membership.admin()?.session.keypair;
                    let chain = if self.other_members_at_current_epoch(None) {
                        Vec::new()
                    } else {
                        fleet.admin_key_chain.clone()
                    };
                    (
                        fleet.id,
                        fleet.epoch.checked_add(1)?,
                        fleet.envelope_hash(),
                        admin,
                        fleet.admin_keybox.clone(),
                        chain,
                        fleet.members.clone(),
                    )
                }
                None => {
                    let (fleet_id, session, keybox, _) =
                        self.enrollment.current.as_ref()?.pending_admin.as_ref()?;
                    (
                        *fleet_id,
                        1,
                        [0u8; 32],
                        &session.keypair,
                        keybox.clone(),
                        Vec::new(),
                        Vec::new(),
                    )
                }
            };
        upsert_member(
            &mut members,
            Member { address: local, label: self.local_name.clone(), x25519_pk: local_pk },
        );
        upsert_member(
            &mut members,
            Member { address: peer, label: peer_name.to_string(), x25519_pk: peer_x25519_pk },
        );
        let body = RosterBody {
            fleet_id,
            epoch,
            prev_hash,
            issued_at: now.unix,
            admin_pk: admin_key.public(),
            admin_keybox,
            admin_key_chain,
            members: members
                .into_iter()
                .map(|m| RosterMember {
                    x25519_pk: m.x25519_pk,
                    address: m.address,
                    label: m.label,
                })
                .collect(),
        };
        let raw = seal_envelope(&body, &fresh_key, admin_key).ok()?;
        let opened = open_envelope(raw.as_bytes(), &self.device_key).ok()?;
        Some(Fleet::from_opened(opened, VecDeque::new()))
    }
    fn pake_context(&self) -> Vec<u8> {
        let (Some(e), Some(local)) = (self.enrollment.current.as_ref(), self.local_address) else {
            return Vec::new();
        };
        enrollment_context(
            e.id,
            e.initiator(),
            local,
            e.peer,
            &self.local_name,
            &e.peer_name,
            e.code_attempt(),
        )
    }
    pub(crate) fn send(&mut self, to: Address, body: Letter) {
        self.outbox.push((to, body));
    }
}

fn upsert_member(members: &mut Vec<Member>, next: Member) {
    members.retain(|m| m.address != next.address && m.x25519_pk != next.x25519_pk);
    members.push(next);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::enroll::Phase;
    use crate::fleet::envelope::{
        AdminKeybox, AdminKeypair, AdminSession, AdminWrapKey, DeviceKeypair, KDF_PROFILE_TEST_FAST,
    };
    use crate::fleet::members::{Fleet, GroupKey};
    use crate::step::{Effect, Input};
    use crate::types::{Code, FleetId};

    fn address(n: u8) -> Address {
        Address::new([n, 2, 3, 4, 5, 6]).unwrap()
    }
    fn dev_key(n: u8) -> DeviceKeypair {
        DeviceKeypair::from_secret([n; 32])
    }
    fn admin_key(n: u8) -> AdminKeypair {
        AdminKeypair::from_secret([100 + n; 32])
    }
    fn admin_session(n: u8) -> AdminSession {
        AdminSession {
            keypair: admin_key(n),
            wrap_key: AdminWrapKey::from_parts([200 + n; 32], [n; 16], KDF_PROFILE_TEST_FAST),
        }
    }
    fn signed_fleet(id: u8, key: u8, admin_seed: u8, hosts: &[(u8, &str)]) -> Fleet {
        let fleet_id = FleetId::new([id; 16]);
        let admin = admin_key(admin_seed);
        let keybox = AdminKeybox::wrap("secret", fleet_id, &admin, KDF_PROFILE_TEST_FAST).unwrap();
        let body = RosterBody {
            fleet_id,
            epoch: 1,
            prev_hash: [0; 32],
            issued_at: crate::types::UnixMs(500),
            admin_pk: admin.public(),
            admin_keybox: keybox,
            admin_key_chain: vec![],
            members: hosts
                .iter()
                .map(|(n, name)| RosterMember {
                    x25519_pk: dev_key(*n).public(),
                    address: address(*n),
                    label: (*name).into(),
                })
                .collect(),
        };
        let raw = seal_envelope(&body, &GroupKey::new([key; 32]), &admin).unwrap();
        let opened = open_envelope(raw.as_bytes(), &dev_key(hosts[0].0)).unwrap();
        Fleet::from_opened(opened, VecDeque::new())
    }
    fn host(
        name: &str,
        n: u8,
        f: Option<Fleet>,
        admin: Option<AdminSession>,
        locked: bool,
    ) -> Daemon {
        let mut d = Daemon::new(name);
        d.set_device_key(dev_key(n));
        d.set_local_address(Some(address(n)));
        if let Some(f) = f {
            d.restore_fleet(f);
        }
        d.set_admin_session(admin, false);
        d.membership.set_locked(locked);
        d
    }
    fn complete_writes(d: &mut Daemon, effects: &[Effect], now: Clock) -> Vec<Effect> {
        let mut out = Vec::new();
        for e in effects {
            if let Effect::WriteKeyring { id, admin, .. } = e {
                out.extend(
                    d.step(
                        Input::KeyringWriteResult {
                            id: *id,
                            ok: true,
                            admin_persisted: admin.is_some(),
                        },
                        now,
                    )
                    .effects,
                );
            }
        }
        out
    }
    fn deliver(to: &mut Daemon, from: Address, letter: Letter, now: Clock) {
        let name = match &letter {
            Letter::JoinRequest { name, .. }
            | Letter::Hello { name, .. }
            | Letter::UpgradeHello { name, .. } => Some(name.clone()),
            _ => None,
        };
        to.deliver_wire(from, letter, name, now);
    }
    fn transfer(from: &mut Daemon, to: &mut Daemon, now: Clock) {
        for (_, body) in std::mem::take(&mut from.outbox) {
            deliver(to, from.local_address.unwrap(), body, now);
        }
    }
    fn wire_parts(from: u8, to: u8, name: &str, letter: &Letter, nonce: u8) -> Vec<Vec<u8>> {
        let wire =
            crate::fleet::cppmsg::encode(address(from), address(to), name, letter, None).unwrap();
        crate::fleet::radio::fragments(&wire, address(from), address(to), [nonce; 8])
    }
    fn feed_parts(d: &mut Daemon, parts: &[Vec<u8>], now: Clock) -> Vec<Effect> {
        parts.iter().flat_map(|p| d.step(Input::Advertisement(p.clone()), now).effects).collect()
    }
    fn authenticated_pair(joiner_fleet: Option<Fleet>) -> (Daemon, Daemon, Clock) {
        let now = Clock::new(1000, 1000);
        let f = signed_fleet(1, 1, 1, &[(1, "xps"), (9, "other")]);
        let mut inviter = host("xps", 1, Some(f), Some(admin_session(1)), false);
        let mut joiner = host("gram", 2, joiner_fleet, None, false);
        let id = InvitationId::new([5; 16]);
        let code = Code::parse("123456").unwrap();
        assert!(inviter.invite(address(2), "gram", code.clone(), id, now));
        assert!(joiner.enrollment.receive_invite(address(2), address(1), "xps", id, now.mono));
        assert!(inviter.enrollment.mark_delivered(id));
        inviter.send_offer();
        transfer(&mut inviter, &mut joiner, now);
        assert!(joiner.enrollment.submit_code(id, code));
        joiner.answer_submit();
        transfer(&mut joiner, &mut inviter, now);
        let write_id = inviter
            .effects
            .queued
            .iter()
            .find_map(|e| match e {
                Effect::WriteKeyring { id, .. } => Some(*id),
                _ => None,
            })
            .expect("WriteKeyring queued on inviter");
        inviter.effects.queued.clear();
        inviter.finish_keyring_write(write_id, true, false);
        transfer(&mut inviter, &mut joiner, now);
        (inviter, joiner, now)
    }

    #[test]
    fn dismiss_requires_the_confirmed_peer_and_its_session_proof() {
        let (mut inviter, mut joiner, now) = authenticated_pair(None);
        let id = InvitationId::new([5; 16]);
        let j_write = joiner
            .effects
            .queued
            .iter()
            .find_map(|e| match e {
                Effect::WriteKeyring { id, .. } => Some(*id),
                _ => None,
            })
            .unwrap();
        joiner.effects.queued.clear();
        joiner.finish_keyring_write(j_write, true, false);
        let forged = Letter::Dismiss { id, proof: [0; 32], sealed_done: Some(vec![0; 32]) };
        feed_parts(&mut inviter, &wire_parts(2, 1, "gram", &forged, 1), now);
        assert_eq!(inviter.enrollment.phase(), Phase::WaitingDone);

        deliver(&mut joiner, address(1), Letter::Commit { id }, now);
        transfer(&mut joiner, &mut inviter, now);
        for host in [&mut inviter, &mut joiner] {
            host.step(Input::Tick, now);
            assert_eq!(host.enrollment.phase(), Phase::Success);
            assert!(host.enrollment.pake().is_none());
        }
        let (_, dismissal) = inviter.enrollment.dismiss(id).unwrap();
        let close = Letter::Dismiss { id, proof: dismissal.local, sealed_done: None };
        feed_parts(&mut joiner, &wire_parts(3, 2, "other", &close, 2), now);
        feed_parts(&mut joiner, &wire_parts(1, 2, "xps", &forged, 3), now);
        assert_eq!(joiner.enrollment.phase(), Phase::Success);
        let parts = wire_parts(1, 2, "xps", &close, 4);
        assert_eq!(parts.len(), 1);
        let effects = feed_parts(&mut joiner, &parts, now);
        assert_eq!(joiner.enrollment.phase(), Phase::Idle);
        assert!(!effects.iter().any(|e| matches!(e, Effect::Send { .. })));
    }

    #[test]
    fn a_response_for_another_attempt_leaves_the_live_pake_alone() {
        let now = Clock::new(1000, 1000);
        let mut inviter = host("xps", 1, None, None, false);
        let id = InvitationId::new([5; 16]);
        assert!(inviter.invite(address(2), "gram", Code::parse("123456").unwrap(), id, now));
        assert!(inviter.enrollment.mark_delivered(id));
        inviter.send_offer();
        inviter.outbox.clear();
        deliver(
            &mut inviter,
            address(2),
            Letter::Response {
                id,
                attempt: 99,
                public: vec![0x42; 32],
                confirm: [0; 16],
                x25519_pk: dev_key(2).public(),
            },
            now,
        );
        assert!(inviter.enrollment.pake().is_some());
        assert_eq!(inviter.enrollment.phase(), Phase::Inviting);
        assert_eq!(inviter.enrollment.current.as_ref().unwrap().code_attempt(), 0);
    }

    #[test]
    fn a_replayed_response_after_acceptance_keeps_the_live_pake() {
        let (mut inviter, _joiner, now) = authenticated_pair(None);
        assert_eq!(inviter.enrollment.phase(), Phase::WaitingDone);
        assert!(inviter.enrollment.pake().is_some());
        deliver(
            &mut inviter,
            address(2),
            Letter::Response {
                id: InvitationId::new([5; 16]),
                attempt: 0,
                public: vec![0x42; 32],
                confirm: [0; 16],
                x25519_pk: dev_key(2).public(),
            },
            now,
        );
        assert_eq!(inviter.enrollment.phase(), Phase::WaitingDone);
        assert_eq!(inviter.enrollment.current.as_ref().unwrap().code_attempt(), 0);
        assert!(inviter.enrollment.pake().is_some());
    }

    #[test]
    fn a_phase_letter_from_a_third_party_cannot_move_the_enrollment() {
        let now = Clock::new(1000, 1000);
        let mut joiner = host("gram", 2, None, None, false);
        let id = InvitationId::new([5; 16]);
        assert!(joiner.enrollment.receive_invite(address(2), address(1), "xps", id, now.mono));
        deliver(
            &mut joiner,
            address(3),
            Letter::Offer { id, attempt: 0, public: vec![0x42; 32] },
            now,
        );
        assert_eq!(joiner.enrollment.phase(), Phase::WaitingOffer);
        assert!(joiner.enrollment.current.as_ref().unwrap().offer_bytes().is_none());
        deliver(&mut joiner, address(3), Letter::Done { id }, now);
        assert_eq!(joiner.enrollment.phase(), Phase::WaitingOffer);
    }

    #[test]
    fn joining_without_leaving_never_changes_an_existing_fleet() {
        let original = signed_fleet(9, 8, 9, &[(1, "xps"), (9, "other")]);
        let mut xps = host("xps", 1, Some(original.clone()), None, false);
        assert!(!xps.join_os(address(2), "gram", Clock::new(1, 1)));
        assert_eq!(xps.saved_fleet(), Some(original));
        assert!(xps.outbox.is_empty());
    }

    #[test]
    fn conflicting_fleet_fails_before_any_keyring_write_and_notifies_inviter() {
        for original in [
            signed_fleet(2, 2, 2, &[(2, "gram"), (8, "old")]),
            signed_fleet(1, 2, 2, &[(2, "gram"), (8, "old")]),
        ] {
            let (mut inviter, mut joiner, now) = authenticated_pair(Some(original.clone()));
            assert_eq!(joiner.enrollment.phase(), Phase::Error);
            assert!(joiner
                .enrollment
                .current
                .as_ref()
                .unwrap()
                .error()
                .contains("different fleet"));
            assert_eq!(joiner.saved_fleet(), Some(original));
            assert!(joiner.pending_write.is_none());
            transfer(&mut joiner, &mut inviter, now);
            assert_eq!(inviter.enrollment.phase(), Phase::Error);
            assert!(inviter.enrollment.current.as_ref().unwrap().error().contains("other device"));
            assert!(!joiner
                .step(Input::Tick, now)
                .effects
                .iter()
                .any(|e| matches!(e, Effect::WriteKeyring { .. })));
        }
    }

    #[test]
    fn join_request_respects_panel_and_admin_state() {
        let now = Clock::new(1000, 1000);
        let id = InvitationId::new([9; 16]);
        let letter = Letter::JoinRequest { id, name: "probe".into() };
        let parts = wire_parts(3, 1, "probe", &letter, 1);

        // Panel closed: ignored regardless of enrollment or keyring state.
        for (enrolled, locked) in [(true, false), (false, false), (false, true)] {
            let f = enrolled.then(|| signed_fleet(1, 1, 1, &[(1, "xps"), (9, "other")]));
            let mut d = host("xps", 1, f, enrolled.then(|| admin_session(1)), locked);
            let effects = feed_parts(&mut d, &parts, now);
            assert!(effects.iter().all(|e| !matches!(e, Effect::Send { .. })));
            assert_eq!(d.enrollment.phase(), Phase::Idle);
            assert!(d.outbox.is_empty() && d.discovery.hosts().is_empty());
        }

        // Panel open on unenrolled host: silently ignored.
        let mut unenrolled = host("gram", 1, None, None, false);
        unenrolled.step(Input::Command(crate::panel::ipc::Command::PanelOpen), now);
        let effects = feed_parts(&mut unenrolled, &parts, now);
        assert!(effects.iter().all(|e| !matches!(e, Effect::Send { .. })));
        assert_eq!(unenrolled.enrollment.phase(), Phase::Idle);

        // Panel open on enrolled MEMBER (not admin): enters AwaitingAdmin, sends nothing until unlocked.
        let mut member =
            host("xps", 1, Some(signed_fleet(1, 1, 1, &[(1, "xps"), (9, "other")])), None, false);
        member.step(Input::Command(crate::panel::ipc::Command::PanelOpen), now);
        let effects = feed_parts(&mut member, &parts, now);
        assert_eq!(member.enrollment.phase(), Phase::AwaitingAdmin);
        assert!(effects.iter().all(|e| !matches!(e, Effect::Send { .. })));
        // Unlocking admin immediately approves the waiting join request and sends Offer!
        member.on_admin_unlocked(admin_session(1), true, now);
        assert_eq!(member.enrollment.phase(), Phase::Connecting);
        assert!(member.enrollment.pake().is_some());
        let offer_out = member.step(Input::Tick, now).effects;
        let offer_bytes = offer_out
            .iter()
            .find_map(|e| match e {
                Effect::Send { to, bytes } if *to == address(3) => Some(bytes.clone()),
                _ => None,
            })
            .expect("Offer sent after admin unlock");
        let (offer_letter, _) = crate::fleet::cppmsg::decode(&offer_bytes, None).unwrap();
        assert!(matches!(offer_letter, Letter::Offer { attempt: 0, .. }));

        // Joiner receiving Offer enters Incoming (shows code input) and sends Ack; inviter then reveals code.
        let mut joiner = host("mbp", 3, None, None, false);
        assert!(joiner.enrollment.receive_invite(address(3), address(1), "xps", id, now.mono));
        joiner.enrollment.mark_requested_join();
        deliver(&mut joiner, address(1), offer_letter, now);
        assert_eq!(joiner.enrollment.phase(), Phase::Incoming);
        assert!(
            matches!(joiner.outbox.last(), Some((to, Letter::Ack { id: aid })) if *to == address(1) && *aid == id)
        );
        transfer(&mut joiner, &mut member, now);
        assert_eq!(member.enrollment.phase(), Phase::Inviting);
        assert!(member.enrollment.displayed_code().is_some());

        // Second JoinRequest from another host while busy cannot displace the active invite.
        let other = Letter::JoinRequest { id: InvitationId::new([10; 16]), name: "other".into() };
        let busy = feed_parts(&mut member, &wire_parts(4, 1, "other", &other, 2), now);
        assert!(busy.iter().all(|e| !matches!(e, Effect::Send { .. })));
        assert_eq!(member.enrollment.peer().map(|(a, _)| a), Some(address(3)));
    }

    #[test]
    fn enrolled_host_only_accepts_invites_and_public_setup_when_panel_open() {
        let t0 = Clock::new(1000, 1_700_000_001_000);
        let letter = Letter::Hello { id: InvitationId::new([8; 16]), name: "stranger".into() };
        let mut d = host(
            "xps",
            1,
            Some(signed_fleet(1, 1, 1, &[(1, "xps"), (9, "other")])),
            Some(admin_session(1)),
            false,
        );

        let mut effects = feed_parts(&mut d, &wire_parts(3, 1, "stranger", &letter, 2), t0);
        assert!(effects.iter().all(|e| !matches!(e, Effect::Send { .. })));
        assert_eq!(d.enrollment.phase(), Phase::Idle);
        assert!(d.discovery.hosts().is_empty());
        effects.extend(d.step(Input::Tick, t0).effects);
        let closed_advs: Vec<_> = effects
            .into_iter()
            .filter_map(|e| match e {
                Effect::Advertise(b) => Some(b),
                _ => None,
            })
            .collect();
        assert!(!closed_advs.is_empty());
        assert!(closed_advs.iter().all(|b| !crate::fleet::presence::is_public(b)));

        let t1 = Clock::new(5000, 1_700_000_005_000);
        let open_out = d.step(Input::Command(crate::panel::ipc::Command::PanelOpen), t1);
        let setup_adv = open_out
            .effects
            .iter()
            .find_map(|e| match e {
                Effect::Advertise(b) if crate::fleet::presence::is_public(b) => Some(b),
                _ => None,
            })
            .expect("public setup advertised when panel open");
        let sight =
            crate::fleet::presence::observe(setup_adv, Some(address(3)), t1.unix, None).unwrap();
        assert_eq!(sight.enrolled, Some(true));

        let open_effects = feed_parts(&mut d, &wire_parts(3, 1, "stranger", &letter, 3), t1);
        assert!(open_effects.iter().any(|e| matches!(e, Effect::Send { .. })));
        assert_eq!(d.enrollment.phase(), Phase::WaitingOffer);

        let mut locked = host("gram", 1, None, None, true);
        let locked_effects = feed_parts(&mut locked, &wire_parts(3, 1, "stranger", &letter, 4), t1);
        assert!(locked_effects.iter().all(|e| !matches!(e, Effect::Send { .. })));
        assert_eq!(locked.enrollment.phase(), Phase::Idle);
    }

    #[test]
    fn legacy_v1_upgrade_authenticates_with_shared_key_without_code() {
        let now = Clock::new(1000, 1_700_000_001_000);
        let legacy = crate::fleet::members::LegacyV1 {
            id: FleetId::new([0x55; 16]),
            key: GroupKey::new([0x66; 32]),
            members: vec![address(1), address(2)],
        };
        let mut xps = host("omarchy-xps", 1, None, None, false);
        let mut gram = host("lg-gram", 2, None, None, false);
        xps.membership.set_legacy_v1(legacy.clone());
        gram.membership.set_legacy_v1(legacy);

        let new_fleet_id = FleetId::new([0x77; 16]);
        let admin = admin_key(9);
        let (keybox, wrap_key) =
            AdminKeybox::wrap_session("secret", new_fleet_id, &admin, KDF_PROFILE_TEST_FAST)
                .unwrap();
        assert!(xps.begin_create_fleet(
            address(2),
            "lg-gram",
            new_fleet_id,
            AdminSession { keypair: admin, wrap_key },
            keybox,
            true,
            now
        ));
        assert_eq!(xps.enrollment.phase(), Phase::Connecting);
        assert!(xps.enrollment.current.as_ref().unwrap().upgrading());
        assert!(xps.enrollment.displayed_code().is_none());

        // Exchange runs completely hands-free over real wire frames without gram opening its panel or entering a code.
        let mut nonce = 1u8;
        let mut deliver_effects =
            |from_n: u8, to_n: u8, effects: Vec<Effect>, target: &mut Daemon| -> Vec<Effect> {
                let mut out = Vec::new();
                for eff in effects {
                    if let Effect::Send { to, bytes } = eff {
                        if to == address(to_n) {
                            nonce = nonce.wrapping_add(1);
                            let parts = crate::fleet::radio::fragments(
                                &bytes,
                                address(from_n),
                                address(to_n),
                                [nonce; 8],
                            );
                            out.extend(feed_parts(target, &parts, now));
                        }
                    }
                }
                out
            };
        let mut xps_eff = xps.step(Input::Tick, now).effects;
        for _ in 0..8 {
            let mut gram_eff = deliver_effects(1, 2, std::mem::take(&mut xps_eff), &mut gram);
            let done_g = complete_writes(&mut gram, &gram_eff, now);
            gram_eff.extend(done_g);
            assert_ne!(
                gram.enrollment.phase(),
                Phase::Incoming,
                "legacy upgrade must never prompt for a code"
            );
            xps_eff.extend(deliver_effects(2, 1, gram_eff, &mut xps));
            let done_x = complete_writes(&mut xps, &xps_eff, now);
            xps_eff.extend(done_x);
        }
        assert_eq!(xps.enrollment.phase(), Phase::Success);
        assert_eq!(gram.enrollment.phase(), Phase::Success);
        assert!(xps.enrollment.current.as_ref().unwrap().upgrading());
        assert!(gram.enrollment.current.as_ref().unwrap().upgrading());
        assert!(xps.membership.legacy_v1().is_none());
        assert!(gram.membership.legacy_v1().is_none());
        assert_eq!(xps.membership.fleet().unwrap().epoch, 1);
        assert_eq!(gram.membership.fleet().unwrap().epoch, 1);
        assert_eq!(xps.membership.fleet().unwrap().id, new_fleet_id);
        assert_eq!(gram.membership.fleet().unwrap().id, new_fleet_id);

        // A peer with a mismatched legacy v1 key rejects the unauthenticated UpgradeHello silently.
        let mut xps2 = host("omarchy-xps", 1, None, None, false);
        let mut wrong = host("lg-gram", 2, None, None, false);
        xps2.membership.set_legacy_v1(crate::fleet::members::LegacyV1 {
            id: FleetId::new([0x55; 16]),
            key: GroupKey::new([0x11; 32]),
            members: vec![address(1), address(2)],
        });
        wrong.membership.set_legacy_v1(crate::fleet::members::LegacyV1 {
            id: FleetId::new([0x55; 16]),
            key: GroupKey::new([0x22; 32]),
            members: vec![address(1), address(2)],
        });
        let admin2 = admin_key(10);
        let (kb2, wk2) =
            AdminKeybox::wrap_session("secret", new_fleet_id, &admin2, KDF_PROFILE_TEST_FAST)
                .unwrap();
        assert!(xps2.begin_create_fleet(
            address(2),
            "lg-gram",
            new_fleet_id,
            AdminSession { keypair: admin2, wrap_key: wk2 },
            kb2,
            true,
            now
        ));
        transfer(&mut xps2, &mut wrong, now);
        assert_eq!(wrong.enrollment.phase(), Phase::Idle);
        assert!(wrong.outbox.is_empty());
        assert!(wrong.discovery.hosts().is_empty());
        assert!(wrong.membership.fleet().is_none());
    }

    #[test]
    fn tampered_response_x25519_pk_is_rejected_and_unsolicited_ack_does_not_inject_discovery() {
        let now = Clock::new(1000, 1_700_000_001_000);
        let f = signed_fleet(1, 1, 1, &[(1, "xps"), (9, "other")]);
        let mut inviter = host("xps", 1, Some(f), Some(admin_session(1)), false);
        let mut joiner = host("gram", 2, None, None, false);

        // Unsolicited Ack from a stranger must not inject a host into discovery.
        let fake_ack = Letter::Ack { id: InvitationId::new([0xee; 16]) };
        feed_parts(&mut inviter, &wire_parts(7, 1, "attacker", &fake_ack, 1), now);
        assert!(inviter.discovery.hosts().is_empty());

        // MITM swapping x25519_pk in Letter::Response must fail PAKE confirm verification.
        let id = InvitationId::new([0x33; 16]);
        let code = Code::parse("246810").unwrap();
        assert!(inviter.invite(address(2), "gram", code.clone(), id, now));
        assert!(joiner.enrollment.receive_invite(address(2), address(1), "xps", id, now.mono));
        assert!(inviter.enrollment.mark_delivered(id));
        inviter.send_offer();
        transfer(&mut inviter, &mut joiner, now);
        assert!(joiner.enrollment.submit_code(id, code));
        joiner.answer_submit();
        let (_, mut letter) = joiner.outbox.pop().unwrap();
        if let Letter::Response { ref mut x25519_pk, .. } = letter {
            *x25519_pk = dev_key(99).public();
        } else {
            panic!("expected Response");
        }
        deliver(&mut inviter, address(2), letter, now);
        assert_eq!(inviter.enrollment.phase(), Phase::Inviting);
        assert_eq!(inviter.enrollment.current.as_ref().unwrap().code_attempt(), 1);
        assert!(inviter.pending_write.is_none());
    }

    #[test]
    fn grant_is_not_preempted_by_roster_sync_until_enrollment_completes() {
        let now = Clock::new(1000, 1_700_000_001_000);
        let fleet = signed_fleet(1, 1, 1, &[(1, "xps"), (2, "gram")]);
        let mut xps = host("xps", 1, Some(fleet), Some(admin_session(1)), false);
        let mut mbp = host("mbp", 3, None, None, false);
        let id = InvitationId::new([0x42; 16]);
        let code = Code::parse("654321").unwrap();

        assert!(xps.invite(address(3), "mbp", code.clone(), id, now));
        assert!(mbp.enrollment.receive_invite(address(3), address(1), "xps", id, now.mono));
        assert!(xps.enrollment.mark_delivered(id));
        xps.send_offer();
        transfer(&mut xps, &mut mbp, now);
        assert!(mbp.enrollment.submit_code(id, code));
        mbp.answer_submit();
        transfer(&mut mbp, &mut xps, now);

        // Persisting on xps emits ONLY Grant to mbp; RosterSync to gram must wait until Done.
        let write_id = xps
            .effects
            .queued
            .iter()
            .find_map(|e| match e {
                Effect::WriteKeyring { id, .. } => Some(*id),
                _ => None,
            })
            .unwrap();
        let stored_effects = xps
            .step(Input::KeyringWriteResult { id: write_id, ok: true, admin_persisted: false }, now)
            .effects;
        let targets: Vec<Address> = stored_effects
            .iter()
            .filter_map(|e| match e {
                Effect::Send { to, .. } => Some(*to),
                _ => None,
            })
            .collect();
        assert_eq!(targets, vec![address(3)], "Grant must not be preempted by RosterSync");

        // Stale-epoch presence from gram during WaitingDone must not preempt Grant either.
        xps.queue_roster_sync_peer(address(2), now);
        assert!(xps.outbox.is_empty());

        // Once mbp finishes (Done), xps immediately sends RosterSync to gram.
        deliver(&mut xps, address(3), Letter::Done { id }, now);
        assert_eq!(xps.enrollment.phase(), Phase::Success);
        let sync_effects = xps.step(Input::Tick, now).effects;
        let sync_targets: Vec<Address> = sync_effects
            .iter()
            .filter_map(|e| match e {
                Effect::Send { to, .. } => Some(*to),
                _ => None,
            })
            .collect();
        assert_eq!(sync_targets, vec![address(2)]);
    }

    #[test]
    fn displaced_invite_sends_sealed_cancel_and_cancel_during_persist_still_commits_fleet() {
        let now = Clock::new(1000, 1_700_000_001_000);
        let f = signed_fleet(1, 1, 1, &[(1, "xps"), (9, "other")]);
        let mut inviter = host("xps", 1, Some(f.clone()), Some(admin_session(1)), false);
        let mut displaced = host("gram", 2, None, None, false);
        let id = InvitationId::new([0x51; 16]);
        let code = Code::parse("123456").unwrap();

        // Advance to a completed PAKE on both sides before inviter displaces the exchange.
        assert!(inviter.invite(address(2), "gram", code.clone(), id, now));
        assert!(displaced.enrollment.receive_invite(address(2), address(1), "xps", id, now.mono));
        assert!(inviter.enrollment.mark_delivered(id));
        inviter.send_offer();
        transfer(&mut inviter, &mut displaced, now);
        assert!(displaced.enrollment.submit_code(id, code));
        displaced.answer_submit();
        // Finish inviter PAKE without triggering persistence by displacing while PAKE is live.
        let (_, resp) = displaced.outbox.pop().unwrap();
        if let Letter::Response { public, .. } = resp {
            assert!(inviter
                .enrollment
                .current
                .as_mut()
                .unwrap()
                .pake_mut()
                .unwrap()
                .finish(&public));
        } else {
            panic!("expected Response");
        }

        // Displacing the exchange with a new invite must emit a pre-sealed Cancel for gram.
        assert!(inviter.invite_os(address(3), "mbp", now));
        let effects = inviter.step(Input::Tick, now).effects;
        let cancel_bytes = effects
            .iter()
            .find_map(|e| match e {
                Effect::Send { to, bytes } if *to == address(2) => Some(bytes.clone()),
                _ => None,
            })
            .expect("sealed Cancel sent to displaced peer");
        let (decoded, _) = crate::fleet::cppmsg::decode(&cancel_bytes, displaced.enrollment.pake())
            .expect("displaced peer verifies pre-sealed Cancel under its live PAKE");
        assert!(matches!(decoded, Letter::Cancel { id: cid, .. } if cid == id));

        // Cancelling while PendingWrite::Enrollment is in flight must still apply the persisted
        // fleet when KeyringWriteResult { ok: true } arrives, without sending Grant/Saved.
        let mut inv2 = host("xps", 1, Some(f), Some(admin_session(1)), false);
        let mut join2 = host("gram", 2, None, None, false);
        let id2 = InvitationId::new([0x52; 16]);
        let code2 = Code::parse("654321").unwrap();
        assert!(inv2.invite(address(2), "gram", code2.clone(), id2, now));
        assert!(join2.enrollment.receive_invite(address(2), address(1), "xps", id2, now.mono));
        assert!(inv2.enrollment.mark_delivered(id2));
        inv2.send_offer();
        transfer(&mut inv2, &mut join2, now);
        assert!(join2.enrollment.submit_code(id2, code2));
        join2.answer_submit();
        transfer(&mut join2, &mut inv2, now);
        let write_id = inv2
            .effects
            .queued
            .iter()
            .find_map(|e| match e {
                Effect::WriteKeyring { id, .. } => Some(*id),
                _ => None,
            })
            .expect("WriteKeyring queued");
        inv2.effects.queued.clear();
        assert!(inv2.enrollment.cancel(id2));
        let out = inv2
            .step(Input::KeyringWriteResult { id: write_id, ok: true, admin_persisted: false }, now)
            .effects;
        assert_eq!(inv2.membership.fleet().unwrap().epoch, 2);
        assert!(inv2.membership.contains(address(2)));
        assert!(
            out.iter().all(|e| !matches!(e, Effect::Send { to, .. } if *to == address(2))),
            "cancelled enrollment must not emit Grant after late keyring write"
        );
    }

    #[test]
    fn admin_key_chain_prunes_when_all_peers_caught_up_and_preserves_for_sleeping_peer() {
        let now = Clock::new(1000, 1_700_000_001_000);
        let fleet_id = FleetId::new([1; 16]);
        let a1 = admin_key(1);
        let a2 = admin_key(2);
        let a3 = admin_key(3);
        let link1 = crate::fleet::envelope::AdminRotationLink::sign(fleet_id, &a1, a2.public());
        let link2 = crate::fleet::envelope::AdminRotationLink::sign(fleet_id, &a2, a3.public());
        let keybox = AdminKeybox::wrap("secret", fleet_id, &a3, KDF_PROFILE_TEST_FAST).unwrap();
        let body = RosterBody {
            fleet_id,
            epoch: 4,
            prev_hash: [0; 32],
            issued_at: crate::types::UnixMs(500),
            admin_pk: a3.public(),
            admin_keybox: keybox,
            admin_key_chain: vec![link1, link2],
            members: vec![
                RosterMember {
                    x25519_pk: dev_key(1).public(),
                    address: address(1),
                    label: "xps".into(),
                },
                RosterMember {
                    x25519_pk: dev_key(2).public(),
                    address: address(2),
                    label: "gram".into(),
                },
            ],
        };
        let raw = seal_envelope(&body, &GroupKey::new([9; 32]), &a3).unwrap();
        let fleet = Fleet::from_opened(
            open_envelope(raw.as_bytes(), &dev_key(1)).unwrap(),
            VecDeque::new(),
        );

        let (mut p_inv, offer) = Pake::start(true, b"123456", b"ctx");
        let (mut p_join, resp) = Pake::start(false, b"123456", b"ctx");
        assert!(p_join.finish(&offer) && p_inv.finish(&resp));
        let tag = p_join.confirm_response(&dev_key(3).public()).unwrap();
        let peer_key = p_inv.verify_response_key(dev_key(3).public(), &tag).unwrap();

        // Sleeping peer (gram not yet seen at epoch 4): chain MUST be preserved for enrollment & rotation.
        let mut xps = host("xps", 1, Some(fleet.clone()), Some(admin_session(3)), false);
        let id = InvitationId::new([0x61; 16]);
        assert!(xps.invite(address(3), "mbp", Code::parse("123456").unwrap(), id, now));
        let sleeping_prop = xps.proposal_for_peer(peer_key, now).unwrap();
        assert_eq!(sleeping_prop.admin_key_chain.len(), 2);
        xps.enrollment.current = None;
        let rot_sleeping = xps.rotation_target(None, false, None, now).unwrap();
        assert!(!rot_sleeping.prune_chain);

        // Once gram has proven it is at epoch 4, chain prunes to empty (6-fragment 3-device envelope!).
        xps.peer_current_epoch_seen.insert(address(2), now.mono);
        assert!(xps.invite(address(3), "mbp", Code::parse("123456").unwrap(), id, now));
        let pruned_prop = xps.proposal_for_peer(peer_key, now).unwrap();
        assert!(pruned_prop.admin_key_chain.is_empty());
        assert!(
            crate::fleet::radio::fragments(
                pruned_prop.raw_envelope.as_bytes(),
                address(1),
                address(3),
                [1; 8],
            )
            .len()
                <= 6
        );
        xps.enrollment.current = None;
        let rot_pruned = xps.rotation_target(None, false, None, now).unwrap();
        assert!(rot_pruned.prune_chain);
    }
}
