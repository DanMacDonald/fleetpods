//! A device confirms the other endpoint is in its exact signed roster by returning
//! that endpoint's one-use challenge over a pairwise, directional channel.
use zeroize::Zeroizing;

use super::crypto::hkdf_aead;
use super::envelope::DeviceKeypair;
use super::members::Fleet;
use crate::types::Address;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Check {
    Challenge = 17,
    Confirmation = 18,
}

pub type SealedCheck = [u8; 12 + 16 + 16]; // AEAD nonce, challenge, tag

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

    fn context(&self, kind: Check, from: Address, to: Address) -> Vec<u8> {
        [
            b"fleetpods-roster-check-v1".as_slice(),
            &[kind as u8],
            &self.fleet.id.bytes(),
            &self.fleet.epoch.to_be_bytes(),
            &self.fleet.envelope_hash(),
            &from.bytes(),
            &to.bytes(),
        ]
        .concat()
    }

    pub fn seal(&self, kind: Check, challenge: &[u8; 16]) -> Option<SealedCheck> {
        let ctx = self.context(kind, self.local, self.peer);
        hkdf_aead(
            Some(self.fleet.key.as_bytes()),
            self.shared.as_ref(),
            &ctx,
            &ctx,
            true,
            challenge,
        )?
        .try_into()
        .ok()
    }

    pub fn open(&self, kind: Check, sealed: &SealedCheck) -> Option<[u8; 16]> {
        let ctx = self.context(kind, self.peer, self.local);
        hkdf_aead(Some(self.fleet.key.as_bytes()), self.shared.as_ref(), &ctx, &ctx, false, sealed)?
            .try_into()
            .ok()
    }
}
