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
            Letter::JoinRequest { id, name: pn } => {
                ret!(
                    !self.accepts_join_request(now.mono) || self.enrollment.has_seen_id(id),
                    false
                );
                let ok = if self.admin_unlocked() {
                    Code::from_os().ok().is_some_and(|c| self.invite(from, &pn, c, id, now))
                } else {
                    self.local_address.is_some_and(|l| {
                        self.enrollment.receive_join_needing_admin(l, from, &pn, id, now.mono)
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
            Letter::Hello { .. } | Letter::UpgradeHello { .. } => {
                let (id, pn, sec) = match letter {
                    Letter::UpgradeHello { id, name: pn, sent, mac } => {
                        let Some(s) = self.verify_upgrade_hello(from, id, &pn, sent, &mac, now)
                        else {
                            return false;
                        };
                        (id, pn, Some(s))
                    }
                    Letter::Hello { id, name: pn } => (id, pn, None),
                    _ => unreachable!(),
                };
                let req = sec.is_none()
                    && self.enrollment.current.as_ref().is_some_and(|e| {
                        e.id == id && e.peer == from && e.phase() == Phase::WaitingOffer
                    });
                let loc = self.local_address.unwrap_or(from);
                let ok = req
                    || ((sec.is_some() || self.accepts_unsolicited_invite(now.mono))
                        && self.enrollment.receive_incoming(loc, from, &pn, sec, id, now.mono));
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
                let active = self.enrollment.phase().active();
                let accepted = self.deliver_exchange(from, id, other, now);
                if accepted && active {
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
    fn deliver_exchange(&mut self, from: Address, id: InvitationId, l: Letter, now: Clock) -> bool {
        match l {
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
                let Some((ack, up)) = self.enrollment.offer(id, attempt, public) else {
                    return false;
                };
                self.outbound.stop_repeat();
                if up {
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
            Letter::Commit { .. } if self.enrollment.phase() == Phase::WaitingCommit => {
                self.send(from, Letter::Done { id });
                self.enrollment.note_confirmed(id);
                true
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
                    self.enrollment.fail(id, "The other device could not finish fleet setup. Check its message before trying again.")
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
                    .and_then(|e| <[u8; 32]>::try_from(e.pake_secret()?).ok());
                let ok = matches!((mac, self.local_address, key), (Some(t), Some(l), Some(k)) if verify_upgrade_control_mac(&k, 1, id, attempt, from, l, &t));
                self.enrollment.code_rejected(id, attempt, ok)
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
        pk: &[u8],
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
        let Some(peer_key) = pake.finish(pk).then(|| pake.open_response_pk(&spk)).flatten() else {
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
        t: [u8; 16],
        e: SealedEnvelope,
    ) -> bool {
        let ok = self.enrollment.current.as_ref().is_some_and(|x| {
            x.awaiting_grant() && x.pake.as_ref().is_some_and(|p| p.verify_grant_tag(&e, &t))
        });
        ret!(!ok, false);
        let Ok(opened) = open_envelope(&e, &self.device_key) else {
            self.reject_enrollment(id, Reject::InvalidSignature);
            return true;
        };
        let (pk, m) = (self.device_key.public(), &opened.body.members);
        let member_ok = self
            .local_address
            .is_some_and(|l| m.iter().any(|x| x.x25519_pk == pk && x.address == l))
            && m.iter().any(|x| x.address == from);
        let legacy_ok = !self.enrollment.current.as_ref().is_some_and(|e| e.upgrading)
            || self.membership.legacy_v1().is_some_and(|l| {
                opened.body.epoch == 1 && m.iter().all(|x| l.has_member(x.address))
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
        let (admin_key, mut body) = if self.membership.fleet().is_some() {
            let (f, a) = (self.active_fleet()?, &self.active_admin()?.session.keypair);
            let ch = if self.membership.all_peers_epoch_confirmed(None) {
                Vec::new()
            } else {
                f.admin_key_chain.clone()
            };
            (
                a,
                RosterBody {
                    epoch: f.epoch.checked_add(1)?,
                    prev_hash: f.envelope_hash(),
                    issued_at: now.unix,
                    admin_pk: a.public(),
                    admin_key_chain: ch,
                    ..f.body.clone()
                },
            )
        } else {
            ret!(self.revocation_pending() || self.membership.is_unavailable(), None);
            let (id, s, kb, _) = self.enrollment.current.as_ref()?.pending_admin.as_ref()?;
            (
                &s.keypair,
                RosterBody {
                    id: *id,
                    epoch: 1,
                    prev_hash: [0; 32],
                    issued_at: now.unix,
                    admin_pk: s.keypair.public(),
                    admin_keybox: kb.clone(),
                    admin_key_chain: Vec::new(),
                    members: Vec::new(),
                },
            )
        };
        for m in [
            Member { address: local, label: self.local_name.clone(), x25519_pk: local_pk },
            Member { address: peer, label: peer_name.into(), x25519_pk: peer_pk },
        ] {
            body.members.retain(|x| x.address != m.address && x.x25519_pk != m.x25519_pk);
            body.members.push(m);
        }
        Fleet::seal(&body, &fresh_key, admin_key, &self.device_key, VecDeque::new()).ok()
    }
    fn pake_context(&self) -> Vec<u8> {
        let (Some(e), Some(l)) = (self.enrollment.current.as_ref(), self.local_address) else {
            return Vec::new();
        };
        let n = &self.local_name;
        enrollment_context(e.id, e.initiator, l, e.peer, n, &e.peer_name, e.code_attempt())
    }
    pub(crate) fn send(&mut self, to: Address, body: Letter) {
        self.outbox.push((to, body));
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::cppmsg;
    use crate::fleet::enroll::{AuthKind, Exchange, Phase};
    use crate::fleet::envelope::{
        AdminKeybox, AdminRotationLink, AdminSession, KDF_PROFILE_TEST_FAST,
    };
    use crate::fleet::members::{Fleet, GroupKey, LegacyV1};
    use crate::fleet::presence;
    use crate::fleet::radio::fragments;
    use crate::fleet::testutil::{
        addr, adm, beacon, body, dev, fid, fleet, inv, pake_pair, seal, sess,
    };
    use crate::panel::ipc::Command;
    use crate::step::{Effect, Input};
    use crate::types::{Code, MonoMs, UnixMs};
    use Phase::*;
    fn clk(m: u64) -> Clock {
        Clock::new(m, 1_700_000_000_000 + m)
    }
    fn code(s: &str) -> Code {
        Code::parse(s).unwrap()
    }
    fn fleet1() -> Fleet {
        fleet(1, 1, 1, &adm(1), &[(1, "xps"), (9, "other")])
    }
    fn host(name: &str, n: u8, f: Option<Fleet>, admin: Option<AdminSession>) -> Daemon {
        let mut d = Daemon::new(name);
        d.set_device_key(dev(n));
        d.set_local_address(Some(addr(n)));
        if let Some(f) = f {
            d.restore_saved_fleet(f, None);
            d.confirm_roster(MonoMs(0));
        }
        d.set_admin_session(admin, false);
        d
    }
    fn plain(name: &str, n: u8) -> Daemon {
        host(name, n, None, None)
    }
    fn enrolled(name: &str, n: u8) -> Daemon {
        host(name, n, Some(fleet1()), Some(sess(&adm(1))))
    }
    fn cur(d: &Daemon) -> &Exchange {
        d.enrollment.current.as_ref().unwrap()
    }
    fn ph(d: &Daemon) -> Phase {
        d.enrollment.phase()
    }
    fn drain_writes(d: &mut Daemon, fx: &[Effect], now: Clock) -> Vec<Effect> {
        let src = if fx.is_empty() { std::mem::take(&mut d.effects.queued) } else { fx.to_vec() };
        src.into_iter()
            .filter_map(|e| match e {
                Effect::WriteKeyring { id, admin, .. } => Some((id, admin.is_some())),
                _ => None,
            })
            .flat_map(|(id, a)| {
                let i = Input::KeyringWriteResult {
                    id,
                    ok: true,
                    admin_persisted: a,
                    clear_legacy_v1: false,
                };
                d.step(i, now).effects
            })
            .collect()
    }
    fn commit_queued(d: &mut Daemon, now: Clock) {
        let wid = d.effects.queued.drain(..).find_map(|e| match e {
            Effect::WriteKeyring { id, .. } => Some(id),
            _ => None,
        });
        d.finish_keyring_write(wid.expect("WriteKeyring queued"), true, false, false, now.mono);
    }
    fn deliver(to: &mut Daemon, from: Address, l: Letter, now: Clock) -> bool {
        let name = match &l {
            Letter::JoinRequest { name, .. }
            | Letter::Hello { name, .. }
            | Letter::UpgradeHello { name, .. } => Some(name.clone()),
            _ => None,
        };
        to.deliver_wire(from, l, name, now)
    }
    fn dlv(to: &mut Daemon, from: u8, l: Letter, now: Clock) -> bool {
        deliver(to, addr(from), l, now)
    }
    fn transfer(from: &mut Daemon, to: &mut Daemon, now: Clock) {
        for (_, l) in std::mem::take(&mut from.outbox) {
            deliver(to, from.local_address.unwrap(), l, now);
        }
    }
    fn feed_parts(d: &mut Daemon, parts: &[Vec<u8>], now: Clock) -> Vec<Effect> {
        parts.iter().flat_map(|p| d.step(Input::Advertisement(p.clone()), now).effects).collect()
    }
    fn feed(d: &mut Daemon, from: u8, to: u8, l: &Letter, k: u8, now: Clock) -> Vec<Effect> {
        let parts = fragments(&cppmsg::encode("p", l, None).unwrap(), addr(from), addr(to), [k; 8]);
        feed_parts(d, &parts, now)
    }
    fn sends(fx: &[Effect]) -> Vec<(Address, &[u8])> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::Send { to, bytes } => Some((*to, bytes.as_slice())),
                _ => None,
            })
            .collect()
    }
    fn send_to(fx: &[Effect], peer: u8) -> Option<&[u8]> {
        sends(fx).into_iter().find_map(|(a, b)| (a == addr(peer)).then_some(b))
    }
    fn send_addrs(fx: &[Effect]) -> Vec<Address> {
        sends(fx).into_iter().map(|(a, _)| a).collect()
    }
    fn run_to_response(inv: &mut Daemon, join: &mut Daemon, id: InvitationId, c: &str, t: Clock) {
        let (ia, ja) = (inv.local_address.unwrap(), join.local_address.unwrap());
        let (inm, jnm) = (inv.local_name.clone(), join.local_name.clone());
        assert!(inv.invite(ja, &jnm, code(c), id, t));
        assert!(join.enrollment.receive_incoming(ja, ia, &inm, None, id, t.mono));
        assert!(inv.enrollment.mark_delivered(id));
        inv.send_offer();
        transfer(inv, join, t);
        assert!(join.enrollment.submit_code(id, code(c)));
        join.answer_submit();
    }
    fn authenticated_pair(joiner_fleet: Option<Fleet>) -> (Daemon, Daemon, Clock) {
        let (now, mut inv_d, mut join_d) =
            (Clock::new(1000, 1000), enrolled("xps", 1), host("gram", 2, joiner_fleet, None));
        run_to_response(&mut inv_d, &mut join_d, inv(5), "123456", now);
        transfer(&mut join_d, &mut inv_d, now);
        commit_queued(&mut inv_d, now);
        transfer(&mut inv_d, &mut join_d, now);
        (inv_d, join_d, now)
    }
    fn begin_v1_upgrade(d: &mut Daemon, peer: u8, name: &str, new_id: u8, seed: u8, now: Clock) {
        let (id, a) = (fid(new_id), adm(seed));
        let (kb, wk) = AdminKeybox::wrap_session("secret", id, &a, KDF_PROFILE_TEST_FAST).unwrap();
        let s = AdminSession { keypair: a, wrap_key: wk };
        assert!(d.begin_create_fleet(addr(peer), name, id, s, kb, true, now));
    }
    #[test]
    fn dismiss_requires_the_confirmed_peer_and_its_session_proof() {
        let ((mut i, mut j, now), id) = (authenticated_pair(None), inv(5));
        commit_queued(&mut j, now);
        let forged = Letter::Dismiss { id, proof: [0; 32], sealed_done: Some(vec![0; 32]) };
        feed(&mut i, 2, 1, &forged, 1, now);
        assert_eq!(ph(&i), WaitingDone);
        dlv(&mut j, 1, Letter::Commit { id }, now);
        transfer(&mut j, &mut i, now);
        for h in [&mut i, &mut j] {
            h.step(Input::Tick, now);
            assert!(ph(h) == Success && h.enrollment.pake().is_none());
        }
        let proof = i.enrollment.dismiss(id).unwrap().1.local_bytes();
        let close = Letter::Dismiss { id, proof, sealed_done: None };
        feed(&mut j, 3, 2, &close, 2, now);
        feed(&mut j, 1, 2, &forged, 3, now);
        assert_eq!(ph(&j), Success);
        let parts =
            fragments(&cppmsg::encode("xps", &close, None).unwrap(), addr(1), addr(2), [4; 8]);
        assert!(parts.len() == 1 && sends(&feed_parts(&mut j, &parts, now)).is_empty());
        assert_eq!(ph(&j), Idle);
    }
    #[test]
    fn mismatched_replayed_third_party_and_existing_fleet_guards() {
        let (now, id, mut i) = (Clock::new(1000, 1000), inv(5), plain("xps", 1));
        assert!(
            i.invite(addr(2), "gram", code("123456"), id, now) && i.enrollment.mark_delivered(id)
        );
        i.send_offer();
        i.outbox.clear();
        let resp =
            |a| Letter::Response { id, attempt: a, public: vec![0x42; 32], sealed_pk: [0; 48] };
        dlv(&mut i, 2, resp(99), now);
        assert!(i.enrollment.pake().is_some() && ph(&i) == Inviting && cur(&i).code_attempt() == 0);
        let (mut a, _, now2) = authenticated_pair(None);
        assert!(ph(&a) == WaitingDone && a.enrollment.pake().is_some());
        dlv(&mut a, 2, resp(0), now2);
        assert!(
            ph(&a) == WaitingDone && a.enrollment.pake().is_some() && cur(&a).code_attempt() == 0
        );
        let mut j = plain("gram", 2);
        assert!(j.enrollment.receive_incoming(addr(2), addr(1), "xps", None, id, now.mono));
        dlv(&mut j, 3, Letter::Offer { id, attempt: 0, public: vec![0x42; 32] }, now);
        assert!(ph(&j) == WaitingOffer && cur(&j).offer_bytes().is_none());
        dlv(&mut j, 3, Letter::Done { id }, now);
        assert_eq!(ph(&j), WaitingOffer);
        let orig = fleet(9, 8, 1, &adm(9), &[(1, "xps"), (9, "other")]);
        let mut xps = host("xps", 1, Some(orig.clone()), None);
        assert!(!xps.join_os(addr(2), "gram", Clock::new(1, 1)));
        assert!(xps.saved_fleet() == Some(orig) && xps.outbox.is_empty());
    }
    #[test]
    fn conflicting_fleet_fails_before_any_keyring_write_and_notifies_inviter() {
        for fid_n in [2, 1] {
            let orig = fleet(fid_n, 2, 1, &adm(2), &[(2, "gram"), (8, "old")]);
            let (mut i, mut j, now) = authenticated_pair(Some(orig.clone()));
            assert!(ph(&j) == Error && cur(&j).error().contains("different fleet"));
            assert!(j.saved_fleet() == Some(orig) && j.pending_write.is_none());
            transfer(&mut j, &mut i, now);
            assert!(ph(&i) == Error && cur(&i).error().contains("other device"));
            let fx = j.step(Input::Tick, now).effects;
            assert!(!fx.iter().any(|e| matches!(e, Effect::WriteKeyring { .. })));
        }
    }
    #[test]
    fn join_request_respects_panel_and_admin_state() {
        let (now, id) = (Clock::new(1000, 1000), inv(9));
        let jr = Letter::JoinRequest { id, name: "probe".into() };
        for (enr, locked) in [(true, false), (false, false), (false, true)] {
            let mut d = host("xps", 1, enr.then(fleet1), enr.then(|| sess(&adm(1))));
            d.membership.set_locked(locked);
            assert!(sends(&feed(&mut d, 3, 1, &jr, 1, now)).is_empty());
            assert!(ph(&d) == Idle && d.outbox.is_empty() && d.discovery.hosts().is_empty());
        }
        let mut un = plain("gram", 1);
        un.step(Input::Command(Command::PanelOpen), now);
        assert!(sends(&feed(&mut un, 3, 1, &jr, 1, now)).is_empty() && ph(&un) == Idle);
        let mut m = host("xps", 1, Some(fleet1()), None);
        m.step(Input::Command(Command::PanelOpen), now);
        assert!(sends(&feed(&mut m, 3, 1, &jr, 1, now)).is_empty() && ph(&m) == AwaitingAdmin);
        m.on_admin_unlocked(sess(&adm(1)), true, now);
        assert!(ph(&m) == Connecting && m.enrollment.pake().is_some());
        let fx = m.step(Input::Tick, now).effects;
        let (offer, _) = cppmsg::decode(send_to(&fx, 3).expect("Offer sent"), None).unwrap();
        assert!(matches!(offer, Letter::Offer { attempt: 0, .. }));
        let mut j = plain("mbp", 3);
        assert!(j.enrollment.receive_incoming(addr(3), addr(1), "xps", None, id, now.mono));
        j.enrollment.mark_requested_join();
        dlv(&mut j, 1, offer, now);
        assert_eq!(ph(&j), Incoming);
        assert!(
            matches!(j.outbox.last(), Some((t, Letter::Ack { id: a })) if *t == addr(1) && *a == id)
        );
        transfer(&mut j, &mut m, now);
        assert!(ph(&m) == Inviting && m.enrollment.displayed_code().is_some());
        let other = Letter::JoinRequest { id: inv(10), name: "other".into() };
        assert!(sends(&feed(&mut m, 4, 1, &other, 2, now)).is_empty());
        assert_eq!(m.enrollment.peer().map(|(a, _)| a), Some(addr(3)));
    }
    #[test]
    fn enrolled_host_only_accepts_invites_and_public_setup_when_panel_open() {
        let (t0, t1, l) =
            (clk(1000), clk(5000), Letter::Hello { id: inv(8), name: "stranger".into() });
        fn advs(fx: &[Effect]) -> Vec<&[u8]> {
            fx.iter()
                .filter_map(
                    |e| if let Effect::Advertise(b) = e { Some(b.as_slice()) } else { None },
                )
                .collect()
        }
        let mut d = enrolled("xps", 1);
        let mut fx = feed(&mut d, 3, 1, &l, 2, t0);
        assert!(sends(&fx).is_empty() && ph(&d) == Idle && d.discovery.hosts().is_empty());
        fx.extend(d.step(Input::Tick, t0).effects);
        let closed = advs(&fx);
        assert!(!closed.is_empty() && closed.iter().all(|b| b.first() != Some(&presence::SETUP)));
        let open_fx = d.step(Input::Command(Command::PanelOpen), t1).effects;
        let setup =
            advs(&open_fx).into_iter().find(|b| b.first() == Some(&presence::SETUP)).unwrap();
        assert_eq!(presence::observe(setup, Some(addr(3)), t1.unix).unwrap().enrolled, Some(true));
        assert!(!sends(&feed(&mut d, 3, 1, &l, 3, t1)).is_empty() && ph(&d) == WaitingOffer);
        let mut locked = plain("gram", 1);
        locked.membership.set_locked(true);
        assert!(sends(&feed(&mut locked, 3, 1, &l, 4, t1)).is_empty() && ph(&locked) == Idle);
    }
    #[test]
    fn legacy_v1_upgrade_authenticates_with_shared_key_without_code() {
        let now = clk(1000);
        let v1 = |k| LegacyV1 {
            id: fid(0x55),
            key: GroupKey::new([k; 32]),
            members: vec![addr(1), addr(2)],
        };
        let (mut x, mut g) = (plain("omarchy-xps", 1), plain("lg-gram", 2));
        x.membership.set_legacy_v1(v1(0x66));
        g.membership.set_legacy_v1(v1(0x66));
        begin_v1_upgrade(&mut x, 2, "lg-gram", 0x77, 9, now);
        assert!(
            ph(&x) == Connecting && cur(&x).upgrading && x.enrollment.displayed_code().is_none()
        );
        let mut nonce = 1u8;
        let mut relay = |from_n, to_n, fx: &[Effect], tgt: &mut Daemon| -> Vec<Effect> {
            sends(fx)
                .into_iter()
                .filter(|(a, _)| *a == addr(to_n))
                .flat_map(|(_, b)| {
                    nonce = nonce.wrapping_add(1);
                    feed_parts(tgt, &fragments(b, addr(from_n), addr(to_n), [nonce; 8]), now)
                })
                .collect()
        };
        let mut x_fx = x.step(Input::Tick, now).effects;
        for _ in 0..8 {
            let mut g_fx = relay(1, 2, &std::mem::take(&mut x_fx), &mut g);
            g_fx.extend(drain_writes(&mut g, &g_fx, now));
            assert_ne!(ph(&g), Incoming);
            x_fx.extend(relay(2, 1, &g_fx, &mut x));
            x_fx.extend(drain_writes(&mut x, &x_fx, now));
        }
        for h in [&x, &g] {
            let f = h.membership.fleet().unwrap();
            assert!(ph(h) == Success && cur(h).upgrading && h.membership.legacy_v1().is_none());
            assert_eq!((f.epoch, f.id), (1, fid(0x77)));
        }
        let (mut x2, mut w) = (plain("omarchy-xps", 1), plain("lg-gram", 2));
        x2.membership.set_legacy_v1(v1(0x11));
        w.membership.set_legacy_v1(v1(0x22));
        begin_v1_upgrade(&mut x2, 2, "lg-gram", 0x77, 10, now);
        transfer(&mut x2, &mut w, now);
        assert!(ph(&w) == Idle && w.outbox.is_empty() && w.discovery.hosts().is_empty());
        assert!(w.membership.fleet().is_none());
    }
    #[test]
    fn tampered_response_x25519_pk_is_rejected_and_unsolicited_ack_does_not_inject_discovery() {
        let (now, mut i, mut j) = (clk(1000), enrolled("xps", 1), plain("gram", 2));
        feed(&mut i, 7, 1, &Letter::Ack { id: inv(0xee) }, 1, now);
        assert!(i.discovery.hosts().is_empty());
        run_to_response(&mut i, &mut j, inv(0x33), "246810", now);
        let (_, mut l) = j.outbox.pop().unwrap();
        let Letter::Response { ref mut sealed_pk, .. } = l else { panic!("expected Response") };
        sealed_pk[0] ^= 0xff;
        dlv(&mut i, 2, l, now);
        assert!(ph(&i) == Inviting && i.pending_write.is_none() && cur(&i).code_attempt() == 1);
    }
    #[test]
    fn grant_is_not_preempted_by_roster_sync_until_enrollment_completes() {
        let now = clk(1000);
        let f = fleet(1, 1, 1, &adm(1), &[(1, "xps"), (2, "gram")]);
        let mut x = host("xps", 1, Some(f), Some(sess(&adm(1))));
        let stale = beacon(now.unix, 2, 9, 1).encode(&x.fleet_keys().unwrap()).unwrap();
        let (mut mbp, id) = (plain("mbp", 3), inv(0x42));
        run_to_response(&mut x, &mut mbp, id, "654321", now);
        transfer(&mut mbp, &mut x, now);
        assert_eq!(send_addrs(&drain_writes(&mut x, &[], now)), vec![addr(3)]);
        assert!(x.check_stale_epoch_presence(&stale, now) && x.outbox.is_empty());
        dlv(&mut x, 3, Letter::Done { id }, now);
        assert_eq!(ph(&x), Success);
        assert_eq!(send_addrs(&x.step(Input::Tick, now).effects), vec![addr(2)]);
    }
    #[test]
    fn displaced_invite_sends_sealed_cancel_and_cancel_during_persist_still_commits_fleet() {
        let (now, id) = (clk(1000), inv(0x51));
        let (mut i, mut disp) = (enrolled("xps", 1), plain("gram", 2));
        run_to_response(&mut i, &mut disp, id, "123456", now);
        let (_, Letter::Response { public, .. }) = disp.outbox.pop().unwrap() else { panic!() };
        assert!(i.enrollment.current.as_mut().unwrap().pake.as_mut().unwrap().finish(&public));
        assert!(i.invite_os(addr(3), "mbp", now));
        let fx = i.step(Input::Tick, now).effects;
        let (dec, _) = cppmsg::decode(send_to(&fx, 2).unwrap(), disp.enrollment.pake()).unwrap();
        assert!(matches!(dec, Letter::Cancel { id: cid, .. } if cid == id));
        let (mut i2, mut j2, id2) = (enrolled("xps", 1), plain("gram", 2), inv(0x52));
        run_to_response(&mut i2, &mut j2, id2, "654321", now);
        transfer(&mut j2, &mut i2, now);
        assert!(i2.enrollment.cancel(id2));
        let out = drain_writes(&mut i2, &[], now);
        assert!(i2.membership.fleet().unwrap().epoch == 2 && i2.membership.contains(addr(2)));
        assert!(send_to(&out, 2).is_none());
    }
    #[test]
    fn admin_key_chain_prunes_when_all_peers_caught_up_and_preserves_for_sleeping_peer() {
        let (now, a1, a2, a3) = (clk(1000), adm(1), adm(2), adm(3));
        let mut b = body(1, 4, &a3, &[(1, "xps"), (2, "gram")]);
        b.admin_key_chain = vec![
            AdminRotationLink::sign(fid(1), &a1, a2.public()),
            AdminRotationLink::sign(fid(1), &a2, a3.public()),
        ];
        let (p_inv, p_join, _, _) = pake_pair(b"123456", b"123456", b"ctx");
        let pk =
            p_inv.open_response_pk(&p_join.seal_response_pk(dev(3).public()).unwrap()).unwrap();
        let mut x = host("xps", 1, Some(seal(&b, 9, &a3, 1)), Some(sess(&a3)));
        x.membership.clear_peer_epoch_confirmed(None);
        let id = inv(0x61);
        assert!(x.invite(addr(3), "mbp", code("123456"), id, now));
        assert_eq!(x.proposal_for_peer(pk, now).unwrap().admin_key_chain.len(), 2);
        x.enrollment.current = None;
        assert!(!x.rotation_target(None, false, None, now).unwrap().prune_chain);
        x.membership.mark_peer_epoch_confirmed(addr(2));
        assert!(x.invite(addr(3), "mbp", code("123456"), id, now));
        let pr = x.proposal_for_peer(pk, now).unwrap();
        assert!(pr.admin_key_chain.is_empty());
        assert!(fragments(pr.raw_envelope.as_bytes(), addr(1), addr(3), [1; 8]).len() <= 6);
        x.enrollment.current = None;
        assert!(x.rotation_target(None, false, None, now).unwrap().prune_chain);
    }
    #[test]
    fn enrollment_hardening_blocks_spoofed_rejected_hello_displacement_and_rogue_v1_upgrade() {
        let now = clk(10_000);
        let leg =
            LegacyV1 { id: fid(7), key: GroupKey::new([8; 32]), members: vec![addr(1), addr(2)] };
        let (mut x, mut g) = (plain("xps", 1), plain("gram", 2));
        x.membership.set_legacy_v1(leg.clone());
        g.membership.set_legacy_v1(leg);
        begin_v1_upgrade(&mut g, 1, "xps", 9, 1, now);
        let h = Letter::Hello { id: inv(0xaa), name: "xps".into() };
        assert!(cur(&g).upgrading && !dlv(&mut g, 1, h, now) && cur(&g).upgrading);
        let (_, Letter::UpgradeHello { id: uid, name: un, sent: us, mac: um }) =
            g.outbox.pop().unwrap()
        else {
            panic!()
        };
        let hello = |sent| Letter::UpgradeHello { id: uid, name: un.clone(), sent, mac: um };
        assert!(!dlv(&mut x, 2, hello(UnixMs(now.unix.0 - 60_000)), now));
        assert!(dlv(&mut x, 2, hello(us), now) && x.enrollment.cancel(uid));
        assert!(!dlv(&mut x, 2, hello(us), now));
        let (mut i, mut j, id) = (plain("xps", 1), plain("gram", 2), inv(0xbb));
        run_to_response(&mut i, &mut j, id, "123456", now);
        let rej = Letter::Rejected { id, attempt: 0, mac: None };
        assert!(ph(&j) == Exchanging && !dlv(&mut j, 1, rej, now) && ph(&j) == Exchanging);
        let mut l = host("xps", 1, Some(fleet(1, 1, 1, &adm(1), &[(1, "xps"), (2, "gram")])), None);
        l.membership.set_locked(true);
        assert!(l.fleet_keys().is_none());
        l.membership.set_locked(false);
        let spoof = presence::advertise_setup(addr(2), "fake-gram", now.unix, Some(false)).unwrap();
        l.step(Input::Advertisement(spoof), now);
        assert!(l.discovery.hosts().is_empty());
    }
    #[test]
    fn expired_admin_cannot_mint_grant_and_forged_cancel_cannot_abort_legacy_upgrade() {
        let (now, later) = (Clock::new(1_000, 1_000), Clock::new(36_000, 36_000));
        let (mut i, mut j) = (enrolled("xps", 1), plain("gram", 2));
        run_to_response(&mut i, &mut j, inv(0xcc), "246810", now);
        i.step(Input::Tick, later);
        assert!(!i.fleet_active());
        transfer(&mut j, &mut i, later);
        assert!(i.pending_write.is_none());
        let (mut up, uid) = (plain("xps", 1), inv(0xdd));
        let sec = AuthKind::Legacy(zeroize::Zeroizing::new([0x55; 32]));
        assert!(up.enrollment.begin_outgoing(addr(1), addr(2), "gram", sec, uid, now.mono));
        feed(&mut up, 2, 1, &Letter::Cancel { id: uid, sealed: Some(vec![0xaa; 24]) }, 1, now);
        assert_eq!(ph(&up), Connecting);
    }
}
