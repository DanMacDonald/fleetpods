use crate::daemon::{Daemon, PendingWrite};
use crate::fleet::cppmsg::Letter;
use crate::fleet::crypto::{
    enrollment_context, verify_upgrade_control_mac, AuthenticatedPeerKey, Pake,
};
use crate::fleet::enroll::{ExchangeState, Phase};
use crate::fleet::envelope::{open_envelope, RosterBody, SealedEnvelope};
use crate::fleet::members::{Fleet, GroupKey, Member, Proposal, Reject, UnlockedAdmin};
use crate::linux::os;
use crate::types::{Address, Clock, Code, InvitationId};
use std::collections::VecDeque;
impl Daemon {
    pub(crate) fn deliver_wire(
        &mut self,
        from: Address,
        letter: Letter,
        name: Option<String>,
        now: Clock,
    ) -> bool {
        match letter {
            Letter::RosterSync { envelope } => self.apply_roster_sync(from, envelope, now),
            Letter::RosterAck(ack) => self.on_roster_ack(from, ack),
            Letter::Revoked(notice) => self.apply_revoked(notice, now.mono),
            Letter::JoinRequest { id, name: peer_name } => {
                ret!(
                    !self.accepts_join_request(now.mono) || self.enrollment.has_seen_id(id),
                    false
                );
                let ok = if self.admin_unlocked() {
                    Code::from_os().ok().is_some_and(|c| self.invite(from, &peer_name, c, id, now))
                } else {
                    self.local_address.is_some_and(|l| {
                        self.enrollment
                            .receive_join_needing_admin(l, from, &peer_name, id, now.mono)
                    })
                };
                if ok {
                    self.note_letter_peer(from, name, now);
                    if self.admin_unlocked() {
                        self.send_offer();
                    }
                }
                ok
            }
            Letter::UpgradeHello { id, name: pn, sent, mac } => {
                let Some(secret) = self.verify_upgrade_hello(from, id, &pn, sent, &mac, now) else {
                    return false;
                };
                let ok = self.enrollment.receive_incoming(
                    self.local_address.unwrap_or(from),
                    from,
                    &pn,
                    Some(secret),
                    id,
                    now.mono,
                );
                if ok {
                    self.note_letter_peer(from, name, now);
                    self.send(from, Letter::Ack { id });
                }
                ok
            }
            Letter::Hello { id, name: pn } => {
                let req = self.enrollment.current.as_ref().is_some_and(|e| {
                    e.id == id
                        && e.peer == from
                        && matches!(e.state, ExchangeState::WaitingOffer { .. })
                });
                let ok = req
                    || (self.accepts_unsolicited_invite(now.mono)
                        && self.enrollment.receive_incoming(
                            self.local_address.unwrap_or(from),
                            from,
                            &pn,
                            None,
                            id,
                            now.mono,
                        ));
                if ok {
                    self.note_letter_peer(from, name, now);
                    self.send(from, Letter::Ack { id });
                }
                ok
            }
            other => {
                let Some(id) = other.id() else { return false };
                ret!(
                    !self.enrollment.current.as_ref().is_some_and(|e| e.id == id && e.peer == from),
                    false
                );
                let active_before = self.enrollment.phase().active();
                let accepted = self.deliver_exchange(from, id, other, now);
                if accepted && active_before {
                    self.note_letter_peer(from, name, now);
                }
                accepted
            }
        }
    }
    fn finish_waiting_done(&mut self, from: Address, id: InvitationId, now: Clock) {
        self.enrollment.note_confirmed(id);
        self.membership.mark_peer_epoch_confirmed(from);
        self.queue_roster_sync_others(from, now);
    }
    fn deliver_exchange(
        &mut self,
        from: Address,
        id: InvitationId,
        letter: Letter,
        now: Clock,
    ) -> bool {
        match letter {
            Letter::Ack { .. } => {
                ret!(!self.enrollment.mark_delivered(id), false);
                if self.enrollment.pake().is_none() {
                    self.send_offer();
                } else {
                    self.outbound.stop_repeat();
                }
                true
            }
            Letter::Offer { attempt, public, .. } => {
                let Some((ack, upgrade)) = self.enrollment.offer(id, attempt, public) else {
                    return false;
                };
                self.outbound.stop_repeat();
                if upgrade {
                    self.answer_submit();
                } else if ack {
                    self.send(from, Letter::Ack { id });
                }
                true
            }
            Letter::Response { attempt, public, sealed_pk, .. } => {
                self.on_response(from, id, attempt, &public, sealed_pk, now)
            }
            Letter::Grant { confirm, envelope, .. } => self.on_grant(from, id, confirm, envelope),
            Letter::Saved { .. } => self
                .enrollment
                .note_peer_saved(id)
                .then(|| self.send(from, Letter::Commit { id }))
                .is_some(),
            Letter::Commit { .. } => {
                let ok = self
                    .enrollment
                    .current
                    .as_ref()
                    .is_some_and(|e| matches!(e.state, ExchangeState::WaitingCommit));
                if ok {
                    self.send(from, Letter::Done { id });
                    self.enrollment.note_confirmed(id);
                }
                ok
            }
            Letter::Done { .. } if self.enrollment.phase() == Phase::WaitingDone => {
                self.finish_waiting_done(from, id, now);
                true
            }
            Letter::Dismiss { proof, sealed_done, .. } => {
                let handled =
                    sealed_done.is_some() && self.enrollment.phase() == Phase::WaitingDone;
                if handled {
                    self.finish_waiting_done(from, id, now);
                }
                let had = self.enrollment.current.is_some();
                self.enrollment.peer_dismissed(id, proof);
                handled || (had && self.enrollment.current.is_none())
            }
            Letter::Cancel { sealed, .. } if self.enrollment.phase().active() => {
                ret!(
                    self.enrollment.current.as_ref().is_some_and(|e| e.upgrading)
                        && sealed.is_none(),
                    false
                );
                if matches!(
                    self.enrollment.phase(),
                    Phase::Exchanging
                        | Phase::WaitingAck
                        | Phase::WaitingCommit
                        | Phase::WaitingDone
                ) {
                    self.enrollment.fail(
                        id,
                        "The other device could not finish fleet setup. Check its message before trying again.",
                    )
                } else {
                    self.enrollment.cancel(id)
                }
            }
            Letter::Rejected { attempt, mac, .. } => {
                let key = self
                    .enrollment
                    .current
                    .as_ref()
                    .filter(|e| e.upgrading)
                    .and_then(|e| e.pake_secret())
                    .and_then(|s| <[u8; 32]>::try_from(s).ok());
                let legacy_ok = matches!((mac, self.local_address, key), (Some(tag), Some(local), Some(k)) if verify_upgrade_control_mac(&k, 1, id, attempt, from, local, &tag));
                self.enrollment.code_rejected(id, attempt, legacy_ok)
            }
            _ => false,
        }
    }
    pub(crate) fn answer_submit(&mut self) {
        let (ctx, pk) = (self.pake_context(), self.device_key.public());
        let Some(e) = self.enrollment.current.as_mut() else { return };
        let (Some(offer), Some(secret)) = (e.offer_bytes(), e.pake_secret()) else { return };
        let (id, peer, attempt) = (e.id, e.peer, e.code_attempt());
        let (mut pake, public) = Pake::start(false, secret, &ctx);
        let Some(sealed_pk) = pake.finish(offer).then(|| pake.seal_response_pk(pk)).flatten()
        else {
            return;
        };
        e.set_pake(pake);
        self.send(peer, Letter::Response { id, attempt, public, sealed_pk });
    }
    fn on_response(
        &mut self,
        from: Address,
        id: InvitationId,
        att: u8,
        pub_k: &[u8],
        spk: [u8; 48],
        now: Clock,
    ) -> bool {
        let Some(pake) = self
            .enrollment
            .current
            .as_mut()
            .filter(|e| matches!(e.state, ExchangeState::Inviting { attempt: a, .. } if a == att))
            .and_then(|e| e.pake.as_mut())
        else {
            return false;
        };
        let Some(peer_key) = pake.finish(pub_k).then(|| pake.open_response_pk(&spk)).flatten()
        else {
            if self.enrollment.auth_rejected(id, att, now.mono) {
                if self.enrollment.phase() == Phase::Error {
                    self.send(from, Letter::Rejected { id, attempt: att, mac: None });
                } else {
                    self.send_offer();
                }
            }
            return false;
        };
        let Some(fleet) =
            self.proposal_for_peer(peer_key, now).and_then(|p| self.prepare_enrollment(id, p))
        else {
            return false;
        };
        let Some(tag) = self.enrollment.pake().and_then(|p| p.grant_tag(&fleet.raw_envelope))
        else {
            return false;
        };
        let admin = self
            .enrollment
            .current
            .as_mut()
            .and_then(|e| e.pending_admin.take())
            .map(|(_, s, _, p)| UnlockedAdmin::new(s, p, now.mono));
        self.persist_enrollment(id, Some(tag), fleet, admin)
    }
    fn persist_enrollment(
        &mut self,
        id: InvitationId,
        tag: Option<[u8; 16]>,
        fleet: Fleet,
        admin: Option<UnlockedAdmin>,
    ) -> bool {
        ret!(!self.enrollment.begin_persisting(id, tag), false);
        self.outbound.stop_repeat();
        let wid = self.next_write_id();
        self.queue_keyring_write(PendingWrite::Enrollment {
            id: wid,
            invitation: id,
            fleet,
            admin,
        });
        true
    }
    fn on_grant(
        &mut self,
        from: Address,
        id: InvitationId,
        tag: [u8; 16],
        env: SealedEnvelope,
    ) -> bool {
        ret!(
            !self.enrollment.current.as_ref().is_some_and(|e| {
                e.awaiting_grant()
                    && e.pake.as_ref().is_some_and(|p| p.verify_grant_tag(&env, &tag))
            }),
            false
        );
        let Ok(opened) = open_envelope(&env, &self.device_key) else {
            self.reject_enrollment(id, Reject::InvalidSignature);
            return true;
        };
        let pk = self.device_key.public();
        let member_ok = self.local_address.is_some_and(|l| {
            opened.body.members.iter().any(|m| m.x25519_pk == pk && m.address == l)
        }) && opened.body.members.iter().any(|m| m.address == from);
        let legacy_ok = !self.enrollment.current.as_ref().is_some_and(|e| e.upgrading)
            || self.membership.legacy_v1().is_some_and(|l| {
                opened.body.epoch == 1
                    && opened.body.members.iter().all(|m| l.has_member(m.address))
            });
        if !member_ok || !legacy_ok {
            self.reject_enrollment(id, Reject::InvalidMember);
            return true;
        }
        if let Some(fleet) =
            self.prepare_enrollment(id, Fleet::from_opened(opened, VecDeque::new()))
        {
            self.persist_enrollment(id, None, fleet, None);
        }
        true
    }
    fn prepare_enrollment(&mut self, id: InvitationId, proposal: Proposal) -> Option<Proposal> {
        if self.revocation_pending() || self.is_fleet_revoked(&proposal) {
            self.reject_enrollment(id, Reject::StaleEpoch);
            return None;
        }
        self.membership.prepare(proposal).map_err(|r| self.reject_enrollment(id, r)).ok()
    }
    pub(crate) fn reject_enrollment(&mut self, id: InvitationId, reject: Reject) {
        let msg = match reject {
            Reject::ForeignFleet | Reject::KeyMismatch | Reject::InvalidSignature => "This device already belongs to a different fleet. Reset its fleet before joining this one. Its saved fleet was not replaced.",
            Reject::Unavailable => "The keyring is unavailable. Unlock it before joining a fleet.",
            _ => "The proposed fleet membership is invalid. Its saved fleet was not replaced.",
        };
        let sealed = self.enrollment.current.as_ref().and_then(|e| e.seal_cancel());
        if self.enrollment.fail(id, msg) {
            if let Some((peer, _)) = self.enrollment.peer() {
                self.send(peer, Letter::Cancel { id, sealed });
            }
            eprintln!("fleetpodsd: fleet enrollment rejected: {reject:?}");
        }
    }
    pub(crate) fn send_offer(&mut self) {
        let ctx = self.pake_context();
        let Some(e) = self.enrollment.current.as_mut() else { return };
        let Some(secret) = e.pake_secret() else { return };
        let (id, peer, attempt) = (e.id, e.peer, e.code_attempt());
        let (pake, public) = Pake::start(true, secret, &ctx);
        e.set_pake(pake);
        self.send(peer, Letter::Offer { id, attempt, public });
    }
    fn proposal_for_peer(&self, peer_key: AuthenticatedPeerKey, now: Clock) -> Option<Proposal> {
        let ((peer, peer_name), local) = (self.enrollment.peer()?, self.local_address?);
        let (local_pk, peer_pk) = (self.device_key.public(), peer_key.0);
        ret!(peer_pk == local_pk, None);
        let fresh_key = GroupKey::new(os::random_array()?);
        let (admin_key, id, epoch, prev_hash, admin_keybox, admin_key_chain, mut members) =
            if self.membership.fleet().is_some() {
                let (f, a) = (self.active_fleet()?, &self.active_admin()?.session.keypair);
                let ch = if self.membership.all_peers_epoch_confirmed(None) {
                    Vec::new()
                } else {
                    f.admin_key_chain.clone()
                };
                (
                    a,
                    f.id,
                    f.epoch.checked_add(1)?,
                    f.envelope_hash(),
                    f.admin_keybox.clone(),
                    ch,
                    f.members.clone(),
                )
            } else {
                ret!(self.revocation_pending() || self.membership.is_unavailable(), None);
                let (id, s, kb, _) = self.enrollment.current.as_ref()?.pending_admin.as_ref()?;
                (&s.keypair, *id, 1, [0; 32], kb.clone(), Vec::new(), Vec::new())
            };
        for m in [
            Member { address: local, label: self.local_name.clone(), x25519_pk: local_pk },
            Member { address: peer, label: peer_name.into(), x25519_pk: peer_pk },
        ] {
            members.retain(|x| x.address != m.address && x.x25519_pk != m.x25519_pk);
            members.push(m);
        }
        let body = RosterBody {
            id,
            epoch,
            prev_hash,
            issued_at: now.unix,
            admin_pk: admin_key.public(),
            admin_keybox,
            admin_key_chain,
            members,
        };
        Fleet::seal(&body, &fresh_key, admin_key, &self.device_key, VecDeque::new()).ok()
    }
    fn pake_context(&self) -> Vec<u8> {
        let (Some(e), Some(l)) = (self.enrollment.current.as_ref(), self.local_address) else {
            return Vec::new();
        };
        enrollment_context(
            e.id,
            e.initiator,
            l,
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
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::beacon::FleetBeacon;
    use crate::fleet::cppmsg;
    use crate::fleet::enroll::Phase;
    use crate::fleet::envelope::{
        AdminKeybox, AdminKeypair, AdminRotationLink, AdminSession, AdminWrapKey, DeviceKeypair,
        KDF_PROFILE_TEST_FAST,
    };
    use crate::fleet::members::{Fleet, GroupKey, LegacyV1};
    use crate::fleet::presence;
    use crate::fleet::radio::fragments;
    use crate::panel::ipc::Command;
    use crate::step::{Effect, Input, WriteId};
    use crate::types::{Code, FleetId, MonoMs, UnixMs};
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
    fn signed_fleet_ex(
        id: u8,
        key: u8,
        epoch: u32,
        admin_seed: u8,
        chain: Vec<AdminRotationLink>,
        hosts: &[(u8, &str)],
    ) -> Fleet {
        let (fleet_id, admin) = (FleetId::new([id; 16]), admin_key(admin_seed));
        let body = RosterBody {
            id: fleet_id,
            epoch,
            prev_hash: [0; 32],
            issued_at: UnixMs(500),
            admin_pk: admin.public(),
            admin_keybox: AdminKeybox::wrap("secret", fleet_id, &admin, KDF_PROFILE_TEST_FAST)
                .unwrap(),
            admin_key_chain: chain,
            members: hosts
                .iter()
                .map(|(n, name)| Member {
                    x25519_pk: dev_key(*n).public(),
                    address: address(*n),
                    label: (*name).into(),
                })
                .collect(),
        };
        Fleet::seal(&body, &GroupKey::new([key; 32]), &admin, &dev_key(hosts[0].0), VecDeque::new())
            .unwrap()
    }
    fn signed_fleet(id: u8, key: u8, admin_seed: u8, hosts: &[(u8, &str)]) -> Fleet {
        signed_fleet_ex(id, key, 1, admin_seed, vec![], hosts)
    }
    fn fleet1() -> Fleet {
        signed_fleet(1, 1, 1, &[(1, "xps"), (9, "other")])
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
            d.restore_saved_fleet(f, None);
            d.confirm_roster(MonoMs(0));
        }
        d.set_admin_session(admin, false);
        d.membership.set_locked(locked);
        d
    }
    fn take_write_id(d: &mut Daemon) -> WriteId {
        let id = d
            .effects
            .queued
            .iter()
            .find_map(|e| match e {
                Effect::WriteKeyring { id, .. } => Some(*id),
                _ => None,
            })
            .expect("WriteKeyring queued");
        d.effects.queued.clear();
        id
    }
    fn finish_write(d: &mut Daemon, id: WriteId, admin_persisted: bool, now: Clock) -> Vec<Effect> {
        d.step(
            Input::KeyringWriteResult { id, ok: true, admin_persisted, clear_legacy_v1: false },
            now,
        )
        .effects
    }
    fn complete_writes(d: &mut Daemon, effects: &[Effect], now: Clock) -> Vec<Effect> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::WriteKeyring { id, admin, .. } => Some((*id, admin.is_some())),
                _ => None,
            })
            .flat_map(|(id, adm)| finish_write(d, id, adm, now))
            .collect()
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
        let wire = cppmsg::encode(name, letter, None).unwrap();
        fragments(&wire, address(from), address(to), [nonce; 8])
    }
    fn feed_parts(d: &mut Daemon, parts: &[Vec<u8>], now: Clock) -> Vec<Effect> {
        parts.iter().flat_map(|p| d.step(Input::Advertisement(p.clone()), now).effects).collect()
    }
    fn sent_to(effects: &[Effect], peer: u8) -> Option<Vec<u8>> {
        effects.iter().find_map(|e| match e {
            Effect::Send { to, bytes } if *to == address(peer) => Some(bytes.clone()),
            _ => None,
        })
    }
    fn send_targets(effects: &[Effect]) -> Vec<Address> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::Send { to, .. } => Some(*to),
                _ => None,
            })
            .collect()
    }
    fn has_send(effects: &[Effect]) -> bool {
        effects.iter().any(|e| matches!(e, Effect::Send { .. }))
    }
    fn run_to_response(
        inviter: &mut Daemon,
        joiner: &mut Daemon,
        id: InvitationId,
        code_str: &str,
        now: Clock,
    ) {
        let (inv_a, join_a) = (inviter.local_address.unwrap(), joiner.local_address.unwrap());
        let (inv_n, join_n) = (inviter.local_name.clone(), joiner.local_name.clone());
        let code = Code::parse(code_str).unwrap();
        assert!(inviter.invite(join_a, &join_n, code.clone(), id, now));
        assert!(joiner.enrollment.receive_incoming(join_a, inv_a, &inv_n, None, id, now.mono));
        assert!(inviter.enrollment.mark_delivered(id));
        inviter.send_offer();
        transfer(inviter, joiner, now);
        assert!(joiner.enrollment.submit_code(id, code));
        joiner.answer_submit();
    }
    fn authenticated_pair(joiner_fleet: Option<Fleet>) -> (Daemon, Daemon, Clock) {
        let (now, id) = (Clock::new(1000, 1000), InvitationId::new([5; 16]));
        let mut inviter = host("xps", 1, Some(fleet1()), Some(admin_session(1)), false);
        let mut joiner = host("gram", 2, joiner_fleet, None, false);
        run_to_response(&mut inviter, &mut joiner, id, "123456", now);
        transfer(&mut joiner, &mut inviter, now);
        let wid = take_write_id(&mut inviter);
        inviter.finish_keyring_write(wid, true, false, false, now.mono);
        transfer(&mut inviter, &mut joiner, now);
        (inviter, joiner, now)
    }
    fn begin_v1_upgrade(
        d: &mut Daemon,
        peer: u8,
        name: &str,
        new_id: FleetId,
        admin_seed: u8,
        now: Clock,
    ) {
        let admin = admin_key(admin_seed);
        let (kb, wk) =
            AdminKeybox::wrap_session("secret", new_id, &admin, KDF_PROFILE_TEST_FAST).unwrap();
        assert!(d.begin_create_fleet(
            address(peer),
            name,
            new_id,
            AdminSession { keypair: admin, wrap_key: wk },
            kb,
            true,
            now
        ));
    }
    #[test]
    fn dismiss_requires_the_confirmed_peer_and_its_session_proof() {
        let (mut inviter, mut joiner, now) = authenticated_pair(None);
        let id = InvitationId::new([5; 16]);
        let jw = take_write_id(&mut joiner);
        joiner.finish_keyring_write(jw, true, false, false, now.mono);
        let forged = Letter::Dismiss { id, proof: [0; 32], sealed_done: Some(vec![0; 32]) };
        feed_parts(&mut inviter, &wire_parts(2, 1, "gram", &forged, 1), now);
        assert_eq!(inviter.enrollment.phase(), Phase::WaitingDone);
        deliver(&mut joiner, address(1), Letter::Commit { id }, now);
        transfer(&mut joiner, &mut inviter, now);
        for h in [&mut inviter, &mut joiner] {
            h.step(Input::Tick, now);
            assert_eq!(h.enrollment.phase(), Phase::Success);
            assert!(h.enrollment.pake().is_none());
        }
        let (_, dismissal) = inviter.enrollment.dismiss(id).unwrap();
        let close = Letter::Dismiss { id, proof: dismissal.local_bytes(), sealed_done: None };
        feed_parts(&mut joiner, &wire_parts(3, 2, "other", &close, 2), now);
        feed_parts(&mut joiner, &wire_parts(1, 2, "xps", &forged, 3), now);
        assert_eq!(joiner.enrollment.phase(), Phase::Success);
        let parts = wire_parts(1, 2, "xps", &close, 4);
        assert_eq!(parts.len(), 1);
        let fx = feed_parts(&mut joiner, &parts, now);
        assert_eq!(joiner.enrollment.phase(), Phase::Idle);
        assert!(!has_send(&fx));
    }
    #[test]
    fn a_response_for_another_attempt_leaves_the_live_pake_alone() {
        let (now, id) = (Clock::new(1000, 1000), InvitationId::new([5; 16]));
        let mut inviter = host("xps", 1, None, None, false);
        assert!(inviter.invite(address(2), "gram", Code::parse("123456").unwrap(), id, now));
        assert!(inviter.enrollment.mark_delivered(id));
        inviter.send_offer();
        inviter.outbox.clear();
        deliver(
            &mut inviter,
            address(2),
            Letter::Response { id, attempt: 99, public: vec![0x42; 32], sealed_pk: [0; 48] },
            now,
        );
        assert!(
            inviter.enrollment.pake().is_some() && inviter.enrollment.phase() == Phase::Inviting
        );
        assert_eq!(inviter.enrollment.current.as_ref().unwrap().code_attempt(), 0);
    }
    #[test]
    fn a_replayed_response_after_acceptance_keeps_the_live_pake() {
        let (mut inviter, _joiner, now) = authenticated_pair(None);
        assert!(
            inviter.enrollment.phase() == Phase::WaitingDone && inviter.enrollment.pake().is_some()
        );
        deliver(
            &mut inviter,
            address(2),
            Letter::Response {
                id: InvitationId::new([5; 16]),
                attempt: 0,
                public: vec![0x42; 32],
                sealed_pk: [0; 48],
            },
            now,
        );
        assert!(
            inviter.enrollment.phase() == Phase::WaitingDone && inviter.enrollment.pake().is_some()
        );
        assert_eq!(inviter.enrollment.current.as_ref().unwrap().code_attempt(), 0);
    }
    #[test]
    fn a_phase_letter_from_a_third_party_cannot_move_the_enrollment() {
        let (now, id) = (Clock::new(1000, 1000), InvitationId::new([5; 16]));
        let mut joiner = host("gram", 2, None, None, false);
        assert!(joiner.enrollment.receive_incoming(
            address(2),
            address(1),
            "xps",
            None,
            id,
            now.mono
        ));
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
            assert!(joiner.saved_fleet() == Some(original) && joiner.pending_write.is_none());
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
        let (now, id) = (Clock::new(1000, 1000), InvitationId::new([9; 16]));
        let parts = wire_parts(3, 1, "probe", &Letter::JoinRequest { id, name: "probe".into() }, 1);
        for (enrolled, locked) in [(true, false), (false, false), (false, true)] {
            let mut d =
                host("xps", 1, enrolled.then(fleet1), enrolled.then(|| admin_session(1)), locked);
            assert!(!has_send(&feed_parts(&mut d, &parts, now)));
            assert!(
                d.enrollment.phase() == Phase::Idle
                    && d.outbox.is_empty()
                    && d.discovery.hosts().is_empty()
            );
        }
        let mut unenrolled = host("gram", 1, None, None, false);
        unenrolled.step(Input::Command(Command::PanelOpen), now);
        assert!(
            !has_send(&feed_parts(&mut unenrolled, &parts, now))
                && unenrolled.enrollment.phase() == Phase::Idle
        );
        let mut member = host("xps", 1, Some(fleet1()), None, false);
        member.step(Input::Command(Command::PanelOpen), now);
        assert!(
            !has_send(&feed_parts(&mut member, &parts, now))
                && member.enrollment.phase() == Phase::AwaitingAdmin
        );
        member.on_admin_unlocked(admin_session(1), true, now);
        assert!(
            member.enrollment.phase() == Phase::Connecting && member.enrollment.pake().is_some()
        );
        let offer_bytes = sent_to(&member.step(Input::Tick, now).effects, 3).expect("Offer sent");
        let (offer_letter, _) = cppmsg::decode(&offer_bytes, None).unwrap();
        assert!(matches!(offer_letter, Letter::Offer { attempt: 0, .. }));
        let mut joiner = host("mbp", 3, None, None, false);
        assert!(joiner.enrollment.receive_incoming(
            address(3),
            address(1),
            "xps",
            None,
            id,
            now.mono
        ));
        joiner.enrollment.mark_requested_join();
        deliver(&mut joiner, address(1), offer_letter, now);
        assert_eq!(joiner.enrollment.phase(), Phase::Incoming);
        assert!(
            matches!(joiner.outbox.last(), Some((to, Letter::Ack { id: aid })) if *to == address(1) && *aid == id)
        );
        transfer(&mut joiner, &mut member, now);
        assert!(
            member.enrollment.phase() == Phase::Inviting
                && member.enrollment.displayed_code().is_some()
        );
        let other = Letter::JoinRequest { id: InvitationId::new([10; 16]), name: "other".into() };
        assert!(!has_send(&feed_parts(&mut member, &wire_parts(4, 1, "other", &other, 2), now)));
        assert_eq!(member.enrollment.peer().map(|(a, _)| a), Some(address(3)));
    }
    #[test]
    fn enrolled_host_only_accepts_invites_and_public_setup_when_panel_open() {
        let (t0, t1) = (Clock::new(1000, 1_700_000_001_000), Clock::new(5000, 1_700_000_005_000));
        let letter = Letter::Hello { id: InvitationId::new([8; 16]), name: "stranger".into() };
        let mut d = host("xps", 1, Some(fleet1()), Some(admin_session(1)), false);
        let mut fx = feed_parts(&mut d, &wire_parts(3, 1, "stranger", &letter, 2), t0);
        assert!(
            !has_send(&fx) && d.enrollment.phase() == Phase::Idle && d.discovery.hosts().is_empty()
        );
        fx.extend(d.step(Input::Tick, t0).effects);
        let closed_advs: Vec<_> = fx
            .into_iter()
            .filter_map(|e| match e {
                Effect::Advertise(b) => Some(b),
                _ => None,
            })
            .collect();
        assert!(
            !closed_advs.is_empty()
                && closed_advs.iter().all(|b| b.first() != Some(&presence::SETUP))
        );
        let open_out = d.step(Input::Command(Command::PanelOpen), t1);
        let setup_adv = open_out
            .effects
            .iter()
            .find_map(|e| match e {
                Effect::Advertise(b) if b.first() == Some(&presence::SETUP) => Some(b),
                _ => None,
            })
            .expect("public setup advertised");
        assert_eq!(
            presence::observe(setup_adv, Some(address(3)), t1.unix).unwrap().enrolled,
            Some(true)
        );
        assert!(has_send(&feed_parts(&mut d, &wire_parts(3, 1, "stranger", &letter, 3), t1)));
        assert_eq!(d.enrollment.phase(), Phase::WaitingOffer);
        let mut locked = host("gram", 1, None, None, true);
        assert!(!has_send(&feed_parts(&mut locked, &wire_parts(3, 1, "stranger", &letter, 4), t1)));
        assert_eq!(locked.enrollment.phase(), Phase::Idle);
    }
    #[test]
    fn legacy_v1_upgrade_authenticates_with_shared_key_without_code() {
        let now = Clock::new(1000, 1_700_000_001_000);
        let v1 = |k| LegacyV1 {
            id: FleetId::new([0x55; 16]),
            key: GroupKey::new([k; 32]),
            members: vec![address(1), address(2)],
        };
        let (mut xps, mut gram) =
            (host("omarchy-xps", 1, None, None, false), host("lg-gram", 2, None, None, false));
        xps.membership.set_legacy_v1(v1(0x66));
        gram.membership.set_legacy_v1(v1(0x66));
        let new_id = FleetId::new([0x77; 16]);
        begin_v1_upgrade(&mut xps, 2, "lg-gram", new_id, 9, now);
        assert!(
            xps.enrollment.phase() == Phase::Connecting
                && xps.enrollment.current.as_ref().unwrap().upgrading
        );
        assert!(xps.enrollment.displayed_code().is_none());
        let mut nonce = 1u8;
        let mut relay = |from_n, to_n, fx: Vec<Effect>, target: &mut Daemon| -> Vec<Effect> {
            fx.into_iter()
                .filter_map(|e| match e {
                    Effect::Send { to, bytes } if to == address(to_n) => Some(bytes),
                    _ => None,
                })
                .flat_map(|b| {
                    nonce = nonce.wrapping_add(1);
                    feed_parts(
                        target,
                        &fragments(&b, address(from_n), address(to_n), [nonce; 8]),
                        now,
                    )
                })
                .collect()
        };
        let mut xps_fx = xps.step(Input::Tick, now).effects;
        for _ in 0..8 {
            let mut gram_fx = relay(1, 2, std::mem::take(&mut xps_fx), &mut gram);
            gram_fx.extend(complete_writes(&mut gram, &gram_fx, now));
            assert_ne!(gram.enrollment.phase(), Phase::Incoming);
            xps_fx.extend(relay(2, 1, gram_fx, &mut xps));
            xps_fx.extend(complete_writes(&mut xps, &xps_fx, now));
        }
        for h in [&xps, &gram] {
            assert!(
                h.enrollment.phase() == Phase::Success
                    && h.enrollment.current.as_ref().unwrap().upgrading
            );
            assert!(h.membership.legacy_v1().is_none());
            let f = h.membership.fleet().unwrap();
            assert_eq!((f.epoch, f.id), (1, new_id));
        }
        let (mut xps2, mut wrong) =
            (host("omarchy-xps", 1, None, None, false), host("lg-gram", 2, None, None, false));
        xps2.membership.set_legacy_v1(v1(0x11));
        wrong.membership.set_legacy_v1(v1(0x22));
        begin_v1_upgrade(&mut xps2, 2, "lg-gram", new_id, 10, now);
        transfer(&mut xps2, &mut wrong, now);
        assert!(
            wrong.enrollment.phase() == Phase::Idle
                && wrong.outbox.is_empty()
                && wrong.discovery.hosts().is_empty()
                && wrong.membership.fleet().is_none()
        );
    }
    #[test]
    fn tampered_response_x25519_pk_is_rejected_and_unsolicited_ack_does_not_inject_discovery() {
        let now = Clock::new(1000, 1_700_000_001_000);
        let mut inviter = host("xps", 1, Some(fleet1()), Some(admin_session(1)), false);
        let mut joiner = host("gram", 2, None, None, false);
        feed_parts(
            &mut inviter,
            &wire_parts(7, 1, "attacker", &Letter::Ack { id: InvitationId::new([0xee; 16]) }, 1),
            now,
        );
        assert!(inviter.discovery.hosts().is_empty());
        run_to_response(&mut inviter, &mut joiner, InvitationId::new([0x33; 16]), "246810", now);
        let (_, mut letter) = joiner.outbox.pop().unwrap();
        let Letter::Response { ref mut sealed_pk, .. } = letter else {
            panic!("expected Response")
        };
        sealed_pk[0] ^= 0xff;
        deliver(&mut inviter, address(2), letter, now);
        assert!(inviter.enrollment.phase() == Phase::Inviting && inviter.pending_write.is_none());
        assert_eq!(inviter.enrollment.current.as_ref().unwrap().code_attempt(), 1);
    }
    #[test]
    fn grant_is_not_preempted_by_roster_sync_until_enrollment_completes() {
        let now = Clock::new(1000, 1_700_000_001_000);
        let mut xps = host(
            "xps",
            1,
            Some(signed_fleet(1, 1, 1, &[(1, "xps"), (2, "gram")])),
            Some(admin_session(1)),
            false,
        );
        let stale = FleetBeacon {
            sent: now.unix,
            reporter: address(2),
            session: [9; 16],
            seq: 1,
            roster: None,
            activity: None,
            pod_state: None,
            challenge: None,
            proofs: Vec::new(),
        }
        .encode(&xps.fleet_keys().unwrap())
        .unwrap();
        let mut mbp = host("mbp", 3, None, None, false);
        let id = InvitationId::new([0x42; 16]);
        run_to_response(&mut xps, &mut mbp, id, "654321", now);
        transfer(&mut mbp, &mut xps, now);
        let wid = take_write_id(&mut xps);
        assert_eq!(send_targets(&finish_write(&mut xps, wid, false, now)), vec![address(3)]);
        assert!(xps.check_stale_epoch_presence(&stale, now) && xps.outbox.is_empty());
        deliver(&mut xps, address(3), Letter::Done { id }, now);
        assert_eq!(xps.enrollment.phase(), Phase::Success);
        assert_eq!(send_targets(&xps.step(Input::Tick, now).effects), vec![address(2)]);
    }
    #[test]
    fn displaced_invite_sends_sealed_cancel_and_cancel_during_persist_still_commits_fleet() {
        let now = Clock::new(1000, 1_700_000_001_000);
        let mut inviter = host("xps", 1, Some(fleet1()), Some(admin_session(1)), false);
        let mut displaced = host("gram", 2, None, None, false);
        let id = InvitationId::new([0x51; 16]);
        run_to_response(&mut inviter, &mut displaced, id, "123456", now);
        let (_, Letter::Response { public, .. }) = displaced.outbox.pop().unwrap() else {
            panic!("expected Response")
        };
        assert!(inviter
            .enrollment
            .current
            .as_mut()
            .unwrap()
            .pake
            .as_mut()
            .unwrap()
            .finish(&public));
        assert!(inviter.invite_os(address(3), "mbp", now));
        let cancel_bytes =
            sent_to(&inviter.step(Input::Tick, now).effects, 2).expect("sealed Cancel");
        let (decoded, _) =
            cppmsg::decode(&cancel_bytes, displaced.enrollment.pake()).expect("valid Cancel");
        assert!(matches!(decoded, Letter::Cancel { id: cid, .. } if cid == id));
        let mut inv2 = host("xps", 1, Some(fleet1()), Some(admin_session(1)), false);
        let mut join2 = host("gram", 2, None, None, false);
        let id2 = InvitationId::new([0x52; 16]);
        run_to_response(&mut inv2, &mut join2, id2, "654321", now);
        transfer(&mut join2, &mut inv2, now);
        let wid = take_write_id(&mut inv2);
        assert!(inv2.enrollment.cancel(id2));
        let out = finish_write(&mut inv2, wid, false, now);
        assert_eq!(inv2.membership.fleet().unwrap().epoch, 2);
        assert!(inv2.membership.contains(address(2)) && sent_to(&out, 2).is_none());
    }
    #[test]
    fn admin_key_chain_prunes_when_all_peers_caught_up_and_preserves_for_sleeping_peer() {
        let (now, fleet_id) = (Clock::new(1000, 1_700_000_001_000), FleetId::new([1; 16]));
        let (a1, a2, a3) = (admin_key(1), admin_key(2), admin_key(3));
        let chain = vec![
            AdminRotationLink::sign(fleet_id, &a1, a2.public()),
            AdminRotationLink::sign(fleet_id, &a2, a3.public()),
        ];
        let fleet = signed_fleet_ex(1, 9, 4, 3, chain, &[(1, "xps"), (2, "gram")]);
        let (mut p_inv, offer) = Pake::start(true, b"123456", b"ctx");
        let (mut p_join, resp) = Pake::start(false, b"123456", b"ctx");
        assert!(p_join.finish(&offer) && p_inv.finish(&resp));
        let peer_key =
            p_inv.open_response_pk(&p_join.seal_response_pk(dev_key(3).public()).unwrap()).unwrap();
        let mut xps = host("xps", 1, Some(fleet), Some(admin_session(3)), false);
        xps.membership.clear_peer_epoch_confirmed(None);
        let id = InvitationId::new([0x61; 16]);
        assert!(xps.invite(address(3), "mbp", Code::parse("123456").unwrap(), id, now));
        assert_eq!(xps.proposal_for_peer(peer_key, now).unwrap().admin_key_chain.len(), 2);
        xps.enrollment.current = None;
        assert!(!xps.rotation_target(None, false, None, now).unwrap().prune_chain);
        xps.membership.mark_peer_epoch_confirmed(address(2));
        assert!(xps.invite(address(3), "mbp", Code::parse("123456").unwrap(), id, now));
        let pruned = xps.proposal_for_peer(peer_key, now).unwrap();
        assert!(pruned.admin_key_chain.is_empty());
        assert!(
            fragments(pruned.raw_envelope.as_bytes(), address(1), address(3), [1; 8]).len() <= 6
        );
        xps.enrollment.current = None;
        assert!(xps.rotation_target(None, false, None, now).unwrap().prune_chain);
    }
    #[test]
    fn enrollment_hardening_blocks_spoofed_rejected_hello_displacement_and_rogue_v1_upgrade() {
        let now = Clock::new(10_000, 1_700_000_010_000);
        let legacy = LegacyV1 {
            id: FleetId::new([7; 16]),
            key: GroupKey::new([8; 32]),
            members: vec![address(1), address(2)],
        };
        let (mut xps, mut gram) =
            (host("xps", 1, None, None, false), host("gram", 2, None, None, false));
        xps.membership.set_legacy_v1(legacy.clone());
        gram.membership.set_legacy_v1(legacy);
        begin_v1_upgrade(&mut gram, 1, "xps", FleetId::new([9; 16]), 1, now);
        assert!(gram.enrollment.current.as_ref().unwrap().upgrading);
        assert!(!gram.deliver_wire(
            address(1),
            Letter::Hello { id: InvitationId::new([0xaa; 16]), name: "xps".into() },
            Some("xps".into()),
            now
        ));
        assert!(gram.enrollment.current.as_ref().unwrap().upgrading);
        let (_, Letter::UpgradeHello { id: up_id, name: up_name, sent: up_sent, mac: up_mac }) =
            gram.outbox.pop().unwrap()
        else {
            panic!("expected UpgradeHello");
        };
        assert!(!xps.deliver_wire(
            address(2),
            Letter::UpgradeHello {
                id: up_id,
                name: up_name.clone(),
                sent: UnixMs(now.unix.0 - 60_000),
                mac: up_mac
            },
            Some("gram".into()),
            now
        ));
        assert!(xps.deliver_wire(
            address(2),
            Letter::UpgradeHello { id: up_id, name: up_name.clone(), sent: up_sent, mac: up_mac },
            Some("gram".into()),
            now
        ));
        assert!(xps.enrollment.cancel(up_id));
        assert!(!xps.deliver_wire(
            address(2),
            Letter::UpgradeHello { id: up_id, name: up_name, sent: up_sent, mac: up_mac },
            Some("gram".into()),
            now
        ));
        let (mut inv, mut join) =
            (host("xps", 1, None, None, false), host("gram", 2, None, None, false));
        let id = InvitationId::new([0xbb; 16]);
        run_to_response(&mut inv, &mut join, id, "123456", now);
        assert_eq!(join.enrollment.phase(), Phase::Exchanging);
        assert!(!join.deliver_wire(
            address(1),
            Letter::Rejected { id, attempt: 0, mac: None },
            None,
            now
        ));
        assert_eq!(join.enrollment.phase(), Phase::Exchanging);
        let mut locked =
            host("xps", 1, Some(signed_fleet(1, 1, 1, &[(1, "xps"), (2, "gram")])), None, false);
        locked.membership.set_locked(true);
        assert!(locked.fleet_keys().is_none());
        locked.membership.set_locked(false);
        let spoof =
            presence::advertise_setup(address(2), "fake-gram", now.unix, Some(false)).unwrap();
        locked.step(Input::Advertisement(spoof), now);
        assert!(locked.discovery.hosts().is_empty());
    }
    #[test]
    fn expired_admin_cannot_mint_grant_and_forged_cancel_cannot_abort_legacy_upgrade() {
        let now = Clock::new(1_000, 1_000);
        let mut inviter = host("xps", 1, Some(fleet1()), Some(admin_session(1)), false);
        let mut joiner = host("gram", 2, None, None, false);
        run_to_response(&mut inviter, &mut joiner, InvitationId::new([0xcc; 16]), "246810", now);
        let later = Clock::new(36_000, 36_000);
        inviter.step(Input::Tick, later);
        assert!(!inviter.fleet_active());
        transfer(&mut joiner, &mut inviter, later);
        assert!(inviter.pending_write.is_none());
        let mut upgrader = host("xps", 1, None, None, false);
        let up_id = InvitationId::new([0xdd; 16]);
        assert!(upgrader.enrollment.begin_outgoing(
            address(1),
            address(2),
            "gram",
            crate::fleet::enroll::AuthKind::Legacy(zeroize::Zeroizing::new([0x55; 32])),
            up_id,
            now.mono
        ));
        feed_parts(
            &mut upgrader,
            &wire_parts(
                2,
                1,
                "gram",
                &Letter::Cancel { id: up_id, sealed: Some(vec![0xaa; 24]) },
                1,
            ),
            now,
        );
        assert_eq!(upgrader.enrollment.phase(), Phase::Connecting);
    }
}
