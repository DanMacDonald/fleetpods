use super::crypto::FleetKeys;
use super::envelope::*;
use crate::types::{Address, FleetId, MonoMs, UnixMs};
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::ops::{Deref, DerefMut};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};
pub const MEMBER_LIMIT: usize = 32;
pub const REVOKED_PROOF_LIMIT: usize = 16;
pub const ADMIN_SESSION_TTL_MS: u64 = 15 * 60_000;
pub(crate) const CONFIRMATION_LEASE_MS: u64 = 30_000;
pub(crate) const BROADCAST_CHALLENGE_ROTATE_MS: u64 = 12_000;
pub(crate) const BROADCAST_CHALLENGE_PIGGYBACK_MS: u64 = 10_000;
const MAX_BROADCAST_CHALLENGES: usize = 3;
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct GroupKey([u8; 32]);
impl GroupKey {
    pub fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}
impl fmt::Debug for GroupKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GroupKey([redacted])")
    }
}
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct AccessoryKeys {
    pub irk: [u8; 16],
    pub encryption: [u8; 16],
}
impl fmt::Debug for AccessoryKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AccessoryKeys([redacted])")
    }
}
pub type Member = RosterMember;
pub type Proposal = Fleet;
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnlockedAdmin {
    pub session: AdminSession,
    pub persisted: bool,
    pub expires_at: Option<MonoMs>,
}
impl UnlockedAdmin {
    pub fn persisted(session: AdminSession) -> Self {
        Self { session, persisted: true, expires_at: None }
    }
    pub fn session(session: AdminSession, now: MonoMs) -> Self {
        Self::new(session, false, now)
    }
    pub fn new(session: AdminSession, persisted: bool, now: MonoMs) -> Self {
        Self {
            session,
            persisted,
            expires_at: (!persisted).then(|| now.saturating_add(ADMIN_SESSION_TTL_MS)),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BroadcastChallenge {
    pub id: u8,
    pub nonce: [u8; 16],
    pub sent: MonoMs,
    pub confirmed: u32,
}
impl BroadcastChallenge {
    fn is_valid(&self, now: MonoMs) -> bool {
        now < self.sent.saturating_add(CONFIRMATION_LEASE_MS)
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PeerCheck {
    valid_until: Option<MonoMs>,
    epoch_confirmed: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnrolledFleet {
    fleet: Fleet,
    admin: Option<UnlockedAdmin>,
    checks: Option<BTreeMap<Address, PeerCheck>>,
    broadcast_challenges: VecDeque<BroadcastChallenge>,
    next_challenge_id: u8,
}
impl EnrolledFleet {
    fn new(fleet: Fleet) -> Self {
        Self {
            fleet,
            admin: None,
            checks: None,
            broadcast_challenges: VecDeque::new(),
            next_challenge_id: 1,
        }
    }
    fn is_revalidated(&self) -> bool {
        self.checks.as_ref().is_some_and(|p| p.values().all(|c| c.valid_until.is_some()))
    }
    fn has_peers(&self) -> bool {
        self.checks.as_ref().is_some_and(|p| !p.is_empty())
    }
    fn unlock_admin(&mut self, admin: UnlockedAdmin) -> bool {
        (admin.session.keypair.public() == self.fleet.admin_pk)
            .then(|| self.admin = Some(admin))
            .is_some()
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Store {
    #[default]
    Empty,
    Legacy(LegacyV1),
    Open(Box<EnrolledFleet>),
    Unavailable {
        invalid: bool,
        cached: Option<Box<EnrolledFleet>>,
    },
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fleet {
    pub body: RosterBody,
    pub key: GroupKey,
    pub raw_envelope: SealedEnvelope,
    pub old_keys: VecDeque<GroupKey>,
    pub revoked_proofs: BTreeMap<Address, SealedRevocation>,
}
impl Deref for Fleet {
    type Target = RosterBody;
    fn deref(&self) -> &RosterBody {
        &self.body
    }
}
impl DerefMut for Fleet {
    fn deref_mut(&mut self) -> &mut RosterBody {
        &mut self.body
    }
}
pub struct RotationPlan<'a> {
    pub device_key: &'a DeviceKeypair,
    pub unlocked_admin: Option<AdminSession>,
    pub remove: Option<Address>,
    pub passphrase: Option<&'a str>,
    pub new_passphrase: Option<&'a str>,
    pub kdf_profile: u8,
    pub fresh_key: GroupKey,
    pub now_unix: UnixMs,
    pub prune_chain: bool,
    pub prune_revocation_chain: bool,
    pub sign_revocation: bool,
}
type Rotated = Result<(Fleet, AdminSession, Option<SealedRevocation>), String>;
impl Fleet {
    pub fn from_opened(o: OpenedEnvelope, old_keys: VecDeque<GroupKey>) -> Self {
        Self {
            body: o.body,
            key: o.fleet_key,
            raw_envelope: o.raw,
            old_keys,
            revoked_proofs: BTreeMap::new(),
        }
    }
    pub fn seal(
        b: &RosterBody,
        k: &GroupKey,
        s: &AdminKeypair,
        o: &DeviceKeypair,
        old: VecDeque<GroupKey>,
    ) -> Result<Self, EnvelopeError> {
        Ok(Self::from_opened(open_envelope(&seal_envelope(b, k, s)?, o)?, old))
    }
    pub fn keys(&self) -> FleetKeys {
        FleetKeys { id: self.id.bytes(), key: *self.key.as_bytes() }
    }
    pub fn member(&self, address: Address) -> Option<&Member> {
        self.members.iter().find(|m| m.address == address)
    }
    pub fn rotate(&self, plan: RotationPlan<'_>) -> Rotated {
        let err = |e: EnvelopeError| e.message().to_string();
        let old = match plan.passphrase {
            Some(pw) => {
                let (keypair, wrap_key) =
                    self.admin_keybox.unwrap_session(pw, self.id, self.admin_pk).map_err(err)?;
                AdminSession { keypair, wrap_key }
            }
            None => plan.unlocked_admin.ok_or("sign in as fleet admin first")?,
        };
        let ep = self.epoch.checked_add(1).ok_or("fleet epoch overflow")?;
        let rev = plan
            .sign_revocation
            .then(|| plan.remove.and_then(|p| self.member(p)))
            .flatten()
            .map(|m| {
                let ch =
                    if plan.prune_revocation_chain { vec![] } else { self.admin_key_chain.clone() };
                RevocationNotice::sign(self.id, ep, m.address, m.x25519_pk, &old.keypair, ch)
                    .seal_for(m.x25519_pk)
                    .map_err(err)
            })
            .transpose()?;
        let new_admin = AdminKeypair::generate();
        let link = AdminRotationLink::sign(self.id, &old.keypair, new_admin.public());
        let ch =
            push_rotation_link(if plan.prune_chain { &[] } else { &self.admin_key_chain }, link);
        let (kb, wk) = match plan.new_passphrase {
            Some(pw) => AdminKeybox::wrap_session(pw, self.id, &new_admin, plan.kdf_profile),
            None => AdminKeybox::wrap_with_key(&old.wrap_key, self.id, &new_admin)
                .map(|kb| (kb, old.wrap_key.clone())),
        }
        .map_err(err)?;
        let next_session = AdminSession { keypair: new_admin, wrap_key: wk };
        let body = RosterBody {
            epoch: ep,
            prev_hash: self.envelope_hash(),
            issued_at: plan.now_unix,
            admin_pk: next_session.keypair.public(),
            admin_keybox: kb,
            admin_key_chain: ch,
            members: self
                .members
                .iter()
                .filter(|m| Some(m.address) != plan.remove)
                .cloned()
                .collect(),
            ..self.body
        };
        let mut ring = self.old_keys.clone();
        ring.push_front(self.key.clone());
        ring.truncate(OLD_KEY_RING_LIMIT);
        let mut next =
            Fleet::seal(&body, &plan.fresh_key, &next_session.keypair, plan.device_key, ring)
                .map_err(err)?;
        next.revoked_proofs = self.revoked_proofs.clone();
        if let (Some(peer), Some(notice)) = (plan.remove, rev.as_ref()) {
            next.record_revoked_proof(peer, notice.clone());
        }
        next.prune_revoked_proofs();
        Ok((next, next_session, rev))
    }
    pub fn record_revoked_proof(&mut self, peer: Address, notice: SealedRevocation) {
        if self.revoked_proofs.len() >= REVOKED_PROOF_LIMIT
            && !self.revoked_proofs.contains_key(&peer)
        {
            self.revoked_proofs.pop_first();
        }
        self.revoked_proofs.insert(peer, notice);
    }
    pub fn prune_revoked_proofs(&mut self) {
        self.body.members.iter().for_each(|m| {
            self.revoked_proofs.remove(&m.address);
        });
        while self.revoked_proofs.len() > REVOKED_PROOF_LIMIT {
            self.revoked_proofs.pop_first();
        }
    }
    pub fn envelope_hash(&self) -> [u8; 32] {
        self.raw_envelope.hash()
    }
    pub fn member_index(&self, address: Address) -> Option<u8> {
        self.members.iter().position(|m| m.address == address).and_then(|i| u8::try_from(i).ok())
    }
    pub fn member_at(&self, index: u8) -> Option<&Member> {
        self.members.get(usize::from(index))
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reject {
    Unavailable,
    ForeignFleet,
    KeyMismatch,
    StaleEpoch,
    InvalidSignature,
    Empty,
    Oversized,
    InvalidMember,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyV1 {
    pub id: FleetId,
    pub key: GroupKey,
    pub members: Vec<Address>,
}
impl LegacyV1 {
    pub fn upgrade_secret(&self) -> Zeroizing<[u8; 32]> {
        let mut h = Sha256::new();
        h.update(b"fleetpods-v1-upgrade");
        h.update(self.id.bytes());
        h.update(self.key.as_bytes());
        Zeroizing::new(h.finalize().into())
    }
    pub fn has_member(&self, addr: Address) -> bool {
        self.members.contains(&addr)
    }
}
#[derive(Default)]
pub struct Membership {
    pub store: Store,
    pub accessory_keys: BTreeMap<Address, AccessoryKeys>,
}
impl Membership {
    fn open(&self) -> Option<&EnrolledFleet> {
        let Store::Open(ef) = &self.store else { return None };
        Some(ef)
    }
    fn open_mut(&mut self) -> Option<&mut EnrolledFleet> {
        let Store::Open(ef) = &mut self.store else { return None };
        Some(ef)
    }
    fn cached(&self) -> Option<&EnrolledFleet> {
        let (Store::Open(ef) | Store::Unavailable { cached: Some(ef), .. }) = &self.store else {
            return None;
        };
        Some(ef)
    }
    fn cached_mut(&mut self) -> Option<&mut EnrolledFleet> {
        let (Store::Open(ef) | Store::Unavailable { cached: Some(ef), .. }) = &mut self.store
        else {
            return None;
        };
        Some(ef)
    }
    pub fn is_unavailable(&self) -> bool {
        matches!(self.store, Store::Unavailable { .. })
    }
    pub fn waiting_for_keyring(&self) -> bool {
        matches!(self.store, Store::Unavailable { cached: None, .. })
    }
    pub fn is_invalid(&self) -> bool {
        matches!(self.store, Store::Unavailable { invalid: true, .. })
    }
    pub fn legacy_v1(&self) -> Option<&LegacyV1> {
        let Store::Legacy(l) = &self.store else { return None };
        Some(l)
    }
    pub fn set_legacy_v1(&mut self, legacy: LegacyV1) {
        if matches!(self.store, Store::Empty | Store::Legacy(_)) {
            self.store = Store::Legacy(legacy);
        }
    }
    pub fn legacy_v1_members(&self) -> &[Address] {
        self.legacy_v1().map_or(&[], |l| l.members.as_slice())
    }
    pub fn fleet(&self) -> Option<&Fleet> {
        self.cached().map(|ef| &ef.fleet)
    }
    pub fn active_fleet(&self) -> Option<&Fleet> {
        self.open().filter(|ef| ef.is_revalidated()).map(|ef| &ef.fleet)
    }
    pub fn needs_revalidation(&self) -> bool {
        self.open().is_some_and(|ef| !ef.is_revalidated())
    }
    pub(crate) fn identify_local(&mut self, local: Option<Address>, device_pk: [u8; 32]) {
        let Some(ef) = self.open_mut() else { return };
        if !ef.fleet.members.iter().any(|m| Some(m.address) == local && m.x25519_pk == device_pk) {
            (ef.checks, ef.broadcast_challenges) = (None, VecDeque::new());
        } else if ef.checks.is_none() {
            ef.checks = Some(
                ef.fleet
                    .members
                    .iter()
                    .filter(|m| Some(m.address) != local)
                    .map(|m| (m.address, PeerCheck::default()))
                    .collect(),
            );
        }
    }
    pub(crate) fn expire_confirmations(&mut self, now: MonoMs) -> Vec<Address> {
        let Some(ef) = self.open_mut() else { return Vec::new() };
        ef.broadcast_challenges.retain(|c| c.is_valid(now));
        let was_active = ef.is_revalidated();
        let mut expired = Vec::new();
        for (&peer, c) in ef.checks.iter_mut().flatten() {
            if c.valid_until.take_if(|end| now >= *end).is_some() {
                expired.push(peer);
            }
        }
        if was_active && !ef.is_revalidated() {
            expired
        } else {
            Vec::new()
        }
    }
    pub(crate) fn reset_confirmations(&mut self) {
        if let Some(ef) = self.open_mut() {
            ef.checks.iter_mut().flatten().for_each(|(_, c)| c.valid_until = None);
            ef.broadcast_challenges.clear();
        }
    }
    pub(crate) fn mark_peer_epoch_confirmed(&mut self, peer: Address) {
        if let Some(c) = self.open_mut().and_then(|ef| ef.checks.as_mut()?.get_mut(&peer)) {
            c.epoch_confirmed = true;
        }
    }
    pub(crate) fn peer_epoch_confirmed(&self, peer: Address) -> bool {
        self.cached()
            .and_then(|ef| ef.checks.as_ref()?.get(&peer))
            .is_some_and(|c| c.epoch_confirmed)
    }
    pub(crate) fn all_peers_epoch_confirmed(&self, exclude: Option<Address>) -> bool {
        self.cached().and_then(|ef| ef.checks.as_ref()).is_some_and(|p| {
            p.iter().filter(|&(&a, _)| Some(a) != exclude).all(|(_, c)| c.epoch_confirmed)
        })
    }
    pub(crate) fn current_broadcast_challenge(&self) -> Option<&BroadcastChallenge> {
        self.open().filter(|ef| ef.has_peers())?.broadcast_challenges.back()
    }
    pub(crate) fn broadcast_challenge_due(&self, now: MonoMs, piggyback: bool) -> bool {
        let Some(ef) = self.open().filter(|ef| ef.has_peers()) else { return false };
        let t = if piggyback {
            BROADCAST_CHALLENGE_PIGGYBACK_MS
        } else {
            BROADCAST_CHALLENGE_ROTATE_MS
        };
        ef.broadcast_challenges
            .back()
            .is_none_or(|c| !c.is_valid(now) || now.saturating_since(c.sent) >= t)
    }
    pub(crate) fn ensure_broadcast_challenge(
        &mut self,
        now: MonoMs,
        pig: bool,
    ) -> Option<(BroadcastChallenge, bool)> {
        let needs_new = self.broadcast_challenge_due(now, pig);
        let ef = self.open_mut().filter(|ef| ef.has_peers())?;
        ef.broadcast_challenges.retain(|c| c.is_valid(now));
        if needs_new || ef.broadcast_challenges.is_empty() {
            let mut nonce = [0u8; 16];
            rand::rngs::OsRng.try_fill_bytes(&mut nonce).ok()?;
            let id = ef.next_challenge_id.max(1);
            ef.next_challenge_id = if id == u8::MAX { 1 } else { id + 1 };
            while ef.broadcast_challenges.len() >= MAX_BROADCAST_CHALLENGES {
                ef.broadcast_challenges.pop_front();
            }
            let c = BroadcastChallenge { id, nonce, sent: now, confirmed: 0 };
            ef.broadcast_challenges.push_back(c.clone());
            return Some((c, true));
        }
        ef.broadcast_challenges.back().cloned().map(|c| (c, false))
    }
    pub(crate) fn find_broadcast_challenge(
        &self,
        id: u8,
        t: MonoMs,
    ) -> Option<&BroadcastChallenge> {
        self.open()?.broadcast_challenges.iter().rev().find(|c| c.id == id && c.is_valid(t))
    }
    pub(crate) fn confirm_peer_broadcast(
        &mut self,
        p: Address,
        cid: u8,
        t: MonoMs,
    ) -> Option<bool> {
        let ef = self.open_mut()?;
        ef.broadcast_challenges.retain(|c| c.is_valid(t));
        let bit = 1u32.checked_shl(u32::from(ef.fleet.member_index(p)?))?;
        let check = ef.checks.as_mut()?.get_mut(&p)?;
        let c = ef.broadcast_challenges.iter_mut().rev().find(|c| c.id == cid)?;
        let until = c.sent.saturating_add(CONFIRMATION_LEASE_MS);
        check.valid_until = Some(check.valid_until.map_or(until, |cur| cur.max(until)));
        check.epoch_confirmed = true;
        let fresh = (c.confirmed & bit) == 0;
        c.confirmed |= bit;
        Some(fresh)
    }
    pub fn admin(&self) -> Option<&UnlockedAdmin> {
        self.open().filter(|ef| ef.is_revalidated())?.admin.as_ref()
    }
    pub fn admin_persisted(&self) -> bool {
        self.admin().is_some_and(|a| a.persisted)
    }
    pub fn unlock_admin(&mut self, admin: UnlockedAdmin) -> bool {
        self.open_mut().is_some_and(|ef| ef.unlock_admin(admin))
    }
    pub(crate) fn expire_admin(&mut self, now: MonoMs) -> bool {
        self.cached_mut().is_some_and(|ef| {
            ef.admin.take_if(|a| a.expires_at.is_some_and(|e| now >= e)).is_some()
        })
    }
    pub fn lock_admin(&mut self) {
        if let Some(ef) = self.cached_mut() {
            ef.admin = None;
        }
    }
    pub fn lock_session_admin(&mut self) {
        if let Some(ef) = self.cached_mut() {
            ef.admin.take_if(|a| !a.persisted);
        }
    }
    pub fn contains(&self, address: Address) -> bool {
        self.fleet().is_some_and(|f| f.member(address).is_some())
    }
    pub fn accessory_for_advertiser(
        &self,
        adv: Address,
        res: impl Fn(&[u8; 16], Address) -> bool,
    ) -> Option<Address> {
        self.accessory_keys.iter().find(|(_, k)| res(&k.irk, adv)).map(|(a, _)| *a)
    }
    pub fn mark_unavailable(&mut self, invalid: bool) {
        self.reset_confirmations();
        self.lock_session_admin();
        self.store = match std::mem::take(&mut self.store) {
            Store::Open(ef) => Store::Unavailable { invalid, cached: Some(ef) },
            Store::Unavailable { cached, invalid: was } => {
                Store::Unavailable { invalid: invalid || was, cached }
            }
            Store::Empty | Store::Legacy(_) => Store::Unavailable { invalid, cached: None },
        };
    }
    pub fn set_locked(&mut self, locked: bool) {
        if locked {
            self.mark_unavailable(false);
        } else if let Store::Unavailable { invalid: false, cached: c @ Some(_) } = &mut self.store {
            self.store = Store::Open(c.take().unwrap());
        }
    }
    pub fn clear_to_empty(&mut self) {
        self.store = Store::Empty;
    }
    pub fn prepare(&self, mut next: Proposal) -> Result<Fleet, Reject> {
        let empty = next.members.is_empty();
        let map_err = |e| match e {
            EnvelopeError::TooManyMembers => Reject::Oversized,
            EnvelopeError::ForeignFleet => Reject::ForeignFleet,
            EnvelopeError::StaleEpoch => Reject::StaleEpoch,
            EnvelopeError::InvalidMembers if empty => Reject::Empty,
            EnvelopeError::InvalidMembers => Reject::InvalidMember,
            _ => Reject::InvalidSignature,
        };
        validate_member_list(&next.members).map_err(map_err)?;
        ret!(next.epoch == 0 || next.raw_envelope.is_empty(), Err(Reject::InvalidMember));
        match &self.store {
            Store::Unavailable { .. } => return Err(Reject::Unavailable),
            Store::Empty | Store::Legacy(_) => {}
            Store::Open(ef) => {
                let cur = &ef.fleet;
                ret!(
                    cur.id == next.id
                        && next.envelope_hash() == cur.envelope_hash()
                        && next.key == cur.key,
                    Ok(cur.clone())
                );
                verify_transition(
                    (&cur.body, cur.envelope_hash()),
                    (&next.body, next.envelope_hash()),
                )
                .map_err(map_err)?;
                let mut ring = cur.old_keys.clone();
                if next.key != cur.key && !ring.contains(&cur.key) {
                    ring.push_front(cur.key.clone());
                }
                for k in next.old_keys.drain(..) {
                    if k != next.key && !ring.contains(&k) {
                        ring.push_back(k);
                    }
                }
                next.old_keys = ring;
                for (peer, notice) in &cur.revoked_proofs {
                    next.revoked_proofs.entry(*peer).or_insert_with(|| notice.clone());
                }
            }
        }
        next.old_keys.truncate(OLD_KEY_RING_LIMIT);
        next.prune_revoked_proofs();
        Ok(next)
    }
    pub fn apply(&mut self, prop: Proposal, repl: Option<UnlockedAdmin>) -> Result<bool, Reject> {
        let next = self.prepare(prop)?;
        if let Some(ef) = self.open_mut() {
            let pk = next.admin_pk;
            if next.envelope_hash() != ef.fleet.envelope_hash() {
                (ef.checks, ef.broadcast_challenges) = (None, VecDeque::new());
            }
            ef.fleet = next;
            return Ok(match repl.filter(|a| a.session.keypair.public() == pk) {
                Some(a) => {
                    ef.admin.replace(a).is_some_and(|o| o.persisted)
                        && !ef.admin.as_ref().is_some_and(|a| a.persisted)
                }
                None => ef
                    .admin
                    .take_if(|a| a.session.keypair.public() != pk)
                    .is_some_and(|a| a.persisted),
            });
        }
        let mut ef = EnrolledFleet::new(next);
        if let Some(admin) = repl {
            let _ = ef.unlock_admin(admin);
        }
        self.store = Store::Open(Box::new(ef));
        Ok(false)
    }
}
#[cfg(test)]
impl Membership {
    pub(crate) fn clear_peer_epoch_confirmed(&mut self, peer: Option<Address>) {
        if let Some(peers) = self.open_mut().and_then(|ef| ef.checks.as_mut()) {
            for (&a, c) in peers.iter_mut() {
                if peer.is_none_or(|p| p == a) {
                    c.epoch_confirmed = false;
                }
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::testutil::{addr, adm, body, dev, fid, fleet, seal, sess};
    use Reject::*;
    #[test]
    fn fleet_isolation_rotation_continuity_and_redaction() {
        let (a1, a2, rogue) = (adm(10), adm(20), adm(99));
        let f1 = fleet(1, 9, 1, &a1, &[(1, "gram"), (2, "xps")]);
        let (mut locked, mut open) = (Membership::default(), Membership::default());
        locked.mark_unavailable(false);
        assert!(locked.apply(f1.clone(), None) == Err(Unavailable) && locked.is_unavailable());
        assert!(!open.apply(f1.clone(), None).unwrap() && !open.apply(f1.clone(), None).unwrap());
        assert_eq!(open.fleet().unwrap().members.len(), 2);
        assert!(open.unlock_admin(UnlockedAdmin::session(sess(&a1), MonoMs(0))));
        let foreign = fleet(2, 9, 1, &a1, &[(1, "gram"), (3, "other")]);
        let forged = fleet(1, 8, 2, &rogue, &[(1, "gram"), (3, "other")]);
        assert_eq!(
            (open.apply(foreign, None), open.apply(forged, None)),
            (Err(ForeignFleet), Err(InvalidSignature))
        );
        let mut b2 = body(1, 2, &a2, &[(1, "gram"), (3, "mbp")]);
        b2.admin_key_chain = vec![AdminRotationLink::sign(fid(1), &a1, a2.public())];
        assert!(!open.apply(seal(&b2, 8, &a2, 1), None).unwrap() && open.admin().is_none());
        let u = open.fleet().unwrap();
        assert_eq!((u.epoch, u.admin_pk), (2, a2.public()));
        assert_eq!(u.old_keys.iter().collect::<Vec<_>>(), vec![&GroupKey::new([9; 32])]);
        assert_eq!(open.apply(f1, None).err(), Some(StaleEpoch));
        assert!(!format!("{:?}", GroupKey::new([0xab; 32])).contains("ab"));
    }
    #[test]
    fn accessory_keys_and_unavailable_state_guards() {
        let mut m = Membership::default();
        let ak = |a, b| AccessoryKeys { irk: [a; 16], encryption: [b; 16] };
        let (k2, rot) = (ak(3, 4), ak(9, 9));
        m.accessory_keys.extend([
            (addr(1), ak(1, 2)),
            (addr(2), k2.clone()),
            (addr(1), rot.clone()),
        ]);
        assert_eq!(
            (m.accessory_keys.get(&addr(1)), m.accessory_keys.get(&addr(2))),
            (Some(&rot), Some(&k2))
        );
        assert!(
            m.accessory_keys.contains_key(&addr(2)) && !m.accessory_keys.contains_key(&addr(3))
        );
        assert_eq!(m.accessory_for_advertiser(addr(7), |irk, _| *irk == [3; 16]), Some(addr(2)));
        let (mut inv_m, mut unl, mut cached) = Default::default();
        let _: (&Membership, &Membership, &Membership) = (&inv_m, &unl, &cached);
        inv_m.mark_unavailable(true);
        inv_m.set_locked(false);
        assert!(inv_m.is_unavailable() && inv_m.is_invalid());
        unl.mark_unavailable(false);
        unl.set_locked(false);
        assert!(unl.is_unavailable() && unl.waiting_for_keyring());
        cached.apply(fleet(1, 9, 1, &adm(10), &[(1, "gram")]), None).unwrap();
        cached.set_locked(true);
        assert!(cached.is_unavailable() && !cached.is_invalid());
        cached.set_locked(false);
        assert!(!cached.is_unavailable() && cached.fleet().is_some());
        cached.mark_unavailable(true);
        cached.set_locked(false);
        assert!(cached.is_unavailable() && cached.is_invalid());
    }
    #[test]
    fn session_admin_expires_monotonically_locks_on_unavailable_and_replace_signals_clear() {
        let (admin, mut m) = (adm(10), Membership::default());
        let s = sess(&admin);
        m.apply(fleet(1, 9, 1, &admin, &[(1, "gram")]), None).unwrap();
        m.identify_local(Some(addr(1)), dev(1).public());
        assert!(m.unlock_admin(UnlockedAdmin::session(s.clone(), MonoMs(1_000))));
        assert!(m.admin().is_some() && !m.expire_admin(MonoMs(1_000 + ADMIN_SESSION_TTL_MS - 1)));
        assert!(m.admin().is_some() && m.expire_admin(MonoMs(1_000 + ADMIN_SESSION_TTL_MS)));
        assert!(
            m.admin().is_none() && m.unlock_admin(UnlockedAdmin::session(s.clone(), MonoMs(5_000)))
        );
        m.set_locked(true);
        m.set_locked(false);
        assert!(
            m.admin().is_none()
                && m.unlock_admin(UnlockedAdmin::persisted(s.clone()))
                && m.admin_persisted()
        );
        let f2 = fleet(1, 8, 2, &admin, &[(1, "gram")]);
        assert!(m.apply(f2, Some(UnlockedAdmin::session(s, MonoMs(6_000)))).unwrap());
    }
    #[test]
    fn broadcast_challenge_enforces_30s_lease_and_clears_on_reset() {
        let mut m = Membership::default();
        m.apply(fleet(1, 9, 1, &adm(10), &[(1, "xps"), (2, "mbp"), (3, "gram")]), None).unwrap();
        m.identify_local(Some(addr(1)), dev(1).public());
        let (c1, rot) = m.ensure_broadcast_challenge(MonoMs(0), false).unwrap();
        assert!(rot && c1.id == 1 && c1.confirmed == 0);
        assert_eq!(m.confirm_peer_broadcast(addr(2), c1.id, MonoMs(1_000)), Some(true));
        assert_eq!(m.confirm_peer_broadcast(addr(2), c1.id, MonoMs(5_000)), Some(false));
        assert!(m.active_fleet().is_none());
        assert_eq!(m.confirm_peer_broadcast(addr(3), c1.id, MonoMs(2_000)), Some(true));
        assert!(
            m.active_fleet().is_some() && m.current_broadcast_challenge().unwrap().confirmed == 6
        );
        let (c2, rot) = m.ensure_broadcast_challenge(MonoMs(12_000), false).unwrap();
        assert!(rot && c2.id == 2 && c2.confirmed == 0);
        assert!(m.find_broadcast_challenge(c1.id, MonoMs(29_999)).is_some());
        assert!(m.find_broadcast_challenge(c1.id, MonoMs(30_000)).is_none());
        assert_eq!(m.confirm_peer_broadcast(addr(2), c2.id, MonoMs(13_000)), Some(true));
        assert!(m.expire_confirmations(MonoMs(29_999)).is_empty());
        assert!(m.expire_confirmations(MonoMs(30_000)) == vec![addr(3)] && m.needs_revalidation());
        m.reset_confirmations();
        assert!(m.find_broadcast_challenge(c2.id, MonoMs(30_500)).is_none());
        let (c3, rot) = m.ensure_broadcast_challenge(MonoMs(31_000), false).unwrap();
        assert!(rot && c3.id == 3);
    }
}
