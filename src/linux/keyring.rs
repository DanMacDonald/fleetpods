use crate::fleet::cppmsg::{b64, unb64};
use crate::fleet::crypto::{Reader, SecretBytes, KEYRING_APP, KEYRING_SCHEMA};
use crate::fleet::envelope::{open_envelope, AdminSession, DeviceKeypair, RevocationNotice};
use crate::fleet::envelope::{SealedRevocation, OLD_KEY_RING_LIMIT};
use crate::fleet::members::{AccessoryKeys, Fleet, GroupKey, LegacyV1, REVOKED_PROOF_LIMIT};
use crate::linux::{bluez::Props, os, paths};
use crate::types::{Address, FleetId};
use dbus::arg::{AppendAll, ReadAll, RefArg, Variant};
use dbus::{blocking::Connection, Path};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path as FsPath, PathBuf};
use std::{fs, io, time::Duration};
pub const FLEET_V1_ITEM: &str = "fleet-v1";
pub const FLEET_ITEM: &str = "fleet-v2";
pub const DEVICE_KEY_ITEM: &str = "device-key-v1";
pub const ADMIN_KEY_ITEM: &str = "fleet-admin-v1";
pub const REVOCATIONS_ITEM: &str = "fleet-revocations-v1";
pub const REVOCATIONS_FILE: &str = "revocations.bin";
pub const IRK_ITEM: &str = "magic-acc-irk";
pub const ENC_ITEM: &str = "magic-acc-enc-key";
pub const KEYS_ITEM: &str = "magic-acc-keys-v2";
const REVOCATIONS_MAGIC: &[u8; 5] = b"FPRV1";
const MAX_REVOCATIONS: usize = 32;
const SERVICE: &str = "org.freedesktop.secrets";
const TIMEOUT: Duration = Duration::from_secs(5);
const RECORD_VERSION: u8 = 2;
pub enum Load {
    Missing { device_key: DeviceKeypair },
    LegacyV1 { device_key: DeviceKeypair, legacy: LegacyV1 },
    Open { device_key: DeviceKeypair, fleet: Box<Fleet>, admin_session: Option<AdminSession> },
    Locked,
    Invalid(String),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredRevocation {
    pub fleet_id: FleetId,
    pub device_pk: [u8; 32],
    pub address: Address,
    pub notice: RevocationNotice,
}
fn rev_file(env: &str, fb: &str) -> Option<PathBuf> {
    os::xdg_dir(env, fb).map(|d| d.join(paths::STATUS_DIR).join(REVOCATIONS_FILE))
}
pub fn revocations_path() -> Option<PathBuf> {
    rev_file("XDG_STATE_HOME", ".local/state")
}
pub fn revocations_backup_path() -> Option<PathBuf> {
    rev_file("XDG_CONFIG_HOME", ".config")
}
pub fn encode_revocations(entries: &[StoredRevocation]) -> Option<Vec<u8>> {
    ret!(entries.len() > MAX_REVOCATIONS, None);
    let mut out = Vec::with_capacity(6 + entries.len() * 160);
    out.extend_from_slice(REVOCATIONS_MAGIC);
    out.push(entries.len() as u8);
    for e in entries {
        out.extend_from_slice(&e.fleet_id.bytes());
        out.extend_from_slice(&e.device_pk);
        out.extend_from_slice(&e.address.bytes());
        e.notice.encode(&mut out)?;
    }
    Some(out)
}
pub fn decode_revocations(bytes: &[u8]) -> Option<Vec<StoredRevocation>> {
    let mut r = Reader::new(bytes);
    ret!(&r.take::<5>()? != REVOCATIONS_MAGIC, None);
    let count = usize::from(r.u8()?);
    ret!(count > MAX_REVOCATIONS, None);
    let out = r.read_vec(count, |r| {
        Some(StoredRevocation {
            fleet_id: FleetId::new(r.take::<16>()?),
            device_pk: r.take::<32>()?,
            address: r.addr()?,
            notice: RevocationNotice::decode(r)?,
        })
    })?;
    r.finish().then_some(out)
}
pub fn upsert_revocation(entries: &mut Vec<StoredRevocation>, entry: StoredRevocation) {
    if let Some(pos) = entries.iter().position(|e| {
        (e.fleet_id, e.device_pk, e.address) == (entry.fleet_id, entry.device_pk, entry.address)
    }) {
        if entry.notice.epoch >= entries[pos].notice.epoch {
            entries.remove(pos);
            entries.push(entry);
        }
        return;
    }
    entries.push(entry);
    if let Some(excess) = entries.len().checked_sub(MAX_REVOCATIONS) {
        entries.drain(..excess);
    }
}
fn merge_revs(dst: &mut Vec<StoredRevocation>, inc: impl IntoIterator<Item = StoredRevocation>) {
    inc.into_iter().for_each(|e| upsert_revocation(dst, e));
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RevocationLoadError {
    Io(String),
    Corrupt(String),
}
pub fn load_revocations_at(path: &FsPath) -> Result<Vec<StoredRevocation>, RevocationLoadError> {
    match fs::read(path) {
        Ok(b) => decode_revocations(&b).ok_or_else(|| {
            RevocationLoadError::Corrupt("revocations state file is corrupt".into())
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => {
            Err(RevocationLoadError::Io(format!("could not read revocations state file: {e}")))
        }
    }
}
pub fn load_revocations() -> Result<Vec<StoredRevocation>, RevocationLoadError> {
    let primary = revocations_path()
        .ok_or_else(|| RevocationLoadError::Io("state directory is not set".into()))?;
    let mut entries = load_revocations_at(&primary)?;
    if let Some(backup) = revocations_backup_path().filter(|b| b != &primary) {
        merge_revs(&mut entries, load_revocations_at(&backup)?);
    }
    Ok(entries)
}
fn write_revocations_at(path: &FsPath, incoming: &[StoredRevocation]) -> Result<(), String> {
    let mut entries = match load_revocations_at(path) {
        Ok(e) => e,
        Err(RevocationLoadError::Corrupt(e)) => {
            eprintln!("fleetpodsd: resetting corrupt revocations state file: {e}");
            Vec::new()
        }
        Err(RevocationLoadError::Io(e)) => return Err(e),
    };
    merge_revs(&mut entries, incoming.iter().cloned());
    let enc = encode_revocations(&entries).ok_or("could not encode revocation record")?;
    os::write_private_atomic(path, &enc, "rev.tmp", true)
        .map_err(|e| format!("could not write revocations state file: {e}"))
}
pub fn persist_revocation_at(path: &FsPath, entry: StoredRevocation) -> Result<(), String> {
    write_revocations_at(path, &[entry])
}
fn persist_revocation_paths(
    pri: Option<&FsPath>,
    bak: Option<&FsPath>,
    e: StoredRevocation,
) -> Result<(), (Vec<StoredRevocation>, String)> {
    let mut merged = Vec::new();
    for p in [pri, bak].into_iter().flatten() {
        if let Ok(entries) = load_revocations_at(p) {
            merge_revs(&mut merged, entries);
        }
    }
    upsert_revocation(&mut merged, e);
    let write = |p: Option<&FsPath>, m: &str| {
        p.map_or_else(|| Err(m.to_string()), |p| write_revocations_at(p, &merged))
    };
    let p_res = write(pri, "state directory is not set");
    let b_res = write(bak, "config directory is not set");
    p_res.or(b_res).map_err(|err| (merged, err))
}
pub(super) fn persist_revocation(entry: StoredRevocation) -> Result<(), String> {
    let primary = revocations_path();
    let backup = revocations_backup_path().filter(|b| primary.as_ref() != Some(b));
    match persist_revocation_paths(primary.as_deref(), backup.as_deref(), entry) {
        Ok(()) => Ok(()),
        Err((merged, err)) => {
            let mut client = Client::open().map_err(|_| err.clone())?;
            let mut entries = match client.load_item(REVOCATIONS_ITEM).map_err(|_| err.clone())? {
                SecretLoad::Locked => return Err(err),
                SecretLoad::Missing => Vec::new(),
                SecretLoad::Found(b) => decode_revocations(&b).unwrap_or_default(),
            };
            merge_revs(&mut entries, merged);
            let enc = encode_revocations(&entries).ok_or_else(|| err.clone())?;
            client.store_secret(REVOCATIONS_ITEM, &enc).or(Err(err))
        }
    }
}
pub fn fleet_is_revoked(f: &Fleet, dk: &DeviceKeypair, revs: &[StoredRevocation]) -> bool {
    let pk = dk.public();
    let Some(m) = f.members.iter().find(|m| m.x25519_pk == pk) else { return false };
    revs.iter().any(|r| {
        (r.fleet_id, r.device_pk, r.address) == (f.id, pk, m.address)
            && r.notice.verify(f.id, f.epoch, f.admin_pk, m.address, pk)
    })
}
pub fn resolve_loaded_fleet(
    sec: &[u8],
    dk: &DeviceKeypair,
    revs: &[StoredRevocation],
) -> Result<Option<Fleet>, &'static str> {
    let f = decode(sec, dk).ok_or("fleet keyring item is invalid")?;
    Ok((!fleet_is_revoked(&f, dk, revs)).then_some(f))
}
fn decode_v1_legacy(bytes: &[u8]) -> Option<LegacyV1> {
    let v = serde_json::from_slice::<Value>(bytes).ok()?;
    let id = FleetId::parse_hex(v.get("id")?.as_str()?)?;
    let key = GroupKey::new(unb64(v.get("key")?.as_str()?)?.try_into().ok()?);
    let members: Vec<Address> = v
        .get("members")?
        .as_array()?
        .iter()
        .filter_map(|m| Address::parse(m.get("address")?.as_str()?))
        .collect();
    (members.len() >= 2).then_some(LegacyV1 { id, key, members })
}
pub fn encode(fleet: &Fleet) -> SecretBytes {
    let raw = fleet.raw_envelope.as_bytes();
    let (env_len, old_n, proof_n) = (
        u16::try_from(raw.len()).unwrap_or(0),
        fleet.old_keys.len().min(OLD_KEY_RING_LIMIT),
        fleet.revoked_proofs.len().min(REVOKED_PROOF_LIMIT),
    );
    let mut out = Vec::with_capacity(4 + raw.len() + old_n * 32);
    out.push(RECORD_VERSION);
    out.extend_from_slice(&env_len.to_be_bytes());
    out.extend_from_slice(&raw[..usize::from(env_len)]);
    out.push(old_n as u8);
    fleet.old_keys.iter().take(old_n).for_each(|k| out.extend_from_slice(k.as_bytes()));
    if proof_n > 0 {
        out.push(proof_n as u8);
        for (addr, proof) in fleet.revoked_proofs.iter().take(proof_n) {
            let b = proof.as_bytes();
            let len = u16::try_from(b.len()).unwrap_or(0);
            out.extend_from_slice(&addr.bytes());
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(&b[..usize::from(len)]);
        }
    }
    SecretBytes::new(out)
}
pub fn decode(bytes: &[u8], device: &DeviceKeypair) -> Option<Fleet> {
    let mut r = Reader::new(bytes);
    ret!(r.u8()? != RECORD_VERSION, None);
    let env_len = usize::from(r.u16()?);
    let raw_env = (env_len > 0).then(|| r.take_slice(env_len))??;
    let old_n = usize::from(r.u8()?);
    ret!(old_n > OLD_KEY_RING_LIMIT, None);
    let old_keys = VecDeque::from(r.read_vec(old_n, |r| Some(GroupKey::new(r.take::<32>()?)))?);
    let mut revoked_proofs = BTreeMap::new();
    if let Some(n) = r.u8().map(usize::from) {
        ret!(n > REVOKED_PROOF_LIMIT, None);
        for _ in 0..n {
            let (addr, len) = (r.addr()?, usize::from(r.u16()?));
            revoked_proofs.insert(addr, SealedRevocation::from_wire(r.take_slice(len)?.to_vec())?);
        }
    }
    ret!(!r.finish(), None);
    let mut fleet = Fleet::from_opened(open_envelope(raw_env, device).ok()?, old_keys);
    fleet.revoked_proofs = revoked_proofs;
    fleet.prune_revoked_proofs();
    Some(fleet)
}
pub fn encode_keys(keys: &BTreeMap<Address, AccessoryKeys>) -> SecretBytes {
    let entries: Vec<_> = keys
        .iter()
        .map(
            |(a, k)| json!({"address": a.display(), "irk": b64(&k.irk), "enc": b64(&k.encryption)}),
        )
        .collect();
    SecretBytes::new(serde_json::to_vec(&json!({ "keys": entries })).unwrap_or_default())
}
pub fn decode_keys(bytes: &[u8]) -> Option<BTreeMap<Address, AccessoryKeys>> {
    serde_json::from_slice::<Value>(bytes)
        .ok()?
        .get("keys")?
        .as_array()?
        .iter()
        .map(|e| {
            Some((
                Address::parse(e.get("address")?.as_str()?)?,
                AccessoryKeys {
                    irk: unb64(e.get("irk")?.as_str()?)?.try_into().ok()?,
                    encryption: unb64(e.get("enc")?.as_str()?)?.try_into().ok()?,
                },
            ))
        })
        .collect()
}
type Secret = (Path<'static>, Vec<u8>, Vec<u8>, String);
enum SecretLoad {
    Missing,
    Locked,
    Found(SecretBytes),
}
struct Client {
    bus: Connection,
    session: Option<Path<'static>>,
}
impl Drop for Client {
    fn drop(&mut self) {
        if let Some(p) = &self.session {
            let _: Result<(), _> = self.call(p, "org.freedesktop.Secret.Session", "Close", ());
        }
    }
}
impl Client {
    fn open() -> Result<Self, String> {
        Ok(Self { bus: Connection::new_session().map_err(|e| e.to_string())?, session: None })
    }
    fn call<'a, R: ReadAll, A: AppendAll>(
        &self,
        p: impl Into<Path<'a>>,
        i: &str,
        m: &str,
        a: A,
    ) -> Result<R, String> {
        self.bus.with_proxy(SERVICE, p, TIMEOUT).method_call(i, m, a).map_err(|e| e.to_string())
    }
    fn session_path(&mut self) -> Result<Path<'static>, String> {
        if self.session.is_none() {
            let (_, p): (Variant<Box<dyn RefArg>>, Path<'static>) = self.call(
                "/org/freedesktop/secrets",
                "org.freedesktop.Secret.Service",
                "OpenSession",
                ("plain", Variant(String::new())),
            )?;
            self.session = Some(p);
        }
        Ok(self.session.clone().unwrap())
    }
    fn search(&self, name: &str) -> Result<(Vec<Path<'static>>, Vec<Path<'static>>), String> {
        self.call(
            "/org/freedesktop/secrets",
            "org.freedesktop.Secret.Service",
            "SearchItems",
            (attributes(name),),
        )
    }
    fn load_item(&mut self, name: &str) -> Result<SecretLoad, String> {
        let (unlocked, locked) = self.search(name)?;
        ret!(
            unlocked.is_empty(),
            Ok(if locked.is_empty() { SecretLoad::Missing } else { SecretLoad::Locked })
        );
        let session = self.session_path()?;
        let (s,): (Secret,) =
            self.call(&unlocked[0], "org.freedesktop.Secret.Item", "GetSecret", (&session,))?;
        Ok(if s.2.is_empty() {
            SecretLoad::Missing
        } else {
            SecretLoad::Found(SecretBytes::new(s.2))
        })
    }
    fn store_secret(&mut self, name: &str, bytes: &[u8]) -> Result<(), String> {
        let session = self.session_path()?;
        let secret = (&session, &[] as &[u8], bytes, "application/octet-stream");
        let props: Props = HashMap::from([
            (
                "org.freedesktop.Secret.Item.Label".into(),
                Variant(Box::new(format!("FleetPods {name}")) as Box<dyn RefArg>),
            ),
            (
                "org.freedesktop.Secret.Item.Attributes".into(),
                Variant(Box::new(attributes(name)) as Box<dyn RefArg>),
            ),
        ]);
        let (item, prompt): (Path<'static>, Path<'static>) = self.call(
            "/org/freedesktop/secrets/aliases/default",
            "org.freedesktop.Secret.Collection",
            "CreateItem",
            (props, secret, true),
        )?;
        ret!(
            item.as_str() == Some("/") || prompt.as_str() != Some("/"),
            Err("keyring is locked".into())
        );
        Ok(())
    }
    fn delete_item(&self, name: &str) -> Result<(), String> {
        let (unlocked, locked) = self.search(name)?;
        ret!(
            !locked.is_empty(),
            Err(format!("{name} keyring item is locked; unlock the keyring and retry"))
        );
        for item in unlocked {
            let (prompt,): (Path<'static>,) =
                self.call(item, "org.freedesktop.Secret.Item", "Delete", ())?;
            ret!(
                prompt.as_str() != Some("/"),
                Err(format!("{name} deletion requires keyring confirmation; unlock and retry"))
            );
        }
        let (u, l) = self.search(name)?;
        ret!(
            !u.is_empty() || !l.is_empty(),
            Err(format!("{name} keyring item still exists; retry"))
        );
        Ok(())
    }
    fn clear_fleet(&self) -> Result<(), String> {
        let mut err =
            self.delete_item(FLEET_V1_ITEM).err().or_else(|| self.delete_item(FLEET_ITEM).err());
        if let Err(e) = self.delete_item(ADMIN_KEY_ITEM) {
            err.get_or_insert(e);
        }
        err.map_or(Ok(()), Err)
    }
}
pub fn load() -> Result<(Load, Vec<StoredRevocation>), String> {
    let mut revs = match load_revocations() {
        Ok(e) => e,
        Err(RevocationLoadError::Corrupt(m)) => return Ok((Load::Invalid(m), Vec::new())),
        Err(RevocationLoadError::Io(m)) => return Err(m),
    };
    let mut client = Client::open()?;
    match client.load_item(REVOCATIONS_ITEM)? {
        SecretLoad::Locked => return Ok((Load::Locked, revs)),
        SecretLoad::Found(b) => match decode_revocations(&b) {
            Some(e) => merge_revs(&mut revs, e),
            None => return Ok((Load::Invalid("revocations keyring item is invalid".into()), revs)),
        },
        SecretLoad::Missing => {}
    }
    let device_key = match client.load_item(DEVICE_KEY_ITEM)? {
        SecretLoad::Locked => return Ok((Load::Locked, revs)),
        SecretLoad::Found(s) => match <[u8; 32]>::try_from(s.as_bytes()) {
            Ok(arr) => DeviceKeypair::from_secret(arr),
            Err(_) => return Ok((Load::Invalid("device keyring item is invalid".into()), revs)),
        },
        SecretLoad::Missing => {
            let key = DeviceKeypair::generate();
            client.store_secret(DEVICE_KEY_ITEM, key.secret_bytes())?;
            key
        }
    };
    let load = match client.load_item(FLEET_ITEM)? {
        SecretLoad::Locked => Load::Locked,
        SecretLoad::Found(s) => match resolve_loaded_fleet(&s, &device_key, &revs) {
            Ok(Some(fleet)) => {
                let admin_session = match client.load_item(ADMIN_KEY_ITEM) {
                    Ok(SecretLoad::Found(s)) => AdminSession::decode(&s)
                        .filter(|a| a.keypair.public() == fleet.admin_pk)
                        .or_else(|| {
                            let _ = client.delete_item(ADMIN_KEY_ITEM);
                            None
                        }),
                    _ => None,
                };
                Load::Open { device_key, fleet: Box::new(fleet), admin_session }
            }
            Ok(None) => {
                match client.clear_fleet() {
                    Ok(()) => eprintln!("fleetpodsd: rejected revoked saved fleet roster; cleared keyring"),
                    Err(e) => eprintln!("fleetpodsd: rejected revoked saved fleet roster, but could not clear keyring yet: {e}"),
                }
                Load::Missing { device_key }
            }
            Err(m) => Load::Invalid(m.to_string()),
        },
        SecretLoad::Missing => match client.load_item(FLEET_V1_ITEM)? {
            SecretLoad::Locked => Load::Locked,
            SecretLoad::Found(b) => match decode_v1_legacy(&b) {
                Some(legacy) => Load::LegacyV1 { device_key, legacy },
                None => {
                    let _ = client.delete_item(FLEET_V1_ITEM);
                    Load::Missing { device_key }
                }
            },
            SecretLoad::Missing => Load::Missing { device_key },
        },
    };
    Ok((load, revs))
}
pub(crate) struct KeyringCleared(());
pub(super) fn store(fleet: &Fleet) -> Result<bool, String> {
    let mut client = Client::open()?;
    client.store_secret(FLEET_ITEM, &encode(fleet))?;
    Ok(client
        .delete_item(FLEET_V1_ITEM)
        .inspect_err(|e| {
            eprintln!("fleetpodsd: stored fleet-v2, but could not delete legacy fleet-v1 yet: {e}")
        })
        .is_err())
}
pub(super) fn clear_fleet() -> Result<KeyringCleared, String> {
    Client::open()?.clear_fleet().map(|()| KeyringCleared(()))
}
pub(super) fn delete_item(name: &str) -> Result<(), String> {
    Client::open()?.delete_item(name)
}
pub fn load_secret(name: &str) -> Result<Option<SecretBytes>, String> {
    match Client::open()?.load_item(name)? {
        SecretLoad::Missing => Ok(None),
        SecretLoad::Locked => Err("keyring is locked".into()),
        SecretLoad::Found(s) => Ok(Some(s)),
    }
}
pub(super) fn store_secret(name: &str, bytes: &[u8]) -> Result<(), String> {
    Client::open()?.store_secret(name, bytes)
}
fn attributes(name: &str) -> HashMap<String, String> {
    HashMap::from([
        ("application".into(), KEYRING_APP.into()),
        ("name".into(), name.to_string()),
        ("xdg:schema".into(), KEYRING_SCHEMA.into()),
    ])
}
#[cfg(test)]
impl KeyringCleared {
    pub(crate) fn for_test() -> Self {
        Self(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::envelope::{
        AdminKeybox, AdminKeypair, AdminRotationLink, RosterBody, RosterMember,
        KDF_PROFILE_TEST_FAST,
    };
    use crate::types::{FleetId, UnixMs};
    fn addr(n: u8) -> Address {
        Address::new([0x10, 0, 0, 0, 0, n]).unwrap()
    }
    fn test_fleet(
        fleet_id: FleetId,
        epoch: u32,
        admin: &AdminKeypair,
        chain: Vec<AdminRotationLink>,
        d1: &DeviceKeypair,
        d2: &DeviceKeypair,
        old: VecDeque<GroupKey>,
    ) -> Fleet {
        let body = RosterBody {
            id: fleet_id,
            epoch,
            prev_hash: [epoch as u8; 32],
            issued_at: UnixMs(5_000 + u64::from(epoch)),
            admin_pk: admin.public(),
            admin_keybox: AdminKeybox::wrap("secret", fleet_id, admin, KDF_PROFILE_TEST_FAST)
                .unwrap(),
            admin_key_chain: chain,
            members: vec![
                RosterMember { x25519_pk: d1.public(), address: addr(1), label: "gram".into() },
                RosterMember { x25519_pk: d2.public(), address: addr(2), label: "xps".into() },
            ],
        };
        Fleet::seal(&body, &GroupKey::new([0x11; 32]), admin, d1, old).unwrap()
    }
    fn test_rev(
        fleet_id: FleetId,
        epoch: u32,
        a: Address,
        dev: &DeviceKeypair,
        admin: &AdminKeypair,
        chain: Vec<AdminRotationLink>,
    ) -> StoredRevocation {
        StoredRevocation {
            fleet_id,
            device_pk: dev.public(),
            address: a,
            notice: RevocationNotice::sign(fleet_id, epoch, a, dev.public(), admin, chain),
        }
    }
    #[test]
    fn fleet_deletion_attributes_cannot_match_accessory_or_device_keys() {
        let fleet = attributes(FLEET_ITEM);
        assert_eq!(fleet.get("application").map(String::as_str), Some(KEYRING_APP));
        assert_eq!(fleet.get("name").map(String::as_str), Some("fleet-v2"));
        assert_eq!(fleet.get("xdg:schema").map(String::as_str), Some(KEYRING_SCHEMA));
        for name in [IRK_ITEM, ENC_ITEM, KEYS_ITEM, DEVICE_KEY_ITEM, REVOCATIONS_ITEM] {
            let keys = attributes(name);
            assert!(!fleet.iter().all(|(k, v)| keys.get(k) == Some(v)));
        }
    }
    #[test]
    fn accessory_keys_round_trip_per_address() {
        let keys = BTreeMap::from([
            (
                Address::parse("10:B5:88:96:4D:AE").unwrap(),
                AccessoryKeys { irk: [1; 16], encryption: [2; 16] },
            ),
            (
                Address::parse("CC:22:FE:54:DF:C7").unwrap(),
                AccessoryKeys { irk: [3; 16], encryption: [4; 16] },
            ),
        ]);
        assert_eq!(decode_keys(&encode_keys(&keys)), Some(keys));
        assert!(decode_keys(b"{\"keys\":[]}").is_some_and(|m| m.is_empty()));
        assert!(decode_keys(b"not json").is_none());
    }
    #[test]
    fn fleet_v2_record_round_trips_and_verifies_under_device_key() {
        let (dev1, dev2, stranger) = (
            DeviceKeypair::from_secret([1; 32]),
            DeviceKeypair::from_secret([2; 32]),
            DeviceKeypair::from_secret([9; 32]),
        );
        let (admin, fleet_id) = (AdminKeypair::from_secret([7; 32]), FleetId::new([0xab; 16]));
        let mut fleet = test_fleet(
            fleet_id,
            3,
            &admin,
            vec![],
            &dev1,
            &dev2,
            VecDeque::from([GroupKey::new([0x09; 32])]),
        );
        let removed_dev = DeviceKeypair::from_secret([3; 32]);
        let sealed_rev =
            RevocationNotice::sign(fleet_id, 4, addr(3), removed_dev.public(), &admin, vec![])
                .seal_for(removed_dev.public())
                .unwrap();
        fleet.record_revoked_proof(addr(3), sealed_rev.clone());
        let bytes = encode(&fleet);
        let decoded = decode(&bytes, &dev1).unwrap();
        assert_eq!(
            (decoded.id, decoded.epoch, decoded.members[0].label.as_str()),
            (fleet_id, 3, "gram")
        );
        assert_eq!(decoded.old_keys.iter().collect::<Vec<_>>(), vec![&GroupKey::new([0x09; 32])]);
        assert_eq!(decoded.revoked_proofs.get(&addr(3)), Some(&sealed_rev));
        assert!(decode(&bytes, &stranger).is_none() && decode(b"bad", &dev1).is_none());
        // Record without trailing revoked_proofs section still decodes cleanly.
        let raw = fleet.raw_envelope.as_bytes();
        let v2 = [&[RECORD_VERSION][..], &(raw.len() as u16).to_be_bytes(), raw, &[1], &[0x09; 32]]
            .concat();
        let decoded_v2 = decode(&v2, &dev1).unwrap();
        assert_eq!(decoded_v2.id, fleet_id);
        assert!(decoded_v2.revoked_proofs.is_empty());
    }
    #[test]
    fn persisted_revocation_rejects_retained_roster_and_allows_reenrollment() {
        let (dev1, dev2) =
            (DeviceKeypair::from_secret([1; 32]), DeviceKeypair::from_secret([2; 32]));
        let (admin1, admin2) =
            (AdminKeypair::from_secret([7; 32]), AdminKeypair::from_secret([8; 32]));
        let fleet_id = FleetId::new([0xcd; 16]);
        let enc2 = encode(&test_fleet(fleet_id, 2, &admin1, vec![], &dev1, &dev2, VecDeque::new()));
        let dir =
            std::env::temp_dir().join(format!("fleetpods-revocations-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let rev_path = dir.join(REVOCATIONS_FILE);
        let empty = load_revocations_at(&rev_path).unwrap();
        assert!(empty.is_empty() && resolve_loaded_fleet(&enc2, &dev1, &empty).unwrap().is_some());
        // Forged (no continuity chain) and stale (epoch <= current) revocations cannot reject.
        assert!(resolve_loaded_fleet(
            &enc2,
            &dev1,
            &[test_rev(fleet_id, 3, addr(1), &dev1, &admin2, vec![])]
        )
        .unwrap()
        .is_some());
        assert!(resolve_loaded_fleet(
            &enc2,
            &dev1,
            &[test_rev(fleet_id, 2, addr(1), &dev1, &admin1, vec![])]
        )
        .unwrap()
        .is_some());
        let link = AdminRotationLink::sign(fleet_id, &admin1, admin2.public());
        let valid = test_rev(fleet_id, 3, addr(1), &dev1, &admin2, vec![link.clone()]);
        persist_revocation_at(&rev_path, valid.clone()).unwrap();
        let loaded = load_revocations_at(&rev_path).unwrap();
        assert_eq!(loaded, vec![valid.clone()]);
        assert!(resolve_loaded_fleet(&enc2, &dev1, &loaded).unwrap().is_none());
        let enc4 =
            encode(&test_fleet(fleet_id, 4, &admin2, vec![link], &dev1, &dev2, VecDeque::new()));
        assert!(resolve_loaded_fleet(&enc4, &dev1, &loaded).unwrap().is_some());
        fs::write(&rev_path, b"corrupt").unwrap();
        assert!(matches!(load_revocations_at(&rev_path), Err(RevocationLoadError::Corrupt(_))));
        let newer = test_rev(fleet_id, 5, addr(1), &dev1, &admin2, vec![]);
        persist_revocation_at(&rev_path, newer.clone()).unwrap();
        assert_eq!(load_revocations_at(&rev_path).unwrap(), vec![newer.clone()]);
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&rev_path, fs::Permissions::from_mode(0o000)).unwrap();
        let (io_load, io_persist) =
            (load_revocations_at(&rev_path), persist_revocation_at(&rev_path, valid));
        fs::set_permissions(&rev_path, fs::Permissions::from_mode(0o600)).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            assert!(matches!(io_load, Err(RevocationLoadError::Io(_))) && io_persist.is_err());
            assert_eq!(load_revocations_at(&rev_path).unwrap(), vec![newer]);
        }
        let _ = fs::remove_dir_all(&dir);
    }
    #[test]
    fn persist_revocation_merges_healthy_backup_when_healing_corrupt_primary() {
        let dir = std::env::temp_dir().join(format!(
            "fleetpods-rev-merge-{}-{}",
            std::process::id(),
            crate::linux::os::random_array::<8>().unwrap()[0]
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (primary, backup) = (dir.join("primary.rev"), dir.join("backup.rev"));
        let (dev1, dev2, admin) = (
            DeviceKeypair::from_secret([11; 32]),
            DeviceKeypair::from_secret([12; 32]),
            AdminKeypair::from_secret([13; 32]),
        );
        let r1 = test_rev(FleetId::new([0x11; 16]), 2, addr(11), &dev1, &admin, vec![]);
        let r2 = test_rev(FleetId::new([0x22; 16]), 3, addr(12), &dev2, &admin, vec![]);
        persist_revocation_at(&backup, r1.clone()).unwrap();
        fs::write(&primary, b"corrupt-primary").unwrap();
        persist_revocation_paths(Some(&primary), Some(&backup), r2.clone()).unwrap();
        let (healed, updated) =
            (load_revocations_at(&primary).unwrap(), load_revocations_at(&backup).unwrap());
        assert!(
            healed.contains(&r1)
                && healed.contains(&r2)
                && updated.contains(&r1)
                && updated.contains(&r2)
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
