use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::io;
use std::path::{Path as FsPath, PathBuf};
use std::time::Duration;

use dbus::arg::{RefArg, Variant};
use dbus::blocking::Connection;
use dbus::Path;
use serde_json::{json, Value};

use crate::fleet::cppmsg::{b64, unb64};
use crate::fleet::crypto::{Reader, SecretBytes, KEYRING_APP, KEYRING_SCHEMA};
use crate::fleet::envelope::{
    open_envelope, AdminSession, DeviceKeypair, RevocationNotice, SealedRevocation,
    OLD_KEY_RING_LIMIT,
};
use crate::fleet::members::{AccessoryKeys, Fleet, GroupKey, LegacyV1, REVOKED_PROOF_LIMIT};
use crate::linux::bluez::Props;
use crate::linux::{os, paths};
use crate::types::{Address, FleetId};

pub const FLEET_V1_ITEM: &str = "fleet-v1";
pub const FLEET_ITEM: &str = "fleet-v2";
pub const DEVICE_KEY_ITEM: &str = "device-key-v1";
pub const ADMIN_KEY_ITEM: &str = "fleet-admin-v1";
pub const REVOCATIONS_ITEM: &str = "fleet-revocations-v1";
pub const REVOCATIONS_FILE: &str = "revocations.bin";
const REVOCATIONS_MAGIC: &[u8; 5] = b"FPRV1";
const MAX_REVOCATIONS: usize = 32;
const SERVICE: &str = "org.freedesktop.secrets";
const TIMEOUT: Duration = Duration::from_secs(5);
pub const IRK_ITEM: &str = "magic-acc-irk";
pub const ENC_ITEM: &str = "magic-acc-enc-key";
pub const KEYS_ITEM: &str = "magic-acc-keys-v2";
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

pub fn revocations_path() -> Option<PathBuf> {
    os::xdg_dir("XDG_STATE_HOME", ".local/state")
        .map(|dir| dir.join(paths::STATUS_DIR).join(REVOCATIONS_FILE))
}

pub fn revocations_backup_path() -> Option<PathBuf> {
    os::xdg_dir("XDG_CONFIG_HOME", ".config")
        .map(|dir| dir.join(paths::STATUS_DIR).join(REVOCATIONS_FILE))
}

pub fn encode_revocations(entries: &[StoredRevocation]) -> Option<Vec<u8>> {
    if entries.len() > MAX_REVOCATIONS {
        return None;
    }
    let mut out = Vec::with_capacity(6 + entries.len() * 160);
    out.extend_from_slice(REVOCATIONS_MAGIC);
    out.push(entries.len() as u8);
    for entry in entries {
        out.extend_from_slice(&entry.fleet_id.bytes());
        out.extend_from_slice(&entry.device_pk);
        out.extend_from_slice(&entry.address.bytes());
        entry.notice.encode(&mut out)?;
    }
    Some(out)
}

pub fn decode_revocations(bytes: &[u8]) -> Option<Vec<StoredRevocation>> {
    let mut r = Reader::new(bytes);
    if &r.take::<5>()? != REVOCATIONS_MAGIC {
        return None;
    }
    let count = usize::from(r.u8()?);
    if count > MAX_REVOCATIONS {
        return None;
    }
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let fleet_id = FleetId::new(r.take::<16>()?);
        let device_pk = r.take::<32>()?;
        let address = Address::new(r.take::<6>()?)?;
        let notice = RevocationNotice::decode(&mut r)?;
        out.push(StoredRevocation { fleet_id, device_pk, address, notice });
    }
    r.rest().is_empty().then_some(out)
}

pub fn upsert_revocation(entries: &mut Vec<StoredRevocation>, entry: StoredRevocation) {
    if let Some(pos) = entries.iter().position(|e| {
        e.fleet_id == entry.fleet_id && e.device_pk == entry.device_pk && e.address == entry.address
    }) {
        if entry.notice.epoch >= entries[pos].notice.epoch {
            entries.remove(pos);
            entries.push(entry);
        }
        return;
    }
    entries.push(entry);
    if entries.len() > MAX_REVOCATIONS {
        let excess = entries.len() - MAX_REVOCATIONS;
        entries.drain(..excess);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RevocationLoadError {
    Io(String),
    Corrupt(String),
}

impl std::fmt::Display for RevocationLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(msg) | Self::Corrupt(msg) => f.write_str(msg),
        }
    }
}

pub fn load_revocations_at(path: &FsPath) -> Result<Vec<StoredRevocation>, RevocationLoadError> {
    match fs::read(path) {
        Ok(bytes) => decode_revocations(&bytes).ok_or_else(|| {
            RevocationLoadError::Corrupt("revocations state file is corrupt".into())
        }),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => {
            Err(RevocationLoadError::Io(format!("could not read revocations state file: {err}")))
        }
    }
}

