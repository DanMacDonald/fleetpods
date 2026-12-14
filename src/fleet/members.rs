use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use rand::RngCore;
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use super::envelope::{
    verify_transition, AdminKeybox, AdminRotationLink, AdminSession, EnvelopeError, OpenedEnvelope,
    RosterBody, RosterMember, SealedEnvelope, SealedRevocation, OLD_KEY_RING_LIMIT,
};
use crate::types::{valid_name, Address, FleetId, MonoMs, UnixMs};

pub const MEMBER_LIMIT: usize = 32;
pub const REVOKED_PROOF_LIMIT: usize = 16;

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub address: Address,
    pub label: String,
    pub x25519_pk: [u8; 32],
}

pub type Proposal = Fleet;

/// Monotonic lifetime for session-only (`persisted: false`) fleet admin unlocks (15 minutes).
pub const ADMIN_SESSION_TTL_MS: u64 = 15 * 60_000;

/// An active fleet admin session paired with whether it is persisted in the OS keyring.
/// Session-only unlocks carry a monotonic (`CLOCK_BOOTTIME`) expiry; persisted unlocks have
/// `expires_at: None` and remain gated by the 30s pairwise roster confirmation lease.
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
        Self {
            session,
            persisted: false,
            expires_at: Some(now.saturating_add(ADMIN_SESSION_TTL_MS)),
        }
    }
    pub fn new(session: AdminSession, persisted: bool, now: MonoMs) -> Self {
        if persisted {
            Self::persisted(session)
        } else {
            Self::session(session, now)
        }
    }
    pub fn is_expired(&self, now: MonoMs) -> bool {
        self.expires_at.is_some_and(|end| now >= end)
    }
}

// Retry every 4.5s if a challenge/confirmation exchange has not landed yet, keeping prior
// unconsumed challenges valid within the 30s lease so BT takeovers or A2DP jitter never drop a reply.
const CHALLENGE_RETRY_MS: u64 = 4_500;
const MAX_PENDING_CHALLENGES: usize = 6;
// Bounded revocation guarantee: every peer confirmation expires 30s after challenge issuance.
pub(crate) const CONFIRMATION_LEASE_MS: u64 = 30_000;
// Start proactive renewal 19.5s before expiry (10.5s into the 30s lease), allowing 5 overlapping tries.
const RENEW_BEFORE_EXPIRY_MS: u64 = 19_500;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Challenge {
    nonce: [u8; 16],
    sent: MonoMs,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PeerCheck {
    pending: VecDeque<Challenge>,
    valid_until: Option<MonoMs>,
}

impl PeerCheck {
    fn due(&self, now: MonoMs) -> bool {
        self.valid_until.is_none_or(|end| end <= now.saturating_add(RENEW_BEFORE_EXPIRY_MS))
            && self.pending.back().is_none_or(|c| now >= c.sent.saturating_add(CHALLENGE_RETRY_MS))
    }
    fn prune(&mut self, now: MonoMs) {
        self.pending.retain(|c| now < c.sent.saturating_add(CONFIRMATION_LEASE_MS));
    }
}

/// An enrolled fleet paired with its optional unlocked admin session.
/// Invariant: if `admin` is `Some(a)`, then `a.session.keypair.public() == fleet.admin_pk`.
/// Checks are scoped to one signed roster. None means local identity is unverified.
/// An empty peer map is valid only for a matching one-member roster.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnrolledFleet {
    fleet: Fleet,
    admin: Option<UnlockedAdmin>,
    checks: Option<BTreeMap<Address, PeerCheck>>,
}

