use std::fmt;
use std::ops::Deref;

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use hkdf::Hkdf;
use hmac::{digest::CtOutput, Hmac, Mac};
use rand::rngs::OsRng;
use rand::RngCore;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::types::{Address, FleetId, InvitationId, UnixMs};

/// Zeroizing secret text whose `Debug` output is always redacted.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretText(Zeroizing<String>);

impl SecretText {
    pub fn new(text: String) -> Self {
        Self(Zeroizing::new(text))
    }
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Deref for SecretText {
    type Target = str;
    fn deref(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Debug for SecretText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

/// Zeroizing secret bytes whose `Debug` output is always redacted.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretBytes(Zeroizing<Vec<u8>>);

impl SecretBytes {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(Zeroizing::new(bytes))
    }
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_slice()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Deref for SecretBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

impl fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

/// An X25519 public key whose possession was proven under an active PAKE session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthenticatedPeerKey([u8; 32]);

impl AuthenticatedPeerKey {
    pub fn as_bytes(self) -> [u8; 32] {
        self.0
    }
}

/// Authenticated acknowledgement for a signed roster sync epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RosterAckProof {
    pub epoch: u32,
    pub hash_prefix: [u8; 8],
    pub mac: [u8; 8],
}

impl RosterAckProof {
    pub fn sign(
        fleet_id: FleetId,
        fleet_key: &[u8; 32],
        epoch: u32,
        envelope_hash: &[u8; 32],
    ) -> Self {
        let mut hash_prefix = [0u8; 8];
        hash_prefix.copy_from_slice(&envelope_hash[..8]);
        let mac = roster_ack_mac(fleet_id.bytes(), fleet_key, epoch, &hash_prefix);
        Self { epoch, hash_prefix, mac }
    }
    pub fn verify(
        &self,
        fleet_id: FleetId,
        fleet_key: &[u8; 32],
        current_epoch: u32,
        current_hash: &[u8; 32],
    ) -> bool {
        self.epoch == current_epoch
            && self.hash_prefix == current_hash[..8]
            && verify_roster_ack_mac(
                fleet_id.bytes(),
                fleet_key,
                self.epoch,
                &self.hash_prefix,
                &self.mac,
            )
    }
}

pub const FLEET_SERVICE_UUID: &str = "bf3f771e-2938-4a3e-b227-746d5d706f64";
pub const ENROLLMENT_CONTEXT: &str = "omnipods-fleet-v1";
pub const KEYRING_SCHEMA: &str = "io.github.danmacdonald.omnipods.Pairing";
pub const KEYRING_APP: &str = "omnipods";
pub const PRESENCE_DOMAIN: &[u8] = b"omnipods-presence-v1";
pub const ROSTER_DOMAIN: &[u8] = b"omnipods-roster-v1";
pub const ROUTE_DOMAIN: &[u8] = b"omnipods-routing-v1";

pub fn enrollment_context(
    id: InvitationId,
    initiator: bool,
    local: Address,
    peer: Address,
    local_name: &str,
    peer_name: &str,
    attempt: u8,
) -> Vec<u8> {
    let (ia, ja, iname, jname) = if initiator {
        (local, peer, local_name, peer_name)
    } else {
        (peer, local, peer_name, local_name)
    };
    let mut items = vec![
        json!(ENROLLMENT_CONTEXT),
        json!(id.hex()),
        json!(ia.display()),
        json!(ja.display()),
        json!(iname),
        json!(jname),
    ];
    if attempt > 0 {
        items.push(json!(attempt));
    }
    serde_json::to_vec(&Value::Array(items)).unwrap_or_default()
}

enum PakeState {
    Pending(Spake2<Ed25519Group>),
    Ready(Zeroizing<[u8; 32]>),
    Failed,
}

pub struct Pake {
    state: PakeState,
    context: Vec<u8>,
    initiator: bool,
}

// Only these single-purpose proofs outlive the pairing session key.
pub(crate) struct Dismissal {
    pub local: [u8; 32],
    peer: CtOutput<Hmac<Sha256>>,
    pub sealed_done: Option<Vec<u8>>,
}

impl Dismissal {
    pub fn accepts(&self, proof: [u8; 32]) -> bool {
        self.peer == CtOutput::new(proof.into())
    }
}

impl Pake {
    pub fn start(initiator: bool, code: &[u8], context: &[u8]) -> (Self, Vec<u8>) {
        let id = |r: &[u8]| [ENROLLMENT_CONTEXT.as_bytes(), b"/", r, b"/", context].concat();
        let (inv, join) = (id(b"inviter"), id(b"joiner"));
        let (inviter, joiner, pw) =
            (Identity::new(&inv), Identity::new(&join), Password::new(code));
        let (pending, message) = if initiator {
            Spake2::start_a(&pw, &inviter, &joiner)
        } else {
            Spake2::start_b(&pw, &inviter, &joiner)
        };
        (Self { state: PakeState::Pending(pending), context: context.to_vec(), initiator }, message)
    }
    pub fn finish(&mut self, message: &[u8]) -> bool {
        let PakeState::Pending(pending) = std::mem::replace(&mut self.state, PakeState::Failed)
        else {
            return false;
        };
        let Ok(shared) = pending.finish(message) else { return false };
        let shared = Zeroizing::new(shared);
        let label = [ENROLLMENT_CONTEXT.as_bytes(), b"/session"].concat();
        let mut key = Zeroizing::new([0u8; 32]);
        if Hkdf::<Sha256>::new(Some(&self.context), &shared).expand(&label, key.as_mut()).is_err() {
            return false;
        }
        self.state = PakeState::Ready(key);
        true
    }
    pub fn is_ready(&self) -> bool {
        matches!(self.state, PakeState::Ready(_))
    }
    fn key(&self) -> Option<&[u8; 32]> {
        match &self.state {
            PakeState::Ready(key) => Some(key),
            _ => None,
        }
    }
    pub fn confirm_response(&self, x25519_pk: &[u8; 32]) -> Option<[u8; 16]> {
        let mut mac = self.mac(self.initiator)?;
        mac.update(b"/pk/");
        mac.update(x25519_pk);
        let bytes = mac.finalize().into_bytes();
        let mut out = [0u8; 16];
        out.copy_from_slice(&bytes[..16]);
        Some(out)
    }
    pub fn verify_response_key(
        &self,
        raw_x25519_pk: [u8; 32],
        tag: &[u8; 16],
    ) -> Option<AuthenticatedPeerKey> {
        if raw_x25519_pk == [0u8; 32] {
            return None;
        }
        let mut mac = self.mac(!self.initiator)?;
        mac.update(b"/pk/");
        mac.update(&raw_x25519_pk);
        mac.verify_truncated_left(tag).ok()?;
        Some(AuthenticatedPeerKey(raw_x25519_pk))
    }
    pub fn grant_tag(&self, envelope: &[u8]) -> Option<[u8; 16]> {
        let mut mac = self.mac(self.initiator)?;
        mac.update(b"/grant/");
        mac.update(&Sha256::digest(envelope));
        let bytes = mac.finalize().into_bytes();
        let mut out = [0u8; 16];
        out.copy_from_slice(&bytes[..16]);
        Some(out)
    }
    pub fn verify_grant_tag(&self, envelope: &[u8], tag: &[u8; 16]) -> bool {
        let Some(mut mac) = self.mac(!self.initiator) else { return false };
        mac.update(b"/grant/");
        mac.update(&Sha256::digest(envelope));
        mac.verify_truncated_left(tag).is_ok()
    }
    pub(super) fn dismissal(&self) -> Option<Dismissal> {
        let proof = |initiator| {
            let mut mac = self.mac(initiator)?;
            mac.update(b"/dismiss");
            Some(mac.finalize())
        };
        Some(Dismissal {
            local: proof(self.initiator)?.into_bytes().into(),
            peer: proof(!self.initiator)?,
            sealed_done: if self.initiator { None } else { Some(self.seal(b"done")?) },
        })
    }
    fn mac(&self, initiator: bool) -> Option<Hmac<Sha256>> {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(self.key()?).ok()?;
        mac.update(if initiator { b"inviter-confirm" } else { b"joiner-confirm" });
        mac.update(&self.context);
        Some(mac)
    }
    pub fn seal(&self, clear: &[u8]) -> Option<Vec<u8>> {
        self.crypt(true, clear)
    }
    pub fn open(&self, sealed: &[u8]) -> Option<Vec<u8>> {
        self.crypt(false, sealed)
    }
    fn crypt(&self, encrypt: bool, input: &[u8]) -> Option<Vec<u8>> {
        let label: &[u8] = if encrypt == self.initiator { b"inviter-data" } else { b"joiner-data" };
        hkdf_aead(None, self.key()?, label, &self.context, encrypt, input)
    }
}

#[derive(Zeroize, ZeroizeOnDrop)]
pub struct FleetKeys {
    pub id: [u8; 16],
    pub key: [u8; 32],
}

impl FleetKeys {
    pub fn seal(&self, version: u8, domain: &[u8], body: &[u8]) -> Option<Vec<u8>> {
        let ctx = [domain, &[version], self.id.as_slice()].concat();
        Some(
            [&[version][..], &hkdf_aead(Some(&self.id), &self.key, &ctx, &ctx, true, body)?]
                .concat(),
        )
    }
    pub fn open(&self, version: u8, domain: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
        let ctx = [domain, &[version], self.id.as_slice()].concat();
        hkdf_aead(Some(&self.id), &self.key, &ctx, &ctx, false, sealed)
    }
    pub fn open_fixed(
        &self,
        version: u8,
        body_len: usize,
        domain: &[u8],
        packet: &[u8],
    ) -> Option<Vec<u8>> {
        if packet.len() != body_len + 29 || packet.first() != Some(&version) {
            return None;
        }
        self.open(version, domain, &packet[1..]).filter(|b| b.len() == body_len)
    }
}

pub fn cap_oldest<K: Ord + Copy, V, T: Ord>(
    map: &mut std::collections::BTreeMap<K, V>,
    limit: usize,
    key: impl Fn(&V) -> T,
) {
    while map.len() > limit {
        let Some(oldest) = map.iter().min_by_key(|(_, v)| key(v)).map(|(&k, _)| k) else { break };
        map.remove(&oldest);
    }
}

pub struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self(bytes)
    }
    pub fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, tail) = self.0.split_first_chunk::<N>()?;
        self.0 = tail;
        Some(*head)
    }
    pub fn u8(&mut self) -> Option<u8> {
        Some(self.take::<1>()?[0])
    }
    pub fn u64(&mut self) -> Option<u64> {
        Some(u64::from_be_bytes(self.take::<8>()?))
    }
    pub fn unix(&mut self) -> Option<UnixMs> {
        Some(UnixMs(self.u64()?))
    }
    pub fn addr(&mut self) -> Option<Address> {
        Address::new(self.take::<6>()?)
    }
    pub fn opt_addr(&mut self) -> Option<Option<Address>> {
        let bytes = self.take::<6>()?;
        Some(if bytes == [0; 6] { None } else { Some(Address::new(bytes)?) })
    }
    pub fn take_slice(&mut self, len: usize) -> Option<&'a [u8]> {
        if self.0.len() < len {
            return None;
        }
        let (head, tail) = self.0.split_at(len);
        self.0 = tail;
        Some(head)
    }
    pub fn rest(self) -> &'a [u8] {
        self.0
    }
}