pub fn load_revocations() -> Result<Vec<StoredRevocation>, RevocationLoadError> {
    let primary = revocations_path()
        .ok_or_else(|| RevocationLoadError::Io("state directory is not set".into()))?;
    let mut entries = load_revocations_at(&primary)?;
    if let Some(backup) = revocations_backup_path().filter(|b| b != &primary) {
        for entry in load_revocations_at(&backup)? {
            upsert_revocation(&mut entries, entry);
        }
    }
    Ok(entries)
}

fn write_revocations_at(path: &FsPath, incoming: &[StoredRevocation]) -> Result<(), String> {
    let mut entries = match load_revocations_at(path) {
        Ok(existing) => existing,
        Err(RevocationLoadError::Corrupt(err)) => {
            eprintln!("fleetpodsd: resetting corrupt revocations state file: {err}");
            Vec::new()
        }
        Err(RevocationLoadError::Io(err)) => return Err(err),
    };
    for entry in incoming {
        upsert_revocation(&mut entries, entry.clone());
    }
    let encoded = encode_revocations(&entries)
        .ok_or_else(|| "could not encode revocation record".to_string())?;
    os::write_private_atomic(path, &encoded, "rev.tmp", true)
        .map_err(|err| format!("could not write revocations state file: {err}"))
}

pub fn persist_revocation_at(path: &FsPath, entry: StoredRevocation) -> Result<(), String> {
    write_revocations_at(path, &[entry])
}

fn persist_revocations_in_keyring(incoming: &[StoredRevocation]) -> Result<(), String> {
    let bus = session_bus()?;
    let mut session = None;
    let mut entries = match load_item_on(&bus, &mut session, REVOCATIONS_ITEM)? {
        SecretLoad::Locked => return Err("keyring is locked".into()),
        SecretLoad::Missing => Vec::new(),
        SecretLoad::Found(bytes) => decode_revocations(&bytes).unwrap_or_default(),
    };
    for entry in incoming {
        upsert_revocation(&mut entries, entry.clone());
    }
    let encoded = encode_revocations(&entries)
        .ok_or_else(|| "could not encode revocation record".to_string())?;
    store_secret_on(&bus, &mut session, REVOCATIONS_ITEM, &encoded)
}

fn persist_revocation_paths(
    primary: Option<&FsPath>,
    backup: Option<&FsPath>,
    entry: StoredRevocation,
) -> Result<(), (Vec<StoredRevocation>, String)> {
    // Gather all readable entries from both state and config copies first so healing one
    // corrupt file never discards earlier revocations preserved in the healthy copy.
    let mut merged = Vec::new();
    for path in [primary, backup].into_iter().flatten() {
        if let Ok(existing) = load_revocations_at(path) {
            for e in existing {
                upsert_revocation(&mut merged, e);
            }
        }
    }
    upsert_revocation(&mut merged, entry);
    let primary_res = match primary {
        Some(path) => write_revocations_at(path, &merged),
        None => Err("state directory is not set".to_string()),
    };
    let backup_res = match backup {
        Some(path) => write_revocations_at(path, &merged),
        None => Err("config directory is not set".to_string()),
    };
    match primary_res.or(backup_res) {
        Ok(()) => Ok(()),
        Err(err) => Err((merged, err)),
    }
}

pub(super) fn persist_revocation(entry: StoredRevocation) -> Result<(), String> {
    let primary = revocations_path();
    let backup = revocations_backup_path().filter(|b| primary.as_ref() != Some(b));
    match persist_revocation_paths(primary.as_deref(), backup.as_deref(), entry) {
        Ok(()) => Ok(()),
        Err((merged, err)) => {
            if persist_revocations_in_keyring(&merged).is_ok() {
                return Ok(());
            }
            Err(err)
        }
    }
}

pub fn fleet_is_revoked(
    fleet: &Fleet,
    device_key: &DeviceKeypair,
    revocations: &[StoredRevocation],
) -> bool {
    let device_pk = device_key.public();
    let Some(member) = fleet.members.iter().find(|m| m.x25519_pk == device_pk) else {
        return false;
    };
    revocations.iter().any(|r| {
        r.fleet_id == fleet.id
            && r.device_pk == device_pk
            && r.address == member.address
            && r.notice.verify(fleet.id, fleet.epoch, fleet.admin_pk, member.address, device_pk)
    })
}

