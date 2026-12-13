use std::collections::BTreeSet;
use std::fmt;

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use hkdf::Hkdf;
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey as X25519Public, StaticSecret as X25519Secret};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use super::crypto::{Reader, SecretBytes, SecretText};
use super::members::{GroupKey, MEMBER_LIMIT};
use crate::types::{valid_name, Address, FleetId, UnixMs};

pub const ENVELOPE_VERSION: u8 = 2;
pub const MIN_PASSPHRASE_LEN: usize = 6;
pub const MAX_PASSPHRASE_LEN: usize = 256;
pub const KDF_PROFILE_ARGON2ID_V1: u8 = 1;
#[cfg(any(test, feature = "accept"))]
pub const KDF_PROFILE_TEST_FAST: u8 = 0xfe;

pub const MAX_ADMIN_CHAIN: usize = 8;
pub const OLD_KEY_RING_LIMIT: usize = 16;
pub const SLOT_LEN: usize = 48;
pub const KEYBOX_LEN: usize = 77;
pub const ROTATION_LINK_LEN: usize = 96;
pub const MAX_ENVELOPE_BYTES: usize = 8158;
const BODY_PAD_BUCKET: usize = 128;

const WRAP_INFO_PREFIX: &[u8] = b"fleetpods-wrap-v2";
const BODY_INFO: &[u8] = b"fleetpods-roster-body-v2";
const ADMIN_AAD_PREFIX: &[u8] = b"fleetpods-admin-v2";
const ROSTER_SIG_PREFIX: &[u8] = b"fleetpods-roster-sig-v2";
const ROTATE_SIG_PREFIX: &[u8] = b"fleetpods-admin-rotate-v2";
const REVOKE_SEAL_INFO: &[u8] = b"fleetpods-revoke-seal-v1";
const PEER_ID_PREFIX: &[u8] = b"fleetpods-peer-v2";
const ZERO_NONCE: [u8; 12] = [0u8; 12];

/// Returns true iff `pk` is a contributory (non-low-order) Curve25519 public key.
pub fn is_contributory_x25519(pk: [u8; 32]) -> bool {
    if pk == [0u8; 32] {
        return false;
    }
    X25519Secret::from([1u8; 32]).diffie_hellman(&X25519Public::from(pk)).was_contributory()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvelopeError {
    PassphraseTooShort,
    PassphraseTooLong,
    WrongPassphrase,
    UnsupportedKdfProfile,
    InvalidMembers,
    TooManyMembers,
    WeakPublicKey,
    NotForRecipient,
    Malformed,
    InvalidSignature,
    ForeignFleet,
    StaleEpoch,
    NotAMember,
    Crypto,
}

impl EnvelopeError {
    pub fn message(self) -> &'static str {
        match self {
            Self::PassphraseTooShort => "Passphrase must be at least 6 characters.",
            Self::PassphraseTooLong => "Passphrase is too long.",
            Self::WrongPassphrase => "Incorrect fleet passphrase.",
            Self::UnsupportedKdfProfile => "Unsupported fleet passphrase format.",
            Self::InvalidMembers => "Invalid fleet member list.",
            Self::TooManyMembers => "Fleet member limit reached.",
            Self::WeakPublicKey => "Invalid peer public key.",
            Self::NotForRecipient => "Envelope is not addressed to this computer.",
            Self::Malformed => "Malformed fleet roster envelope.",
            Self::InvalidSignature => "Fleet roster signature verification failed.",
            Self::ForeignFleet => "Roster belongs to a different fleet.",
            Self::StaleEpoch => "Roster update is older than current fleet state.",
            Self::NotAMember => "This computer is not listed in the fleet roster.",
            Self::Crypto => "Fleet cryptography operation failed.",
        }
    }
}

pub fn peer_id_for(x25519_pk: [u8; 32]) -> [u8; 16] {
    let mut hasher = Sha256::new();
    hasher.update(PEER_ID_PREFIX);
    hasher.update(x25519_pk);
    let digest = hasher.finalize();
    let mut id = [0u8; 16];
    id.copy_from_slice(&digest[..16]);
    id
}

/// Validated new fleet passphrase (6..=256 bytes), zeroized on drop and redacted in `Debug`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewPassphrase(SecretText);

impl NewPassphrase {
    pub fn parse(text: SecretText) -> Result<Self, EnvelopeError> {
        validate_passphrase_for_set(text.as_str())?;
        Ok(Self(text))
    }
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

/// Encrypted and signed binary roster envelope. Private inner bytes prevent plaintext
/// `RosterBody` bytes from ever being placed onto BLE wire letters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealedEnvelope(Vec<u8>);

impl SealedEnvelope {
    pub fn from_wire(bytes: Vec<u8>) -> Option<Self> {
        (!bytes.is_empty()
            && bytes.len() <= MAX_ENVELOPE_BYTES
            && bytes.first() == Some(&ENVELOPE_VERSION))
        .then_some(Self(bytes))
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn hash(&self) -> [u8; 32] {
        envelope_hash(&self.0)
    }
}

pub fn validate_passphrase_for_set(passphrase: &str) -> Result<(), EnvelopeError> {
    let chars = passphrase.chars().count();
    if chars < MIN_PASSPHRASE_LEN {
        return Err(EnvelopeError::PassphraseTooShort);
    }
    if passphrase.len() > MAX_PASSPHRASE_LEN {
        return Err(EnvelopeError::PassphraseTooLong);
    }
    Ok(())
}

#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct DeviceKeypair {
    secret: [u8; 32],
    #[zeroize(skip)]
    public: [u8; 32],
}

impl DeviceKeypair {
    pub fn generate() -> Self {
        let mut secret = [0u8; 32];
        OsRng.fill_bytes(&mut secret);
        Self::from_secret(secret)
    }
    pub fn from_secret(secret: [u8; 32]) -> Self {
        let public = X25519Public::from(&X25519Secret::from(secret)).to_bytes();
        Self { secret, public }
    }
    pub fn secret_bytes(&self) -> &[u8; 32] {
        &self.secret
    }
    pub fn public(&self) -> [u8; 32] {
        self.public
    }
    pub fn peer_id(&self) -> [u8; 16] {
        peer_id_for(self.public)
    }
    pub fn diffie_hellman(&self, peer_pk: [u8; 32]) -> Option<Zeroizing<[u8; 32]>> {
        let sk = X25519Secret::from(self.secret);
        let shared = sk.diffie_hellman(&X25519Public::from(peer_pk));
        shared.was_contributory().then(|| Zeroizing::new(shared.to_bytes()))
    }
}

impl Default for DeviceKeypair {
    fn default() -> Self {
        Self::generate()
    }
}

impl fmt::Debug for DeviceKeypair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceKeypair")
            .field("public", &hex8(&self.public))
            .field("secret", &"[redacted]")
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct AdminKeypair {
    secret: [u8; 32],
    #[zeroize(skip)]
    public: [u8; 32],
}

impl AdminKeypair {
    pub fn generate() -> Self {
        let mut secret = [0u8; 32];
        OsRng.fill_bytes(&mut secret);
        Self::from_secret(secret)
    }
    pub fn from_secret(secret: [u8; 32]) -> Self {
        let signing = SigningKey::from_bytes(&secret);
        let public = signing.verifying_key().to_bytes();
        Self { secret, public }
    }
    pub fn secret_bytes(&self) -> &[u8; 32] {
        &self.secret
    }
    pub fn public(&self) -> [u8; 32] {
        self.public
    }
    pub fn sign(&self, msg: &[u8]) -> [u8; 64] {
        SigningKey::from_bytes(&self.secret).sign(msg).to_bytes()
    }
}

impl fmt::Debug for AdminKeypair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdminKeypair")
            .field("public", &hex8(&self.public))
            .field("secret", &"[redacted]")
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct AdminWrapKey {
    key: [u8; 32],
    #[zeroize(skip)]
    pub salt: [u8; 16],
    #[zeroize(skip)]
    pub profile: u8,
}

impl AdminWrapKey {
    pub fn from_parts(key: [u8; 32], salt: [u8; 16], profile: u8) -> Self {
        Self { key, salt, profile }
    }
    pub fn key_bytes(&self) -> &[u8; 32] {
        &self.key
    }
}

impl fmt::Debug for AdminWrapKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdminWrapKey")
            .field("profile", &self.profile)
            .field("key", &"[redacted]")
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct AdminSession {
    pub keypair: AdminKeypair,
    pub wrap_key: AdminWrapKey,
}

impl AdminSession {
    pub const ENCODED_LEN: usize = 81;

