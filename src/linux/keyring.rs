use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::Duration;

use dbus::arg::{RefArg, Variant};
use dbus::blocking::Connection;
use dbus::Path;
use serde_json::{json, Value};

use crate::fleet::cppmsg::{b64, unb64};
use crate::fleet::crypto::{Reader, SecretBytes, KEYRING_APP, KEYRING_SCHEMA};
use crate::fleet::envelope::{open_envelope, AdminSession, DeviceKeypair, OLD_KEY_RING_LIMIT};
use crate::fleet::members::{AccessoryKeys, Fleet, GroupKey, LegacyV1};
use crate::linux::bluez::Props;
use crate::types::{Address, FleetId};

pub const FLEET_V1_ITEM: &str = "fleet-v1";
pub const FLEET_ITEM: &str = "fleet-v2";
pub const DEVICE_KEY_ITEM: &str = "device-key-v1";
pub const ADMIN_KEY_ITEM: &str = "fleet-admin-v1";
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
    let mut out = Vec::with_capacity(4 + raw.len() + old_count * 32);
    out.push(RECORD_VERSION);
    out.extend_from_slice(&env_len.to_be_bytes());
    out.extend_from_slice(&raw[..usize::from(env_len)]);
    out.push(old_count as u8);
    for key in fleet.old_keys.iter().take(old_count) {
        out.extend_from_slice(key.as_bytes());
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
    if !tail.rest().is_empty() {
        return None;
    }
    let opened = open_envelope(raw_envelope, device).ok()?;
    Some(Fleet::from_opened(opened, old_keys))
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

pub fn load() -> Result<Load, String> {
    let bus = session_bus()?;
    let mut session = None;
    let device_key = match load_or_create_device_key_on(&bus, &mut session)? {
        DeviceKeyLoad::Ready(key) => key,
        DeviceKeyLoad::Locked => return Ok(Load::Locked),
        DeviceKeyLoad::Invalid(msg) => return Ok(Load::Invalid(msg)),
    };
    match load_item_on(&bus, &mut session, FLEET_ITEM)? {
        SecretLoad::Locked => Ok(Load::Locked),
        SecretLoad::Found(secret) => {
            let Some(fleet) = decode(&secret, &device_key) else {
                return Ok(Load::Invalid("fleet keyring item is invalid".to_string()));
            };
            let admin_session = load_admin_session_on(&bus, &mut session, fleet.admin_pk);
            Ok(Load::Open { device_key, fleet: Box::new(fleet), admin_session })
        }
        SecretLoad::Missing => match load_item_on(&bus, &mut session, FLEET_V1_ITEM)? {
            SecretLoad::Locked => Ok(Load::Locked),
            SecretLoad::Found(bytes) => {
                if let Some(legacy) = decode_v1_legacy(&bytes) {
                    Ok(Load::LegacyV1 { device_key, legacy })
                } else {
                    let _ = delete_item_on(&bus, FLEET_V1_ITEM);
                    Ok(Load::Missing { device_key })
                }
            }
            SecretLoad::Missing => Ok(Load::Missing { device_key }),
        },
    }
}

pub(crate) struct KeyringCleared(());
pub(crate) struct KeyringStoredFleet(());

pub(super) fn store(fleet: &Fleet) -> Result<KeyringStoredFleet, String> {
    let encoded = encode(fleet);
    store_secret(FLEET_ITEM, &encoded)?;
    let _ = delete_item(FLEET_V1_ITEM);
    Ok(KeyringStoredFleet(()))
}

pub(super) fn store_admin_session(session: &AdminSession) -> Result<(), String> {
    let encoded = session.encode();
    store_secret(ADMIN_KEY_ITEM, &encoded)
}

pub(super) fn clear_admin_key() -> Result<(), String> {
    delete_item(ADMIN_KEY_ITEM)
}

pub(super) fn clear_fleet() -> Result<KeyringCleared, String> {
    delete_item(FLEET_ITEM)?;
    delete_item(ADMIN_KEY_ITEM)?;
    delete_item(FLEET_V1_ITEM)?;
    Ok(KeyringCleared(()))
}

fn delete_item(name: &str) -> Result<(), String> {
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
        Self(())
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
        for name in [IRK_ITEM, ENC_ITEM, KEYS_ITEM, DEVICE_KEY_ITEM] {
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
        let fleet = Fleet::from_opened(opened, VecDeque::from([GroupKey::new([0x09; 32])]));

        let bytes = encode(&fleet);
        let decoded = decode(&bytes, &dev1).unwrap();
        assert_eq!(decoded.id, fleet_id);
        assert_eq!(decoded.epoch, 3);
        assert_eq!(decoded.members[0].label, "gram");
        assert_eq!(decoded.old_keys.len(), 1);
        assert_eq!(decoded.old_keys[0], GroupKey::new([0x09; 32]));
        assert!(decode(&bytes, &stranger).is_none());
        assert!(decode(b"bad", &dev1).is_none());
    }
}