pub fn resolve_loaded_fleet(
    secret: &[u8],
    device_key: &DeviceKeypair,
    revocations: &[StoredRevocation],
) -> Result<Option<Fleet>, &'static str> {
    let Some(fleet) = decode(secret, device_key) else {
        return Err("fleet keyring item is invalid");
    };
    if fleet_is_revoked(&fleet, device_key, revocations) {
        return Ok(None);
    }
    Ok(Some(fleet))
}

fn decode_v1_legacy(bytes: &[u8]) -> Option<LegacyV1> {
    let v = serde_json::from_slice::<Value>(bytes).ok()?;
    let id = FleetId::parse_hex(v.get("id")?.as_str()?)?;
    let key = GroupKey::new(unb64(v.get("key")?.as_str()?)?.try_into().ok()?);
    let members: Vec<Address> = v
        .get("members")?
        .as_array()?
        .iter()
        .filter_map(|m| m.get("address").and_then(Value::as_str).and_then(Address::parse))
        .collect();
    (members.len() >= 2).then_some(LegacyV1 { id, key, members })
}

pub fn encode(fleet: &Fleet) -> SecretBytes {
    let raw = fleet.raw_envelope.as_bytes();
    let env_len = u16::try_from(raw.len()).unwrap_or(0);
    let old_count = fleet.old_keys.len().min(OLD_KEY_RING_LIMIT);
    let proof_count = fleet.revoked_proofs.len().min(REVOKED_PROOF_LIMIT);
    let proof_bytes: usize =
        fleet.revoked_proofs.values().take(proof_count).map(|s| 8 + s.as_bytes().len()).sum();
    let mut out = Vec::with_capacity(
        4 + raw.len() + old_count * 32 + usize::from(proof_count > 0) + proof_bytes,
    );
    out.push(RECORD_VERSION);
    out.extend_from_slice(&env_len.to_be_bytes());
    out.extend_from_slice(&raw[..usize::from(env_len)]);
    out.push(old_count as u8);
    for key in fleet.old_keys.iter().take(old_count) {
        out.extend_from_slice(key.as_bytes());
    }
    if proof_count > 0 {
        out.push(proof_count as u8);
        for (addr, proof) in fleet.revoked_proofs.iter().take(proof_count) {
            let bytes = proof.as_bytes();
            let len = u16::try_from(bytes.len()).unwrap_or(0);
            out.extend_from_slice(&addr.bytes());
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(&bytes[..usize::from(len)]);
        }
    }
    SecretBytes::new(out)
}

pub fn decode(bytes: &[u8], device: &DeviceKeypair) -> Option<Fleet> {
    let mut r = Reader::new(bytes);
    if r.u8()? != RECORD_VERSION {
        return None;
    }
    let env_len = usize::from(u16::from_be_bytes(r.take::<2>()?));
    let rest = r.rest();
    if env_len == 0 || rest.len() < env_len + 1 {
        return None;
    }
    let raw_envelope = &rest[..env_len];
    let mut tail = Reader::new(&rest[env_len..]);
    let old_count = tail.u8()? as usize;
    if old_count > OLD_KEY_RING_LIMIT {
        return None;
    }
    let mut old_keys = VecDeque::with_capacity(old_count);
    for _ in 0..old_count {
        old_keys.push_back(GroupKey::new(tail.take::<32>()?));
    }
    let mut revoked_proofs = BTreeMap::new();
    if let Some(proof_count) = tail.u8().map(usize::from) {
        if proof_count > REVOKED_PROOF_LIMIT {
            return None;
        }
        for _ in 0..proof_count {
            let addr = Address::new(tail.take::<6>()?)?;
            let len = usize::from(u16::from_be_bytes(tail.take::<2>()?));
            let slice = tail.take_slice(len)?;
            let sealed = SealedRevocation::from_wire(slice.to_vec())?;
            revoked_proofs.insert(addr, sealed);
        }
    }
    if !tail.rest().is_empty() {
        return None;
    }
    let opened = open_envelope(raw_envelope, device).ok()?;
    let mut fleet = Fleet::from_opened(opened, old_keys);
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
    let v: Value = serde_json::from_slice(bytes).ok()?;
    v.get("keys")?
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

fn session_bus() -> Result<Connection, String> {
    Connection::new_session().map_err(|e| e.to_string())
}

fn proxy<'a>(
    bus: &'a Connection,
    path: impl Into<Path<'a>>,
) -> dbus::blocking::Proxy<'a, &'a Connection> {
    bus.with_proxy(SERVICE, path, TIMEOUT)
}

struct SecretSession<'a> {
    bus: &'a Connection,
    path: Path<'static>,
}

