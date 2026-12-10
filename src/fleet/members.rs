use std::collections::BTreeSet;
use std::fmt;

use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::types::{valid_name, Address, FleetId};

pub const MEMBER_LIMIT: usize = 32;
pub const REMOVED_LIMIT: usize = MEMBER_LIMIT * 2;

pub fn cap_removed(removed: &mut BTreeSet<Address>) {
    while removed.len() > REMOVED_LIMIT {
        removed.pop_first();
    }
}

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
}

pub type Proposal = Fleet;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Store {
    #[default]
    Unloaded,
    Unavailable,
    None,
    Open(Fleet),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fleet {
    pub id: FleetId,
    pub key: GroupKey,
    pub members: Vec<Member>,
    pub removed: BTreeSet<Address>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reject {
    Unavailable,
    ForeignFleet,
    KeyMismatch,
    Empty,
    Oversized,
    InvalidMember,
}

#[derive(Default)]
pub struct Membership {
    pub store: Store,
    pub accessory_keys: std::collections::BTreeMap<Address, AccessoryKeys>,
}

impl Membership {
    pub fn fleet(&self) -> Option<&Fleet> {
        match &self.store {
            Store::Open(fleet) => Some(fleet),
            _ => None,
        }
    }
    pub fn contains(&self, address: Address) -> bool {
        self.fleet().is_some_and(|f| f.members.iter().any(|m| m.address == address))
    }
    pub(crate) fn remove(&mut self, address: Address) {
        if let Store::Open(fleet) = &mut self.store {
            fleet.members.retain(|m| m.address != address);
            fleet.removed.insert(address);
            cap_removed(&mut fleet.removed);
        }
    }
    pub fn accessory_for_advertiser(
        &self,
        advertiser: Address,
        resolves: impl Fn(&[u8; 16], Address) -> bool,
    ) -> Option<Address> {
        self.accessory_keys.iter().find(|(_, k)| resolves(&k.irk, advertiser)).map(|(a, _)| *a)
    }
    pub fn mark_unlocked(&mut self) {
        if matches!(self.store, Store::Unavailable) {
            self.store = Store::Unloaded;
        }
    }
    pub fn mark_confirmed_empty(&mut self) -> bool {
        if matches!(self.store, Store::Unavailable) {
            return false;
        }
        self.store = Store::None;
        true
    }
    pub fn prepare(&self, proposal: Proposal) -> Result<Fleet, Reject> {
        if proposal.members.is_empty() {
            return Err(Reject::Empty);
        }
        if proposal.members.len() > MEMBER_LIMIT {
            return Err(Reject::Oversized);
        }
        if proposal.members.iter().any(|m| !valid_name(&m.label)) {
            return Err(Reject::InvalidMember);
        }
        let mut base = match &self.store {
            Store::Unavailable => return Err(Reject::Unavailable),
            Store::Unloaded | Store::None => Fleet {
                id: proposal.id,
                key: proposal.key,
                members: Vec::new(),
                removed: proposal.removed,
            },
            Store::Open(c) if c.id != proposal.id => return Err(Reject::ForeignFleet),
            Store::Open(c) if c.key != proposal.key => return Err(Reject::KeyMismatch),
            Store::Open(c) => {
                let mut merged = c.clone();
                merged.removed.extend(proposal.removed);
                merged.members.retain(|m| !merged.removed.contains(&m.address));
                merged
            }
        };
        for member in proposal.members {
            base.removed.remove(&member.address);
            upsert(&mut base.members, member)?;
        }
        cap_removed(&mut base.removed);
        Ok(base)
    }
    pub fn apply(&mut self, proposal: Proposal) -> Result<&Fleet, Reject> {
        self.store = Store::Open(self.prepare(proposal)?);
        Ok(self.fleet().expect("just stored"))
    }
}

fn upsert(members: &mut Vec<Member>, member: Member) -> Result<(), Reject> {
    if let Some(existing) = members.iter_mut().find(|i| i.address == member.address) {
        existing.label = member.label;
        return Ok(());
    }
    if members.len() >= MEMBER_LIMIT {
        return Err(Reject::Oversized);
    }
    members.push(member);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(n: u8) -> Address {
        Address::new([n, 1, 2, 3, 4, 5]).unwrap()
    }
    fn member(n: u8, label: &str) -> Member {
        Member { address: addr(n), label: label.into() }
    }
    fn proposal(id: u8, key: u8, members: Vec<Member>) -> Proposal {
        Proposal {
            id: FleetId::new([id; 16]),
            key: GroupKey::new([key; 32]),
            members,
            removed: BTreeSet::new(),
        }
    }

    #[test]
    fn fleet_isolation_key_check_member_cap_and_redaction() {
        let mut m = Membership { store: Store::Unavailable, ..Default::default() };
        assert_eq!(
            m.apply(proposal(1, 9, vec![member(1, "gram")])).err(),
            Some(Reject::Unavailable)
        );
        assert!(!m.mark_confirmed_empty() && matches!(m.store, Store::Unavailable));

        let mut open = Membership::default();
        let pair = vec![member(1, "gram"), member(2, "xps")];
        open.apply(proposal(1, 9, pair.clone())).unwrap();
        open.apply(proposal(1, 9, pair)).unwrap();
        assert_eq!(open.fleet().unwrap().members.len(), 2);
        assert_eq!(
            open.apply(proposal(2, 9, vec![member(3, "other")])).err(),
            Some(Reject::ForeignFleet)
        );
        assert_eq!(
            open.apply(proposal(1, 8, vec![member(2, "xps")])).err(),
            Some(Reject::KeyMismatch)
        );

        let too_many = (1..=33).map(|n| member(n, &format!("m{n}"))).collect();
        assert_eq!(
            Membership::default().apply(proposal(1, 1, too_many)).err(),
            Some(Reject::Oversized)
        );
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
    fn removed_set_is_capped_and_pruned_on_merge() {
        let mut m = Membership::default();
        m.apply(proposal(1, 9, vec![member(1, "xps"), member(2, "gram")])).unwrap();
        let mut removed = BTreeSet::new();
        for n in 10u8..90 {
            removed.insert(addr(n));
        }
        removed.insert(addr(2));
        let updated = m
            .apply(Proposal {
                id: FleetId::new([1; 16]),
                key: GroupKey::new([9; 32]),
                members: vec![member(1, "xps")],
                removed,
            })
            .unwrap();
        assert!(updated.removed.len() <= REMOVED_LIMIT);
        assert!(updated.members.iter().all(|m| m.address != addr(2)));
        assert!(updated.members.iter().all(|m| !updated.removed.contains(&m.address)));
    }
}