impl EnrolledFleet {
    pub fn new(fleet: Fleet) -> Self {
        Self { fleet, admin: None, checks: None }
    }
    pub fn fleet(&self) -> &Fleet {
        &self.fleet
    }
    pub fn is_revalidated(&self) -> bool {
        self.checks.as_ref().is_some_and(|peers| peers.values().all(|p| p.valid_until.is_some()))
    }
    pub fn admin(&self) -> Option<&UnlockedAdmin> {
        self.is_revalidated().then_some(self.admin.as_ref()).flatten()
    }
    pub fn unlock_admin(&mut self, admin: UnlockedAdmin) -> bool {
        if admin.session.keypair.public() != self.fleet.admin_pk {
            return false;
        }
        self.admin = Some(admin);
        true
    }
    pub fn lock_admin(&mut self) {
        self.admin = None;
    }
    pub fn lock_session_admin(&mut self) {
        if self.admin.as_ref().is_some_and(|a| !a.persisted) {
            self.admin = None;
        }
    }
    pub fn expire_admin(&mut self, now: MonoMs) -> bool {
        if self.admin.as_ref().is_some_and(|a| a.is_expired(now)) {
            self.admin = None;
            return true;
        }
        false
    }
    /// Replace the fleet with a verified successor and optionally install a matching replacement
    /// admin session. Returns `true` iff a previously persisted admin session was invalidated and
    /// must be cleared from the OS keyring.
    pub fn replace(&mut self, next: Fleet, replacement: Option<UnlockedAdmin>) -> bool {
        let next_admin_pk = next.admin_pk;
        if next.envelope_hash() != self.fleet.envelope_hash() {
            self.checks = None;
        }
        self.fleet = next;
        if let Some(admin) = replacement.filter(|a| a.session.keypair.public() == next_admin_pk) {
            let was_persisted = self.admin.as_ref().is_some_and(|a| a.persisted);
            let now_persisted = admin.persisted;
            self.admin = Some(admin);
            return was_persisted && !now_persisted;
        }
        if self.admin.as_ref().is_some_and(|a| a.session.keypair.public() != next_admin_pk) {
            let was_persisted = self.admin.take().is_some_and(|a| a.persisted);
            return was_persisted;
        }
        false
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
    pub id: FleetId,
    pub key: GroupKey,
    pub members: Vec<Member>,
    pub epoch: u32,
    pub prev_hash: [u8; 32],
    pub issued_at: UnixMs,
    pub admin_pk: [u8; 32],
    pub admin_keybox: AdminKeybox,
    pub admin_key_chain: Vec<AdminRotationLink>,
    pub raw_envelope: SealedEnvelope,
    pub old_keys: VecDeque<GroupKey>,
    pub revoked_proofs: BTreeMap<Address, SealedRevocation>,
}

impl Fleet {
    pub fn from_opened(opened: OpenedEnvelope, old_keys: VecDeque<GroupKey>) -> Self {
        let members = opened
            .body
            .members
            .into_iter()
            .map(|m| Member { address: m.address, label: m.label, x25519_pk: m.x25519_pk })
            .collect();
        Self {
            id: opened.body.fleet_id,
            key: opened.fleet_key,
            members,
            epoch: opened.body.epoch,
            prev_hash: opened.body.prev_hash,
            issued_at: opened.body.issued_at,
            admin_pk: opened.body.admin_pk,
            admin_keybox: opened.body.admin_keybox,
            admin_key_chain: opened.body.admin_key_chain,
            raw_envelope: opened.raw,
            old_keys,
            revoked_proofs: BTreeMap::new(),
        }
    }

    pub fn record_revoked_proof(&mut self, peer: Address, notice: SealedRevocation) {
        if self.revoked_proofs.len() >= REVOKED_PROOF_LIMIT
            && !self.revoked_proofs.contains_key(&peer)
        {
            if let Some(&first) = self.revoked_proofs.keys().next() {
                self.revoked_proofs.remove(&first);
            }
        }
        self.revoked_proofs.insert(peer, notice);
    }

    pub fn prune_revoked_proofs(&mut self) {
        for member in &self.members {
            self.revoked_proofs.remove(&member.address);
        }
        while self.revoked_proofs.len() > REVOKED_PROOF_LIMIT {
            if let Some(&first) = self.revoked_proofs.keys().next() {
                self.revoked_proofs.remove(&first);
            }
        }
    }

    pub fn envelope_hash(&self) -> [u8; 32] {
        self.raw_envelope.hash()
    }

