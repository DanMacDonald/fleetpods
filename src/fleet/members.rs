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

/// An active fleet admin session paired with whether it is persisted in the OS keyring.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnlockedAdmin {
    pub session: AdminSession,
    pub persisted: bool,
}

// Retry on a later presence announcement if neither of the next two refreshes produced a reply.
const CHALLENGE_LIFETIME_MS: u64 = 2 * super::presence::REFRESH_MS;
// Every other member of the saved roster must confirm within one bounded freshness window so a
// confirmation from before an out-of-range removal cannot combine with a lagging peer later.
pub(crate) const CONFIRMATION_WINDOW_MS: u64 = 30_000;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Challenge {
    nonce: [u8; 16],
    expires: MonoMs,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct StartupCheck {
    pending: BTreeMap<Address, Challenge>,
    confirmed: BTreeMap<Address, MonoMs>,
}

/// An enrolled fleet paired with its optional unlocked admin session.
/// Invariant: if `admin` is `Some(a)`, then `a.session.keypair.public() == fleet.admin_pk`.
/// Multi-member restores wait for all peers or a committed successor. A sole member
/// must match the signed roster's device key and local adapter address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnrolledFleet {
    fleet: Fleet,
    admin: Option<UnlockedAdmin>,
    startup: Option<StartupCheck>,
}

impl EnrolledFleet {
    pub fn new(fleet: Fleet) -> Self {
        Self { fleet, admin: None, startup: None }
    }
    pub fn fleet(&self) -> &Fleet {
        &self.fleet
    }
    pub fn is_revalidated(&self) -> bool {
        self.startup.is_none()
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
    /// Replace the fleet with a verified successor and optionally install a matching replacement
    /// admin session. Returns `true` iff a previously persisted admin session was invalidated and
    /// must be cleared from the OS keyring.
    pub fn replace(&mut self, next: Fleet, replacement: Option<UnlockedAdmin>) -> bool {
        let next_admin_pk = next.admin_pk;
        if next.epoch > self.fleet.epoch {
            self.startup = None;
        }
        self.fleet = next;
        if let Some(admin) = replacement.filter(|a| a.session.keypair.public() == next_admin_pk) {
            self.admin = Some(admin);
            return false;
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
    pub fn mark_needs_revalidation(&mut self) {
        if let Store::Open(ef) = &mut self.store {
            ef.startup = Some(StartupCheck::default());
        }
    }
    pub(crate) fn confirm_sole_member(&mut self, local: Option<Address>, device_pk: [u8; 32]) {
        let Store::Open(ef) = &mut self.store else { return };
        let [member] = ef.fleet.members.as_slice() else { return };
        if Some(member.address) == local && member.x25519_pk == device_pk {
            ef.startup = None;
        }
    }
    pub(crate) fn challenge_peer(
        &mut self,
        local: Address,
        peer: Address,
        now: MonoMs,
    ) -> Option<[u8; 16]> {
        let Store::Open(ef) = &mut self.store else { return None };
        let startup = ef.startup.as_mut()?;
        startup.confirmed.retain(|_, &mut until| now < until);
        if peer == local
            || !ef.fleet.members.iter().any(|m| m.address == peer)
            || startup.confirmed.contains_key(&peer)
            || startup.pending.get(&peer).is_some_and(|c| now < c.expires)
        {
            return None;
        }
        let mut nonce = [0; 16];
        rand::rngs::OsRng.try_fill_bytes(&mut nonce).ok()?;
        startup
            .pending
            .insert(peer, Challenge { nonce, expires: now.saturating_add(CHALLENGE_LIFETIME_MS) });
        Some(nonce)
    }
    pub(crate) fn confirm_peer(
        &mut self,
        local: Address,
        peer: Address,
        nonce: [u8; 16],
        now: MonoMs,
    ) -> bool {
        let Store::Open(ef) = &mut self.store else { return false };
        let Some(startup) = ef.startup.as_mut() else { return false };
        if peer == local
            || !startup.pending.get(&peer).is_some_and(|c| now < c.expires && c.nonce == nonce)
        {
            return false;
        }
        startup.pending.remove(&peer);
        startup.confirmed.retain(|_, &mut until| now < until);
        startup.confirmed.insert(peer, now.saturating_add(CONFIRMATION_WINDOW_MS));
        let others_exist = ef.fleet.members.iter().any(|m| m.address != local);
        let all_confirmed = others_exist
            && ef
                .fleet
                .members
                .iter()
                .filter(|m| m.address != local)
                .all(|m| startup.confirmed.contains_key(&m.address));
        if all_confirmed {
            ef.startup = None;
        }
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
    pub fn lock_admin(&mut self) {
        if let Store::Open(ef) | Store::Unavailable { cached: Some(ef), .. } = &mut self.store {
            ef.lock_admin();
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
        let prev = std::mem::take(&mut self.store);
        self.store = match prev {
            Store::Open(ef) => Store::Unavailable { invalid, cached: Some(ef) },
            Store::Unavailable { cached, invalid: was_invalid } => {
                Store::Unavailable { invalid: invalid || was_invalid, cached }
            }
            Store::Empty | Store::Legacy(_) => Store::Unavailable { invalid, cached: None },
        };
    }
    pub fn mark_unlocked(&mut self) {
        if matches!(self.store, Store::Unavailable { .. }) {
            let Store::Unavailable { cached, .. } = std::mem::take(&mut self.store) else {
                unreachable!();
            };
            self.store = match cached {
                Some(ef) => Store::Open(ef),
                None => Store::Empty,
            };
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
        assert!(open.unlock_admin(UnlockedAdmin {
            session: AdminSession { keypair: admin1.clone(), wrap_key: wrap1.clone() },
            persisted: false,
        }));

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
}