pub fn fresh_within(sent: UnixMs, now: UnixMs, skew_ms: u64, ttl_ms: u64, inclusive: bool) -> bool {
    sent.0 != 0
        && sent.0 <= now.0.saturating_add(skew_ms)
        && if inclusive {
            sent.0.saturating_add(ttl_ms) >= now.0
        } else {
            sent.0.saturating_add(ttl_ms) > now.0
        }
}

fn hkdf_aead(
    salt: Option<&[u8]>,
    ikm: &[u8],
    info: &[u8],
    aad: &[u8],
    encrypt: bool,
    input: &[u8],
) -> Option<Vec<u8>> {
    let mut key = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(salt, ikm).expand(info, key.as_mut()).ok()?;
    let cipher = ChaCha20Poly1305::new_from_slice(key.as_ref()).ok()?;
    if encrypt {
        let mut nonce = [0u8; 12];
        OsRng.fill_bytes(&mut nonce);
        let body = cipher.encrypt(Nonce::from_slice(&nonce), Payload { msg: input, aad }).ok()?;
        Some([nonce.as_slice(), &body].concat())
    } else {
        let (nonce, body) = input.split_first_chunk::<12>()?;
        if body.len() < 16 {
            return None;
        }
        cipher.decrypt(Nonce::from_slice(nonce), Payload { msg: body, aad }).ok()
    }
}