    pub fn roster_body(&self) -> RosterBody {
        RosterBody {
            fleet_id: self.id,
            epoch: self.epoch,
            prev_hash: self.prev_hash,
            issued_at: self.issued_at,
            admin_pk: self.admin_pk,
            admin_keybox: self.admin_keybox.clone(),
            admin_key_chain: self.admin_key_chain.clone(),
            members: self
                .members
                .iter()
                .map(|m| RosterMember {
                    x25519_pk: m.x25519_pk,
                    address: m.address,
                    label: m.label.clone(),
                })
                .collect(),
        }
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
    pub accessory_keys: std::collections::BTreeMap<Address, AccessoryKeys>,
}

impl Membership {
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
        match &self.store {
            Store::Legacy(legacy) => Some(legacy),
            _ => None,
        }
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
        match &self.store {
            Store::Open(ef) | Store::Unavailable { cached: Some(ef), .. } => Some(ef.fleet()),
            _ => None,
        }
    }
    pub fn active_fleet(&self) -> Option<&Fleet> {
        match &self.store {
            Store::Open(ef) if ef.is_revalidated() => Some(ef.fleet()),
            _ => None,
        }
    }
    pub fn needs_revalidation(&self) -> bool {
        matches!(&self.store, Store::Open(ef) if !ef.is_revalidated())
    }
    pub(crate) fn peer_confirmed(&self, peer: Address) -> bool {
        let Store::Open(ef) = &self.store else { return false };
        ef.checks.as_ref().and_then(|p| p.get(&peer)).is_some_and(|c| c.valid_until.is_some())
    }
    pub(crate) fn identify_local(&mut self, local: Option<Address>, device_pk: [u8; 32]) {
        let Store::Open(ef) = &mut self.store else { return };
        if !ef.fleet.members.iter().any(|m| Some(m.address) == local && m.x25519_pk == device_pk) {
            ef.checks = None;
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
        let Store::Open(ef) = &mut self.store else { return Vec::new() };
        let was_active = ef.is_revalidated();
        let mut expired = Vec::new();
        if let Some(peers) = &mut ef.checks {
            for (&peer, check) in peers.iter_mut() {
                if check.valid_until.take_if(|end| now >= *end).is_some() {
                    expired.push(peer);
                }
            }
        }
        if was_active && !ef.is_revalidated() {
            expired
        } else {
            Vec::new()
        }
    }
    pub(crate) fn reset_confirmations(&mut self) {
        if let Store::Open(ef) = &mut self.store {
            if let Some(peers) = &mut ef.checks {
                for check in peers.values_mut() {
                    *check = PeerCheck::default();
                }
            }
        }
    }
    pub(crate) fn renewal_due_peers(
        &self,
        now: MonoMs,
        nearby: impl Fn(Address) -> bool,
    ) -> Vec<Address> {
        let Store::Open(ef) = &self.store else { return Vec::new() };
        ef.checks
            .as_ref()
            .into_iter()
            .flat_map(|peers| peers.iter())
            .filter(|(&peer, check)| {
                (check.valid_until.is_some() || nearby(peer)) && check.due(now)
            })
            .map(|(&peer, _)| peer)
            .collect()
    }
    pub(crate) fn challenge_peer(&mut self, peer: Address, now: MonoMs) -> Option<[u8; 16]> {
        let Store::Open(ef) = &mut self.store else { return None };
        let check = ef.checks.as_mut()?.get_mut(&peer)?;
        check.prune(now);
        if !check.due(now) {
            return None;
        }
        let mut nonce = [0; 16];
        rand::rngs::OsRng.try_fill_bytes(&mut nonce).ok()?;
        while check.pending.len() >= MAX_PENDING_CHALLENGES {
            check.pending.pop_front();
        }
        check.pending.push_back(Challenge { nonce, sent: now });
        Some(nonce)
    }
    pub(crate) fn confirm_peer(&mut self, peer: Address, nonce: [u8; 16], now: MonoMs) -> bool {
        let Store::Open(ef) = &mut self.store else { return false };
        let Some(check) = ef.checks.as_mut().and_then(|p| p.get_mut(&peer)) else { return false };
        check.prune(now);
        let Some(pos) = check.pending.iter().position(|c| c.nonce == nonce) else { return false };
        let challenge = check.pending.remove(pos).unwrap();
        // Consume this one-use challenge and any older ones while preserving newer in-flight tries.
        check.pending.retain(|c| c.sent > challenge.sent);
        // Time in transit consumes the lease. A delayed response cannot extend it.
        let until = challenge.sent.saturating_add(CONFIRMATION_LEASE_MS);
        check.valid_until = Some(check.valid_until.map_or(until, |cur| cur.max(until)));
        true
    }
    pub fn admin(&self) -> Option<&UnlockedAdmin> {
        match &self.store {
            Store::Open(ef) => ef.admin(),
            _ => None,
        }
    }
    pub fn admin_persisted(&self) -> bool {
        self.admin().is_some_and(|a| a.persisted)
    }
    pub fn unlock_admin(&mut self, admin: UnlockedAdmin) -> bool {
        match &mut self.store {
            Store::Open(ef) => ef.unlock_admin(admin),
            _ => false,
        }
    }
    pub(crate) fn expire_admin(&mut self, now: MonoMs) -> bool {
        match &mut self.store {
            Store::Open(ef) | Store::Unavailable { cached: Some(ef), .. } => ef.expire_admin(now),
            _ => false,
        }
    }
    pub fn lock_admin(&mut self) {
        if let Store::Open(ef) | Store::Unavailable { cached: Some(ef), .. } = &mut self.store {
            ef.lock_admin();
        }
    }
    pub fn lock_session_admin(&mut self) {
        if let Store::Open(ef) | Store::Unavailable { cached: Some(ef), .. } = &mut self.store {
            ef.lock_session_admin();
        }
    }
    pub fn contains(&self, address: Address) -> bool {
        self.fleet().is_some_and(|f| f.members.iter().any(|m| m.address == address))
    }
    pub fn accessory_for_advertiser(
        &self,
        advertiser: Address,
        resolves: impl Fn(&[u8; 16], Address) -> bool,
    ) -> Option<Address> {
        self.accessory_keys.iter().find(|(_, k)| resolves(&k.irk, advertiser)).map(|(a, _)| *a)
    }
    pub fn mark_unavailable(&mut self, invalid: bool) {
        self.reset_confirmations();
        self.lock_session_admin();
        let prev = std::mem::take(&mut self.store);
        self.store = match prev {
            Store::Open(ef) => Store::Unavailable { invalid, cached: Some(ef) },
            Store::Unavailable { cached, invalid: was_invalid } => {
                Store::Unavailable { invalid: invalid || was_invalid, cached }
            }
            Store::Empty | Store::Legacy(_) => Store::Unavailable { invalid, cached: None },
        };
    }
    /// Restore a previously loaded fleet after a transient keyring lock clears.
    /// Never clears `invalid: true` and never converts an unloaded (`cached: None`) keyring into
    /// `Store::Empty` — only an authoritative keyring load (`keyring_loaded`) may leave that state.
    pub fn mark_unlocked(&mut self) {
        if matches!(self.store, Store::Unavailable { invalid: false, cached: Some(_) }) {
            let Store::Unavailable { cached: Some(ef), .. } = std::mem::take(&mut self.store)
            else {
                unreachable!();
            };
            self.store = Store::Open(ef);
        }
    }
    pub fn set_locked(&mut self, locked: bool) {
        if locked {
            self.mark_unavailable(false);
        } else {
            self.mark_unlocked();
        }
    }
    pub fn clear_to_empty(&mut self) {
        self.store = Store::Empty;
    }
    pub fn prepare(&self, proposal: Proposal) -> Result<Fleet, Reject> {
        validate_members(&proposal.members)?;
        if proposal.epoch == 0 || proposal.raw_envelope.is_empty() {
            return Err(Reject::InvalidMember);
        }
        match &self.store {
            Store::Unavailable { .. } => Err(Reject::Unavailable),
            Store::Empty | Store::Legacy(_) => {
                let mut next = proposal;
                next.old_keys.truncate(OLD_KEY_RING_LIMIT);
                next.prune_revoked_proofs();
                Ok(next)
            }
            Store::Open(cur_ef) => {
                let cur = cur_ef.fleet();
                let cur_hash = cur.envelope_hash();
                let next_hash = proposal.envelope_hash();
                if cur.id == proposal.id && next_hash == cur_hash && proposal.key == cur.key {
                    return Ok(cur.clone());
                }
                let incoming = OpenedEnvelope {
                    fleet_key: proposal.key.clone(),
                    body: proposal.roster_body(),
                    raw: proposal.raw_envelope.clone(),
                    hash: next_hash,
                };
                verify_transition(
                    cur.id,
                    cur.epoch,
                    cur.issued_at,
                    cur_hash,
                    cur.admin_pk,
                    &incoming,
                )
                .map_err(|e| match e {
                    EnvelopeError::ForeignFleet => Reject::ForeignFleet,
                    EnvelopeError::StaleEpoch => Reject::StaleEpoch,
                    _ => Reject::InvalidSignature,
                })?;
                let mut next = proposal;
                let mut ring = cur.old_keys.clone();
                if next.key != cur.key && !ring.iter().any(|k| k == &cur.key) {
                    ring.push_front(cur.key.clone());
                }
                for k in next.old_keys.drain(..) {
                    if k != next.key && !ring.iter().any(|existing| existing == &k) {
                        ring.push_back(k);
                    }
                }
                ring.truncate(OLD_KEY_RING_LIMIT);
                next.old_keys = ring;
                for (peer, notice) in &cur.revoked_proofs {
                    next.revoked_proofs.entry(*peer).or_insert_with(|| notice.clone());
                }
                next.prune_revoked_proofs();
                Ok(next)
            }
        }
    }
    /// Apply a verified fleet transition and optionally install a matching replacement admin
    /// session. Returns `Ok(true)` iff a previously persisted admin session was invalidated and
    /// needs `Effect::ClearAdminKey`.
    pub fn apply(
        &mut self,
        proposal: Proposal,
        replacement_admin: Option<UnlockedAdmin>,
    ) -> Result<bool, Reject> {
        let prepared = self.prepare(proposal)?;
        match &mut self.store {
            Store::Open(ef) => Ok(ef.replace(prepared, replacement_admin)),
            _ => {
                let mut ef = EnrolledFleet::new(prepared);
                if let Some(admin) = replacement_admin {
                    let _ = ef.unlock_admin(admin);
                }
                self.store = Store::Open(Box::new(ef));
                Ok(false)
            }
        }
    }
}

fn validate_members(members: &[Member]) -> Result<(), Reject> {
    if members.is_empty() {
        return Err(Reject::Empty);
    }
    if members.len() > MEMBER_LIMIT {
        return Err(Reject::Oversized);
    }
    let mut addrs = BTreeSet::new();
    let mut pks = BTreeSet::new();
    for m in members {
        if !valid_name(&m.label)
            || m.label.len() > 64
            || !super::envelope::is_contributory_x25519(m.x25519_pk)
        {
            return Err(Reject::InvalidMember);
        }
        if !addrs.insert(m.address) || !pks.insert(m.x25519_pk) {
            return Err(Reject::InvalidMember);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::envelope::{
        open_envelope, seal_envelope, AdminKeybox, AdminKeypair, AdminRotationLink, DeviceKeypair,
        RosterBody, RosterMember, KDF_PROFILE_TEST_FAST,
    };

    fn addr(n: u8) -> Address {
        Address::new([n, 1, 2, 3, 4, 5]).unwrap()
    }

    fn signed_fleet(
        id: u8,
        key: u8,
        epoch: u32,
        issued_at: u64,
        admin: &AdminKeypair,
        chain: Vec<AdminRotationLink>,
        devs: &[(u8, &str, &DeviceKeypair)],
    ) -> Fleet {
        let fleet_id = FleetId::new([id; 16]);
        let keybox = AdminKeybox::wrap("secret", fleet_id, admin, KDF_PROFILE_TEST_FAST).unwrap();
        let body = RosterBody {
            fleet_id,
            epoch,
            prev_hash: [0; 32],
            issued_at: UnixMs(issued_at),
            admin_pk: admin.public(),
            admin_keybox: keybox,
            admin_key_chain: chain,
            members: devs
                .iter()
                .map(|(n, label, d)| RosterMember {
                    x25519_pk: d.public(),
                    address: addr(*n),
                    label: (*label).into(),
                })
                .collect(),
        };
        let raw = seal_envelope(&body, &GroupKey::new([key; 32]), admin).unwrap();
        let opened = open_envelope(raw.as_bytes(), devs[0].2).unwrap();
        Fleet::from_opened(opened, VecDeque::new())
    }

    #[test]
    fn fleet_isolation_rotation_continuity_and_redaction() {
        let d1 = DeviceKeypair::from_secret([1; 32]);
        let d2 = DeviceKeypair::from_secret([2; 32]);
        let d3 = DeviceKeypair::from_secret([3; 32]);
        let admin1 = AdminKeypair::from_secret([10; 32]);
        let admin2 = AdminKeypair::from_secret([20; 32]);
        let rogue = AdminKeypair::from_secret([99; 32]);

        let f1 = signed_fleet(1, 9, 1, 100, &admin1, vec![], &[(1, "gram", &d1), (2, "xps", &d2)]);
        let mut locked = Membership::default();
        locked.mark_unavailable(false);
        assert_eq!(locked.apply(f1.clone(), None).err(), Some(Reject::Unavailable));
        assert!(locked.is_unavailable());

        let mut open = Membership::default();
        assert!(!open.apply(f1.clone(), None).unwrap());
        // Idempotent re-apply succeeds
        assert!(!open.apply(f1.clone(), None).unwrap());
        assert_eq!(open.fleet().unwrap().members.len(), 2);

        // Session-only admin unlock does not request keyring ClearAdminKey on rotation.
        let wrap1 = crate::fleet::envelope::AdminWrapKey::from_parts(
            [1; 32],
            [2; 16],
            KDF_PROFILE_TEST_FAST,
        );
        assert!(open.unlock_admin(UnlockedAdmin::session(
            AdminSession { keypair: admin1.clone(), wrap_key: wrap1.clone() },
            MonoMs(0),
        )));

        // Foreign fleet rejected
        let foreign =
            signed_fleet(2, 9, 1, 100, &admin1, vec![], &[(1, "gram", &d1), (3, "other", &d3)]);
        assert_eq!(open.apply(foreign, None).err(), Some(Reject::ForeignFleet));

        // Rogue admin rejected
        let forged =
            signed_fleet(1, 8, 2, 200, &rogue, vec![], &[(1, "gram", &d1), (3, "other", &d3)]);
        assert_eq!(open.apply(forged, None).err(), Some(Reject::InvalidSignature));

        // Authorized rotation via admin_key_chain succeeds, keeps old key in ring, and drops
        // session-only admin WITHOUT requesting ClearAdminKey.
        let link = AdminRotationLink::sign(FleetId::new([1; 16]), &admin1, admin2.public());
        let f2 =
            signed_fleet(1, 8, 2, 200, &admin2, vec![link], &[(1, "gram", &d1), (3, "mbp", &d3)]);
        assert!(!open.apply(f2, None).unwrap());
        assert!(open.admin().is_none());
        let updated = open.fleet().unwrap();
        assert_eq!(updated.epoch, 2);
        assert_eq!(updated.admin_pk, admin2.public());
        assert_eq!(updated.old_keys.len(), 1);
        assert_eq!(updated.old_keys[0], GroupKey::new([9; 32]));

        // Stale epoch rejected
        assert_eq!(open.apply(f1, None).err(), Some(Reject::StaleEpoch));
        assert!(!format!("{:?}", GroupKey::new([0xab; 32])).contains("ab"));
    }

    #[test]
    fn accessory_keys_are_isolated_per_accessory() {
        let mut m = Membership::default();
        let (k1, k2) = (
            AccessoryKeys { irk: [1; 16], encryption: [2; 16] },
            AccessoryKeys { irk: [3; 16], encryption: [4; 16] },
        );
        m.accessory_keys.insert(addr(1), k1);
        m.accessory_keys.insert(addr(2), k2.clone());
        let rotated = AccessoryKeys { irk: [9; 16], encryption: [9; 16] };
        m.accessory_keys.insert(addr(1), rotated.clone());
        assert_eq!(
            (m.accessory_keys.get(&addr(1)), m.accessory_keys.get(&addr(2))),
            (Some(&rotated), Some(&k2))
        );
        assert!(
            m.accessory_keys.contains_key(&addr(2)) && !m.accessory_keys.contains_key(&addr(3))
        );
        assert_eq!(m.accessory_for_advertiser(addr(7), |irk, _| *irk == [3; 16]), Some(addr(2)));
    }

    #[test]
    fn mark_unlocked_preserves_invalid_and_unloaded_unavailable_state() {
        let mut invalid = Membership::default();
        invalid.mark_unavailable(true);
        invalid.set_locked(false);
        assert!(invalid.is_unavailable() && invalid.is_invalid());

        let mut unloaded = Membership::default();
        unloaded.mark_unavailable(false);
        unloaded.set_locked(false);
        assert!(unloaded.is_unavailable() && unloaded.waiting_for_keyring());

        // Cached open fleet can be restored on unlock unless marked invalid.
        let d1 = DeviceKeypair::from_secret([1; 32]);
        let admin = AdminKeypair::from_secret([10; 32]);
        let f1 = signed_fleet(1, 9, 1, 100, &admin, vec![], &[(1, "gram", &d1)]);
        let mut cached = Membership::default();
        cached.apply(f1, None).unwrap();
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
        let d1 = DeviceKeypair::from_secret([1; 32]);
        let admin = AdminKeypair::from_secret([10; 32]);
        let wrap = crate::fleet::envelope::AdminWrapKey::from_parts(
            [1; 32],
            [2; 16],
            KDF_PROFILE_TEST_FAST,
        );
        let session = AdminSession { keypair: admin.clone(), wrap_key: wrap };
        let f1 = signed_fleet(1, 9, 1, 100, &admin, vec![], &[(1, "gram", &d1)]);
        let f2 = signed_fleet(1, 8, 2, 200, &admin, vec![], &[(1, "gram", &d1)]);

        let mut m = Membership::default();
        m.apply(f1.clone(), None).unwrap();
        m.identify_local(Some(addr(1)), d1.public());
        assert!(m.unlock_admin(UnlockedAdmin::session(session.clone(), MonoMs(1_000))));
        assert!(m.admin().is_some());
        // Still valid right before expiry.
        assert!(!m.expire_admin(MonoMs(1_000 + ADMIN_SESSION_TTL_MS - 1)));
        assert!(m.admin().is_some());
        // Fails closed on expiry boundary.
        assert!(m.expire_admin(MonoMs(1_000 + ADMIN_SESSION_TTL_MS)));
        assert!(m.admin().is_none());

        // Session-only admin is dropped when keyring locks (`mark_unavailable`).
        assert!(m.unlock_admin(UnlockedAdmin::session(session.clone(), MonoMs(5_000))));
        m.set_locked(true);
        m.set_locked(false);
        assert!(m.admin().is_none());

        // Replacing a persisted admin with a session-only admin must signal ClearAdminKey (`true`).
        assert!(m.unlock_admin(UnlockedAdmin::persisted(session.clone())));
        assert!(m.admin_persisted());
        let needs_clear =
            m.apply(f2, Some(UnlockedAdmin::session(session, MonoMs(6_000)))).unwrap();
        assert!(needs_clear);
    }

    #[test]
    fn overlapping_challenges_accept_delayed_reply_within_30s_lease_and_enforce_bound() {
        let d1 = DeviceKeypair::from_secret([1; 32]);
        let d2 = DeviceKeypair::from_secret([2; 32]);
        let admin = AdminKeypair::from_secret([10; 32]);
        let f = signed_fleet(1, 9, 1, 100, &admin, vec![], &[(1, "xps", &d1), (2, "mbp", &d2)]);

        let mut m = Membership::default();
        m.apply(f, None).unwrap();
        m.identify_local(Some(addr(1)), d1.public());

        // Initial confirmation at t=0 -> valid_until = 30s.
        let n0 = m.challenge_peer(addr(2), MonoMs(0)).unwrap();
        assert!(m.confirm_peer(addr(2), n0, MonoMs(500)));
        assert!(m.active_fleet().is_some());

        // Proactive renewal starts at t=10.5s (19.5s remaining) and retries at t=15s without clobbering n1.
        let n1 = m.challenge_peer(addr(2), MonoMs(10_500)).unwrap();
        assert!(m.challenge_peer(addr(2), MonoMs(14_999)).is_none());
        let n2 = m.challenge_peer(addr(2), MonoMs(15_000)).unwrap();

        // Delayed reply to n1 arrives at t=21s (10.5s after issuance, after n2 was issued): ACCEPTED,
        // extending lease to 10.5s + 30s = 40.5s while keeping newer n2 in flight!
        assert!(m.confirm_peer(addr(2), n1, MonoMs(21_000)));
        // Replaying n1 is rejected (one-use).
        assert!(!m.confirm_peer(addr(2), n1, MonoMs(21_500)));
        // Newer n2 still advances valid_until to 15s + 30s = 45s when its reply lands!
        assert!(m.confirm_peer(addr(2), n2, MonoMs(22_000)));
        assert!(m.expire_confirmations(MonoMs(44_999)).is_empty());
        assert_eq!(m.expire_confirmations(MonoMs(45_000)), vec![addr(2)]);

        // A challenge older than CONFIRMATION_LEASE_MS (30s) is rejected.
        let n3 = m.challenge_peer(addr(2), MonoMs(50_000)).unwrap();
        assert!(!m.confirm_peer(addr(2), n3, MonoMs(50_000 + CONFIRMATION_LEASE_MS)));

        // reset_confirmations wipes all pending nonces.
        let n4 = m.challenge_peer(addr(2), MonoMs(90_000)).unwrap();
        m.reset_confirmations();
        assert!(!m.confirm_peer(addr(2), n4, MonoMs(90_500)));
    }
}