impl<'a> SecretSession<'a> {
    fn open(bus: &'a Connection) -> Result<Self, String> {
        let (_output, path): (Variant<Box<dyn RefArg>>, Path<'static>) =
            proxy(bus, "/org/freedesktop/secrets")
                .method_call(
                    "org.freedesktop.Secret.Service",
                    "OpenSession",
                    ("plain", Variant(String::new())),
                )
                .map_err(|e| e.to_string())?;
        Ok(Self { bus, path })
    }
}

impl Drop for SecretSession<'_> {
    fn drop(&mut self) {
        let _: Result<(), _> =
            proxy(self.bus, &self.path).method_call("org.freedesktop.Secret.Session", "Close", ());
    }
}

fn ensure_session<'a, 'b>(
    bus: &'a Connection,
    slot: &'b mut Option<SecretSession<'a>>,
) -> Result<&'b Path<'static>, String> {
    if slot.is_none() {
        *slot = Some(SecretSession::open(bus)?);
    }
    Ok(&slot.as_ref().unwrap().path)
}

fn load_item_on<'a>(
    bus: &'a Connection,
    session: &mut Option<SecretSession<'a>>,
    name: &str,
) -> Result<SecretLoad, String> {
    let (unlocked, locked) = search(bus, name)?;
    if unlocked.is_empty() {
        return Ok(if locked.is_empty() { SecretLoad::Missing } else { SecretLoad::Locked });
    }
    let session_path = ensure_session(bus, session)?;
    let (secret,): (Secret,) = proxy(bus, &unlocked[0])
        .method_call("org.freedesktop.Secret.Item", "GetSecret", (session_path,))
        .map_err(|e| e.to_string())?;
    Ok(if secret.2.is_empty() {
        SecretLoad::Missing
    } else {
        SecretLoad::Found(SecretBytes::new(secret.2))
    })
}

fn load_item(name: &str) -> Result<SecretLoad, String> {
    let bus = session_bus()?;
    let mut session = None;
    load_item_on(&bus, &mut session, name)
}

enum DeviceKeyLoad {
    Ready(DeviceKeypair),
    Locked,
    Invalid(String),
}

fn load_or_create_device_key_on<'a>(
    bus: &'a Connection,
    session: &mut Option<SecretSession<'a>>,
) -> Result<DeviceKeyLoad, String> {
    match load_item_on(bus, session, DEVICE_KEY_ITEM)? {
        SecretLoad::Locked => Ok(DeviceKeyLoad::Locked),
        SecretLoad::Found(secret) => match <[u8; 32]>::try_from(secret.as_bytes()) {
            Ok(arr) => Ok(DeviceKeyLoad::Ready(DeviceKeypair::from_secret(arr))),
            Err(_) => Ok(DeviceKeyLoad::Invalid("device keyring item is invalid".to_string())),
        },
        SecretLoad::Missing => {
            let key = DeviceKeypair::generate();
            store_secret_on(bus, session, DEVICE_KEY_ITEM, key.secret_bytes())?;
            Ok(DeviceKeyLoad::Ready(key))
        }
    }
}

fn load_admin_session_on<'a>(
    bus: &'a Connection,
    session: &mut Option<SecretSession<'a>>,
    expected_pk: [u8; 32],
) -> Option<AdminSession> {
    match load_item_on(bus, session, ADMIN_KEY_ITEM) {
        Ok(SecretLoad::Found(secret)) => {
            if let Some(admin) =
                AdminSession::decode(&secret).filter(|s| s.keypair.public() == expected_pk)
            {
                Some(admin)
            } else {
                let _ = delete_item_on(bus, ADMIN_KEY_ITEM);
                None
            }
        }
        _ => None,
    }
}