fn roster_ack_hmac(
    fleet_id: [u8; 16],
    fleet_key: &[u8; 32],
    epoch: u32,
    hash_prefix: &[u8; 8],
) -> Hmac<Sha256> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(fleet_key).expect("32-byte HMAC key");
    mac.update(b"fleetpods-roster-ack-v1");
    mac.update(&fleet_id);
    mac.update(&epoch.to_be_bytes());
    mac.update(hash_prefix);
    mac
}

pub fn roster_ack_mac(
    fleet_id: [u8; 16],
    fleet_key: &[u8; 32],
    epoch: u32,
    hash_prefix: &[u8; 8],
) -> [u8; 8] {
    let bytes = roster_ack_hmac(fleet_id, fleet_key, epoch, hash_prefix).finalize().into_bytes();
    let mut out = [0u8; 8];
    out.copy_from_slice(&bytes[..8]);
    out
}

pub fn verify_roster_ack_mac(
    fleet_id: [u8; 16],
    fleet_key: &[u8; 32],
    epoch: u32,
    hash_prefix: &[u8; 8],
    tag: &[u8; 8],
) -> bool {
    roster_ack_hmac(fleet_id, fleet_key, epoch, hash_prefix).verify_truncated_left(tag).is_ok()
}

fn upgrade_hello_hmac(
    secret: &[u8; 32],
    id: InvitationId,
    source: Address,
    target: Address,
    name: &str,
) -> Hmac<Sha256> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(secret).expect("32-byte HMAC key");
    mac.update(b"fleetpods-v1-hello-v1");
    mac.update(&id.bytes());
    mac.update(&source.bytes());
    mac.update(&target.bytes());
    mac.update(name.as_bytes());
    mac
}

