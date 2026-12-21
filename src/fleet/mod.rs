macro_rules! sealed_wire {
    ($name:ident, |$b:ident| $check:expr) => {
        #[derive(Clone, PartialEq, Eq)]
        pub struct $name(Vec<u8>);
        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct(stringify!($name)).field("len", &self.0.len()).finish()
            }
        }
        impl $name {
            pub fn from_wire($b: Vec<u8>) -> Option<Self> {
                ($check).then_some(Self($b))
            }
            pub fn as_bytes(&self) -> &[u8] {
                &self.0
            }
        }
    };
}
macro_rules! wire_enum {
    ($(#[$m:meta])* $vis:vis enum $name:ident => $fn:ident { $($(#[$vm:meta])* $v:ident = $s:expr),+ $(,)? }) => {
        $(#[$m])* #[repr(u8)] $vis enum $name { $($(#[$vm])* $v),+ }
        impl $name {
            pub const fn $fn(self) -> &'static str { [$($s),+][self as usize] }
            #[allow(dead_code)]
            pub(crate) const fn from_idx(i: u8) -> Option<Self> {
                const ALL: &[$name] = &[$($name::$v),+];
                if (i as usize) < ALL.len() { Some(ALL[i as usize]) } else { None }
            }
        }
    };
}
pub(crate) use wire_enum;
pub mod activity;
pub mod beacon;
pub mod cppmsg;
pub mod crypto;
pub mod enroll;
pub mod envelope;
pub mod members;
pub mod pod_state;
pub mod presence;
pub mod radio;
pub mod roster;
pub mod route;

/// Maximum BLE ServiceData payload bytes for FleetPods' 128-bit service UUID.
/// Intel Core Ultra CNVi (`btintel_pcie`) reports `MaxAdvLen = 251` via BlueZ
/// but hard-caps `HCI_OP_LE_SET_EXT_ADV_DATA` at 200 total AD bytes (182 bytes
/// after the 18-byte 128-bit ServiceData AD header). See `docs/hardware-constraints.md`.
pub const MAX_BLE_SERVICE_DATA_BYTES: usize = 180;

const _: () = {
    assert!(beacon::MAX_BEACON_BYTES <= MAX_BLE_SERVICE_DATA_BYTES);
    assert!(radio::HEADER + radio::CHUNK <= MAX_BLE_SERVICE_DATA_BYTES);
    assert!(presence::MAX_ADVERTISEMENT <= MAX_BLE_SERVICE_DATA_BYTES);
    assert!(route::PACKET_LEN <= MAX_BLE_SERVICE_DATA_BYTES);
    assert!(69 + 33 + 20 + 6 + pod_state::COMPACT_STATE_LEN + 21 <= beacon::MAX_BEACON_BYTES);
    assert!(beacon::max_proofs_for(true, true, false, true) >= 2);
};

#[cfg(test)]
pub(crate) mod testutil {
    use super::beacon::FleetBeacon;
    use super::crypto::Pake;
    use super::envelope::*;
    use super::members::{Fleet, GroupKey};
    use crate::types::{Address, FleetId, InvitationId, UnixMs};
    use std::collections::VecDeque;
    pub type Issued = (RosterBody, SealedEnvelope, OpenedEnvelope);
    pub fn addr(n: u8) -> Address {
        Address::new([2, 1, 2, 3, 4, n]).unwrap()
    }
    pub fn inv(b: u8) -> InvitationId {
        InvitationId::new([b; 16])
    }
    pub fn fid(b: u8) -> FleetId {
        FleetId::new([b; 16])
    }
    pub fn dev(s: u8) -> DeviceKeypair {
        DeviceKeypair::from_secret([s; 32])
    }
    pub fn adm(s: u8) -> AdminKeypair {
        AdminKeypair::from_secret([s; 32])
    }
    pub fn sess(a: &AdminKeypair) -> AdminSession {
        AdminSession {
            keypair: a.clone(),
            wrap_key: AdminWrapKey::from_parts([1; 32], [2; 16], KDF_PROFILE_TEST_FAST),
        }
    }
    pub fn body(id: u8, ep: u32, a: &AdminKeypair, h: &[(u8, &str)]) -> RosterBody {
        let id = fid(id);
        let members = h
            .iter()
            .map(|&(n, l)| RosterMember {
                x25519_pk: dev(n).public(),
                address: addr(n),
                label: l.into(),
            })
            .collect();
        RosterBody {
            id,
            epoch: ep,
            prev_hash: [0; 32],
            issued_at: UnixMs(500),
            admin_pk: a.public(),
            admin_keybox: AdminKeybox::wrap("secret", id, a, KDF_PROFILE_TEST_FAST).unwrap(),
            admin_key_chain: Vec::new(),
            members,
        }
    }
    pub fn seal(b: &RosterBody, k: u8, a: &AdminKeypair, op: u8) -> Fleet {
        Fleet::seal(b, &GroupKey::new([k; 32]), a, &dev(op), VecDeque::new()).unwrap()
    }
    pub fn fleet(id: u8, k: u8, ep: u32, a: &AdminKeypair, h: &[(u8, &str)]) -> Fleet {
        seal(&body(id, ep, a, h), k, a, h[0].0)
    }
    pub fn issue(b: RosterBody, k: u8, a: &AdminKeypair, op: u8) -> Issued {
        let raw = seal_envelope(&b, &GroupKey::new([k; 32]), a).unwrap();
        let opened = open_envelope(&raw, &dev(op)).unwrap();
        (b, raw, opened)
    }
    pub fn pake_pair(c1: &[u8], c2: &[u8], ctx: &[u8]) -> (Pake, Pake, Vec<u8>, Vec<u8>) {
        let ((mut inv, offer), (mut join, resp)) =
            (Pake::start(true, c1, ctx), Pake::start(false, c2, ctx));
        assert!(join.finish(&offer) && inv.finish(&resp));
        (inv, join, offer, resp)
    }
    pub fn beacon(sent: UnixMs, rep: u8, sess: u8, seq: u64) -> FleetBeacon {
        FleetBeacon {
            sent,
            reporter: addr(rep),
            session: [sess; 16],
            seq,
            roster: None,
            activity: None,
            pod_state: None,
            challenge: None,
            proofs: Vec::new(),
        }
    }
}
