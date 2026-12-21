use super::crypto::{
    aead_open_zero, aead_seal_zero, hkdf_sha256, rand_bytes, Key32, Reader, SecretBytes,
};
use super::members::{GroupKey, MEMBER_LIMIT};
use crate::types::{valid_name, Address, FleetId, UnixMs};
use argon2::{Algorithm, Argon2, Params, Version};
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
wire_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum EnvelopeError => message {
        PassphraseTooShort = "Passphrase must be at least 6 characters.",
        PassphraseTooLong = "Passphrase is too long.",
        WrongPassphrase = "Incorrect fleet passphrase.",
        UnsupportedKdfProfile = "Unsupported fleet passphrase format.",
        InvalidMembers = "Invalid fleet member list.",
        TooManyMembers = "Fleet member limit reached.",
        WeakPublicKey = "Invalid peer public key.",
        NotForRecipient = "Envelope is not addressed to this computer.",
        Malformed = "Malformed fleet roster envelope.",
        InvalidSignature = "Fleet roster signature verification failed.",
        ForeignFleet = "Roster belongs to a different fleet.",
        StaleEpoch = "Roster update is older than current fleet state.",
        NotAMember = "This computer is not listed in the fleet roster.",
        Crypto = "Fleet cryptography operation failed.",
    }
}
sealed_wire!(SealedEnvelope, |b| !b.is_empty()
    && b.len() <= MAX_ENVELOPE_BYTES
    && b[0] == ENVELOPE_VERSION);