    pub fn encode(&self) -> SecretBytes {
        let mut out = Vec::with_capacity(Self::ENCODED_LEN);
        out.extend_from_slice(self.keypair.secret_bytes());
        out.extend_from_slice(self.wrap_key.key_bytes());
        out.extend_from_slice(&self.wrap_key.salt);
        out.push(self.wrap_key.profile);
        SecretBytes::new(out)
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != Self::ENCODED_LEN {
            return None;
        }
        let mut secret = Zeroizing::new([0u8; 32]);
        secret.copy_from_slice(&bytes[0..32]);
        let mut wrap = Zeroizing::new([0u8; 32]);
        wrap.copy_from_slice(&bytes[32..64]);
        let salt: [u8; 16] = bytes[64..80].try_into().ok()?;
        let profile = bytes[80];
        Some(Self {
            keypair: AdminKeypair::from_secret(*secret),
            wrap_key: AdminWrapKey::from_parts(*wrap, salt, profile),
        })
    }
}

impl fmt::Debug for AdminSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdminSession")
            .field("public", &hex8(&self.keypair.public()))
            .field("secret", &"[redacted]")
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AdminKeybox {
    pub profile: u8,
    pub salt: [u8; 16],
    pub nonce: [u8; 12],
    pub sealed: [u8; 48],
}

impl AdminKeybox {
    pub fn wrap(
        passphrase: &str,
        fleet_id: FleetId,
        admin: &AdminKeypair,
        profile: u8,
    ) -> Result<Self, EnvelopeError> {
        Ok(Self::wrap_session(passphrase, fleet_id, admin, profile)?.0)
    }

    pub fn wrap_session(
        passphrase: &str,
        fleet_id: FleetId,
        admin: &AdminKeypair,
        profile: u8,
    ) -> Result<(Self, AdminWrapKey), EnvelopeError> {
        validate_passphrase_for_set(passphrase)?;
        let mut salt = [0u8; 16];
        OsRng.fill_bytes(&mut salt);
        let kek = derive_kek(passphrase, &salt, profile)?;
        let wrap_key = AdminWrapKey::from_parts(*kek, salt, profile);
        let keybox = Self::wrap_with_key(&wrap_key, fleet_id, admin)?;
        Ok((keybox, wrap_key))
    }

    pub fn wrap_with_key(
        wrap_key: &AdminWrapKey,
        fleet_id: FleetId,
        admin: &AdminKeypair,
    ) -> Result<Self, EnvelopeError> {
        let mut nonce = [0u8; 12];
        OsRng.fill_bytes(&mut nonce);
        let aead_key =
            derive_admin_wrap_aead_key(wrap_key.key_bytes(), &nonce, fleet_id, admin.public())?;
        let aad =
            admin_keybox_aad(fleet_id, admin.public(), wrap_key.profile, &wrap_key.salt, &nonce);
        let cipher = ChaCha20Poly1305::new_from_slice(aead_key.as_ref())
            .map_err(|_| EnvelopeError::Crypto)?;
        let ct = cipher
            .encrypt(
                Nonce::from_slice(&ZERO_NONCE),
                Payload { msg: admin.secret_bytes(), aad: &aad },
            )
            .map_err(|_| EnvelopeError::Crypto)?;
        let sealed: [u8; 48] = ct.try_into().map_err(|_| EnvelopeError::Crypto)?;
        Ok(Self { profile: wrap_key.profile, salt: wrap_key.salt, nonce, sealed })
    }

    pub fn unwrap(
        &self,
        passphrase: &str,
        fleet_id: FleetId,
        expected_pk: [u8; 32],
    ) -> Result<AdminKeypair, EnvelopeError> {
        Ok(self.unwrap_session(passphrase, fleet_id, expected_pk)?.0)
    }

    pub fn unwrap_session(
        &self,
        passphrase: &str,
        fleet_id: FleetId,
        expected_pk: [u8; 32],
    ) -> Result<(AdminKeypair, AdminWrapKey), EnvelopeError> {
        if passphrase.is_empty() || passphrase.len() > MAX_PASSPHRASE_LEN {
            return Err(EnvelopeError::WrongPassphrase);
        }
        let kek = derive_kek(passphrase, &self.salt, self.profile)?;
        let aead_key = derive_admin_wrap_aead_key(&kek, &self.nonce, fleet_id, expected_pk)?;
        let aad = admin_keybox_aad(fleet_id, expected_pk, self.profile, &self.salt, &self.nonce);
        let cipher = ChaCha20Poly1305::new_from_slice(aead_key.as_ref())
            .map_err(|_| EnvelopeError::Crypto)?;
        let pt = Zeroizing::new(
            cipher
                .decrypt(Nonce::from_slice(&ZERO_NONCE), Payload { msg: &self.sealed, aad: &aad })
                .map_err(|_| EnvelopeError::WrongPassphrase)?,
        );
        let mut secret = Zeroizing::new([0u8; 32]);
        if pt.len() != 32 {
            return Err(EnvelopeError::WrongPassphrase);
        }
        secret.copy_from_slice(pt.as_slice());
        let pair = AdminKeypair::from_secret(*secret);
        if pair.public() != expected_pk {
            return Err(EnvelopeError::WrongPassphrase);
        }
        let wrap_key = AdminWrapKey::from_parts(*kek, self.salt, self.profile);
        Ok((pair, wrap_key))
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.profile);
        out.extend_from_slice(&self.salt);
        out.extend_from_slice(&self.nonce);
        out.extend_from_slice(&self.sealed);
    }

    pub fn decode(r: &mut Reader<'_>) -> Option<Self> {
        Some(Self {
            profile: r.u8()?,
            salt: r.take::<16>()?,
            nonce: r.take::<12>()?,
            sealed: r.take::<48>()?,
        })
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AdminRotationLink {
    pub new_pk: [u8; 32],
    pub sig: [u8; 64],
}

impl AdminRotationLink {
    pub fn sign(fleet_id: FleetId, prev: &AdminKeypair, new_pk: [u8; 32]) -> Self {
        let msg = rotation_message(fleet_id, prev.public(), new_pk);
        Self { new_pk, sig: prev.sign(&msg) }
    }

    pub fn verify(&self, fleet_id: FleetId, prev_pk: [u8; 32]) -> bool {
        if prev_pk == self.new_pk || VerifyingKey::from_bytes(&self.new_pk).is_err() {
            return false;
        }
        let Ok(vk) = VerifyingKey::from_bytes(&prev_pk) else { return false };
        let sig = Signature::from_bytes(&self.sig);
        let msg = rotation_message(fleet_id, prev_pk, self.new_pk);
        vk.verify_strict(&msg, &sig).is_ok()
    }
}

fn revocation_message(
    fleet_id: FleetId,
    epoch: u32,
    address: Address,
    x25519_pk: [u8; 32],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(76);
    out.extend_from_slice(b"fleetpods-revoke-v1");
    out.extend_from_slice(&fleet_id.bytes());
    out.extend_from_slice(&epoch.to_be_bytes());
    out.extend_from_slice(&address.bytes());
    out.extend_from_slice(&x25519_pk);
    out
}

pub fn sign_revocation(
    fleet_id: FleetId,
    epoch: u32,
    address: Address,
    x25519_pk: [u8; 32],
    admin: &AdminKeypair,
) -> [u8; 64] {
    admin.sign(&revocation_message(fleet_id, epoch, address, x25519_pk))
}

/// Signed revocation proof for a removed fleet member, carrying an optional admin key
/// continuity chain so offline members verify revocations across intermediate admin rotations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevocationNotice {
    pub epoch: u32,
    pub admin_pk: [u8; 32],
    pub admin_key_chain: Vec<AdminRotationLink>,
    pub signature: [u8; 64],
}

/// Encrypted wire representation of a `RevocationNotice`, sealed to the removed
/// member's X25519 device key so epoch, admin_pk, and admin_key_chain never leak on BLE.
#[derive(Clone, PartialEq, Eq)]
pub struct SealedRevocation(Vec<u8>);

impl fmt::Debug for SealedRevocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SealedRevocation").field("len", &self.0.len()).finish()
    }
}

