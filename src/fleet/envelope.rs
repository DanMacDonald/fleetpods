use super::crypto::{aead_open_zero, aead_seal_zero, hkdf_sha256, rand_bytes, Reader, SecretBytes};
use super::members::{GroupKey, MEMBER_LIMIT};
use crate::types::{valid_name, Address, FleetId, UnixMs};
use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use rand::rngs::OsRng;
use rand::seq::SliceRandom;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt;
use std::ops::Deref;
use x25519_dalek::{PublicKey as X25519Public, StaticSecret as X25519Secret};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};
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
const REVOKE_SEAL_INFO: &[u8] = b"fleetpods-revoke-seal-v1";
pub fn is_contributory_x25519(pk: [u8; 32]) -> bool {
    pk != [0; 32]
        && X25519Secret::from([1; 32]).diffie_hellman(&X25519Public::from(pk)).was_contributory()
}
fn verify_ed25519(pk: &[u8; 32], msg: &[u8], sig: &[u8; 64]) -> bool {
    VerifyingKey::from_bytes(pk)
        .is_ok_and(|vk| vk.verify_strict(msg, &Signature::from_bytes(sig)).is_ok())
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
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
        [
            "Passphrase must be at least 6 characters.",
            "Passphrase is too long.",
            "Incorrect fleet passphrase.",
            "Unsupported fleet passphrase format.",
            "Invalid fleet member list.",
            "Fleet member limit reached.",
            "Invalid peer public key.",
            "Envelope is not addressed to this computer.",
            "Malformed fleet roster envelope.",
            "Fleet roster signature verification failed.",
            "Roster belongs to a different fleet.",
            "Roster update is older than current fleet state.",
            "This computer is not listed in the fleet roster.",
            "Fleet cryptography operation failed.",
        ][self as usize]
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealedEnvelope(Vec<u8>);
impl Deref for SealedEnvelope {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.0
    }
}
impl SealedEnvelope {
    pub fn from_wire(bytes: Vec<u8>) -> Option<Self> {
        (!bytes.is_empty() && bytes.len() <= MAX_ENVELOPE_BYTES && bytes[0] == ENVELOPE_VERSION)
            .then_some(Self(bytes))
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
    pub fn hash(&self) -> [u8; 32] {
        envelope_hash(&self.0)
    }
}
pub fn validate_passphrase_for_set(pw: &str) -> Result<(), EnvelopeError> {
    ret!(pw.chars().count() < MIN_PASSPHRASE_LEN, Err(EnvelopeError::PassphraseTooShort));
    ret!(pw.len() > MAX_PASSPHRASE_LEN, Err(EnvelopeError::PassphraseTooLong));
    Ok(())
}
macro_rules! keypair_type {
    ($name:ident, |$sec:ident| $derive_pub:expr) => {
        #[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
        pub struct $name {
            secret: [u8; 32],
            #[zeroize(skip)]
            public: [u8; 32],
        }
        impl $name {
            pub fn generate() -> Self {
                Self::from_secret(*Zeroizing::new(rand_bytes::<32>()))
            }
            pub fn from_secret($sec: [u8; 32]) -> Self {
                Self { secret: $sec, public: $derive_pub }
            }
            pub fn secret_bytes(&self) -> &[u8; 32] {
                &self.secret
            }
            pub fn public(&self) -> [u8; 32] {
                self.public
            }
        }
        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct(stringify!($name))
                    .field("public", &hex8(&self.public))
                    .field("secret", &"[redacted]")
                    .finish()
            }
        }
    };
}
keypair_type!(DeviceKeypair, |s| X25519Public::from(&X25519Secret::from(s)).to_bytes());
keypair_type!(AdminKeypair, |s| SigningKey::from_bytes(&s).verifying_key().to_bytes());
impl DeviceKeypair {
    pub fn diffie_hellman(&self, peer_pk: [u8; 32]) -> Option<Zeroizing<[u8; 32]>> {
        let s = X25519Secret::from(self.secret).diffie_hellman(&X25519Public::from(peer_pk));
        s.was_contributory().then(|| Zeroizing::new(s.to_bytes()))
    }
}
impl Default for DeviceKeypair {
    fn default() -> Self {
        Self::generate()
    }
}
impl AdminKeypair {
    pub fn sign(&self, msg: &[u8]) -> [u8; 64] {
        SigningKey::from_bytes(&self.secret).sign(msg).to_bytes()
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
        SecretBytes::new(
            [
                self.keypair.secret_bytes().as_slice(),
                self.wrap_key.key_bytes(),
                &self.wrap_key.salt,
                &[self.wrap_key.profile],
            ]
            .concat(),
        )
    }
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut r = Reader::new(bytes);
        let (sec, wrap) = (Zeroizing::new(r.take::<32>()?), Zeroizing::new(r.take::<32>()?));
        let (salt, profile) = (r.take::<16>()?, r.u8()?);
        r.finish().then(|| Self {
            keypair: AdminKeypair::from_secret(*sec),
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
type Res<T> = Result<T, EnvelopeError>;
fn keybox_key_aad(
    id: FleetId,
    pk: [u8; 32],
    prof: u8,
    s: &[u8; 16],
    n: &[u8; 12],
    kek: &[u8; 32],
) -> Res<(Zeroizing<[u8; 32]>, Vec<u8>)> {
    let info = [b"fleetpods-admin-v2".as_slice(), &id.bytes(), &pk].concat();
    let key = hkdf_sha256(Some(n), kek, &info).ok_or(EnvelopeError::Crypto)?;
    Ok((key, [&info[..], &[prof], s, n].concat()))
}
impl AdminKeybox {
    pub fn wrap(pw: &str, id: FleetId, admin: &AdminKeypair, profile: u8) -> Res<Self> {
        Ok(Self::wrap_session(pw, id, admin, profile)?.0)
    }
    pub fn wrap_session(
        pw: &str,
        id: FleetId,
        a: &AdminKeypair,
        p: u8,
    ) -> Res<(Self, AdminWrapKey)> {
        validate_passphrase_for_set(pw)?;
        let salt = rand_bytes::<16>();
        let wrap = AdminWrapKey::from_parts(*derive_kek(pw, &salt, p)?, salt, p);
        Ok((Self::wrap_with_key(&wrap, id, a)?, wrap))
    }
    pub fn wrap_with_key(w: &AdminWrapKey, id: FleetId, admin: &AdminKeypair) -> Res<Self> {
        let nonce = rand_bytes::<12>();
        let (key, aad) =
            keybox_key_aad(id, admin.public(), w.profile, &w.salt, &nonce, w.key_bytes())?;
        let sealed = aead_seal_zero(&key, &aad, admin.secret_bytes())
            .and_then(|ct| ct.try_into().ok())
            .ok_or(EnvelopeError::Crypto)?;
        Ok(Self { profile: w.profile, salt: w.salt, nonce, sealed })
    }
    pub fn unwrap_session(
        &self,
        pw: &str,
        id: FleetId,
        pk: [u8; 32],
    ) -> Res<(AdminKeypair, AdminWrapKey)> {
        ret!(pw.is_empty() || pw.len() > MAX_PASSPHRASE_LEN, Err(EnvelopeError::WrongPassphrase));
        let kek = derive_kek(pw, &self.salt, self.profile)?;
        let (key, aad) = keybox_key_aad(id, pk, self.profile, &self.salt, &self.nonce, &kek)?;
        let pt = aead_open_zero(&key, &aad, &self.sealed).ok_or(EnvelopeError::WrongPassphrase)?;
        let sec = Zeroizing::new(
            <[u8; 32]>::try_from(pt.as_slice()).map_err(|_| EnvelopeError::WrongPassphrase)?,
        );
        let pair = AdminKeypair::from_secret(*sec);
        (pair.public() == pk)
            .then(|| (pair, AdminWrapKey::from_parts(*kek, self.salt, self.profile)))
            .ok_or(EnvelopeError::WrongPassphrase)
    }
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.profile);
        out.extend(self.salt);
        out.extend(self.nonce);
        out.extend(self.sealed);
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
    pub fn sign(id: FleetId, prev: &AdminKeypair, new_pk: [u8; 32]) -> Self {
        Self { new_pk, sig: prev.sign(&rotation_message(id, prev.public(), new_pk)) }
    }
    pub fn verify(&self, id: FleetId, prev_pk: [u8; 32]) -> bool {
        prev_pk != self.new_pk
            && VerifyingKey::from_bytes(&self.new_pk).is_ok()
            && verify_ed25519(&prev_pk, &rotation_message(id, prev_pk, self.new_pk), &self.sig)
    }
}
fn encode_chain(chain: &[AdminRotationLink], out: &mut Vec<u8>) -> Option<()> {
    (chain.len() <= MAX_ADMIN_CHAIN).then(|| {
        out.push(chain.len() as u8);
        for l in chain {
            out.extend(l.new_pk);
            out.extend(l.sig);
        }
    })
}
fn decode_chain(r: &mut Reader<'_>) -> Option<Vec<AdminRotationLink>> {
    let n = usize::from(r.u8()?);
    (n <= MAX_ADMIN_CHAIN).then(|| {
        r.read_vec(n, |r| Some(AdminRotationLink { new_pk: r.take::<32>()?, sig: r.take::<64>()? }))
    })?
}
fn revocation_message(id: FleetId, epoch: u32, addr: Address, pk: [u8; 32]) -> Vec<u8> {
    [b"fleetpods-revoke-v1".as_slice(), &id.bytes(), &epoch.to_be_bytes(), &addr.bytes(), &pk]
        .concat()
}
fn revoke_key_aad(
    eph: [u8; 32],
    sh: &[u8],
    target: [u8; 32],
) -> Option<(Zeroizing<[u8; 32]>, Vec<u8>)> {
    let key = hkdf_sha256(Some(&eph), sh, &[REVOKE_SEAL_INFO, &target].concat())?;
    Some((key, [REVOKE_SEAL_INFO, &eph].concat()))
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevocationNotice {
    pub epoch: u32,
    pub admin_pk: [u8; 32],
    pub admin_key_chain: Vec<AdminRotationLink>,
    pub signature: [u8; 64],
}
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
        ret!(!(Self::MIN_WIRE_LEN..=Self::MAX_WIRE_LEN).contains(&self.0.len()), None);
        let (&eph_pk, ct) = self.0.split_first_chunk::<32>()?;
        let (key, aad) =
            revoke_key_aad(eph_pk, device.diffie_hellman(eph_pk)?.as_ref(), device.public())?;
        let clear = aead_open_zero(&key, &aad, ct)?;
        let mut r = Reader::new(&clear);
        let notice = RevocationNotice::decode(&mut r)?;
        r.finish().then_some(notice)
    }
}
impl RevocationNotice {
    pub fn seal_for(&self, target_pk: [u8; 32]) -> Result<SealedRevocation, EnvelopeError> {
        let mut clear = Vec::new();
        self.encode(&mut clear).ok_or(EnvelopeError::Malformed)?;
        let eph = DeviceKeypair::generate();
        let shared = eph.diffie_hellman(target_pk).ok_or(EnvelopeError::WeakPublicKey)?;
        let (key, aad) = revoke_key_aad(eph.public(), shared.as_ref(), target_pk)
            .ok_or(EnvelopeError::Crypto)?;
        let ct = aead_seal_zero(&key, &aad, &clear).ok_or(EnvelopeError::Crypto)?;
        SealedRevocation::from_wire([eph.public().as_slice(), &ct].concat())
            .ok_or(EnvelopeError::Malformed)
    }
    pub fn sign(
        id: FleetId,
        epoch: u32,
        t: Address,
        tpk: [u8; 32],
        a: &AdminKeypair,
        ch: Vec<AdminRotationLink>,
    ) -> Self {
        Self {
            epoch,
            admin_pk: a.public(),
            admin_key_chain: ch,
            signature: a.sign(&revocation_message(id, epoch, t, tpk)),
        }
    }
    pub fn verify(&self, id: FleetId, ep: u32, apk: [u8; 32], loc: Address, dpk: [u8; 32]) -> bool {
        self.epoch > ep
            && verify_admin_continuity(id, apk, self.admin_pk, &self.admin_key_chain).is_ok()
            && verify_ed25519(
                &self.admin_pk,
                &revocation_message(id, self.epoch, loc, dpk),
                &self.signature,
            )
    }
    pub fn encode(&self, out: &mut Vec<u8>) -> Option<()> {
        out.extend(self.epoch.to_be_bytes());
        out.extend(self.admin_pk);
        encode_chain(&self.admin_key_chain, out)?;
        out.extend(self.signature);
        Some(())
    }
    pub fn decode(r: &mut Reader<'_>) -> Option<Self> {
        Some(Self {
            epoch: r.u32()?,
            admin_pk: r.take::<32>()?,
            admin_key_chain: decode_chain(r)?,
            signature: r.take::<64>()?,
        })
    }
}
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RosterMember {
    pub x25519_pk: [u8; 32],
    pub address: Address,
    pub label: String,
}
pub(super) fn validate_member_list(members: &[RosterMember]) -> Result<(), EnvelopeError> {
    ret!(members.is_empty(), Err(EnvelopeError::InvalidMembers));
    ret!(members.len() > MEMBER_LIMIT, Err(EnvelopeError::TooManyMembers));
    let (mut pks, mut addrs) = (BTreeSet::new(), BTreeSet::new());
    for m in members {
        ret!(
            !valid_name(&m.label)
                || m.label.is_empty()
                || m.label.len() > 64
                || !is_contributory_x25519(m.x25519_pk)
                || !pks.insert(m.x25519_pk)
                || !addrs.insert(m.address),
            Err(EnvelopeError::InvalidMembers)
        );
    }
    Ok(())
}
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RosterBody {
    pub id: FleetId,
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
        ret!(
            self.epoch == 0
                || self.admin_key_chain.len() > MAX_ADMIN_CHAIN
                || VerifyingKey::from_bytes(&self.admin_pk).is_err(),
            Err(EnvelopeError::Malformed)
        );
        validate_member_list(&self.members)
    }
    pub fn encode(&self) -> Result<Vec<u8>, EnvelopeError> {
        self.validate()?;
        let mut out = Vec::with_capacity(170 + self.members.len() * 52);
        out.extend(self.id.bytes());
        out.extend(self.epoch.to_be_bytes());
        out.extend(self.prev_hash);
        out.extend(self.issued_at.0.to_be_bytes());
        out.extend(self.admin_pk);
        self.admin_keybox.encode(&mut out);
        encode_chain(&self.admin_key_chain, &mut out).ok_or(EnvelopeError::Malformed)?;
        out.push(self.members.len() as u8);
        for m in &self.members {
            out.extend(m.x25519_pk);
            out.extend(m.address.bytes());
            out.push(m.label.len() as u8);
            out.extend(m.label.as_bytes());
        }
        Ok(out)
    }
    pub fn decode(bytes: &[u8]) -> Result<(Self, &[u8]), EnvelopeError> {
        let mut r = Reader::new(bytes);
        let mal = EnvelopeError::Malformed;
        let (id, epoch, prev_hash, issued_at, admin_pk) = (
            FleetId::new(r.take::<16>().ok_or(mal)?),
            r.u32().ok_or(mal)?,
            r.take::<32>().ok_or(mal)?,
            r.unix().ok_or(mal)?,
            r.take::<32>().ok_or(mal)?,
        );
        let admin_keybox = AdminKeybox::decode(&mut r).ok_or(mal)?;
        let admin_key_chain = decode_chain(&mut r).ok_or(mal)?;
        let count = usize::from(r.u8().ok_or(mal)?);
        ret!(count == 0 || count > MEMBER_LIMIT, Err(EnvelopeError::InvalidMembers));
        let members = r
            .read_vec(count, |r| {
                let (x25519_pk, address, len) = (r.take::<32>()?, r.addr()?, usize::from(r.u8()?));
                (1..=64).contains(&len).then(|| {
                    std::str::from_utf8(r.take_slice(len)?).ok().map(|s| RosterMember {
                        x25519_pk,
                        address,
                        label: s.into(),
                    })
                })?
            })
            .ok_or(mal)?;
        let body = Self {
            id,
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
    member_count.clamp(2, MEMBER_LIMIT).next_power_of_two()
}
pub fn envelope_hash(raw: &[u8]) -> [u8; 32] {
    Sha256::digest(raw).into()
}
pub fn seal_envelope(
    body: &RosterBody,
    fk: &GroupKey,
    signer: &AdminKeypair,
) -> Res<SealedEnvelope> {
    ret!(signer.public() != body.admin_pk, Err(EnvelopeError::InvalidSignature));
    let body_bytes = body.encode()?;
    let eph = DeviceKeypair::generate();
    let (eph_pk, bucket) = (eph.public(), slot_bucket(body.members.len()));
    let slot_aad = [&[ENVELOPE_VERSION][..], &eph_pk].concat();
    let mut slots = Vec::with_capacity(bucket);
    for m in &body.members {
        let shared = eph.diffie_hellman(m.x25519_pk).ok_or(EnvelopeError::WeakPublicKey)?;
        let wk = derive_wrap_key(eph_pk, shared.as_ref(), ENVELOPE_VERSION, m.x25519_pk)?;
        let slot: [u8; SLOT_LEN] = aead_seal_zero(&wk, &slot_aad, fk.as_bytes())
            .and_then(|ct| ct.try_into().ok())
            .ok_or(EnvelopeError::Crypto)?;
        slots.push(slot);
    }
    slots.resize_with(bucket, rand_bytes::<SLOT_LEN>);
    slots.shuffle(&mut OsRng);
    let mut header = Vec::with_capacity(34 + bucket * SLOT_LEN);
    header.push(ENVELOPE_VERSION);
    header.extend(eph_pk);
    header.push(bucket as u8);
    slots.iter().for_each(|s| header.extend(s));
    let sig = signer.sign(&roster_sig_message(&header, &body_bytes));
    let body_len = u16::try_from(body_bytes.len()).map_err(|_| EnvelopeError::Malformed)?;
    let padded = (2 + body_bytes.len() + 64).div_ceil(BODY_PAD_BUCKET) * BODY_PAD_BUCKET;
    let mut pt = Zeroizing::new(vec![0u8; padded]);
    pt[..2].copy_from_slice(&body_len.to_be_bytes());
    pt[2..2 + body_bytes.len()].copy_from_slice(&body_bytes);
    pt[padded - 64..].copy_from_slice(&sig);
    let ct = aead_seal_zero(&*derive_body_key(eph_pk, fk.as_bytes())?, &header, &pt)
        .ok_or(EnvelopeError::Crypto)?;
    let raw = [header, ct].concat();
    (raw.len() <= MAX_ENVELOPE_BYTES).then_some(SealedEnvelope(raw)).ok_or(EnvelopeError::Malformed)
}
pub fn open_envelope(raw: &[u8], device: &DeviceKeypair) -> Result<OpenedEnvelope, EnvelopeError> {
    let mal = EnvelopeError::Malformed;
    ret!(raw.len() < 34 + SLOT_LEN + 16 || raw.len() > MAX_ENVELOPE_BYTES, Err(mal));
    let mut r = Reader::new(raw);
    let (ver, eph_pk, slots) =
        (r.u8().ok_or(mal)?, r.take::<32>().ok_or(mal)?, usize::from(r.u8().ok_or(mal)?));
    let hdr_len = 34 + slots * SLOT_LEN;
    ret!(
        ver != ENVELOPE_VERSION || slots == 0 || slots > MEMBER_LIMIT || raw.len() < hdr_len + 80,
        Err(mal)
    );
    let (header, ct) = raw.split_at(hdr_len);
    let shared = device.diffie_hellman(eph_pk).ok_or(EnvelopeError::WeakPublicKey)?;
    let wk = derive_wrap_key(eph_pk, shared.as_ref(), ver, device.public())?;
    let cipher =
        ChaCha20Poly1305::new_from_slice(wk.as_ref()).map_err(|_| EnvelopeError::Crypto)?;
    let aad = [&[ver][..], &eph_pk].concat();
    let fleet_key = raw[34..hdr_len]
        .as_chunks::<SLOT_LEN>()
        .0
        .iter()
        .find_map(|chunk| {
            let pt = Zeroizing::new(
                cipher
                    .decrypt(Nonce::from_slice(&[0; 12]), Payload { msg: chunk, aad: &aad })
                    .ok()?,
            );
            Some(GroupKey::new(*Zeroizing::new(<[u8; 32]>::try_from(pt.as_slice()).ok()?)))
        })
        .ok_or(EnvelopeError::NotForRecipient)?;
    let pt =
        aead_open_zero(&*derive_body_key(eph_pk, fleet_key.as_bytes())?, header, ct).ok_or(mal)?;
    ret!(pt.len() < 66, Err(mal));
    let body_len = usize::from(u16::from_be_bytes([pt[0], pt[1]]));
    let expected = (2 + body_len + 64).div_ceil(BODY_PAD_BUCKET) * BODY_PAD_BUCKET;
    ret!(
        2 + body_len + 64 > pt.len()
            || pt.len() != expected
            || pt[2 + body_len..pt.len() - 64].iter().any(|&b| b != 0)
            || body_len < 92,
        Err(mal)
    );
    let body_bytes = &pt[2..2 + body_len];
    let admin_pk: [u8; 32] = body_bytes[60..92].try_into().map_err(|_| mal)?;
    let sig: [u8; 64] = pt[pt.len() - 64..].try_into().map_err(|_| mal)?;
    ret!(
        !verify_ed25519(&admin_pk, &roster_sig_message(header, body_bytes), &sig),
        Err(EnvelopeError::InvalidSignature)
    );
    let (body, trailing) = RosterBody::decode(body_bytes)?;
    ret!(!trailing.is_empty(), Err(mal));
    ret!(
        !body.members.iter().any(|m| m.x25519_pk == device.public()),
        Err(EnvelopeError::NotAMember)
    );
    Ok(OpenedEnvelope {
        fleet_key,
        body,
        hash: envelope_hash(raw),
        raw: SealedEnvelope(raw.to_vec()),
    })
}
pub fn verify_transition(cur: (&RosterBody, [u8; 32]), next: (&RosterBody, [u8; 32])) -> Res<()> {
    ret!(next.0.id != cur.0.id, Err(EnvelopeError::ForeignFleet));
    ret!(
        next.0.epoch < cur.0.epoch
            || (next.0.epoch == cur.0.epoch
                && (next.0.issued_at, next.1) <= (cur.0.issued_at, cur.1)),
        Err(EnvelopeError::StaleEpoch)
    );
    verify_admin_continuity(cur.0.id, cur.0.admin_pk, next.0.admin_pk, &next.0.admin_key_chain)
}
pub fn verify_admin_continuity(
    id: FleetId,
    pin: [u8; 32],
    tgt: [u8; 32],
    ch: &[AdminRotationLink],
) -> Res<()> {
    ret!(ch.len() > MAX_ADMIN_CHAIN, Err(EnvelopeError::InvalidSignature));
    let mut seen = BTreeSet::new();
    for (i, link) in ch.iter().enumerate() {
        ret!(
            VerifyingKey::from_bytes(&link.new_pk).is_err()
                || !seen.insert(link.new_pk)
                || verify_ed25519(
                    &link.new_pk,
                    &rotation_message(id, link.new_pk, link.new_pk),
                    &link.sig
                )
                || (i > 0 && !link.verify(id, ch[i - 1].new_pk)),
            Err(EnvelopeError::InvalidSignature)
        );
    }
    let ok = if tgt == pin {
        ch.is_empty() || ch.last().map(|l| l.new_pk) == Some(tgt)
    } else {
        let start = ch.iter().rposition(|l| l.new_pk == pin).map_or(0, |idx| idx + 1);
        start < ch.len() && ch[start].verify(id, pin) && ch.last().map(|l| l.new_pk) == Some(tgt)
    };
    ok.then_some(()).ok_or(EnvelopeError::InvalidSignature)
}
pub fn push_rotation_link(
    ch: &[AdminRotationLink],
    l: AdminRotationLink,
) -> Vec<AdminRotationLink> {
    let mut next = ch.to_vec();
    next.push(l);
    if let Some(n) = next.len().checked_sub(MAX_ADMIN_CHAIN) {
        next.drain(0..n);
    }
    next
}
fn derive_kek(pw: &str, salt: &[u8; 16], profile: u8) -> Res<Zeroizing<[u8; 32]>> {
    let (m, t) = match profile {
        KDF_PROFILE_ARGON2ID_V1 => (65_536, 3),
        #[cfg(any(test, feature = "accept"))]
        KDF_PROFILE_TEST_FAST => (256, 1),
        _ => return Err(EnvelopeError::UnsupportedKdfProfile),
    };
    let params = Params::new(m, t, 1, Some(32)).map_err(|_| EnvelopeError::Crypto)?;
    let mut out = Zeroizing::new([0u8; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(pw.as_bytes(), salt, out.as_mut())
        .map_err(|_| EnvelopeError::Crypto)?;
    Ok(out)
}
fn derive_wrap_key(eph: [u8; 32], sh: &[u8], v: u8, pk: [u8; 32]) -> Res<Zeroizing<[u8; 32]>> {
    hkdf_sha256(Some(&eph), sh, &[b"fleetpods-wrap-v2".as_slice(), &[v], &pk].concat())
        .ok_or(EnvelopeError::Crypto)
}
fn derive_body_key(eph: [u8; 32], fk: &[u8; 32]) -> Res<Zeroizing<[u8; 32]>> {
    hkdf_sha256(Some(&eph), fk, b"fleetpods-roster-body-v2").ok_or(EnvelopeError::Crypto)
}
fn roster_sig_message(header: &[u8], body: &[u8]) -> Vec<u8> {
    [b"fleetpods-roster-sig-v2".as_slice(), &Sha256::digest(header), &Sha256::digest(body)].concat()
}
fn rotation_message(id: FleetId, prev_pk: [u8; 32], new_pk: [u8; 32]) -> Vec<u8> {
    [b"fleetpods-admin-rotate-v2".as_slice(), &id.bytes(), &prev_pk, &new_pk].concat()
}
fn hex8(b: &[u8; 32]) -> String {
    format!("{:02x}{:02x}{:02x}{:02x}", b[0], b[1], b[2], b[3])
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
    fn issue(
        id: FleetId,
        epoch: u32,
        prev_hash: [u8; 32],
        issued_at: u64,
        admin: &AdminKeypair,
        pass: &str,
        key: u8,
        chain: Vec<AdminRotationLink>,
        members: Vec<RosterMember>,
        opener: &DeviceKeypair,
    ) -> (RosterBody, SealedEnvelope, OpenedEnvelope) {
        let body = RosterBody {
            id,
            epoch,
            prev_hash,
            issued_at: UnixMs(issued_at),
            admin_pk: admin.public(),
            admin_keybox: AdminKeybox::wrap(pass, id, admin, KDF_PROFILE_TEST_FAST).unwrap(),
            admin_key_chain: chain,
            members,
        };
        let raw = seal_envelope(&body, &GroupKey::new([key; 32]), admin).unwrap();
        let opened = open_envelope(&raw, opener).unwrap();
        (body, raw, opened)
    }
    #[test]
    fn argon2id_standard_profile_round_trip_and_length_bounds() {
        let (id, admin) = (FleetId::new([7; 16]), AdminKeypair::generate());
        assert_eq!(
            AdminKeybox::wrap("12345", id, &admin, KDF_PROFILE_ARGON2ID_V1).err(),
            Some(EnvelopeError::PassphraseTooShort)
        );
        let kb = AdminKeybox::wrap("hunter", id, &admin, KDF_PROFILE_ARGON2ID_V1).unwrap();
        assert_eq!(
            kb.unwrap_session("hunter", id, admin.public()).unwrap().0.public(),
            admin.public()
        );
        assert_eq!(
            kb.unwrap_session("wrong!", id, admin.public()).err(),
            Some(EnvelopeError::WrongPassphrase)
        );
        assert_eq!(
            kb.unwrap_session("hunter", FleetId::new([8; 16]), admin.public()).err(),
            Some(EnvelopeError::WrongPassphrase)
        );
    }
    #[test]
    fn envelope_round_trip_revocation_tamper_and_ble_size_budgets() {
        let id = FleetId::new([1; 16]);
        let (a, b, c) =
            (DeviceKeypair::generate(), DeviceKeypair::generate(), DeviceKeypair::generate());
        let (admin1, admin2, admin3) =
            (AdminKeypair::generate(), AdminKeypair::generate(), AdminKeypair::generate());
        let two = || vec![member(&a, 1, "omarchy-xps"), member(&b, 2, "omarchy-mbp")];
        let three = || {
            vec![
                member(&a, 1, "omarchy-xps"),
                member(&b, 2, "omarchy-mbp"),
                member(&c, 3, "lg-gram"),
            ]
        };
        let tr = |x: &OpenedEnvelope, y: &OpenedEnvelope| {
            verify_transition((&x.body, x.hash), (&y.body, y.hash))
        };
        let (_, raw1, open_a) =
            issue(id, 1, [0; 32], 1_000, &admin1, "secret", 0x11, vec![], two(), &a);
        assert!(raw1.len() <= 5 * crate::fleet::radio::CHUNK);
        let open_b = open_envelope(&raw1, &b).unwrap();
        assert_eq!((&open_a.fleet_key, open_b.body.members.len()), (&GroupKey::new([0x11; 32]), 2));
        assert_eq!(open_envelope(&raw1, &c).err(), Some(EnvelopeError::NotForRecipient));
        let mut tampered = raw1.to_vec();
        tampered[40] ^= 0x01;
        assert!(open_envelope(&tampered, &a).is_err() || open_envelope(&tampered, &b).is_err());
        let (mut body2, raw2, open_b2) =
            issue(id, 2, open_a.hash, 2_000, &admin1, "secret", 0x22, vec![], three(), &b);
        assert!(raw2.len() <= 6 * crate::fleet::radio::CHUNK);
        body2.members[0].label = "xps".into();
        assert_eq!(
            raw2.len(),
            seal_envelope(&body2, &GroupKey::new([0x22; 32]), &admin1).unwrap().len()
        );
        tr(&open_b, &open_b2).unwrap();
        assert_eq!(open_envelope(&raw2, &c).unwrap().fleet_key, GroupKey::new([0x22; 32]));
        let link1 = AdminRotationLink::sign(id, &admin1, admin2.public());
        let (_, raw3, open_b3) = issue(
            id,
            3,
            open_b2.hash,
            3_000,
            &admin2,
            "secret",
            0x33,
            vec![link1.clone()],
            two(),
            &b,
        );
        assert_eq!(open_envelope(&raw3, &c).err(), Some(EnvelopeError::NotForRecipient));
        tr(&open_b2, &open_b3).unwrap();
        let (_, _, forged) = issue(
            id,
            4,
            open_b3.hash,
            4_000,
            &admin1,
            "evilpw",
            0x99,
            vec![],
            vec![member(&b, 2, "omarchy-mbp"), member(&c, 3, "lg-gram")],
            &b,
        );
        assert_eq!(tr(&open_b3, &forged).err(), Some(EnvelopeError::InvalidSignature));
        assert_eq!(tr(&open_b3, &open_b2).err(), Some(EnvelopeError::StaleEpoch));
        let link2 = AdminRotationLink::sign(id, &admin2, admin3.public());
        let (_, _, open_b4) = issue(
            id,
            4,
            open_b3.hash,
            4_000,
            &admin3,
            "newpass",
            0x44,
            vec![link1, link2],
            two(),
            &b,
        );
        tr(&open_b, &open_b4).unwrap();
        tr(&open_b3, &open_b4).unwrap();
    }
    #[test]
    fn equal_epoch_conflict_converges_deterministically() {
        let id = FleetId::new([9; 16]);
        let (a, b, admin) =
            (DeviceKeypair::generate(), DeviceKeypair::generate(), AdminKeypair::generate());
        let members = vec![member(&a, 1, "xps"), member(&b, 2, "mbp")];
        let (_, _, early) =
            issue(id, 2, [1; 32], 1_000, &admin, "secret", 1, vec![], members.clone(), &a);
        let (_, _, late) = issue(id, 2, [1; 32], 2_000, &admin, "secret", 2, vec![], members, &a);
        assert!(verify_transition((&early.body, early.hash), (&late.body, late.hash)).is_ok());
        assert_eq!(
            verify_transition((&late.body, late.hash), (&early.body, early.hash)).err(),
            Some(EnvelopeError::StaleEpoch)
        );
    }
    #[test]
    fn debug_redacts_device_and_admin_secrets() {
        let (dev, adm) =
            (DeviceKeypair::from_secret([0xab; 32]), AdminKeypair::from_secret([0xcd; 32]));
        let wrap = AdminWrapKey::from_parts([0xef; 32], [0x12; 16], KDF_PROFILE_TEST_FAST);
        let sess = AdminSession { keypair: adm.clone(), wrap_key: wrap.clone() };
        assert!(!format!("{dev:?}").contains("abab") && !format!("{adm:?}").contains("cdcd"));
        assert!(!format!("{wrap:?}").contains("efef"));
        assert!(!format!("{sess:?}").contains("cdcd") && !format!("{sess:?}").contains("efef"));
    }
    #[test]
    fn admin_session_wraps_rotated_key_without_reprompting_passphrase() {
        let (id, admin1, admin2) =
            (FleetId::new([0x44; 16]), AdminKeypair::generate(), AdminKeypair::generate());
        let (box1, wrap1) =
            AdminKeybox::wrap_session("hunter2", id, &admin1, KDF_PROFILE_TEST_FAST).unwrap();
        let sess1 = AdminSession { keypair: admin1, wrap_key: wrap1 };
        let encoded = sess1.encode();
        let decoded = AdminSession::decode(&encoded).unwrap();
        assert_eq!(decoded, sess1);
        assert!(AdminSession::decode(&encoded[..32]).is_none());
        let box2 = AdminKeybox::wrap_with_key(&decoded.wrap_key, id, &admin2).unwrap();
        assert_ne!(box1.nonce, box2.nonce);
        let (opened2, wrap2) = box2.unwrap_session("hunter2", id, admin2.public()).unwrap();
        assert_eq!((opened2.public(), &wrap2), (admin2.public(), &decoded.wrap_key));
        assert_eq!(
            box2.unwrap_session("wrongpw", id, admin2.public()).err(),
            Some(EnvelopeError::WrongPassphrase)
        );
    }
    #[test]
    fn non_canonical_padding_and_invalid_admin_chains_are_rejected() {
        let id = FleetId::new([0x55; 16]);
        let (a, b) = (DeviceKeypair::generate(), DeviceKeypair::generate());
        let (admin1, admin2) = (AdminKeypair::generate(), AdminKeypair::generate());
        let (_, raw, _) = issue(
            id,
            1,
            [0; 32],
            1_000,
            &admin1,
            "secret",
            0x33,
            vec![],
            vec![member(&a, 1, "xps"), member(&b, 2, "gram")],
            &a,
        );
        let hdr_len = 34 + usize::from(raw[33]) * SLOT_LEN;
        let header = &raw[..hdr_len];
        let body_key = derive_body_key(raw[1..33].try_into().unwrap(), &[0x33; 32]).unwrap();
        let pt = aead_open_zero(&body_key, header, &raw[hdr_len..]).unwrap();
        let bloated = [&pt[..pt.len() - 64], &[0; BODY_PAD_BUCKET], &pt[pt.len() - 64..]].concat();
        let forged = [header, &aead_seal_zero(&body_key, header, &bloated).unwrap()].concat();
        assert_eq!(open_envelope(&forged, &a).err(), Some(EnvelopeError::Malformed));
        let ok = |f: &AdminKeypair, t: &AdminKeypair, c: &[AdminRotationLink]| {
            verify_admin_continuity(id, f.public(), t.public(), c).is_ok()
        };
        let self_link = AdminRotationLink::sign(id, &admin1, admin1.public());
        assert!(!self_link.verify(id, admin1.public()) && !ok(&admin1, &admin1, &[self_link]));
        let (l12, l21) = (
            AdminRotationLink::sign(id, &admin1, admin2.public()),
            AdminRotationLink::sign(id, &admin2, admin1.public()),
        );
        assert!(!ok(&admin1, &admin2, &[l12.clone(), l21.clone(), l12.clone()]));
        let f_a1 = AdminRotationLink { new_pk: admin1.public(), sig: [0; 64] };
        let b_a2 = AdminRotationLink { new_pk: admin2.public(), sig: [0; 64] };
        assert!(ok(&admin1, &admin2, &[f_a1.clone(), l12.clone()]));
        assert!(ok(&admin1, &admin1, &[b_a2, l21]));
        assert!(!ok(&admin1, &admin2, &[l12.clone(), f_a1, l12]));
    }
}
