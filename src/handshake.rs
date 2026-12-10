use crate::fleet::cppmsg::Letter;
use crate::fleet::crypto::{enrollment_context, Pake};
use crate::fleet::enroll::Phase;
use crate::fleet::members::{Member, Proposal, Reject};
use crate::linux::os;
use crate::types::{Address, Clock, FleetId, InvitationId};

use crate::daemon::Daemon;

impl Daemon {
    pub(crate) fn deliver(&mut self, from: Address, letter: Letter, now: Clock) {
        if let Letter::Hello { id, name } = letter {
            let requested = self.enrollment.current.as_ref().is_some_and(|e| {
                !e.initiator && e.id == id && e.peer == from && e.phase == Phase::WaitingOffer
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
                self.send(from, Letter::Ack { id });
            }
            return;
        }
        let id = letter.id();
        if !self.enrollment.current.as_ref().is_some_and(|e| e.id == id && e.peer == from) {
            return;
        }
        match letter {
            Letter::Ack { .. } => {
                if self.enrollment.mark_delivered(id) {
                    self.send_offer();
                }
            }
            Letter::Offer { attempt, public, .. } => {
                if self.enrollment.offer(id, attempt) {
                    if let Some(e) = self.enrollment.current.as_mut() {
                        e.offer = Some(public);
                    }
                    self.outbound.stop_repeat();
                }
            }
            Letter::Response { attempt, public, confirm, .. } => {
                self.on_response(from, id, attempt, &public, confirm);
            }
            Letter::Grant { confirm, proposal, .. } => {
                self.on_grant(id, confirm, proposal);
            }
            Letter::Saved { .. } => {
                if self
                    .enrollment
                    .current
                    .as_ref()
                    .is_some_and(|e| e.initiator && e.phase == Phase::WaitingDone)
                {
                    self.send(from, Letter::Commit { id });
                }
            }
            Letter::Commit { .. } => {
                if self
                    .enrollment
                    .current
                    .as_ref()
                    .is_some_and(|e| !e.initiator && e.phase == Phase::WaitingCommit)
                {
                    self.send(from, Letter::Done { id });
                    self.enrollment.note_confirmed(id);
                }
            }
            Letter::Done { .. } => {
                self.enrollment.note_confirmed(id);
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
                self.effects.keyring_dirty = false;
            }
            Letter::Rejected { attempt, .. } => {
                self.enrollment.code_rejected(id, attempt);
            }
            _ => {}
        }
    }
    pub(crate) fn answer_submit(&mut self) {
        let context = self.pake_context();
        let Some(e) = self.enrollment.current.as_mut() else { return };
        let (Some(offer), Some(code)) = (e.offer.as_ref(), e.code.as_ref()) else { return };
        let (id, peer, attempt) = (e.id, e.peer, e.code_attempt);
        let (mut pake, public) = Pake::start(false, code.as_bytes(), &context);
        if !pake.finish(offer) {
            return;
        }
        let Some(confirm) = pake.confirm() else { return };
        e.pake = Some(pake);
        self.send(peer, Letter::Response { id, attempt, public, confirm });
    }
    fn on_response(
        &mut self,
        from: Address,
        id: InvitationId,
        attempt: u8,
        public: &[u8],
        confirm: [u8; 32],
    ) {
        let verified = {
            let Some(e) = self
                .enrollment
                .current
                .as_mut()
                .filter(|e| e.code_attempt == attempt && e.phase == Phase::Inviting)
            else {
                return;
            };
            let Some(pake) = e.pake.as_mut() else { return };
            pake.finish(public) && pake.verify(&confirm)
        };
        if !verified {
            if !self.enrollment.auth_rejected(id, attempt) {
                return;
            }
            if self.enrollment.phase() == Phase::Error {
                self.send(from, Letter::Rejected { id, attempt });
            } else {
                self.send_offer();
            }
            return;
        }
        let Some(proposal) = self.proposal_for_peer().and_then(|p| self.prepare_enrollment(id, p))
        else {
            return;
        };
        let Some(tag) = self.enrollment.pake().and_then(Pake::confirm) else { return };
        if !self.enrollment.auth_accepted(id, proposal, tag) {
            return;
        }
        self.outbound.stop_repeat();
        self.effects.keyring_dirty = true;
    }
    fn on_grant(&mut self, id: InvitationId, confirm: [u8; 32], proposal: Proposal) {
        if !self.enrollment.current.as_ref().is_some_and(|e| {
            !e.initiator
                && e.phase == Phase::Exchanging
                && e.proposal.is_none()
                && e.pake.as_ref().is_some_and(|p| p.verify(&confirm))
        }) {
            return;
        }
        if let Some(proposal) = self.prepare_enrollment(id, proposal) {
            if self.enrollment.grant_accepted(id, proposal) {
                self.outbound.stop_repeat();
                self.effects.keyring_dirty = true;
            }
        }
    }
    fn prepare_enrollment(&mut self, id: InvitationId, proposal: Proposal) -> Option<Proposal> {
        self.membership.prepare(proposal).map_err(|r| self.reject_enrollment(id, r)).ok()
    }
    pub(crate) fn reject_enrollment(&mut self, id: InvitationId, reject: Reject) {
        let message = match reject {
            Reject::ForeignFleet | Reject::KeyMismatch => "This device already belongs to a different fleet. Reset its fleet before joining this one. Its saved fleet was not replaced.",
            Reject::Unavailable => "The keyring is unavailable. Unlock it before joining a fleet.",
            _ => "The proposed fleet membership is invalid. Its saved fleet was not replaced.",
        };
        if self.enrollment.fail(id, message) {
            self.effects.keyring_dirty = false;
            if let Some((peer, _)) = self.enrollment.peer() {
                self.send(peer, Letter::Cancel { id });
            }
            eprintln!("fleetpodsd: fleet enrollment rejected: {reject:?}");
        }
    }
    fn send_offer(&mut self) {
        let context = self.pake_context();
        let Some(e) = self.enrollment.current.as_mut() else { return };
        let Some(code) = e.code.as_ref() else { return };
        let (id, peer, attempt) = (e.id, e.peer, e.code_attempt);
        let (pake, public) = Pake::start(true, code.as_bytes(), &context);
        e.pake = Some(pake);
        self.send(peer, Letter::Offer { id, attempt, public });
    }
    fn proposal_for_peer(&self) -> Option<Proposal> {
        let ((peer, peer_name), local) = (self.enrollment.peer()?, self.local_address?);
        let members = vec![
            Member { address: local, label: self.local_name.clone() },
            Member { address: peer, label: peer_name.to_string() },
        ];
        let (id, key, removed) = match self.membership.fleet() {
            Some(fleet) => {
                let mut removed = fleet.removed.clone();
                removed.remove(&local);
                removed.remove(&peer);
                (fleet.id, fleet.key.clone(), removed)
            }
            None => (
                FleetId::new(os::random_array()?),
                crate::fleet::members::GroupKey::new(os::random_array()?),
                std::collections::BTreeSet::new(),
            ),
        };
        Some(Proposal { id, key, members, removed })
    }
    fn pake_context(&self) -> Vec<u8> {
        let (Some(e), Some(local)) = (self.enrollment.current.as_ref(), self.local_address) else {
            return Vec::new();
        };
        enrollment_context(
            e.id,
            e.initiator,
            local,
            e.peer,
            &self.local_name,
            &e.peer_name,
            e.code_attempt,
        )
    }
    pub(crate) fn send(&mut self, to: Address, body: Letter) {
        self.outbox.push((to, body));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::enroll::Phase;
    use crate::fleet::members::{Fleet, GroupKey};
    use crate::step::{Effect, Input};
    use crate::types::Code;

    fn address(n: u8) -> Address {
        Address::new([n, 2, 3, 4, 5, 6]).unwrap()
    }
    fn fleet(id: u8, key: u8) -> Fleet {
        Fleet {
            id: FleetId::new([id; 16]),
            key: GroupKey::new([key; 32]),
            members: vec![Member { address: address(2), label: "gram".into() }],
            removed: std::collections::BTreeSet::new(),
        }
    }
    fn transfer(from: &mut Daemon, to: &mut Daemon, now: Clock) {
        for (_, body) in std::mem::take(&mut from.outbox) {
            to.deliver(from.local_address.unwrap(), body, now);
        }
    }
    fn authenticated_pair(joiner_fleet: Option<Fleet>) -> (Daemon, Daemon, Clock) {
        let now = Clock::new(1000, 1000);
        let mut inviter = Daemon::new("xps");
        let mut joiner = Daemon::new("gram");
        inviter.set_local_address(Some(address(1)));
        joiner.set_local_address(Some(address(2)));
        inviter.restore_fleet(fleet(1, 1));
        if let Some(fleet) = joiner_fleet {
            joiner.restore_fleet(fleet);
        }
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
        let (to, confirm, proposal) = {
            let e = inviter.enrollment.current.as_ref().unwrap();
            (e.peer, e.confirm.unwrap(), e.proposal.clone().unwrap())
        };
        inviter.persist_enrollment(id).unwrap();
        inviter.effects.keyring_dirty = false;
        inviter.send(to, Letter::Grant { id, confirm, proposal });
        transfer(&mut inviter, &mut joiner, now);
        (inviter, joiner, now)
    }

    #[test]
    fn a_response_for_another_attempt_leaves_the_live_pake_alone() {
        let now = Clock::new(1000, 1000);
        let mut inviter = Daemon::new("xps");
        inviter.set_local_address(Some(address(1)));
        let id = InvitationId::new([5; 16]);
        let code = Code::parse("123456").unwrap();
        assert!(inviter.invite(address(2), "gram", code, id, now));
        assert!(inviter.enrollment.mark_delivered(id));
        inviter.send_offer();
        inviter.outbox.clear();
        inviter.deliver(
            address(2),
            Letter::Response { id, attempt: 99, public: vec![0x42; 32], confirm: [0; 32] },
            now,
        );
        assert!(inviter.enrollment.pake().is_some());
        assert_eq!(inviter.enrollment.phase(), Phase::Inviting);
        assert_eq!(inviter.enrollment.current.as_ref().unwrap().code_attempt, 0);
    }

    #[test]
    fn a_replayed_response_after_acceptance_keeps_the_live_pake() {
        let (mut inviter, _joiner, now) = authenticated_pair(None);
        assert_eq!(inviter.enrollment.phase(), Phase::WaitingDone);
        assert!(inviter.enrollment.pake().is_some());
        inviter.deliver(
            address(2),
            Letter::Response {
                id: InvitationId::new([5; 16]),
                attempt: 0,
                public: vec![0x42; 32],
                confirm: [0; 32],
            },
            now,
        );
        assert_eq!(inviter.enrollment.phase(), Phase::WaitingDone);
        assert_eq!(inviter.enrollment.current.as_ref().unwrap().code_attempt, 0);
        assert!(inviter.enrollment.pake().is_some());
    }

    #[test]
    fn a_phase_letter_from_a_third_party_cannot_move_the_enrollment() {
        let now = Clock::new(1000, 1000);
        let mut joiner = Daemon::new("gram");
        joiner.set_local_address(Some(address(2)));
        let id = InvitationId::new([5; 16]);
        assert!(joiner.enrollment.receive_invite(address(2), address(1), "xps", id, now.mono));
        joiner.deliver(address(3), Letter::Offer { id, attempt: 0, public: vec![0x42; 32] }, now);
        assert_eq!(joiner.enrollment.phase(), Phase::WaitingOffer);
        assert!(joiner.enrollment.current.as_ref().unwrap().offer.is_none());
        joiner.deliver(address(3), Letter::Done { id }, now);
        assert_eq!(joiner.enrollment.phase(), Phase::WaitingOffer);
    }

    #[test]
    fn joining_without_leaving_never_changes_an_existing_fleet() {
        let mut xps = Daemon::new("xps");
        xps.set_local_address(Some(address(1)));
        let original = fleet(9, 8);
        xps.restore_fleet(original.clone());
        assert!(!xps.join_os(address(2), "gram", Clock::new(1, 1)));
        assert_eq!(xps.saved_fleet(), Some(original));
        assert!(xps.outbox.is_empty());
    }

    #[test]
    fn conflicting_fleet_fails_before_any_keyring_write_and_notifies_inviter() {
        for original in [fleet(2, 2), fleet(1, 2)] {
            let (mut inviter, mut joiner, now) = authenticated_pair(Some(original.clone()));
            assert_eq!(joiner.enrollment.phase(), Phase::Error);
            assert!(joiner.enrollment.current.as_ref().unwrap().error.contains("different fleet"));
            assert_eq!(joiner.saved_fleet(), Some(original));
            assert!(joiner.enrollment.pending_fleet().is_none() && !joiner.effects.keyring_dirty);
            transfer(&mut joiner, &mut inviter, now);
            assert_eq!(inviter.enrollment.phase(), Phase::Error);
            assert!(inviter.enrollment.current.as_ref().unwrap().error.contains("other device"));
            assert!(!joiner
                .step(Input::Tick, now)
                .effects
                .iter()
                .any(|e| matches!(e, Effect::WriteKeyring(_))));
        }
    }

    #[test]
    fn unsolicited_join_request_is_silently_ignored_regardless_of_enrollment() {
        let now = Clock::new(1000, 1000);
        let id = InvitationId::new([9; 16]);
        let wire = crate::fleet::cppmsg::encode(
            address(3),
            address(1),
            "probe",
            &Letter::JoinRequest { id, name: "probe".into() },
            None,
        )
        .unwrap();
        let parts = crate::fleet::radio::fragments(&wire, address(3), address(1), [1; 8]);

        for (enrolled, locked) in [(true, false), (false, false), (false, true)] {
            let mut host = Daemon::new("xps");
            host.set_local_address(Some(address(1)));
            if enrolled {
                host.restore_fleet(fleet(1, 1));
            }
            if locked {
                host.keyring_locked = true;
            }
            for part in &parts {
                let out = host.step(Input::Advertisement(part.clone()), now);
                assert!(out.effects.iter().all(|e| !matches!(e, Effect::Send { .. })));
            }
            assert_eq!(host.enrollment.phase(), Phase::Idle);
            assert!(host.outbox.is_empty());
            assert!(host.discovery.hosts().is_empty());
        }
    }

    #[test]
    fn enrolled_host_only_accepts_invites_and_public_setup_when_panel_open() {
        let t0 = Clock::new(1000, 1_700_000_001_000);
        let id = InvitationId::new([8; 16]);
        let hello = crate::fleet::cppmsg::encode(
            address(3),
            address(1),
            "stranger",
            &Letter::Hello { id, name: "stranger".into() },
            None,
        )
        .unwrap();
        let parts = crate::fleet::radio::fragments(&hello, address(3), address(1), [2; 8]);

        // Enrolled with panel closed: drops unsolicited Hello and only emits sealed presence.
        let mut host = Daemon::new("xps");
        host.set_local_address(Some(address(1)));
        host.restore_fleet(fleet(1, 1));
        let mut closed_advs = Vec::new();
        for part in &parts {
            let out = host.step(Input::Advertisement(part.clone()), t0);
            assert!(out.effects.iter().all(|e| !matches!(e, Effect::Send { .. })));
            for e in out.effects {
                if let Effect::Advertise(b) = e {
                    closed_advs.push(b);
                }
            }
        }
        assert_eq!(host.enrollment.phase(), Phase::Idle);
        assert!(host.discovery.hosts().is_empty());

        let out = host.step(Input::Tick, t0);
        for e in out.effects {
            if let Effect::Advertise(b) = e {
                closed_advs.push(b);
            }
        }
        assert!(!closed_advs.is_empty());
        assert!(closed_advs.iter().all(|b| !crate::fleet::presence::is_public(b)));

        // Opening the panel makes enrolled host advertise public setup (Some(true)) and accept invites.
        let t1 = Clock::new(5000, 1_700_000_005_000);
        let open_out = host.step(Input::Command(crate::panel::ipc::Command::PanelOpen), t1);
        let setup_adv = open_out.effects.iter().find_map(|e| match e {
            Effect::Advertise(b) if crate::fleet::presence::is_public(b) => Some(b.clone()),
            _ => None,
        });
        let sight = crate::fleet::presence::observe(
            &setup_adv.expect("public setup advertised when panel open"),
            Some(address(3)),
            t1.unix,
            None,
        )
        .unwrap();
        assert_eq!(sight.enrolled, Some(true));

        let parts2 = crate::fleet::radio::fragments(&hello, address(3), address(1), [3; 8]);
        let mut sent_ack = false;
        for part in &parts2 {
            let out = host.step(Input::Advertisement(part.clone()), t1);
            sent_ack |= out.effects.iter().any(|e| matches!(e, Effect::Send { .. }));
        }
        assert!(sent_ack);
        assert_eq!(host.enrollment.phase(), Phase::WaitingOffer);

        // Keyring locked unenrolled host also ignores unsolicited Hello.
        let mut locked = Daemon::new("gram");
        locked.set_local_address(Some(address(1)));
        locked.keyring_locked = true;
        let parts3 = crate::fleet::radio::fragments(&hello, address(3), address(1), [4; 8]);
        for part in &parts3 {
            let out = locked.step(Input::Advertisement(part.clone()), t1);
            assert!(out.effects.iter().all(|e| !matches!(e, Effect::Send { .. })));
        }
        assert_eq!(locked.enrollment.phase(), Phase::Idle);
    }
}
