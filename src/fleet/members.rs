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

// Bounded revocation guarantee: every peer confirmation expires 30s after challenge issuance.
pub(crate) const CONFIRMATION_LEASE_MS: u64 = 30_000;
// v2 broadcast challenge cadence: rotate every 12s (or piggyback onto a natural beacon after 10s),
// keeping the last 3 challenges valid within the 30s lease window.
pub(crate) const BROADCAST_CHALLENGE_ROTATE_MS: u64 = 12_000;
pub(crate) const BROADCAST_CHALLENGE_PIGGYBACK_MS: u64 = 10_000;
const MAX_BROADCAST_CHALLENGES: usize = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BroadcastChallenge {
    pub id: u8,
    pub nonce: [u8; 16],
    pub sent: MonoMs,
    pub confirmed: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PeerCheck {
    valid_until: Option<MonoMs>,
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
    broadcast_challenges: VecDeque<BroadcastChallenge>,
    next_challenge_id: u8,
}

impl EnrolledFleet {
    pub fn new(fleet: Fleet) -> Self {
        Self {
            fleet,
            admin: None,
            checks: None,
            broadcast_challenges: VecDeque::new(),
            next_challenge_id: 1,
        }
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
            self.broadcast_challenges.clear();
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
    fn alloc_challenge_id(&mut self) -> u8 {
        let id = if self.next_challenge_id == 0 { 1 } else { self.next_challenge_id };
        self.next_challenge_id = if id == u8::MAX { 1 } else { id + 1 };
        id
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

    pub fn member_index(&self, address: Address) -> Option<u8> {
        self.members.iter().position(|m| m.address == address).and_then(|i| u8::try_from(i).ok())
    }

    pub fn member_at(&self, index: u8) -> Option<&Member> {
        self.members.get(usize::from(index))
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
    pub(crate) fn identify_local(&mut self, local: Option<Address>, device_pk: [u8; 32]) {
        let Store::Open(ef) = &mut self.store else { return };
        if !ef.fleet.members.iter().any(|m| Some(m.address) == local && m.x25519_pk == device_pk) {
            ef.checks = None;
            ef.broadcast_challenges.clear();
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
        ef.broadcast_challenges.retain(|c| now < c.sent.saturating_add(CONFIRMATION_LEASE_MS));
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
            ef.broadcast_challenges.clear();
        }
    }
    pub(crate) fn current_broadcast_challenge(&self) -> Option<&BroadcastChallenge> {
        let Store::Open(ef) = &self.store else { return None };
        if !ef.checks.as_ref().is_some_and(|p| !p.is_empty()) {
            return None;
        }
        ef.broadcast_challenges.back()
    }
    pub(crate) fn broadcast_challenge_due(&self, now: MonoMs, piggyback: bool) -> bool {
        let Store::Open(ef) = &self.store else { return false };
        if !ef.checks.as_ref().is_some_and(|p| !p.is_empty()) {
            return false;
        }
        let threshold = if piggyback {
            BROADCAST_CHALLENGE_PIGGYBACK_MS
        } else {
            BROADCAST_CHALLENGE_ROTATE_MS
        };
        match ef.broadcast_challenges.back() {
            None => true,
            Some(c) => {
                now >= c.sent.saturating_add(CONFIRMATION_LEASE_MS)
                    || now.saturating_since(c.sent) >= threshold
            }
        }
    }
    pub(crate) fn ensure_broadcast_challenge(
        &mut self,
        now: MonoMs,
        piggyback: bool,
    ) -> Option<(BroadcastChallenge, bool)> {
        let needs_new = self.broadcast_challenge_due(now, piggyback);
        let Store::Open(ef) = &mut self.store else { return None };
        if !ef.checks.as_ref().is_some_and(|p| !p.is_empty()) {
            return None;
        }
        ef.broadcast_challenges.retain(|c| now < c.sent.saturating_add(CONFIRMATION_LEASE_MS));
        if needs_new || ef.broadcast_challenges.is_empty() {
            let mut nonce = [0u8; 16];
            rand::rngs::OsRng.try_fill_bytes(&mut nonce).ok()?;
            let id = ef.alloc_challenge_id();
            while ef.broadcast_challenges.len() >= MAX_BROADCAST_CHALLENGES {
                ef.broadcast_challenges.pop_front();
            }
            let challenge = BroadcastChallenge { id, nonce, sent: now, confirmed: 0 };
            ef.broadcast_challenges.push_back(challenge.clone());
            return Some((challenge, true));
        }
        ef.broadcast_challenges.back().cloned().map(|c| (c, false))
    }
    pub(crate) fn find_broadcast_challenge(
        &self,
        id: u8,
        now: MonoMs,
    ) -> Option<&BroadcastChallenge> {
        let Store::Open(ef) = &self.store else { return None };
        ef.broadcast_challenges
            .iter()
            .rev()
            .find(|c| c.id == id && now < c.sent.saturating_add(CONFIRMATION_LEASE_MS))
    }
    /// Record a cryptographically verified peer proof against broadcast challenge `challenge_id`.
    /// Returns `Some(true)` if the peer's bit in that challenge's `confirmed` mask newly flipped
    /// from 0 to 1, `Some(false)` if it was already confirmed for that challenge, or `None` if
    /// the challenge is unknown/expired or the peer is not in the roster.
    pub(crate) fn confirm_peer_broadcast(
        &mut self,
        peer: Address,
        challenge_id: u8,
        now: MonoMs,
    ) -> Option<bool> {
        let Store::Open(ef) = &mut self.store else { return None };
        ef.broadcast_challenges.retain(|c| now < c.sent.saturating_add(CONFIRMATION_LEASE_MS));
        let idx = ef.fleet.member_index(peer)?;
        let bit = 1u32.checked_shl(u32::from(idx))?;
        let check = ef.checks.as_mut()?.get_mut(&peer)?;
        let challenge = ef.broadcast_challenges.iter_mut().rev().find(|c| c.id == challenge_id)?;
        // Time in transit consumes the lease. A delayed or replayed proof cannot extend it.
        let until = challenge.sent.saturating_add(CONFIRMATION_LEASE_MS);
        check.valid_until = Some(check.valid_until.map_or(until, |cur| cur.max(until)));
        let newly_marked = (challenge.confirmed & bit) == 0;
        challenge.confirmed |= bit;
        Some(newly_marked)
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
    fn broadcast_challenge_enforces_30s_lease_and_clears_on_reset() {
        let d1 = DeviceKeypair::from_secret([1; 32]);
        let d2 = DeviceKeypair::from_secret([2; 32]);
        let d3 = DeviceKeypair::from_secret([3; 32]);
        let admin = AdminKeypair::from_secret([10; 32]);
        let f = signed_fleet(
            1,
            9,
            1,
            100,
            &admin,
            vec![],
            &[(1, "xps", &d1), (2, "mbp", &d2), (3, "gram", &d3)],
        );
        let mut m = Membership::default();
        m.apply(f, None).unwrap();
        m.identify_local(Some(addr(1)), d1.public());

        // Mint first broadcast challenge at t=0.
        let (c1, rotated) = m.ensure_broadcast_challenge(MonoMs(0), false).unwrap();
        assert!(rotated);
        assert_eq!(c1.id, 1);
        assert_eq!(c1.confirmed, 0);

        // Confirm peer 2 (idx 1) and peer 3 (idx 2) against c1.
        assert_eq!(m.confirm_peer_broadcast(addr(2), c1.id, MonoMs(1_000)), Some(true));
        // Duplicate confirmation is idempotent and does not flip bit again or extend lease.
        assert_eq!(m.confirm_peer_broadcast(addr(2), c1.id, MonoMs(5_000)), Some(false));
        assert!(m.active_fleet().is_none()); // still waiting on peer 3
        assert_eq!(m.confirm_peer_broadcast(addr(3), c1.id, MonoMs(2_000)), Some(true));
        assert!(m.active_fleet().is_some());
        let cur = m.current_broadcast_challenge().unwrap();
        assert_eq!(cur.confirmed, (1 << 1) | (1 << 2));

        // Rotate at t=12s -> c2; c1 still remains valid for late proofs within 30s.
        let (c2, rotated) = m.ensure_broadcast_challenge(MonoMs(12_000), false).unwrap();
        assert!(rotated);
        assert_eq!(c2.id, 2);
        assert_eq!(c2.confirmed, 0);
        assert!(m.find_broadcast_challenge(c1.id, MonoMs(29_999)).is_some());
        assert!(m.find_broadcast_challenge(c1.id, MonoMs(30_000)).is_none());

        // Only peer 2 confirms c2 -> peer 3 must expire at exactly t=30_000 (c1.sent + 30s).
        assert_eq!(m.confirm_peer_broadcast(addr(2), c2.id, MonoMs(13_000)), Some(true));
        assert!(m.expire_confirmations(MonoMs(29_999)).is_empty());
        assert_eq!(m.expire_confirmations(MonoMs(30_000)), vec![addr(3)]);
        assert!(m.needs_revalidation());

        // reset_confirmations clears all challenges and advances next challenge id.
        m.reset_confirmations();
        assert!(m.find_broadcast_challenge(c2.id, MonoMs(30_500)).is_none());
        let (c3, rotated) = m.ensure_broadcast_challenge(MonoMs(31_000), false).unwrap();
        assert!(rotated);
        assert_eq!(c3.id, 3);
    }
}