pub fn upgrade_hello_mac(
    secret: &[u8; 32],
    id: InvitationId,
    source: Address,
    target: Address,
    name: &str,
) -> [u8; 16] {
    let bytes = upgrade_hello_hmac(secret, id, source, target, name).finalize().into_bytes();
    let mut out = [0u8; 16];
    out.copy_from_slice(&bytes[..16]);
    out
}

pub fn verify_upgrade_hello_mac(
    secret: &[u8; 32],
    id: InvitationId,
    source: Address,
    target: Address,
    name: &str,
    tag: &[u8; 16],
) -> bool {
    upgrade_hello_hmac(secret, id, source, target, name).verify_truncated_left(tag).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_roles_bind_the_same_context_and_spake2_rejects_wrong_code() {
        let id = InvitationId::new([1; 16]);
        let (gram, xps) = (
            Address::parse("11:22:33:44:55:66").unwrap(),
            Address::parse("AA:BB:CC:DD:EE:FF").unwrap(),
        );
        let from_inviter = enrollment_context(id, true, gram, xps, "gram", "xps", 0);
        assert_eq!(from_inviter, enrollment_context(id, false, xps, gram, "xps", "gram", 0));
        let text = String::from_utf8(from_inviter.clone()).unwrap();
        assert!(text.starts_with(&format!("[\"{ENROLLMENT_CONTEXT}\"")) && !text.contains(' '));
        assert!(String::from_utf8(enrollment_context(id, true, gram, xps, "gram", "xps", 2))
            .unwrap()
            .ends_with(",2]"));

        let pk = [0x42; 32];
        let (mut inv, offer) = Pake::start(true, b"012345", &from_inviter);
        let (mut join, resp) = Pake::start(false, b"012345", &from_inviter);
        assert!(join.finish(&offer) && inv.finish(&resp));
        let tag = join.confirm_response(&pk).unwrap();
        assert_eq!(inv.verify_response_key(pk, &tag).map(AuthenticatedPeerKey::as_bytes), Some(pk));
        assert!(inv.verify_response_key([0; 32], &tag).is_none());

        let (mut inv, offer) = Pake::start(true, b"012345", &from_inviter);
        let (mut join, resp) = Pake::start(false, b"999999", &from_inviter);
        assert!(join.finish(&offer) && inv.finish(&resp));
        let bad_tag = join.confirm_response(&pk).unwrap();
        assert!(inv.verify_response_key(pk, &bad_tag).is_none());
    }

    #[test]
    fn fleet_keys_bind_version_byte_into_aead() {
        let keys = FleetKeys { id: [7; 16], key: [0x42; 32] };
        let packet = keys.seal(3, PRESENCE_DOMAIN, b"payload").unwrap();
        assert_eq!(keys.open(3, PRESENCE_DOMAIN, &packet[1..]).as_deref(), Some(&b"payload"[..]));
        assert!(keys.open(4, PRESENCE_DOMAIN, &packet[1..]).is_none());
    }
}