impl Deref for SealedEnvelope {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.0
    }
}
impl SealedEnvelope {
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
        write!(f, "AdminWrapKey {{ profile: {}, key: [redacted] }}", self.profile)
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
        write!(f, "AdminSession {{ public: {}, secret: [redacted] }}", hex8(&self.keypair.public()))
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
type Chain = Vec<AdminRotationLink>;
fn keybox_key_aad(
    id: FleetId,
    pk: [u8; 32],
    w: (u8, &[u8; 16], &[u8; 12]),
    kek: &[u8; 32],
) -> Res<(Key32, Vec<u8>)> {
    let info = [b"fleetpods-admin-v2".as_slice(), &id.bytes(), &pk].concat();
    let key = hkdf_sha256(Some(w.2), kek, &info).ok_or(EnvelopeError::Crypto)?;
    Ok((key, [&info[..], &[w.0], w.1, w.2].concat()))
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
            keybox_key_aad(id, admin.public(), (w.profile, &w.salt, &nonce), w.key_bytes())?;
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
        let (key, aad) = keybox_key_aad(id, pk, (self.profile, &self.salt, &self.nonce), &kek)?;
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
        out.extend([self.profile]);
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
fn revoke_key_aad(eph: [u8; 32], sh: &[u8], tgt: [u8; 32]) -> Option<(Key32, Vec<u8>)> {
    let key = hkdf_sha256(Some(&eph), sh, &[REVOKE_SEAL_INFO, &tgt].concat())?;
    Some((key, [REVOKE_SEAL_INFO, &eph].concat()))
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevocationNotice {
    pub epoch: u32,
    pub admin_pk: [u8; 32],
    pub admin_key_chain: Vec<AdminRotationLink>,
    pub signature: [u8; 64],
}
sealed_wire!(SealedRevocation, |b| (Self::MIN_WIRE_LEN..=Self::MAX_WIRE_LEN).contains(&b.len()));
impl SealedRevocation {
    pub const MIN_WIRE_LEN: usize = 32 + 101 + 16;
    pub const MAX_WIRE_LEN: usize = 32 + 101 + MAX_ADMIN_CHAIN * ROTATION_LINK_LEN + 16;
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
    pub fn decode(bytes: &[u8]) -> Res<(Self, &[u8])> {
        let (mut r, mal) = (Reader::new(bytes), EnvelopeError::Malformed);
        let body = Self {
            id: FleetId::new(r.take::<16>().ok_or(mal)?),
            epoch: r.u32().ok_or(mal)?,
            prev_hash: r.take::<32>().ok_or(mal)?,
            issued_at: r.unix().ok_or(mal)?,
            admin_pk: r.take::<32>().ok_or(mal)?,
            admin_keybox: AdminKeybox::decode(&mut r).ok_or(mal)?,
            admin_key_chain: decode_chain(&mut r).ok_or(mal)?,
            members: {
                let n = usize::from(r.u8().ok_or(mal)?);
                ret!(n == 0 || n > MEMBER_LIMIT, Err(EnvelopeError::InvalidMembers));
                r.read_vec(n, |r| {
                    Some(RosterMember {
                        x25519_pk: r.take::<32>()?,
                        address: r.addr()?,
                        label: r.read_str_u8(64)?.into(),
                    })
                })
                .ok_or(mal)?
            },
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
pub fn seal_envelope(b: &RosterBody, k: &GroupKey, s: &AdminKeypair) -> Res<SealedEnvelope> {
    ret!(s.public() != b.admin_pk, Err(EnvelopeError::InvalidSignature));
    let body_bytes = b.encode()?;
    let eph = DeviceKeypair::generate();
    let (eph_pk, bucket) = (eph.public(), slot_bucket(b.members.len()));
    let slot_aad = [&[ENVELOPE_VERSION][..], &eph_pk].concat();
    let mut slots = Vec::with_capacity(bucket);
    for m in &b.members {
        let sh = eph.diffie_hellman(m.x25519_pk).ok_or(EnvelopeError::WeakPublicKey)?;
        let wk = derive_wrap_key(eph_pk, sh.as_ref(), ENVELOPE_VERSION, m.x25519_pk)?;
        let slot: [u8; SLOT_LEN] = aead_seal_zero(&wk, &slot_aad, k.as_bytes())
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
    let sig = s.sign(&roster_sig_message(&header, &body_bytes));
    let body_len = u16::try_from(body_bytes.len()).map_err(|_| EnvelopeError::Malformed)?;
    let padded = (2 + body_bytes.len() + 64).div_ceil(BODY_PAD_BUCKET) * BODY_PAD_BUCKET;
    let mut pt = Zeroizing::new(vec![0u8; padded]);
    pt[..2].copy_from_slice(&body_len.to_be_bytes());
    pt[2..2 + body_bytes.len()].copy_from_slice(&body_bytes);
    pt[padded - 64..].copy_from_slice(&sig);
    let ct = aead_seal_zero(&*derive_body_key(eph_pk, k.as_bytes())?, &header, &pt)
        .ok_or(EnvelopeError::Crypto)?;
    let raw = [header, ct].concat();
    (raw.len() <= MAX_ENVELOPE_BYTES).then_some(SealedEnvelope(raw)).ok_or(EnvelopeError::Malformed)
}
pub fn open_envelope(raw: &[u8], device: &DeviceKeypair) -> Res<OpenedEnvelope> {
    let mal = EnvelopeError::Malformed;
    ret!(raw.len() < 34 + SLOT_LEN + 16 || raw.len() > MAX_ENVELOPE_BYTES, Err(mal));
    let (ver, eph_pk, slots) = (raw[0], raw[1..33].try_into().unwrap(), usize::from(raw[33]));
    let hdr_len = 34 + slots * SLOT_LEN;
    ret!(
        ver != ENVELOPE_VERSION || slots == 0 || slots > MEMBER_LIMIT || raw.len() < hdr_len + 80,
        Err(mal)
    );
    let (header, ct) = raw.split_at(hdr_len);
    let shared = device.diffie_hellman(eph_pk).ok_or(EnvelopeError::WeakPublicKey)?;
    let (wk, aad) = (
        derive_wrap_key(eph_pk, shared.as_ref(), ver, device.public())?,
        [&[ver][..], &eph_pk].concat(),
    );
    let fleet_key = raw[34..hdr_len]
        .as_chunks::<SLOT_LEN>()
        .0
        .iter()
        .find_map(|c| aead_open_zero(&wk, &aad, c)?.as_slice().try_into().ok().map(GroupKey::new))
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
    let admin_pk: [u8; 32] = body_bytes[60..92].try_into().unwrap();
    let sig: [u8; 64] = pt[pt.len() - 64..].try_into().unwrap();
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
    let err = EnvelopeError::InvalidSignature;
    ret!(ch.len() > MAX_ADMIN_CHAIN, Err(err));
    let mut seen = BTreeSet::new();
    for (i, l) in ch.iter().enumerate() {
        ret!(
            VerifyingKey::from_bytes(&l.new_pk).is_err()
                || !seen.insert(l.new_pk)
                || verify_ed25519(&l.new_pk, &rotation_message(id, l.new_pk, l.new_pk), &l.sig)
                || (i > 0 && !l.verify(id, ch[i - 1].new_pk)),
            Err(err)
        );
    }
    let ok = if tgt == pin {
        ch.is_empty() || ch.last().map(|l| l.new_pk) == Some(tgt)
    } else {
        let s = ch.iter().rposition(|l| l.new_pk == pin).map_or(0, |i| i + 1);
        s < ch.len() && ch[s].verify(id, pin) && ch.last().map(|l| l.new_pk) == Some(tgt)
    };
    ok.then_some(()).ok_or(err)
}
pub fn push_rotation_link(ch: &[AdminRotationLink], l: AdminRotationLink) -> Chain {
    let mut next = ch.to_vec();
    next.push(l);
    if let Some(n) = next.len().checked_sub(MAX_ADMIN_CHAIN) {
        next.drain(0..n);
    }
    next
}
fn derive_kek(pw: &str, salt: &[u8; 16], profile: u8) -> Res<Key32> {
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
fn derive_wrap_key(eph: [u8; 32], sh: &[u8], v: u8, pk: [u8; 32]) -> Res<Key32> {
    hkdf_sha256(Some(&eph), sh, &[b"fleetpods-wrap-v2".as_slice(), &[v], &pk].concat())
        .ok_or(EnvelopeError::Crypto)
}
fn derive_body_key(eph: [u8; 32], fk: &[u8; 32]) -> Res<Key32> {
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
    use crate::fleet::testutil::{adm, body, dev, fid, issue};
    use EnvelopeError::*;
    fn with(mut b: RosterBody, prev: [u8; 32], at: u64, ch: Vec<AdminRotationLink>) -> RosterBody {
        (b.prev_hash, b.issued_at, b.admin_key_chain) = (prev, UnixMs(at), ch);
        b
    }
    fn tr(x: &OpenedEnvelope, y: &OpenedEnvelope) -> Res<()> {
        verify_transition((&x.body, x.hash), (&y.body, y.hash))
    }
    #[test]
    fn argon2id_standard_profile_round_trip_and_length_bounds() {
        let (id, a, p) = (fid(7), AdminKeypair::generate(), KDF_PROFILE_ARGON2ID_V1);
        assert_eq!(AdminKeybox::wrap("12345", id, &a, p).err(), Some(PassphraseTooShort));
        let kb = AdminKeybox::wrap("hunter", id, &a, p).unwrap();
        assert_eq!(kb.unwrap_session("hunter", id, a.public()).unwrap().0.public(), a.public());
        assert_eq!(kb.unwrap_session("wrong!", id, a.public()).err(), Some(WrongPassphrase));
        assert_eq!(kb.unwrap_session("hunter", fid(8), a.public()).err(), Some(WrongPassphrase));
    }
    #[test]
    fn envelope_round_trip_revocation_tamper_and_ble_size_budgets() {
        let (id, a1, a2, a3) = (fid(1), adm(1), adm(2), adm(3));
        let two = [(1, "omarchy-xps"), (2, "omarchy-mbp")];
        let three = [(1, "omarchy-xps"), (2, "omarchy-mbp"), (3, "lg-gram")];
        let (_, r1, oa) = issue(body(1, 1, &a1, &two), 0x11, &a1, 1);
        assert!(r1.len() <= 5 * crate::fleet::radio::CHUNK);
        let ob = open_envelope(&r1, &dev(2)).unwrap();
        assert_eq!((&oa.fleet_key, ob.body.members.len()), (&GroupKey::new([0x11; 32]), 2));
        assert_eq!(open_envelope(&r1, &dev(3)).err(), Some(NotForRecipient));
        let mut tam = r1.to_vec();
        tam[40] ^= 0x01;
        assert!(open_envelope(&tam, &dev(1)).is_err() || open_envelope(&tam, &dev(2)).is_err());
        let (mut b2, r2, o2) =
            issue(with(body(1, 2, &a1, &three), oa.hash, 2_000, vec![]), 0x22, &a1, 2);
        assert!(r2.len() <= 6 * crate::fleet::radio::CHUNK);
        b2.members[0].label = "xps".into();
        assert_eq!(r2.len(), seal_envelope(&b2, &GroupKey::new([0x22; 32]), &a1).unwrap().len());
        assert!(tr(&ob, &o2).is_ok());
        assert_eq!(open_envelope(&r2, &dev(3)).unwrap().fleet_key, GroupKey::new([0x22; 32]));
        let l1 = AdminRotationLink::sign(id, &a1, a2.public());
        let (_, r3, o3) =
            issue(with(body(1, 3, &a2, &two), o2.hash, 3_000, vec![l1.clone()]), 0x33, &a2, 2);
        assert!(open_envelope(&r3, &dev(3)).err() == Some(NotForRecipient) && tr(&o2, &o3).is_ok());
        let fb =
            with(body(1, 4, &a1, &[(2, "omarchy-mbp"), (3, "lg-gram")]), o3.hash, 4_000, vec![]);
        let (_, _, forged) = issue(fb, 0x99, &a1, 2);
        assert_eq!(
            (tr(&o3, &forged).err(), tr(&o3, &o2).err()),
            (Some(InvalidSignature), Some(StaleEpoch))
        );
        let l2 = AdminRotationLink::sign(id, &a2, a3.public());
        let (_, _, o4) =
            issue(with(body(1, 4, &a3, &two), o3.hash, 4_000, vec![l1, l2]), 0x44, &a3, 2);
        assert!(tr(&ob, &o4).is_ok() && tr(&o3, &o4).is_ok());
    }
    #[test]
    fn equal_epoch_conflict_converges_deterministically() {
        let (a, h) = (adm(9), [(1, "xps"), (2, "mbp")]);
        let (_, _, e) = issue(with(body(9, 2, &a, &h), [1; 32], 1_000, vec![]), 1, &a, 1);
        let (_, _, l) = issue(with(body(9, 2, &a, &h), [1; 32], 2_000, vec![]), 2, &a, 1);
        assert!(tr(&e, &l).is_ok() && tr(&l, &e).err() == Some(StaleEpoch));
    }
    #[test]
    fn debug_redacts_device_and_admin_secrets() {
        let (d, a) = (dev(0xab), adm(0xcd));
        let w = AdminWrapKey::from_parts([0xef; 32], [0x12; 16], KDF_PROFILE_TEST_FAST);
        let s = AdminSession { keypair: a.clone(), wrap_key: w.clone() };
        assert!(!format!("{d:?}").contains("abab") && !format!("{a:?}").contains("cdcd"));
        assert!(!format!("{w:?}").contains("efef") && !format!("{s:?}").contains("cdcd"));
        assert!(!format!("{s:?}").contains("efef"));
    }
    #[test]
    fn admin_session_wraps_rotated_key_without_reprompting_passphrase() {
        let (id, a1, a2) = (fid(0x44), adm(1), adm(2));
        let (b1, w1) =
            AdminKeybox::wrap_session("hunter2", id, &a1, KDF_PROFILE_TEST_FAST).unwrap();
        let s1 = AdminSession { keypair: a1, wrap_key: w1 };
        let enc = s1.encode();
        let dec = AdminSession::decode(&enc).unwrap();
        assert!(dec == s1 && AdminSession::decode(&enc[..32]).is_none());
        let b2 = AdminKeybox::wrap_with_key(&dec.wrap_key, id, &a2).unwrap();
        assert_ne!(b1.nonce, b2.nonce);
        let (o2, w2) = b2.unwrap_session("hunter2", id, a2.public()).unwrap();
        assert_eq!((o2.public(), &w2), (a2.public(), &dec.wrap_key));
        assert_eq!(b2.unwrap_session("wrongpw", id, a2.public()).err(), Some(WrongPassphrase));
    }
    #[test]
    fn non_canonical_padding_and_invalid_admin_chains_are_rejected() {
        let (id, a1, a2) = (fid(0x55), adm(1), adm(2));
        let (_, raw, _) = issue(body(0x55, 1, &a1, &[(1, "xps"), (2, "gram")]), 0x33, &a1, 1);
        let n = 34 + usize::from(raw[33]) * SLOT_LEN;
        let (hdr, bk) =
            (&raw[..n], derive_body_key(raw[1..33].try_into().unwrap(), &[0x33; 32]).unwrap());
        let pt = aead_open_zero(&bk, hdr, &raw[n..]).unwrap();
        let bloated = [&pt[..pt.len() - 64], &[0; BODY_PAD_BUCKET], &pt[pt.len() - 64..]].concat();
        let forged = [hdr, &aead_seal_zero(&bk, hdr, &bloated).unwrap()].concat();
        assert_eq!(open_envelope(&forged, &dev(1)).err(), Some(Malformed));
        let ok = |f: &AdminKeypair, t: &AdminKeypair, c: &[AdminRotationLink]| {
            verify_admin_continuity(id, f.public(), t.public(), c).is_ok()
        };
        let self_l = AdminRotationLink::sign(id, &a1, a1.public());
        assert!(!self_l.verify(id, a1.public()) && !ok(&a1, &a1, &[self_l]));
        let l12 = AdminRotationLink::sign(id, &a1, a2.public());
        let l21 = AdminRotationLink::sign(id, &a2, a1.public());
        assert!(!ok(&a1, &a2, &[l12.clone(), l21.clone(), l12.clone()]));
        let f1 = AdminRotationLink { new_pk: a1.public(), sig: [0; 64] };
        let b2 = AdminRotationLink { new_pk: a2.public(), sig: [0; 64] };
        assert!(ok(&a1, &a2, &[f1.clone(), l12.clone()]) && ok(&a1, &a1, &[b2, l21]));
        assert!(!ok(&a1, &a2, &[l12.clone(), f1, l12]));
    }
}