pub fn load() -> Result<(Load, Vec<StoredRevocation>), String> {
    let mut revocations = match load_revocations() {
        Ok(entries) => entries,
        Err(RevocationLoadError::Corrupt(msg)) => return Ok((Load::Invalid(msg), Vec::new())),
        Err(RevocationLoadError::Io(msg)) => return Err(msg),
    };
    let bus = session_bus()?;
    let mut session = None;
    match load_item_on(&bus, &mut session, REVOCATIONS_ITEM)? {
        SecretLoad::Locked => return Ok((Load::Locked, revocations)),
        SecretLoad::Found(bytes) => {
            let Some(entries) = decode_revocations(&bytes) else {
                return Ok((
                    Load::Invalid("revocations keyring item is invalid".to_string()),
                    revocations,
                ));
            };
            for entry in entries {
                upsert_revocation(&mut revocations, entry);
            }
        }
        SecretLoad::Missing => {}
    }
    let device_key = match load_or_create_device_key_on(&bus, &mut session)? {
        DeviceKeyLoad::Ready(key) => key,
        DeviceKeyLoad::Locked => return Ok((Load::Locked, revocations)),
        DeviceKeyLoad::Invalid(msg) => return Ok((Load::Invalid(msg), revocations)),
    };
    let load = match load_item_on(&bus, &mut session, FLEET_ITEM)? {
        SecretLoad::Locked => Load::Locked,
        SecretLoad::Found(secret) => {
            let fleet = match resolve_loaded_fleet(&secret, &device_key, &revocations) {
                Ok(Some(fleet)) => fleet,
                Ok(None) => {
                    if let Err(err) = clear_fleet_on(&bus) {
                        eprintln!(
                            "fleetpodsd: rejected revoked saved fleet roster, but could not clear keyring yet: {err}"
                        );
                    } else {
                        eprintln!(
                            "fleetpodsd: rejected revoked saved fleet roster; cleared keyring"
                        );
                    }
                    return Ok((Load::Missing { device_key }, revocations));
                }
                Err(msg) => return Ok((Load::Invalid(msg.to_string()), revocations)),
            };
            let admin_session = load_admin_session_on(&bus, &mut session, fleet.admin_pk);
            Load::Open { device_key, fleet: Box::new(fleet), admin_session }
        }
        SecretLoad::Missing => match load_item_on(&bus, &mut session, FLEET_V1_ITEM)? {
            SecretLoad::Locked => Load::Locked,
            SecretLoad::Found(bytes) => {
                if let Some(legacy) = decode_v1_legacy(&bytes) {
                    Load::LegacyV1 { device_key, legacy }
                } else {
                    let _ = delete_item_on(&bus, FLEET_V1_ITEM);
                    Load::Missing { device_key }
                }
            }
            SecretLoad::Missing => Load::Missing { device_key },
        },
    };
    Ok((load, revocations))
}

pub(crate) struct KeyringCleared(());
pub(crate) struct KeyringStoredFleet {
    pub(crate) legacy_v1_clear_needed: bool,
}

pub(super) fn store(fleet: &Fleet) -> Result<KeyringStoredFleet, String> {
    let encoded = encode(fleet);
    let bus = session_bus()?;
    let mut session = None;
    store_secret_on(&bus, &mut session, FLEET_ITEM, &encoded)?;
    let legacy_v1_clear_needed = match delete_item_on(&bus, FLEET_V1_ITEM) {
        Ok(()) => false,
        Err(err) => {
            eprintln!(
                "fleetpodsd: stored fleet-v2, but could not delete legacy fleet-v1 yet: {err}"
            );
            true
        }
    };
    Ok(KeyringStoredFleet { legacy_v1_clear_needed })
}

pub(super) fn store_admin_session(session: &AdminSession) -> Result<(), String> {
    let encoded = session.encode();
    store_secret(ADMIN_KEY_ITEM, &encoded)
}

pub(super) fn clear_admin_key() -> Result<(), String> {
    delete_item(ADMIN_KEY_ITEM)
}

pub(super) fn clear_legacy_v1() -> Result<(), String> {
    delete_item(FLEET_V1_ITEM)
}

pub(super) fn clear_fleet() -> Result<KeyringCleared, String> {
    let bus = session_bus()?;
    clear_fleet_on(&bus)?;
    Ok(KeyringCleared(()))
}