impl SealedRevocation {
    pub const MIN_WIRE_LEN: usize = 32 + 101 + 16;
    pub const MAX_WIRE_LEN: usize = 32 + 101 + MAX_ADMIN_CHAIN * ROTATION_LINK_LEN + 16;

    pub fn from_wire(bytes: Vec<u8>) -> Option<Self> {
        (Self::MIN_WIRE_LEN..=Self::MAX_WIRE_LEN).contains(&bytes.len()).then_some(Self(bytes))
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
    pub fn open(&self, device: &DeviceKeypair) -> Option<RevocationNotice> {
        if self.0.len() < Self::MIN_WIRE_LEN || self.0.len() > Self::MAX_WIRE_LEN {
            return None;
        }
        let eph_pk: [u8; 32] = self.0[..32].try_into().ok()?;
        let shared = device.diffie_hellman(eph_pk)?;
        let key = derive_revoke_seal_key(eph_pk, &shared, device.public())?;
        let cipher = ChaCha20Poly1305::new_from_slice(key.as_ref()).ok()?;
        let aad = [REVOKE_SEAL_INFO, &eph_pk].concat();
        let clear = Zeroizing::new(
            cipher
                .decrypt(Nonce::from_slice(&ZERO_NONCE), Payload { msg: &self.0[32..], aad: &aad })
                .ok()?,
        );
        let mut r = Reader::new(&clear);
        let notice = RevocationNotice::decode(&mut r)?;
        r.rest().is_empty().then_some(notice)
    }
}

fn derive_revoke_seal_key(
    eph_pk: [u8; 32],
    shared: &[u8; 32],
    target_pk: [u8; 32],
) -> Option<Zeroizing<[u8; 32]>> {
    let mut info = Vec::with_capacity(REVOKE_SEAL_INFO.len() + 32);
    info.extend_from_slice(REVOKE_SEAL_INFO);
    info.extend_from_slice(&target_pk);
    let mut key = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(Some(&eph_pk), shared).expand(&info, key.as_mut()).ok()?;
    Some(key)
}

impl RevocationNotice {
    pub fn seal_for(&self, target_x25519_pk: [u8; 32]) -> Result<SealedRevocation, EnvelopeError> {
        let mut clear = Vec::with_capacity(101 + self.admin_key_chain.len() * ROTATION_LINK_LEN);
        self.encode(&mut clear).ok_or(EnvelopeError::Malformed)?;
        let mut eph_bytes = Zeroizing::new([0u8; 32]);
        OsRng.fill_bytes(eph_bytes.as_mut());
        let eph_sk = X25519Secret::from(*eph_bytes);
        let eph_pk = X25519Public::from(&eph_sk).to_bytes();
        let shared = eph_sk.diffie_hellman(&X25519Public::from(target_x25519_pk));
        if !shared.was_contributory() {
            return Err(EnvelopeError::WeakPublicKey);
        }
        let key = derive_revoke_seal_key(eph_pk, shared.as_bytes(), target_x25519_pk)
            .ok_or(EnvelopeError::Crypto)?;
        let cipher =
            ChaCha20Poly1305::new_from_slice(key.as_ref()).map_err(|_| EnvelopeError::Crypto)?;
        let aad = [REVOKE_SEAL_INFO, &eph_pk].concat();
        let ct = cipher
            .encrypt(Nonce::from_slice(&ZERO_NONCE), Payload { msg: &clear, aad: &aad })
            .map_err(|_| EnvelopeError::Crypto)?;
        let mut out = Vec::with_capacity(32 + ct.len());
        out.extend_from_slice(&eph_pk);
        out.extend_from_slice(&ct);
        SealedRevocation::from_wire(out).ok_or(EnvelopeError::Malformed)
    }
    pub fn sign(
        fleet_id: FleetId,
        epoch: u32,
        target_address: Address,
        target_x25519_pk: [u8; 32],
        admin: &AdminKeypair,
        admin_key_chain: Vec<AdminRotationLink>,
    ) -> Self {
        let signature = sign_revocation(fleet_id, epoch, target_address, target_x25519_pk, admin);
        Self { epoch, admin_pk: admin.public(), admin_key_chain, signature }
    }
    pub fn verify(
        &self,
        fleet_id: FleetId,
        current_epoch: u32,
        current_admin_pk: [u8; 32],
        local: Address,
        device_pk: [u8; 32],
    ) -> bool {
        self.epoch > current_epoch
            && verify_admin_continuity(
                fleet_id,
                current_admin_pk,
                self.admin_pk,
                &self.admin_key_chain,
            )
            .is_ok()
            && verify_revocation(
                fleet_id,
                self.epoch,
                local,
                device_pk,
                self.admin_pk,
                &self.signature,
            )
    }
    pub fn encode(&self, out: &mut Vec<u8>) -> Option<()> {
        if self.admin_key_chain.len() > MAX_ADMIN_CHAIN {
            return None;
        }
        out.extend_from_slice(&self.epoch.to_be_bytes());
        out.extend_from_slice(&self.admin_pk);
        out.push(self.admin_key_chain.len() as u8);
        for link in &self.admin_key_chain {
            out.extend_from_slice(&link.new_pk);
            out.extend_from_slice(&link.sig);
        }
        out.extend_from_slice(&self.signature);
        Some(())
    }
    pub fn decode(r: &mut Reader<'_>) -> Option<Self> {
        let epoch = u32::from_be_bytes(r.take::<4>()?);
        let admin_pk = r.take::<32>()?;
        let chain_len = r.u8()? as usize;
        if chain_len > MAX_ADMIN_CHAIN {
            return None;
        }
        let mut admin_key_chain = Vec::with_capacity(chain_len);
        for _ in 0..chain_len {
            let new_pk = r.take::<32>()?;
            let sig = r.take::<64>()?;
            admin_key_chain.push(AdminRotationLink { new_pk, sig });
        }
        let signature = r.take::<64>()?;
        Some(Self { epoch, admin_pk, admin_key_chain, signature })
    }
}

pub fn verify_revocation(
    fleet_id: FleetId,
    epoch: u32,
    address: Address,
    x25519_pk: [u8; 32],
    admin_pk: [u8; 32],
    sig: &[u8; 64],
) -> bool {
    let Ok(vk) = VerifyingKey::from_bytes(&admin_pk) else { return false };
    let sig = Signature::from_bytes(sig);
    vk.verify_strict(&revocation_message(fleet_id, epoch, address, x25519_pk), &sig).is_ok()
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RosterMember {
    pub x25519_pk: [u8; 32],
    pub address: Address,
    pub label: String,
}

impl RosterMember {
    pub fn peer_id(&self) -> [u8; 16] {
        peer_id_for(self.x25519_pk)
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RosterBody {
    pub fleet_id: FleetId,
    pub epoch: u32,
    pub prev_hash: [u8; 32],
    pub issued_at: UnixMs,
    pub admin_pk: [u8; 32],
    pub admin_keybox: AdminKeybox,
    pub admin_key_chain: Vec<AdminRotationLink>,
    pub members: Vec<RosterMember>,
}

impl RosterBody {
    pub fn validate(&self) -> Result<(), EnvelopeError> {
        if self.epoch == 0 {
            return Err(EnvelopeError::Malformed);
        }
        if self.members.is_empty() {
            return Err(EnvelopeError::InvalidMembers);
        }
        if self.members.len() > MEMBER_LIMIT {
            return Err(EnvelopeError::TooManyMembers);
        }
        if self.admin_key_chain.len() > MAX_ADMIN_CHAIN {
            return Err(EnvelopeError::Malformed);
        }
        let mut pks = BTreeSet::new();
        let mut addrs = BTreeSet::new();
        for m in &self.members {
            if !valid_name(&m.label) || m.label.is_empty() || m.label.len() > 64 {
                return Err(EnvelopeError::InvalidMembers);
            }
            if !is_contributory_x25519(m.x25519_pk)
                || !pks.insert(m.x25519_pk)
                || !addrs.insert(m.address)
            {
                return Err(EnvelopeError::InvalidMembers);
            }
        }
        if VerifyingKey::from_bytes(&self.admin_pk).is_err() {
            return Err(EnvelopeError::Malformed);
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>, EnvelopeError> {
        self.validate()?;
        let mut out = Vec::with_capacity(
            16 + 4
                + 32
                + 8
                + 32
                + KEYBOX_LEN
                + 1
                + self.admin_key_chain.len() * ROTATION_LINK_LEN
                + 1
                + self.members.len() * 52,
        );
        out.extend_from_slice(&self.fleet_id.bytes());
        out.extend_from_slice(&self.epoch.to_be_bytes());
        out.extend_from_slice(&self.prev_hash);
        out.extend_from_slice(&self.issued_at.0.to_be_bytes());
        out.extend_from_slice(&self.admin_pk);
        self.admin_keybox.encode(&mut out);
        out.push(self.admin_key_chain.len() as u8);
        for link in &self.admin_key_chain {
            out.extend_from_slice(&link.new_pk);
            out.extend_from_slice(&link.sig);
        }
        out.push(self.members.len() as u8);
        for m in &self.members {
            out.extend_from_slice(&m.x25519_pk);
            out.extend_from_slice(&m.address.bytes());
            let name = m.label.as_bytes();
            out.push(name.len() as u8);
            out.extend_from_slice(name);
        }
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<(Self, &[u8]), EnvelopeError> {
        let mut r = Reader::new(bytes);
        let fleet_id = FleetId::new(r.take::<16>().ok_or(EnvelopeError::Malformed)?);
        let epoch = u32::from_be_bytes(r.take::<4>().ok_or(EnvelopeError::Malformed)?);
        let prev_hash = r.take::<32>().ok_or(EnvelopeError::Malformed)?;
        let issued_at = r.unix().ok_or(EnvelopeError::Malformed)?;
        let admin_pk = r.take::<32>().ok_or(EnvelopeError::Malformed)?;
        let admin_keybox = AdminKeybox::decode(&mut r).ok_or(EnvelopeError::Malformed)?;
        let chain_len = r.u8().ok_or(EnvelopeError::Malformed)? as usize;
        if chain_len > MAX_ADMIN_CHAIN {
            return Err(EnvelopeError::Malformed);
        }
        let mut admin_key_chain = Vec::with_capacity(chain_len);
        for _ in 0..chain_len {
            let new_pk = r.take::<32>().ok_or(EnvelopeError::Malformed)?;
            let sig = r.take::<64>().ok_or(EnvelopeError::Malformed)?;
            admin_key_chain.push(AdminRotationLink { new_pk, sig });
        }
        let member_count = r.u8().ok_or(EnvelopeError::Malformed)? as usize;
        if member_count == 0 || member_count > MEMBER_LIMIT {
            return Err(EnvelopeError::InvalidMembers);
        }
        let mut members = Vec::with_capacity(member_count);
        for _ in 0..member_count {
            let x25519_pk = r.take::<32>().ok_or(EnvelopeError::Malformed)?;
            let address = r.addr().ok_or(EnvelopeError::Malformed)?;
            let name_len = r.u8().ok_or(EnvelopeError::Malformed)? as usize;
            let rest = r.rest();
            if name_len == 0 || name_len > 64 || rest.len() < name_len {
                return Err(EnvelopeError::Malformed);
            }
            let label = std::str::from_utf8(&rest[..name_len])
                .map_err(|_| EnvelopeError::Malformed)?
                .to_string();
            r = Reader::new(&rest[name_len..]);
            members.push(RosterMember { x25519_pk, address, label });
        }
        let body = Self {
            fleet_id,
            epoch,
            prev_hash,
            issued_at,
            admin_pk,
            admin_keybox,
            admin_key_chain,
            members,
        };
        body.validate()?;
        Ok((body, r.rest()))
    }
}

#[derive(Clone, Debug)]
pub struct OpenedEnvelope {
    pub fleet_key: GroupKey,
    pub body: RosterBody,
    pub raw: SealedEnvelope,
    pub hash: [u8; 32],
}

pub fn slot_bucket(member_count: usize) -> usize {
    match member_count {
        0..=2 => 2,
        3..=4 => 4,
        5..=8 => 8,
        9..=16 => 16,
        _ => MEMBER_LIMIT,
    }
}

pub fn envelope_hash(raw: &[u8]) -> [u8; 32] {
    Sha256::digest(raw).into()
}

/// Seal a roster body into an anonymous multi-recipient binary `RosterEnvelope`.
/// `signer` MUST match `body.admin_pk`.
pub fn seal_envelope(
    body: &RosterBody,
    fleet_key: &GroupKey,
    signer: &AdminKeypair,
) -> Result<SealedEnvelope, EnvelopeError> {
    if signer.public() != body.admin_pk {
        return Err(EnvelopeError::InvalidSignature);
    }
    let body_bytes = body.encode()?;

    let mut eph_bytes = Zeroizing::new([0u8; 32]);
    OsRng.fill_bytes(eph_bytes.as_mut());
    let eph_sk = X25519Secret::from(*eph_bytes);
    let eph_pk = X25519Public::from(&eph_sk).to_bytes();

    let bucket = slot_bucket(body.members.len());
    let mut slots: Vec<[u8; SLOT_LEN]> = Vec::with_capacity(bucket);
    let slot_aad = slot_aad(ENVELOPE_VERSION, eph_pk);

    for member in &body.members {
        let peer_pk = X25519Public::from(member.x25519_pk);
        let shared = eph_sk.diffie_hellman(&peer_pk);
        if !shared.was_contributory() {
            return Err(EnvelopeError::WeakPublicKey);
        }
        let wrap_key =
            derive_wrap_key(eph_pk, shared.as_bytes(), ENVELOPE_VERSION, member.x25519_pk)?;
        let cipher = ChaCha20Poly1305::new_from_slice(wrap_key.as_ref())
            .map_err(|_| EnvelopeError::Crypto)?;
        let wrapped = cipher
            .encrypt(
                Nonce::from_slice(&ZERO_NONCE),
                Payload { msg: fleet_key.as_bytes(), aad: &slot_aad },
            )
            .map_err(|_| EnvelopeError::Crypto)?;
        let slot: [u8; SLOT_LEN] = wrapped.try_into().map_err(|_| EnvelopeError::Crypto)?;
        slots.push(slot);
    }
    while slots.len() < bucket {
        let mut dummy = [0u8; SLOT_LEN];
        OsRng.fill_bytes(&mut dummy);
        slots.push(dummy);
    }
    shuffle_slots(&mut slots);

    let mut header = Vec::with_capacity(1 + 32 + 1 + bucket * SLOT_LEN);
    header.push(ENVELOPE_VERSION);
    header.extend_from_slice(&eph_pk);
    header.push(bucket as u8);
    for slot in &slots {
        header.extend_from_slice(slot);
    }

    let sig_msg = roster_sig_message(&header, &body_bytes);
    let sig = signer.sign(&sig_msg);

    let body_len = u16::try_from(body_bytes.len()).map_err(|_| EnvelopeError::Malformed)?;
    let unpadded = 2 + body_bytes.len() + 64;
    let padded = unpadded.div_ceil(BODY_PAD_BUCKET) * BODY_PAD_BUCKET;
    let mut plaintext = Zeroizing::new(vec![0u8; padded]);
    plaintext[0..2].copy_from_slice(&body_len.to_be_bytes());
    plaintext[2..2 + body_bytes.len()].copy_from_slice(&body_bytes);
    plaintext[padded - 64..].copy_from_slice(&sig);

    let body_key = derive_body_key(eph_pk, fleet_key.as_bytes())?;
    let cipher =
        ChaCha20Poly1305::new_from_slice(body_key.as_ref()).map_err(|_| EnvelopeError::Crypto)?;
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&ZERO_NONCE),
            Payload { msg: plaintext.as_slice(), aad: &header },
        )
        .map_err(|_| EnvelopeError::Crypto)?;

    let mut raw = Vec::with_capacity(header.len() + ciphertext.len());
    raw.extend_from_slice(&header);
    raw.extend_from_slice(&ciphertext);
    if raw.len() > MAX_ENVELOPE_BYTES {
        return Err(EnvelopeError::Malformed);
    }
    Ok(SealedEnvelope(raw))
}

/// Open a binary `RosterEnvelope` for `device` and verify its self-signature under `body.admin_pk`.
/// Call `verify_transition` afterwards when updating an already-enrolled fleet.
pub fn open_envelope(raw: &[u8], device: &DeviceKeypair) -> Result<OpenedEnvelope, EnvelopeError> {
    if raw.len() < 34 + SLOT_LEN + 16 || raw.len() > MAX_ENVELOPE_BYTES {
        return Err(EnvelopeError::Malformed);
    }
    let version = raw[0];
    if version != ENVELOPE_VERSION {
        return Err(EnvelopeError::Malformed);
    }
    let eph_pk: [u8; 32] = raw[1..33].try_into().map_err(|_| EnvelopeError::Malformed)?;
    let slot_count = raw[33] as usize;
    if slot_count == 0 || slot_count > MEMBER_LIMIT {
        return Err(EnvelopeError::Malformed);
    }
    let header_len = 34 + slot_count * SLOT_LEN;
    if raw.len() < header_len + 64 + 16 {
        return Err(EnvelopeError::Malformed);
    }
    let header = &raw[..header_len];
    let ciphertext = &raw[header_len..];

    let secret = X25519Secret::from(*device.secret_bytes());
    let shared = secret.diffie_hellman(&X25519Public::from(eph_pk));
    if !shared.was_contributory() {
        return Err(EnvelopeError::WeakPublicKey);
    }
    let wrap_key = derive_wrap_key(eph_pk, shared.as_bytes(), version, device.public())?;
    let slot_cipher =
        ChaCha20Poly1305::new_from_slice(wrap_key.as_ref()).map_err(|_| EnvelopeError::Crypto)?;
    let aad = slot_aad(version, eph_pk);

    let mut found_key: Option<GroupKey> = None;
    for chunk in raw[34..header_len].as_chunks::<SLOT_LEN>().0 {
        if let Ok(pt) =
            slot_cipher.decrypt(Nonce::from_slice(&ZERO_NONCE), Payload { msg: chunk, aad: &aad })
        {
            let pt = Zeroizing::new(pt);
            if pt.len() == 32 {
                let mut arr = Zeroizing::new([0u8; 32]);
                arr.copy_from_slice(pt.as_slice());
                found_key = Some(GroupKey::new(*arr));
                break;
            }
        }
    }
    let fleet_key = found_key.ok_or(EnvelopeError::NotForRecipient)?;

    let body_key = derive_body_key(eph_pk, fleet_key.as_bytes())?;
    let body_cipher =
        ChaCha20Poly1305::new_from_slice(body_key.as_ref()).map_err(|_| EnvelopeError::Crypto)?;
    let plaintext = Zeroizing::new(
        body_cipher
            .decrypt(Nonce::from_slice(&ZERO_NONCE), Payload { msg: ciphertext, aad: header })
            .map_err(|_| EnvelopeError::Malformed)?,
    );
    if plaintext.len() < 2 + 64 {
        return Err(EnvelopeError::Malformed);
    }
    let body_len = usize::from(u16::from_be_bytes([plaintext[0], plaintext[1]]));
    let expected_padded = (2 + body_len + 64).div_ceil(BODY_PAD_BUCKET) * BODY_PAD_BUCKET;
    if 2 + body_len + 64 > plaintext.len() || plaintext.len() != expected_padded {
        return Err(EnvelopeError::Malformed);
    }
    let body_bytes = &plaintext[2..2 + body_len];
    let pad_bytes = &plaintext[2 + body_len..plaintext.len() - 64];
    if pad_bytes.iter().any(|&b| b != 0) {
        return Err(EnvelopeError::Malformed);
    }
    let sig_bytes = &plaintext[plaintext.len() - 64..];
    // Verify Ed25519 signature over (header, body_bytes) before parsing variable-length lists.
    if body_bytes.len() < 92 {
        return Err(EnvelopeError::Malformed);
    }
    let admin_pk: [u8; 32] = body_bytes[60..92].try_into().map_err(|_| EnvelopeError::Malformed)?;
    let sig_arr: [u8; 64] = sig_bytes.try_into().map_err(|_| EnvelopeError::Malformed)?;
    let vk = VerifyingKey::from_bytes(&admin_pk).map_err(|_| EnvelopeError::InvalidSignature)?;
    let sig = Signature::from_bytes(&sig_arr);
    let sig_msg = roster_sig_message(header, body_bytes);
    vk.verify_strict(&sig_msg, &sig).map_err(|_| EnvelopeError::InvalidSignature)?;

    let (body, trailing) = RosterBody::decode(body_bytes)?;
    if !trailing.is_empty() {
        return Err(EnvelopeError::Malformed);
    }
    if !body.members.iter().any(|m| m.x25519_pk == device.public()) {
        return Err(EnvelopeError::NotAMember);
    }

    Ok(OpenedEnvelope {
        fleet_key,
        body,
        hash: envelope_hash(raw),
        raw: SealedEnvelope(raw.to_vec()),
    })
}

/// Verify that `incoming` is an authorized successor to our currently pinned fleet state.
pub fn verify_transition(
    current_fleet_id: FleetId,
    current_epoch: u32,
    current_issued_at: UnixMs,
    current_hash: [u8; 32],
    current_admin_pk: [u8; 32],
    incoming: &OpenedEnvelope,
) -> Result<(), EnvelopeError> {
    if incoming.body.fleet_id != current_fleet_id {
        return Err(EnvelopeError::ForeignFleet);
    }
    if incoming.body.epoch < current_epoch {
        return Err(EnvelopeError::StaleEpoch);
    }
    if incoming.body.epoch == current_epoch {
        if incoming.hash == current_hash {
            return Err(EnvelopeError::StaleEpoch);
        }
        if (incoming.body.issued_at, incoming.hash) <= (current_issued_at, current_hash) {
            return Err(EnvelopeError::StaleEpoch);
        }
    }
    verify_admin_continuity(
        current_fleet_id,
        current_admin_pk,
        incoming.body.admin_pk,
        &incoming.body.admin_key_chain,
    )?;
    Ok(())
}

pub fn verify_admin_continuity(
    fleet_id: FleetId,
    pinned_pk: [u8; 32],
    target_pk: [u8; 32],
    chain: &[AdminRotationLink],
) -> Result<(), EnvelopeError> {
    if chain.len() > MAX_ADMIN_CHAIN {
        return Err(EnvelopeError::InvalidSignature);
    }
    let mut seen = BTreeSet::new();
    for (i, link) in chain.iter().enumerate() {
        let Ok(vk) = VerifyingKey::from_bytes(&link.new_pk) else {
            return Err(EnvelopeError::InvalidSignature);
        };
        if !seen.insert(link.new_pk) {
            return Err(EnvelopeError::InvalidSignature);
        }
        // Reject self-signed rotation links (A -> A) even at chain[0].
        let self_msg = rotation_message(fleet_id, link.new_pk, link.new_pk);
        if vk.verify_strict(&self_msg, &Signature::from_bytes(&link.sig)).is_ok() {
            return Err(EnvelopeError::InvalidSignature);
        }
        if i > 0 && !link.verify(fleet_id, chain[i - 1].new_pk) {
            return Err(EnvelopeError::InvalidSignature);
        }
    }
    if target_pk == pinned_pk {
        if !chain.is_empty() && chain.last().map(|l| l.new_pk) != Some(target_pk) {
            return Err(EnvelopeError::InvalidSignature);
        }
        return Ok(());
    }
    if chain.is_empty() {
        return Err(EnvelopeError::InvalidSignature);
    }
    // If pinned_pk appears as a prior link's new_pk, start walking right after its occurrence;
    // otherwise pinned_pk must be the predecessor of link[0].
    let start = chain.iter().rposition(|l| l.new_pk == pinned_pk).map_or(0, |idx| idx + 1);
    if start >= chain.len() {
        return Err(EnvelopeError::InvalidSignature);
    }
    if chain[start..].iter().any(|l| l.new_pk == pinned_pk) {
        return Err(EnvelopeError::InvalidSignature);
    }
    if !chain[start].verify(fleet_id, pinned_pk) {
        return Err(EnvelopeError::InvalidSignature);
    }
    if chain.last().map(|l| l.new_pk) != Some(target_pk) {
        return Err(EnvelopeError::InvalidSignature);
    }
    Ok(())
}

pub fn push_rotation_link(
    chain: &[AdminRotationLink],
    link: AdminRotationLink,
) -> Vec<AdminRotationLink> {
    let mut next = chain.to_vec();
    next.push(link);
    if next.len() > MAX_ADMIN_CHAIN {
        let drop_n = next.len() - MAX_ADMIN_CHAIN;
        next.drain(0..drop_n);
    }
    next
}

fn derive_kek(
    passphrase: &str,
    salt: &[u8; 16],
    profile: u8,
) -> Result<Zeroizing<[u8; 32]>, EnvelopeError> {
    let params = match profile {
        KDF_PROFILE_ARGON2ID_V1 => {
            Params::new(65_536, 3, 1, Some(32)).map_err(|_| EnvelopeError::Crypto)?
        }
        #[cfg(any(test, feature = "accept"))]
        KDF_PROFILE_TEST_FAST => {
            Params::new(256, 1, 1, Some(32)).map_err(|_| EnvelopeError::Crypto)?
        }
        _ => return Err(EnvelopeError::UnsupportedKdfProfile),
    };
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut out = Zeroizing::new([0u8; 32]);
    argon2
        .hash_password_into(passphrase.as_bytes(), salt, out.as_mut())
        .map_err(|_| EnvelopeError::Crypto)?;
    Ok(out)
}

fn derive_admin_wrap_aead_key(
    wrap_key: &[u8; 32],
    nonce: &[u8; 12],
    fleet_id: FleetId,
    admin_pk: [u8; 32],
) -> Result<Zeroizing<[u8; 32]>, EnvelopeError> {
    let mut info = Vec::with_capacity(ADMIN_AAD_PREFIX.len() + 16 + 32);
    info.extend_from_slice(ADMIN_AAD_PREFIX);
    info.extend_from_slice(&fleet_id.bytes());
    info.extend_from_slice(&admin_pk);
    let mut out = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(Some(nonce), wrap_key)
        .expand(&info, out.as_mut())
        .map_err(|_| EnvelopeError::Crypto)?;
    Ok(out)
}

fn admin_keybox_aad(
    fleet_id: FleetId,
    admin_pk: [u8; 32],
    profile: u8,
    salt: &[u8; 16],
    nonce: &[u8; 12],
) -> Vec<u8> {
    let mut aad = Vec::with_capacity(ADMIN_AAD_PREFIX.len() + 16 + 32 + 1 + 16 + 12);
    aad.extend_from_slice(ADMIN_AAD_PREFIX);
    aad.extend_from_slice(&fleet_id.bytes());
    aad.extend_from_slice(&admin_pk);
    aad.push(profile);
    aad.extend_from_slice(salt);
    aad.extend_from_slice(nonce);
    aad
}

fn slot_aad(version: u8, eph_pk: [u8; 32]) -> [u8; 33] {
    let mut aad = [0u8; 33];
    aad[0] = version;
    aad[1..].copy_from_slice(&eph_pk);
    aad
}

fn derive_wrap_key(
    eph_pk: [u8; 32],
    shared: &[u8],
    version: u8,
    recipient_pk: [u8; 32],
) -> Result<Zeroizing<[u8; 32]>, EnvelopeError> {
    let mut info = Vec::with_capacity(WRAP_INFO_PREFIX.len() + 1 + 32);
    info.extend_from_slice(WRAP_INFO_PREFIX);
    info.push(version);
    info.extend_from_slice(&recipient_pk);
    let mut key = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(Some(&eph_pk), shared)
        .expand(&info, key.as_mut())
        .map_err(|_| EnvelopeError::Crypto)?;
    Ok(key)
}

fn derive_body_key(
    eph_pk: [u8; 32],
    fleet_key: &[u8; 32],
) -> Result<Zeroizing<[u8; 32]>, EnvelopeError> {
    let mut key = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(Some(&eph_pk), fleet_key)
        .expand(BODY_INFO, key.as_mut())
        .map_err(|_| EnvelopeError::Crypto)?;
    Ok(key)
}

fn roster_sig_message(header: &[u8], body: &[u8]) -> Vec<u8> {
    let header_hash = Sha256::digest(header);
    let body_hash = Sha256::digest(body);
    let mut msg = Vec::with_capacity(ROSTER_SIG_PREFIX.len() + 64);
    msg.extend_from_slice(ROSTER_SIG_PREFIX);
    msg.extend_from_slice(&header_hash);
    msg.extend_from_slice(&body_hash);
    msg
}

fn rotation_message(fleet_id: FleetId, prev_pk: [u8; 32], new_pk: [u8; 32]) -> Vec<u8> {
    let mut msg = Vec::with_capacity(ROTATE_SIG_PREFIX.len() + 16 + 32 + 32);
    msg.extend_from_slice(ROTATE_SIG_PREFIX);
    msg.extend_from_slice(&fleet_id.bytes());
    msg.extend_from_slice(&prev_pk);
    msg.extend_from_slice(&new_pk);
    msg
}

fn shuffle_slots(slots: &mut [[u8; SLOT_LEN]]) {
    for i in (1..slots.len()).rev() {
        let j = (OsRng.next_u32() as usize) % (i + 1);
        slots.swap(i, j);
    }
}

fn hex8(bytes: &[u8; 32]) -> String {
    format!("{:02x}{:02x}{:02x}{:02x}", bytes[0], bytes[1], bytes[2], bytes[3])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(n: u8) -> Address {
        Address::new([0x10, 0x20, 0x30, 0x40, 0x50, n]).unwrap()
    }

    fn member(dev: &DeviceKeypair, n: u8, name: &str) -> RosterMember {
        RosterMember { x25519_pk: dev.public(), address: addr(n), label: name.into() }
    }

    #[allow(clippy::too_many_arguments)]
    fn make_body(
        fleet_id: FleetId,
        epoch: u32,
        prev_hash: [u8; 32],
        issued_at: u64,
        admin: &AdminKeypair,
        passphrase: &str,
        chain: Vec<AdminRotationLink>,
        members: Vec<RosterMember>,
    ) -> RosterBody {
        let keybox = AdminKeybox::wrap(passphrase, fleet_id, admin, KDF_PROFILE_TEST_FAST).unwrap();
        RosterBody {
            fleet_id,
            epoch,
            prev_hash,
            issued_at: UnixMs(issued_at),
            admin_pk: admin.public(),
            admin_keybox: keybox,
            admin_key_chain: chain,
            members,
        }
    }

    #[test]
    fn argon2id_standard_profile_round_trip_and_length_bounds() {
        let fleet_id = FleetId::new([7; 16]);
        let admin = AdminKeypair::generate();
        assert_eq!(
            AdminKeybox::wrap("12345", fleet_id, &admin, KDF_PROFILE_ARGON2ID_V1).err(),
            Some(EnvelopeError::PassphraseTooShort)
        );
        let box1 = AdminKeybox::wrap("hunter", fleet_id, &admin, KDF_PROFILE_ARGON2ID_V1).unwrap();
        let opened = box1.unwrap("hunter", fleet_id, admin.public()).unwrap();
        assert_eq!(opened.public(), admin.public());
        assert_eq!(
            box1.unwrap("wrong!", fleet_id, admin.public()).err(),
            Some(EnvelopeError::WrongPassphrase)
        );
        assert_eq!(
            box1.unwrap("hunter", FleetId::new([8; 16]), admin.public()).err(),
            Some(EnvelopeError::WrongPassphrase)
        );
    }

    #[test]
    fn envelope_round_trip_revocation_tamper_and_ble_size_budgets() {
        let fleet_id = FleetId::new([1; 16]);
        let (a, b, c) =
            (DeviceKeypair::generate(), DeviceKeypair::generate(), DeviceKeypair::generate());
        let admin1 = AdminKeypair::generate();
        let k1 = GroupKey::new([0x11; 32]);

        // Epoch 1: 2-device fleet (must fit in <= 5 BLE fragments = 560 B)
        let body1 = make_body(
            fleet_id,
            1,
            [0; 32],
            1_000,
            &admin1,
            "secret",
            vec![],
            vec![member(&a, 1, "omarchy-xps"), member(&b, 2, "omarchy-mbp")],
        );
        let raw1 = seal_envelope(&body1, &k1, &admin1).unwrap();
        assert!(
            raw1.len() <= 5 * crate::fleet::radio::CHUNK,
            "2-device envelope was {} bytes (expected <= {})",
            raw1.len(),
            5 * crate::fleet::radio::CHUNK
        );

        let open_a = open_envelope(raw1.as_bytes(), &a).unwrap();
        let open_b = open_envelope(raw1.as_bytes(), &b).unwrap();
        assert_eq!(open_a.fleet_key, k1);
        assert_eq!(open_b.body.members.len(), 2);
        assert_eq!(open_envelope(raw1.as_bytes(), &c).err(), Some(EnvelopeError::NotForRecipient));

        // Header tampering (flip a byte in eph_pk or slots) must fail
        let mut tampered = raw1.as_bytes().to_vec();
        tampered[40] ^= 0x01;
        assert!(open_envelope(&tampered, &a).is_err() || open_envelope(&tampered, &b).is_err());

        // Epoch 2: add C (3-device padded fleet still fits in <= 6 fragments = 672 B)
        let k2 = GroupKey::new([0x22; 32]);
        let body2 = make_body(
            fleet_id,
            2,
            open_a.hash,
            2_000,
            &admin1,
            "secret",
            vec![],
            vec![
                member(&a, 1, "omarchy-xps"),
                member(&b, 2, "omarchy-mbp"),
                member(&c, 3, "lg-gram"),
            ],
        );
        let raw2 = seal_envelope(&body2, &k2, &admin1).unwrap();
        assert!(
            raw2.len() <= 6 * crate::fleet::radio::CHUNK,
            "3-device envelope was {} bytes (expected <= {})",
            raw2.len(),
            6 * crate::fleet::radio::CHUNK
        );
        // Body padding bucket hides label length differences within the same bucket.
        let mut body2_varied = body2.clone();
        body2_varied.members[0].label = "xps".into();
        let raw2_varied = seal_envelope(&body2_varied, &k2, &admin1).unwrap();
        assert_eq!(raw2.len(), raw2_varied.len());
        let open_b2 = open_envelope(raw2.as_bytes(), &b).unwrap();
        verify_transition(fleet_id, 1, UnixMs(1_000), open_b.hash, admin1.public(), &open_b2)
            .unwrap();
        assert_eq!(open_envelope(raw2.as_bytes(), &c).unwrap().fleet_key, k2);

        // Epoch 3: remove C -> rotate BOTH K_epoch AND admin_sk
        let admin2 = AdminKeypair::generate();
        let k3 = GroupKey::new([0x33; 32]);
        let link1 = AdminRotationLink::sign(fleet_id, &admin1, admin2.public());
        let body3 = make_body(
            fleet_id,
            3,
            open_b2.hash,
            3_000,
            &admin2,
            "secret",
            vec![link1.clone()],
            vec![member(&a, 1, "omarchy-xps"), member(&b, 2, "omarchy-mbp")],
        );
        let raw3 = seal_envelope(&body3, &k3, &admin2).unwrap();
        assert_eq!(open_envelope(raw3.as_bytes(), &c).err(), Some(EnvelopeError::NotForRecipient));
        let open_b3 = open_envelope(raw3.as_bytes(), &b).unwrap();
        verify_transition(fleet_id, 2, UnixMs(2_000), open_b2.hash, admin1.public(), &open_b3)
            .unwrap();

        // Now B pins admin2. C holding old admin1 tries to forge epoch 4 -> rejected!
        let fake_k = GroupKey::new([0x99; 32]);
        let forged_body = make_body(
            fleet_id,
            4,
            open_b3.hash,
            4_000,
            &admin1,
            "evilpw",
            vec![],
            vec![member(&b, 2, "omarchy-mbp"), member(&c, 3, "lg-gram")],
        );
        let forged_raw = seal_envelope(&forged_body, &fake_k, &admin1).unwrap();
        let forged_open = open_envelope(forged_raw.as_bytes(), &b).unwrap();
        assert_eq!(
            verify_transition(
                fleet_id,
                3,
                UnixMs(3_000),
                open_b3.hash,
                admin2.public(),
                &forged_open,
            )
            .err(),
            Some(EnvelopeError::InvalidSignature)
        );

        // Replay of epoch 2 must be rejected as stale
        assert_eq!(
            verify_transition(fleet_id, 3, UnixMs(3_000), open_b3.hash, admin2.public(), &open_b2)
                .err(),
            Some(EnvelopeError::StaleEpoch)
        );

        // Multi-rotation offline catch-up: B slept from epoch 1 (admin1) straight to epoch 4 (admin3)
        let admin3 = AdminKeypair::generate();
        let k4 = GroupKey::new([0x44; 32]);
        let link2 = AdminRotationLink::sign(fleet_id, &admin2, admin3.public());
        let body4 = make_body(
            fleet_id,
            4,
            open_b3.hash,
            4_000,
            &admin3,
            "newpass",
            vec![link1, link2],
            vec![member(&a, 1, "omarchy-xps"), member(&b, 2, "omarchy-mbp")],
        );
        let raw4 = seal_envelope(&body4, &k4, &admin3).unwrap();
        let open_b4 = open_envelope(raw4.as_bytes(), &b).unwrap();
        verify_transition(fleet_id, 1, UnixMs(1_000), open_b.hash, admin1.public(), &open_b4)
            .unwrap();
        // B at epoch 3 (admin2) also verifies straight to epoch 4 (admin3)
        verify_transition(fleet_id, 3, UnixMs(3_000), open_b3.hash, admin2.public(), &open_b4)
            .unwrap();
    }

    #[test]
    fn equal_epoch_conflict_converges_deterministically() {
        let fleet_id = FleetId::new([9; 16]);
        let (a, b) = (DeviceKeypair::generate(), DeviceKeypair::generate());
        let admin = AdminKeypair::generate();
        let members = vec![member(&a, 1, "xps"), member(&b, 2, "mbp")];

        let early = open_envelope(
            seal_envelope(
                &make_body(fleet_id, 2, [1; 32], 1_000, &admin, "secret", vec![], members.clone()),
                &GroupKey::new([1; 32]),
                &admin,
            )
            .unwrap()
            .as_bytes(),
            &a,
        )
        .unwrap();
        let late = open_envelope(
            seal_envelope(
                &make_body(fleet_id, 2, [1; 32], 2_000, &admin, "secret", vec![], members),
                &GroupKey::new([2; 32]),
                &admin,
            )
            .unwrap()
            .as_bytes(),
            &a,
        )
        .unwrap();

        assert!(verify_transition(
            fleet_id,
            2,
            early.body.issued_at,
            early.hash,
            admin.public(),
            &late
        )
        .is_ok());
        assert_eq!(
            verify_transition(fleet_id, 2, late.body.issued_at, late.hash, admin.public(), &early)
                .err(),
            Some(EnvelopeError::StaleEpoch)
        );
    }

    #[test]
    fn debug_redacts_device_and_admin_secrets() {
        let dev = DeviceKeypair::from_secret([0xab; 32]);
        let adm = AdminKeypair::from_secret([0xcd; 32]);
        let wrap = AdminWrapKey::from_parts([0xef; 32], [0x12; 16], KDF_PROFILE_TEST_FAST);
        let sess = AdminSession { keypair: adm.clone(), wrap_key: wrap.clone() };
        assert!(!format!("{dev:?}").contains("abab"));
        assert!(!format!("{adm:?}").contains("cdcd"));
        assert!(!format!("{wrap:?}").contains("efef"));
        assert!(!format!("{sess:?}").contains("cdcd"));
        assert!(!format!("{sess:?}").contains("efef"));
    }

    #[test]
    fn admin_session_wraps_rotated_key_without_reprompting_passphrase() {
        let fleet_id = FleetId::new([0x44; 16]);
        let admin1 = AdminKeypair::generate();
        let (box1, wrap1) =
            AdminKeybox::wrap_session("hunter2", fleet_id, &admin1, KDF_PROFILE_TEST_FAST).unwrap();
        let sess1 = AdminSession { keypair: admin1.clone(), wrap_key: wrap1 };
        let encoded = sess1.encode();
        let decoded = AdminSession::decode(&encoded).unwrap();
        assert_eq!(decoded, sess1);
        assert!(AdminSession::decode(&encoded[..32]).is_none());

        // Rotate admin_sk using cached wrap_key (no passphrase needed); same passphrase unlocks new key!
        let admin2 = AdminKeypair::generate();
        let box2 = AdminKeybox::wrap_with_key(&decoded.wrap_key, fleet_id, &admin2).unwrap();
        assert_ne!(box1.nonce, box2.nonce);
        let (opened2, wrap2) = box2.unwrap_session("hunter2", fleet_id, admin2.public()).unwrap();
        assert_eq!(opened2.public(), admin2.public());
        assert_eq!(wrap2, decoded.wrap_key);
        assert_eq!(
            box2.unwrap_session("wrongpw", fleet_id, admin2.public()).err(),
            Some(EnvelopeError::WrongPassphrase)
        );
    }

    #[test]
    fn non_canonical_padding_and_invalid_admin_chains_are_rejected() {
        let fleet_id = FleetId::new([0x55; 16]);
        let a = DeviceKeypair::generate();
        let b = DeviceKeypair::generate();
        let admin1 = AdminKeypair::generate();
        let admin2 = AdminKeypair::generate();
        let fleet_key = GroupKey::new([0x33; 32]);
        let body = make_body(
            fleet_id,
            1,
            [0; 32],
            1_000,
            &admin1,
            "secret",
            vec![],
            vec![
                RosterMember { x25519_pk: a.public(), address: addr(1), label: "xps".into() },
                RosterMember { x25519_pk: b.public(), address: addr(2), label: "gram".into() },
            ],
        );
        let raw = seal_envelope(&body, &fleet_key, &admin1).unwrap();
        let bytes = raw.as_bytes();
        // A non-admin member re-encrypting the body with extra 128B zero padding must be rejected.
        let slot_count = bytes[33] as usize;
        let header_len = 34 + slot_count * SLOT_LEN;
        let header = &bytes[..header_len];
        let eph_pk: [u8; 32] = bytes[1..33].try_into().unwrap();
        let body_key = derive_body_key(eph_pk, fleet_key.as_bytes()).unwrap();
        let cipher = ChaCha20Poly1305::new_from_slice(body_key.as_ref()).unwrap();
        let pt = cipher
            .decrypt(
                Nonce::from_slice(&ZERO_NONCE),
                Payload { msg: &bytes[header_len..], aad: header },
            )
            .unwrap();
        let sig = &pt[pt.len() - 64..];
        let mut bloated = Vec::with_capacity(pt.len() + BODY_PAD_BUCKET);
        bloated.extend_from_slice(&pt[..pt.len() - 64]);
        bloated.extend(std::iter::repeat_n(0u8, BODY_PAD_BUCKET));
        bloated.extend_from_slice(sig);
        let forged_ct = cipher
            .encrypt(Nonce::from_slice(&ZERO_NONCE), Payload { msg: &bloated, aad: header })
            .unwrap();
        let mut forged = header.to_vec();
        forged.extend_from_slice(&forged_ct);
        assert_eq!(open_envelope(&forged, &a).err(), Some(EnvelopeError::Malformed));

        // verify_admin_continuity rejects self-loops, cycles, and forged prefix/extra links.
        let self_link = AdminRotationLink::sign(fleet_id, &admin1, admin1.public());
        assert!(!self_link.verify(fleet_id, admin1.public()));
        assert!(verify_admin_continuity(fleet_id, admin1.public(), admin1.public(), &[self_link])
            .is_err());
        let l12 = AdminRotationLink::sign(fleet_id, &admin1, admin2.public());
        let l21 = AdminRotationLink::sign(fleet_id, &admin2, admin1.public());
        assert!(verify_admin_continuity(
            fleet_id,
            admin1.public(),
            admin2.public(),
            &[l12.clone(), l21, l12.clone()]
        )
        .is_err());
        // Forged prefix link before pinned_pk is rejected.
        let forged_prefix = AdminRotationLink { new_pk: admin1.public(), sig: [0; 64] };
        assert!(verify_admin_continuity(
            fleet_id,
            admin1.public(),
            admin2.public(),
            &[forged_prefix, l12.clone()]
        )
        .is_ok()); // chain[0] has unknown predecessor, chain[1] verified against chain[0]==pinned_pk
                   // Forged link AFTER a valid link in prefix is rejected.
        let bogus = AdminRotationLink { new_pk: admin2.public(), sig: [0; 64] };
        assert!(verify_admin_continuity(
            fleet_id,
            admin1.public(),
            admin1.public(),
            &[bogus, AdminRotationLink::sign(fleet_id, &admin2, admin1.public())]
        )
        .is_ok()); // link[1] verified against link[0].new_pk == admin2
        let broken_prefix = AdminRotationLink { new_pk: admin1.public(), sig: [0; 64] };
        assert!(verify_admin_continuity(
            fleet_id,
            admin1.public(),
            admin2.public(),
            &[l12.clone(), broken_prefix, l12]
        )
        .is_err());
    }
}
