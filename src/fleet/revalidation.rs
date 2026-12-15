//! A device confirms the other endpoint is in its exact signed roster by returning
//! that endpoint's one-use challenge over a pairwise, directional channel.
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use zeroize::Zeroizing;

use super::envelope::DeviceKeypair;
use super::members::Fleet;
use crate::types::Address;

pub(crate) struct RosterChannel<'a> {
    fleet: &'a Fleet,
    shared: Zeroizing<[u8; 32]>,
    local: Address,
    peer: Address,
}

impl<'a> RosterChannel<'a> {
    pub fn new(
        fleet: &'a Fleet,
        device: &DeviceKeypair,
        local: Address,
        peer: Address,
    ) -> Option<Self> {
        let key =
            |address| fleet.members.iter().find(|m| m.address == address).map(|m| m.x25519_pk);
        let peer_key = key(peer)?;
        if peer == local || key(local)? != device.public() || peer_key == device.public() {
            return None;
        }
        Some(Self { fleet, shared: device.diffie_hellman(peer_key)?, local, peer })
    }

    fn proof_hmac(&self, from: Address, to: Address, challenge: &[u8; 16]) -> Option<Hmac<Sha256>> {
        let info = [
            b"fleetpods-roster-proof-v2".as_slice(),
            &self.fleet.id.bytes(),
            &self.fleet.epoch.to_be_bytes(),
            &self.fleet.envelope_hash(),
            &from.bytes(),
            &to.bytes(),
        ]
        .concat();
        let mut key = Zeroizing::new([0u8; 32]);
        Hkdf::<Sha256>::new(Some(self.fleet.key.as_bytes()), self.shared.as_ref())
            .expand(&info, key.as_mut())
            .ok()?;
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key.as_ref()).ok()?;
        mac.update(challenge);
        Some(mac)
    }

    /// Compute a 16-byte pairwise proof proving `local` holds `fleet`'s exact signed roster
    /// and `local`'s X25519 private key in response to `peer`'s broadcast `challenge` nonce.
    pub fn proof(&self, challenge: &[u8; 16]) -> Option<[u8; 16]> {
        let bytes = self.proof_hmac(self.local, self.peer, challenge)?.finalize().into_bytes();
        let mut out = [0u8; 16];
        out.copy_from_slice(&bytes[..16]);
        Some(out)
    }

    /// Verify a 16-byte pairwise proof from `peer` responding to `local`'s broadcast `challenge`.
    pub fn verify_proof(&self, challenge: &[u8; 16], tag: &[u8; 16]) -> bool {
        self.proof_hmac(self.peer, self.local, challenge)
            .is_some_and(|mac| mac.verify_truncated_left(tag).is_ok())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::fleet::envelope::{
        seal_envelope, AdminKeybox, AdminKeypair, RosterBody, RosterMember,
    };
    use crate::fleet::members::GroupKey;
    use crate::types::{FleetId, UnixMs};

    fn addr(b: u8) -> Address {
        Address::new([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, b]).unwrap()
    }

    fn key(seed: u8) -> DeviceKeypair {
        DeviceKeypair::from_secret([seed; 32])
    }

    fn make_fleet(
        epoch: u32,
        members: Vec<(Address, &str, [u8; 32])>,
        opener: &DeviceKeypair,
    ) -> Fleet {
        let admin = AdminKeypair::from_secret([0x42; 32]);
        let fleet_id = FleetId::new([0x11; 16]);
        let keybox = AdminKeybox::wrap("secret", fleet_id, &admin, 1).unwrap();
        let body = RosterBody {
            fleet_id,
            epoch,
            prev_hash: [0; 32],
            issued_at: UnixMs(1_000),
            admin_pk: admin.public(),
            admin_keybox: keybox,
            admin_key_chain: Vec::new(),
            members: members
                .into_iter()
                .map(|(address, label, x25519_pk)| RosterMember {
                    x25519_pk,
                    address,
                    label: label.to_owned(),
                })
                .collect(),
        };
        let gk = GroupKey::new([0x77; 32]);
        let raw = seal_envelope(&body, &gk, &admin).unwrap();
        let opened = crate::fleet::envelope::open_envelope(raw.as_bytes(), opener).unwrap();
        Fleet::from_opened(opened, VecDeque::new())
    }

    #[test]
    fn pairwise_proof_verifies_and_rejects_forgery_reflection_and_stale_epoch() {
        let ka = key(1);
        let kb = key(2);
        let kc = key(3);
        let fleet = make_fleet(
            1,
            vec![
                (addr(1), "a", ka.public()),
                (addr(2), "b", kb.public()),
                (addr(3), "c", kc.public()),
            ],
            &ka,
        );
        let nonce = [0x99; 16];

        let ch_b_to_a = RosterChannel::new(&fleet, &kb, addr(2), addr(1)).unwrap();
        let ch_a_from_b = RosterChannel::new(&fleet, &ka, addr(1), addr(2)).unwrap();
        let tag = ch_b_to_a.proof(&nonce).unwrap();

        // Legitimate directional verification succeeds.
        assert!(ch_a_from_b.verify_proof(&nonce, &tag));
        // Wrong nonce fails.
        assert!(!ch_a_from_b.verify_proof(&[0x98; 16], &tag));
        // Reflection (B trying to use its own proof as if it came from A) fails.
        assert!(!ch_b_to_a.verify_proof(&nonce, &tag));
        // Forgery by another fleet member C fails.
        let ch_c_to_a = RosterChannel::new(&fleet, &kc, addr(3), addr(1)).unwrap();
        let forged = ch_c_to_a.proof(&nonce).unwrap();
        assert!(!ch_a_from_b.verify_proof(&nonce, &forged));
        // Stale epoch / different roster hash fails.
        let fleet_e2 = make_fleet(
            2,
            vec![
                (addr(1), "a", ka.public()),
                (addr(2), "b", kb.public()),
                (addr(3), "c", kc.public()),
            ],
            &ka,
        );
        let ch_a_e2 = RosterChannel::new(&fleet_e2, &ka, addr(1), addr(2)).unwrap();
        assert!(!ch_a_e2.verify_proof(&nonce, &tag));
    }
}
