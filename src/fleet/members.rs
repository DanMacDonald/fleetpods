use std::fmt;

use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::types::{valid_name, Address, FleetId};

pub const MEMBER_LIMIT: usize = 32;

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Store {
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

pub struct Membership {
    store: Store,
    accessory_keys: std::collections::BTreeMap<Address, AccessoryKeys>,
}

impl Membership {
    pub fn new() -> Self {
        Self { store: Store::Unloaded, accessory_keys: std::collections::BTreeMap::new() }
    }
    pub fn store(&self) -> &Store {
        &self.store
    }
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
        }
    }
    pub fn accessory_keys_ready(&self, address: Address) -> bool {
        self.accessory_keys.contains_key(&address)
    }
    pub fn any_accessory_keys(&self) -> bool {
        !self.accessory_keys.is_empty()
    }
    pub fn accessory_keys(&self, address: Address) -> Option<&AccessoryKeys> {
        self.accessory_keys.get(&address)
    }
    pub fn accessory_key_map(&self) -> &std::collections::BTreeMap<Address, AccessoryKeys> {
        &self.accessory_keys
    }
    pub fn set_accessory_keys(&mut self, address: Address, keys: AccessoryKeys) {
        self.accessory_keys.insert(address, keys);
    }
    pub fn accessory_for_advertiser(
        &self,
        advertiser: Address,
        resolves: impl Fn(&[u8; 16], Address) -> bool,
    ) -> Option<Address> {
        self.accessory_keys.iter().find(|(_, k)| resolves(&k.irk, advertiser)).map(|(a, _)| *a)
    }
    pub fn mark_unavailable(&mut self) {
        self.store = Store::Unavailable;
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
        match &self.store {
            Store::Unavailable => Err(Reject::Unavailable),
            Store::Unloaded | Store::None => {
                let mut members = Vec::new();
                for member in proposal.members {
                    let _ = upsert(&mut members, member);
                }
                Ok(Fleet { id: proposal.id, key: proposal.key, members })
            }
            Store::Open(c) if c.id != proposal.id => Err(Reject::ForeignFleet),
            Store::Open(c) if c.key != proposal.key => Err(Reject::KeyMismatch),
            Store::Open(c) => {
                let mut merged = c.clone();
                for member in proposal.members {
                    upsert(&mut merged.members, member)?;
                }
                Ok(merged)
            }
        }
    }

    pub fn apply(&mut self, proposal: Proposal) -> Result<&Fleet, Reject> {
        self.store = Store::Open(self.prepare(proposal)?);
        Ok(self.fleet().expect("just stored"))
    }
}

impl Default for Membership {
    fn default() -> Self {
        Self::new()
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
        Proposal { id: FleetId::new([id; 16]), key: GroupKey::new([key; 32]), members }
    }

    #[test]
    fn fleet_isolation_key_check_member_cap_and_redaction() {
        let mut m = Membership::new();
        m.mark_unavailable();
        assert_eq!(
            m.apply(proposal(1, 9, vec![member(1, "gram")])).err(),
            Some(Reject::Unavailable)
        );
        assert!(!m.mark_confirmed_empty() && matches!(m.store(), Store::Unavailable));

        let mut open = Membership::new();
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
            Membership::new().apply(proposal(1, 1, too_many)).err(),
            Some(Reject::Oversized)
        );
        assert!(!format!("{:?}", GroupKey::new([0xab; 32])).contains("ab"));
    }

    #[test]
    fn accessory_keys_are_isolated_per_accessory() {
        let mut m = Membership::new();
        let (k1, k2) = (
            AccessoryKeys { irk: [1; 16], encryption: [2; 16] },
            AccessoryKeys { irk: [3; 16], encryption: [4; 16] },
        );
        m.set_accessory_keys(addr(1), k1);
        m.set_accessory_keys(addr(2), k2.clone());
        let rotated = AccessoryKeys { irk: [9; 16], encryption: [9; 16] };
        m.set_accessory_keys(addr(1), rotated.clone());
        assert_eq!(
            (m.accessory_keys(addr(1)), m.accessory_keys(addr(2))),
            (Some(&rotated), Some(&k2))
        );
        assert!(m.accessory_keys_ready(addr(2)) && !m.accessory_keys_ready(addr(3)));
        assert_eq!(m.accessory_for_advertiser(addr(7), |irk, _| *irk == [3; 16]), Some(addr(2)));
    }
}