fn clear_fleet_on(bus: &Connection) -> Result<(), String> {
    let mut first_err = None;
    // Remove FLEET_V1_ITEM before FLEET_ITEM so a failed legacy deletion never exposes FLEET_V1_ITEM
    // as a fallback on restart. ADMIN_KEY_ITEM deletion failure must NOT block removing FLEET_ITEM.
    let v1_err = delete_item_on(bus, FLEET_V1_ITEM).err();
    if v1_err.is_none() {
        if let Err(err) = delete_item_on(bus, FLEET_ITEM) {
            first_err.get_or_insert(err);
        }
    } else {
        first_err = v1_err;
    }
    if let Err(err) = delete_item_on(bus, ADMIN_KEY_ITEM) {
        first_err.get_or_insert(err);
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

pub(super) fn delete_item(name: &str) -> Result<(), String> {
    let bus = session_bus()?;
    delete_item_on(&bus, name)
}

fn delete_item_on(bus: &Connection, name: &str) -> Result<(), String> {
    let (unlocked, locked) = search(bus, name)?;
    if !locked.is_empty() {
        return Err(format!("{name} keyring item is locked; unlock the keyring and retry"));
    }
    for item in unlocked {
        let (prompt,): (Path<'static>,) = proxy(bus, item)
            .method_call("org.freedesktop.Secret.Item", "Delete", ())
            .map_err(|e| e.to_string())?;
        if prompt.as_str() != Some("/") {
            return Err(format!("{name} deletion requires keyring confirmation; unlock and retry"));
        }
    }
    let (unlocked, locked) = search(bus, name)?;
    if !unlocked.is_empty() || !locked.is_empty() {
        return Err(format!("{name} keyring item still exists; retry"));
    }
    Ok(())
}

pub fn load_secret(name: &str) -> Result<Option<SecretBytes>, String> {
    match load_item(name)? {
        SecretLoad::Missing => Ok(None),
        SecretLoad::Locked => Err("keyring is locked".into()),
        SecretLoad::Found(secret) => Ok(Some(secret)),
    }
}

pub(super) fn store_secret(name: &str, bytes: &[u8]) -> Result<(), String> {
    let bus = session_bus()?;
    let mut session = None;
    store_secret_on(&bus, &mut session, name, bytes)
}

fn store_secret_on<'a>(
    bus: &'a Connection,
    session: &mut Option<SecretSession<'a>>,
    name: &str,
    bytes: &[u8],
) -> Result<(), String> {
    let session_path = ensure_session(bus, session)?.clone();
    let secret = (&session_path, &[] as &[u8], bytes, "application/octet-stream");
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
    let (item, prompt): (Path<'static>, Path<'static>) =
        proxy(bus, "/org/freedesktop/secrets/aliases/default")
            .method_call("org.freedesktop.Secret.Collection", "CreateItem", (props, secret, true))
            .map_err(|e| e.to_string())?;
    if item.as_str() == Some("/") || prompt.as_str() != Some("/") {
        return Err("keyring is locked".into());
    }
    Ok(())
}

fn search(
    bus: &Connection,
    name: &str,
) -> Result<(Vec<Path<'static>>, Vec<Path<'static>>), String> {
    proxy(bus, "/org/freedesktop/secrets")
        .method_call("org.freedesktop.Secret.Service", "SearchItems", (attributes(name),))
        .map_err(|e| e.to_string())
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
impl KeyringStoredFleet {
    pub(crate) fn for_test() -> Self {
        Self { legacy_v1_clear_needed: false }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::envelope::{
        seal_envelope, AdminKeybox, AdminKeypair, RosterBody, RosterMember, KDF_PROFILE_TEST_FAST,
    };
    use crate::types::{FleetId, UnixMs};

    #[test]
    fn fleet_deletion_attributes_cannot_match_accessory_or_device_keys() {
        let fleet = attributes(FLEET_ITEM);
        assert_eq!(fleet.get("application").map(String::as_str), Some(KEYRING_APP));
        assert_eq!(fleet.get("name").map(String::as_str), Some("fleet-v2"));
        assert_eq!(fleet.get("xdg:schema").map(String::as_str), Some(KEYRING_SCHEMA));
        for name in [IRK_ITEM, ENC_ITEM, KEYS_ITEM, DEVICE_KEY_ITEM, REVOCATIONS_ITEM] {
            let keys = attributes(name);
            assert!(!fleet.iter().all(|(key, value)| keys.get(key) == Some(value)));
        }
    }

    #[test]
    fn accessory_keys_round_trip_per_address() {
        let mut keys = std::collections::BTreeMap::new();
        keys.insert(
            Address::parse("10:B5:88:96:4D:AE").unwrap(),
            crate::fleet::members::AccessoryKeys { irk: [1; 16], encryption: [2; 16] },
        );
        keys.insert(
            Address::parse("CC:22:FE:54:DF:C7").unwrap(),
            crate::fleet::members::AccessoryKeys { irk: [3; 16], encryption: [4; 16] },
        );
        assert_eq!(decode_keys(&encode_keys(&keys)), Some(keys));
        assert!(decode_keys(b"{\"keys\":[]}").is_some_and(|map| map.is_empty()));
        assert!(decode_keys(b"not json").is_none());
    }

    #[test]
    fn fleet_v2_record_round_trips_and_verifies_under_device_key() {
        let dev1 = DeviceKeypair::from_secret([1; 32]);
        let dev2 = DeviceKeypair::from_secret([2; 32]);
        let stranger = DeviceKeypair::from_secret([9; 32]);
        let admin = AdminKeypair::from_secret([7; 32]);
        let fleet_id = FleetId::new([0xab; 16]);
        let keybox = AdminKeybox::wrap("secret", fleet_id, &admin, KDF_PROFILE_TEST_FAST).unwrap();
        let body = RosterBody {
            fleet_id,
            epoch: 3,
            prev_hash: [0x22; 32],
            issued_at: UnixMs(5_000),
            admin_pk: admin.public(),
            admin_keybox: keybox,
            admin_key_chain: vec![],
            members: vec![
                RosterMember {
                    x25519_pk: dev1.public(),
                    address: Address::parse("10:00:00:00:00:01").unwrap(),
                    label: "gram".into(),
                },
                RosterMember {
                    x25519_pk: dev2.public(),
                    address: Address::parse("10:00:00:00:00:02").unwrap(),
                    label: "xps".into(),
                },
            ],
        };
        let raw = seal_envelope(&body, &GroupKey::new([0x11; 32]), &admin).unwrap();
        let opened = open_envelope(raw.as_bytes(), &dev1).unwrap();
        let mut fleet = Fleet::from_opened(opened, VecDeque::from([GroupKey::new([0x09; 32])]));
        let removed_addr = Address::parse("10:00:00:00:00:03").unwrap();
        let removed_dev = DeviceKeypair::from_secret([3; 32]);
        let rev_notice =
            RevocationNotice::sign(fleet_id, 4, removed_addr, removed_dev.public(), &admin, vec![]);
        let sealed_rev = rev_notice.seal_for(removed_dev.public()).unwrap();
        fleet.record_revoked_proof(removed_addr, sealed_rev.clone());

        let bytes = encode(&fleet);
        let decoded = decode(&bytes, &dev1).unwrap();
        assert_eq!(decoded.id, fleet_id);
        assert_eq!(decoded.epoch, 3);
        assert_eq!(decoded.members[0].label, "gram");
        assert_eq!(decoded.old_keys.len(), 1);
        assert_eq!(decoded.old_keys[0], GroupKey::new([0x09; 32]));
        assert_eq!(decoded.revoked_proofs.get(&removed_addr), Some(&sealed_rev));
        assert!(decode(&bytes, &stranger).is_none());
        assert!(decode(b"bad", &dev1).is_none());

        // Record without trailing revoked_proofs section still decodes cleanly as empty proofs.
        let raw_bytes = fleet.raw_envelope.as_bytes();
        let mut v2 = Vec::new();
        v2.push(RECORD_VERSION);
        v2.extend_from_slice(&(raw_bytes.len() as u16).to_be_bytes());
        v2.extend_from_slice(raw_bytes);
        v2.push(1);
        v2.extend_from_slice(&[0x09; 32]);
        let decoded_v2 = decode(&v2, &dev1).unwrap();
        assert_eq!(decoded_v2.id, fleet_id);
        assert!(decoded_v2.revoked_proofs.is_empty());
    }

    #[test]
    fn persisted_revocation_rejects_retained_roster_and_allows_reenrollment() {
        let dev1 = DeviceKeypair::from_secret([1; 32]);
        let dev2 = DeviceKeypair::from_secret([2; 32]);
        let admin1 = AdminKeypair::from_secret([7; 32]);
        let admin2 = AdminKeypair::from_secret([8; 32]);
        let fleet_id = FleetId::new([0xcd; 16]);
        let addr1 = Address::parse("10:00:00:00:00:01").unwrap();
        let addr2 = Address::parse("10:00:00:00:00:02").unwrap();
        let make_fleet = |epoch: u32, admin: &AdminKeypair, chain| {
            let keybox =
                AdminKeybox::wrap("secret", fleet_id, admin, KDF_PROFILE_TEST_FAST).unwrap();
            let body = RosterBody {
                fleet_id,
                epoch,
                prev_hash: [epoch as u8; 32],
                issued_at: UnixMs(5_000 + u64::from(epoch)),
                admin_pk: admin.public(),
                admin_keybox: keybox,
                admin_key_chain: chain,
                members: vec![
                    RosterMember { x25519_pk: dev1.public(), address: addr1, label: "gram".into() },
                    RosterMember { x25519_pk: dev2.public(), address: addr2, label: "xps".into() },
                ],
            };
            let raw = seal_envelope(&body, &GroupKey::new([0x11; 32]), admin).unwrap();
            let opened = open_envelope(raw.as_bytes(), &dev1).unwrap();
            Fleet::from_opened(opened, VecDeque::new())
        };

        let epoch2 = make_fleet(2, &admin1, vec![]);
        let encoded_epoch2 = encode(&epoch2);
        let dir =
            std::env::temp_dir().join(format!("fleetpods-revocations-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let rev_path = dir.join(REVOCATIONS_FILE);

        // Missing file loads empty and allows active fleet.
        let empty = load_revocations_at(&rev_path).unwrap();
        assert!(empty.is_empty());
        assert!(resolve_loaded_fleet(&encoded_epoch2, &dev1, &empty).unwrap().is_some());

        // Forged revocation (bad signature / missing continuity chain / stale epoch) cannot reject.
        let mut forged = RevocationNotice::sign(fleet_id, 3, addr1, dev1.public(), &admin2, vec![]);
        let forged_entry = StoredRevocation {
            fleet_id,
            device_pk: dev1.public(),
            address: addr1,
            notice: forged.clone(),
        };
        assert!(resolve_loaded_fleet(&encoded_epoch2, &dev1, &[forged_entry]).unwrap().is_some());
        forged.epoch = 2;
        let stale_entry = StoredRevocation {
            fleet_id,
            device_pk: dev1.public(),
            address: addr1,
            notice: RevocationNotice::sign(fleet_id, 2, addr1, dev1.public(), &admin1, vec![]),
        };
        assert!(resolve_loaded_fleet(&encoded_epoch2, &dev1, &[stale_entry]).unwrap().is_some());

        // Authenticated revocation across rotated admin key persists durably and rejects epoch 2.
        let link =
            crate::fleet::envelope::AdminRotationLink::sign(fleet_id, &admin1, admin2.public());
        let valid_notice =
            RevocationNotice::sign(fleet_id, 3, addr1, dev1.public(), &admin2, vec![link.clone()]);
        let valid_entry = StoredRevocation {
            fleet_id,
            device_pk: dev1.public(),
            address: addr1,
            notice: valid_notice,
        };
        persist_revocation_at(&rev_path, valid_entry.clone()).unwrap();
        let loaded = load_revocations_at(&rev_path).unwrap();
        assert_eq!(loaded, vec![valid_entry.clone()]);
        assert!(resolve_loaded_fleet(&encoded_epoch2, &dev1, &loaded).unwrap().is_none());

        // Legitimate re-enrollment at epoch 4 (> revoked epoch 3) is accepted.
        let epoch4 = make_fleet(4, &admin2, vec![link]);
        let encoded_epoch4 = encode(&epoch4);
        assert!(resolve_loaded_fleet(&encoded_epoch4, &dev1, &loaded).unwrap().is_some());

        // Corrupt state file fails closed with Corrupt on load, and a new persist recovers cleanly.
        fs::write(&rev_path, b"corrupt").unwrap();
        assert!(matches!(load_revocations_at(&rev_path), Err(RevocationLoadError::Corrupt(_))));
        let newer_entry = StoredRevocation {
            fleet_id,
            device_pk: dev1.public(),
            address: addr1,
            notice: RevocationNotice::sign(fleet_id, 5, addr1, dev1.public(), &admin2, vec![]),
        };
        persist_revocation_at(&rev_path, newer_entry.clone()).unwrap();
        assert_eq!(load_revocations_at(&rev_path).unwrap(), vec![newer_entry.clone()]);

        // Unreadable state file (OS I/O error) must fail closed and MUST NOT be wiped by persist.
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&rev_path, fs::Permissions::from_mode(0o000)).unwrap();
        let io_load = load_revocations_at(&rev_path);
        let io_persist = persist_revocation_at(&rev_path, valid_entry);
        fs::set_permissions(&rev_path, fs::Permissions::from_mode(0o600)).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            assert!(matches!(io_load, Err(RevocationLoadError::Io(_))));
            assert!(io_persist.is_err());
            assert_eq!(load_revocations_at(&rev_path).unwrap(), vec![newer_entry]);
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
        let primary = dir.join("primary.rev");
        let backup = dir.join("backup.rev");

        let dev1 = DeviceKeypair::from_secret([11; 32]);
        let dev2 = DeviceKeypair::from_secret([12; 32]);
        let admin = AdminKeypair::from_secret([13; 32]);
        let addr1 = Address::parse("02:00:00:00:00:11").unwrap();
        let addr2 = Address::parse("02:00:00:00:00:12").unwrap();
        let id1 = FleetId::new([0x11; 16]);
        let id2 = FleetId::new([0x22; 16]);
        let r1 = StoredRevocation {
            fleet_id: id1,
            device_pk: dev1.public(),
            address: addr1,
            notice: RevocationNotice::sign(id1, 2, addr1, dev1.public(), &admin, vec![]),
        };
        let r2 = StoredRevocation {
            fleet_id: id2,
            device_pk: dev2.public(),
            address: addr2,
            notice: RevocationNotice::sign(id2, 3, addr2, dev2.public(), &admin, vec![]),
        };

        persist_revocation_at(&backup, r1.clone()).unwrap();
        fs::write(&primary, b"corrupt-primary").unwrap();
        persist_revocation_paths(Some(&primary), Some(&backup), r2.clone()).unwrap();

        let healed_primary = load_revocations_at(&primary).unwrap();
        let updated_backup = load_revocations_at(&backup).unwrap();
        assert!(healed_primary.contains(&r1) && healed_primary.contains(&r2));
        assert!(updated_backup.contains(&r1) && updated_backup.contains(&r2));
        let _ = fs::remove_dir_all(&dir);
    }
}
