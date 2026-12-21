use super::envelope::{is_contributory_x25519, DeviceKeypair};
use super::members::Fleet;
use crate::types::{Address, InvitationId, UnixMs};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use hkdf::Hkdf;
use hmac::{digest::CtOutput, Hmac, Mac};
use rand::rngs::OsRng;
use rand::RngCore;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use std::collections::BTreeMap;
use std::fmt;
use std::ops::Deref;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};
pub const FLEET_SERVICE_UUID: &str = "bf3f771e-2938-4a3e-b227-746d5d706f64";
pub const ENROLLMENT_CONTEXT: &str = "omnipods-fleet-v1";
pub const KEYRING_SCHEMA: &str = "io.github.danmacdonald.omnipods.Pairing";
pub const KEYRING_APP: &str = "omnipods";
pub const ROUTE_DOMAIN: &[u8] = b"omnipods-routing-v1";
pub const ROSTER_ACK_DOMAIN: &[u8] = b"omnipods-roster-ack-v2";
macro_rules! redacted_secret {
    ($name:ident, $inner:ty, $target:ty, $as_fn:ident, $slice:ident) => {
        #[derive(Clone, PartialEq, Eq)]
        pub struct $name(Zeroizing<$inner>);
        impl $name {
            pub fn new(v: $inner) -> Self {
                Self(Zeroizing::new(v))
            }
            pub fn $as_fn(&self) -> &$target {
                self.0.$slice()
            }
            pub fn is_empty(&self) -> bool {
                self.0.is_empty()
            }
        }
        impl Deref for $name {
            type Target = $target;
            fn deref(&self) -> &$target {
                self.0.$slice()
            }
        }
        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("[redacted]")
            }
        }
    };
}
redacted_secret!(SecretText, String, str, as_str, as_str);
redacted_secret!(SecretBytes, Vec<u8>, [u8], as_bytes, as_slice);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthenticatedPeerKey(pub [u8; 32]);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RosterAckProof {
    pub epoch: u32,
    pub hash_prefix: [u8; 8],
    pub mac: [u8; 16],
}
sealed_wire!(SealedRosterAck, |b| b.len() == Self::WIRE_LEN);
impl SealedRosterAck {
    pub const WIRE_LEN: usize = 1 + 12 + 28 + 16;
    pub fn open(&self, keys: &FleetKeys) -> Option<RosterAckProof> {
        let clear = keys.open_fixed(2, 28, ROSTER_ACK_DOMAIN, &self.0)?;
        let mut r = Reader::new(&clear);
        let p =
            RosterAckProof { epoch: r.u32()?, hash_prefix: r.take::<8>()?, mac: r.take::<16>()? };
        r.finish().then_some(p)
    }
}
pub(super) type Key32 = Zeroizing<[u8; 32]>;
type H = Hmac<Sha256>;
impl RosterAckProof {
    fn mac_for(k: &FleetKeys, ep: u32, p: &[u8; 8], a: [Address; 2], dh: &[u8; 32]) -> H {
        let mut ikm = Zeroizing::new([0u8; 64]);
        ikm[..32].copy_from_slice(dh);
        ikm[32..].copy_from_slice(&k.key);
        let key = hkdf_sha256(Some(&k.id), ikm.as_ref(), b"fleetpods-roster-ack-key-v2").unwrap();
        let parts: [&[u8]; 6] =
            [b"fleetpods-roster-ack-v2", &k.id, &ep.to_be_bytes(), p, &a[0].bytes(), &a[1].bytes()];
        hmac_sha256(key.as_ref(), &parts).unwrap()
    }
    pub fn sign(
        k: &FleetKeys,
        e: u32,
        h: &[u8; 32],
        s: Address,
        t: Address,
        dh: &[u8; 32],
    ) -> Self {
        let hash_prefix: [u8; 8] = h[..8].try_into().unwrap();
        Self { epoch: e, hash_prefix, mac: mac16(Self::mac_for(k, e, &hash_prefix, [s, t], dh)) }
    }
    pub fn seal_wire(&self, keys: &FleetKeys) -> Option<SealedRosterAck> {
        let clear = [&self.epoch.to_be_bytes()[..], &self.hash_prefix, &self.mac].concat();
        SealedRosterAck::from_wire(keys.seal(2, ROSTER_ACK_DOMAIN, &clear)?)
    }
    pub fn verify(
        &self,
        k: &FleetKeys,
        ep: u32,
        h: &[u8; 32],
        s: Address,
        t: Address,
        dh: &[u8; 32],
    ) -> bool {
        self.epoch == ep
            && self.hash_prefix == h[..8]
            && Self::mac_for(k, self.epoch, &self.hash_prefix, [s, t], dh)
                .verify_truncated_left(&self.mac)
                .is_ok()
    }
}
pub(crate) struct RosterChannel<'a> {
    fleet: &'a Fleet,
    shared: Zeroizing<[u8; 32]>,
    local: Address,
    peer: Address,
}
impl<'a> RosterChannel<'a> {
    pub fn new(fleet: &'a Fleet, d: &DeviceKeypair, local: Address, peer: Address) -> Option<Self> {
        let pk = fleet.member(peer)?.x25519_pk;
        (peer != local && fleet.member(local)?.x25519_pk == d.public() && pk != d.public())
            .then(|| Some(Self { fleet, shared: d.diffie_hellman(pk)?, local, peer }))?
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
        let key = hkdf_sha256(Some(self.fleet.key.as_bytes()), self.shared.as_ref(), &info)?;
        hmac_sha256(key.as_ref(), &[challenge])
    }
    pub fn proof(&self, challenge: &[u8; 16]) -> Option<[u8; 16]> {
        Some(mac16(self.proof_hmac(self.local, self.peer, challenge)?))
    }
    pub fn verify_proof(&self, challenge: &[u8; 16], tag: &[u8; 16]) -> bool {
        self.proof_hmac(self.peer, self.local, challenge)
            .is_some_and(|m| m.verify_truncated_left(tag).is_ok())
    }
}
pub fn enrollment_context(
    id: InvitationId,
    init: bool,
    l: Address,
    p: Address,
    ln: &str,
    pn: &str,
    att: u8,
) -> Vec<u8> {
    let (ia, ja, iname, jname) = if init { (l, p, ln, pn) } else { (p, l, pn, ln) };
    let mut items = vec![
        json!(ENROLLMENT_CONTEXT),
        json!(id.hex()),
        json!(ia.display()),
        json!(ja.display()),
        json!(iname),
        json!(jname),
    ];
    if att > 0 {
        items.push(json!(att));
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
pub(crate) struct Dismissal {
    local: Zeroizing<[u8; 32]>,
    peer: CtOutput<Hmac<Sha256>>,
    pub sealed_done: Option<Vec<u8>>,
}
impl Dismissal {
    pub fn local_bytes(&self) -> [u8; 32] {
        *self.local
    }
    pub fn accepts(&self, proof: [u8; 32]) -> bool {
        self.peer == CtOutput::new(proof.into())
    }
}
impl Pake {
    pub fn start(initiator: bool, code: &[u8], context: &[u8]) -> (Self, Vec<u8>) {
        let id = |r: &[u8]| [ENROLLMENT_CONTEXT.as_bytes(), b"/", r, b"/", context].concat();
        let (inv, join, pw) = (id(b"inviter"), id(b"joiner"), Password::new(code));
        let (i, j) = (Identity::new(&inv), Identity::new(&join));
        let (pending, msg) =
            if initiator { Spake2::start_a(&pw, &i, &j) } else { Spake2::start_b(&pw, &i, &j) };
        (Self { state: PakeState::Pending(pending), context: context.to_vec(), initiator }, msg)
    }
    pub fn finish(&mut self, message: &[u8]) -> bool {
        let PakeState::Pending(p) = std::mem::replace(&mut self.state, PakeState::Failed) else {
            return false;
        };
        let Ok(shared) = p.finish(message).map(Zeroizing::new) else { return false };
        let info = [ENROLLMENT_CONTEXT.as_bytes(), b"/session"].concat();
        let Some(key) = hkdf_sha256(Some(&self.context), &shared, &info) else { return false };
        self.state = PakeState::Ready(key);
        true
    }
    pub fn is_ready(&self) -> bool {
        matches!(self.state, PakeState::Ready(_))
    }
    fn key(&self) -> Option<&[u8; 32]> {
        let PakeState::Ready(k) = &self.state else { return None };
        Some(k)
    }
    pub fn seal_response_pk(&self, pk: [u8; 32]) -> Option<[u8; 48]> {
        (!self.initiator && is_contributory_x25519(pk)).then(|| {
            let subkey = hkdf_sha256(None, self.key()?, b"joiner-pk")?;
            aead_seal_zero(&subkey, &self.context, &pk)?.try_into().ok()
        })?
    }
    pub fn open_response_pk(&self, sealed: &[u8; 48]) -> Option<AuthenticatedPeerKey> {
        let subkey = self.initiator.then(|| hkdf_sha256(None, self.key()?, b"joiner-pk"))??;
        let pk: [u8; 32] =
            aead_open_zero(&subkey, &self.context, sealed)?.as_slice().try_into().ok()?;
        is_contributory_x25519(pk).then_some(AuthenticatedPeerKey(pk))
    }
    fn grant_mac(&self, initiator: bool, envelope: &[u8]) -> Option<Hmac<Sha256>> {
        let mut mac = self.mac(initiator)?;
        mac.update(b"/grant/");
        mac.update(&Sha256::digest(envelope));
        Some(mac)
    }
    pub fn grant_tag(&self, envelope: &[u8]) -> Option<[u8; 16]> {
        Some(mac16(self.grant_mac(self.initiator, envelope)?))
    }
    pub fn verify_grant_tag(&self, envelope: &[u8], tag: &[u8; 16]) -> bool {
        self.grant_mac(!self.initiator, envelope)
            .is_some_and(|m| m.verify_truncated_left(tag).is_ok())
    }
    pub(super) fn dismissal(&self) -> Option<Dismissal> {
        let proof = |init| {
            let mut m = self.mac(init)?;
            m.update(b"/dismiss");
            Some(m.finalize())
        };
        Some(Dismissal {
            local: Zeroizing::new(proof(self.initiator)?.into_bytes().into()),
            peer: proof(!self.initiator)?,
            sealed_done: if self.initiator { None } else { Some(self.seal(b"done")?) },
        })
    }
    fn mac(&self, initiator: bool) -> Option<Hmac<Sha256>> {
        hmac_sha256(
            self.key()?,
            &[if initiator { b"inviter-confirm" } else { b"joiner-confirm" }, &self.context],
        )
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
    fn ctx(&self, version: u8, domain: &[u8]) -> Vec<u8> {
        [domain, &[version], &self.id].concat()
    }
    pub fn seal(&self, version: u8, domain: &[u8], body: &[u8]) -> Option<Vec<u8>> {
        let ctx = self.ctx(version, domain);
        let ct = hkdf_aead(Some(&self.id), &self.key, &ctx, &ctx, true, body)?;
        Some([&[version][..], &ct].concat())
    }
    pub fn open(&self, version: u8, domain: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
        let ctx = self.ctx(version, domain);
        hkdf_aead(Some(&self.id), &self.key, &ctx, &ctx, false, sealed)
    }
    pub fn open_fixed(&self, v: u8, len: usize, dom: &[u8], pkt: &[u8]) -> Option<Vec<u8>> {
        (pkt.len() == len + 29 && pkt.first() == Some(&v))
            .then(|| self.open(v, dom, &pkt[1..]).filter(|b| b.len() == len))?
    }
}
pub fn cap_oldest<K: Ord + Copy, V, T: Ord>(
    m: &mut BTreeMap<K, V>,
    lim: usize,
    k: impl Fn(&V) -> T,
) {
    while m.len() > lim {
        let Some(old) = m.iter().min_by_key(|(_, v)| k(v)).map(|(&k, _)| k) else { break };
        m.remove(&old);
    }
}
pub struct Reader<'a>(&'a [u8]);
macro_rules! read_ints {
    ($($m:ident => $t:ty : $f:ident),+) => {
        $(pub fn $m(&mut self) -> Option<$t> { Some(<$t>::$f(self.take()?)) })+
    };
}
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
    read_ints!(u16 => u16: from_be_bytes, u16_le => u16: from_le_bytes, u32 => u32: from_be_bytes, u64 => u64: from_be_bytes);
    pub fn unix(&mut self) -> Option<UnixMs> {
        Some(UnixMs(self.u64()?))
    }
    pub fn addr(&mut self) -> Option<Address> {
        Address::new(self.take::<6>()?)
    }
    pub fn opt_addr(&mut self) -> Option<Option<Address>> {
        let b = self.take::<6>()?;
        Some(if b == [0; 6] { None } else { Some(Address::new(b)?) })
    }
    pub fn take_slice(&mut self, len: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(len)?;
        self.0 = tail;
        Some(head)
    }
    pub fn read_vec<T>(
        &mut self,
        n: usize,
        mut f: impl FnMut(&mut Self) -> Option<T>,
    ) -> Option<Vec<T>> {
        (0..n).map(|_| f(self)).collect()
    }
    pub fn read_str_u8(&mut self, max: usize) -> Option<&'a str> {
        let len = usize::from(self.u8()?);
        (1..=max).contains(&len).then(|| std::str::from_utf8(self.take_slice(len)?).ok())?
    }
    pub fn read_bytes_u8(&mut self) -> Option<Vec<u8>> {
        let len = usize::from(self.u8().filter(|&n| n > 0)?);
        Some(self.take_slice(len)?.to_vec())
    }
    pub fn read_opt_bytes_u8(&mut self) -> Option<Option<Vec<u8>>> {
        let len = usize::from(self.u8()?);
        Some(if len == 0 { None } else { Some(self.take_slice(len)?.to_vec()) })
    }
    pub fn finish(self) -> bool {
        self.0.is_empty()
    }
    pub fn rest(self) -> &'a [u8] {
        self.0
    }
}
pub fn fresh_within(sent: UnixMs, now: UnixMs, skew: u64, ttl: u64, inclusive: bool) -> bool {
    let end = sent.0.saturating_add(ttl);
    sent.0 != 0
        && sent.0 <= now.0.saturating_add(skew)
        && if inclusive { end >= now.0 } else { end > now.0 }
}
pub(super) fn rand_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    OsRng.fill_bytes(&mut out);
    out
}
pub(super) fn hkdf_sha256(salt: Option<&[u8]>, ikm: &[u8], info: &[u8]) -> Option<Key32> {
    let mut key = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(salt, ikm).expand(info, key.as_mut()).ok()?;
    Some(key)
}
fn aead(key: &[u8; 32]) -> Option<ChaCha20Poly1305> {
    ChaCha20Poly1305::new_from_slice(key).ok()
}
pub(super) fn aead_seal_zero(key: &[u8; 32], aad: &[u8], msg: &[u8]) -> Option<Vec<u8>> {
    aead(key)?.encrypt(Nonce::from_slice(&[0; 12]), Payload { msg, aad }).ok()
}
pub(super) fn aead_open_zero(key: &[u8; 32], aad: &[u8], ct: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    aead(key)?
        .decrypt(Nonce::from_slice(&[0; 12]), Payload { msg: ct, aad })
        .ok()
        .map(Zeroizing::new)
}
pub(super) fn hkdf_aead(
    salt: Option<&[u8]>,
    ikm: &[u8],
    info: &[u8],
    aad: &[u8],
    enc: bool,
    inp: &[u8],
) -> Option<Vec<u8>> {
    let cipher = aead(&*hkdf_sha256(salt, ikm, info)?)?;
    if enc {
        let nonce = rand_bytes::<12>();
        let body = cipher.encrypt(Nonce::from_slice(&nonce), Payload { msg: inp, aad }).ok()?;
        Some([nonce.as_slice(), &body].concat())
    } else {
        let (nonce, body) = inp.split_first_chunk::<12>()?;
        (body.len() >= 16)
            .then(|| cipher.decrypt(Nonce::from_slice(nonce), Payload { msg: body, aad }).ok())?
    }
}
pub(super) fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> Option<Hmac<Sha256>> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).ok()?;
    parts.iter().for_each(|p| mac.update(p));
    Some(mac)
}
pub(super) fn mac16(mac: Hmac<Sha256>) -> [u8; 16] {
    mac.finalize().into_bytes()[..16].try_into().unwrap()
}
fn up_hmac(sec: &[u8; 32], id: InvitationId, a: [Address; 2], name: &str, at: UnixMs) -> H {
    let p: [&[u8]; 6] = [
        b"fleetpods-v1-hello-v2",
        &id.bytes(),
        &a[0].bytes(),
        &a[1].bytes(),
        &at.0.to_be_bytes(),
        name.as_bytes(),
    ];
    hmac_sha256(sec, &p).unwrap()
}
pub fn upgrade_hello_mac(
    sec: &[u8; 32],
    id: InvitationId,
    s: Address,
    d: Address,
    name: &str,
    at: UnixMs,
) -> [u8; 16] {
    mac16(up_hmac(sec, id, [s, d], name, at))
}
pub fn verify_upgrade_hello_mac(
    sec: &[u8; 32],
    id: InvitationId,
    s: Address,
    d: Address,
    n: &str,
    at: UnixMs,
    tag: &[u8; 16],
) -> bool {
    up_hmac(sec, id, [s, d], n, at).verify_truncated_left(tag).is_ok()
}
pub fn verify_upgrade_control_mac(
    sec: &[u8; 32],
    k: u8,
    id: InvitationId,
    a: u8,
    s: Address,
    d: Address,
    tag: &[u8; 16],
) -> bool {
    hmac_sha256(sec, &[b"fleetpods-v1-ctrl-v1", &[k, a], &id.bytes(), &s.bytes(), &d.bytes()])
        .unwrap()
        .verify_truncated_left(tag)
        .is_ok()
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::testutil::{addr, adm, dev, fleet, inv, pake_pair};
    #[test]
    fn both_roles_bind_the_same_context_and_spake2_rejects_wrong_code() {
        let (id, gram, xps) = (inv(1), addr(1), addr(2));
        let ctx = enrollment_context(id, true, gram, xps, "gram", "xps", 0);
        assert_eq!(ctx, enrollment_context(id, false, xps, gram, "xps", "gram", 0));
        let text = String::from_utf8(ctx.clone()).unwrap();
        assert!(text.starts_with(&format!("[\"{ENROLLMENT_CONTEXT}\"")) && !text.contains(' '));
        assert!(String::from_utf8(enrollment_context(id, true, gram, xps, "gram", "xps", 2))
            .unwrap()
            .ends_with(",2]"));
        let pk = dev(0x42).public();
        let (inv_p, join, _, _) = pake_pair(b"012345", b"012345", &ctx);
        let sealed = join.seal_response_pk(pk).unwrap();
        assert_eq!(inv_p.open_response_pk(&sealed).map(|k| k.0), Some(pk));
        assert!(join.seal_response_pk([0; 32]).is_none());
        let (inv_p, join, _, _) = pake_pair(b"012345", b"999999", &ctx);
        assert!(inv_p.open_response_pk(&join.seal_response_pk(pk).unwrap()).is_none());
    }
    #[test]
    fn secrets_never_print_their_bytes() {
        let (t, b) = (SecretText::new("hunter2".into()), SecretBytes::new(vec![1, 2, 3]));
        assert_eq!(
            (format!("{t:?}"), format!("{b:?}")),
            ("[redacted]".into(), "[redacted]".into())
        );
    }
    #[test]
    fn pairwise_proof_verifies_and_rejects_forgery_reflection_and_stale_epoch() {
        let (a, h, n) = (adm(0x42), [(1, "a"), (2, "b"), (3, "c")], [0x99; 16]);
        let (f1, f2) = (fleet(0x11, 0x77, 1, &a, &h), fleet(0x11, 0x77, 2, &a, &h));
        let ch = |f, d, l, p| RosterChannel::new(f, &dev(d), addr(l), addr(p)).unwrap();
        let (ch_a, ch_b) = (ch(&f1, 1, 1, 2), ch(&f1, 2, 2, 1));
        let tag = ch_b.proof(&n).unwrap();
        assert!(ch_a.verify_proof(&n, &tag) && !ch_a.verify_proof(&[0x98; 16], &tag));
        assert!(!ch_b.verify_proof(&n, &tag));
        assert!(!ch_a.verify_proof(&n, &ch(&f1, 3, 3, 1).proof(&n).unwrap()));
        assert!(!ch(&f2, 1, 1, 2).verify_proof(&n, &tag));
    }
}
