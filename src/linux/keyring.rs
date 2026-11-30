use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use dbus::arg::{RefArg, Variant};
use dbus::blocking::Connection;
use dbus::Path;
use serde_json::{json, Value};

use crate::fleet::cppmsg::{b64, unb64};
use crate::fleet::crypto::{KEYRING_APP, KEYRING_SCHEMA};
use crate::fleet::members::{AccessoryKeys, Fleet, GroupKey, Member};
use crate::types::{Address, FleetId};

const ITEM: &str = "fleet-v1";
const SERVICE: &str = "org.freedesktop.secrets";
const TIMEOUT: Duration = Duration::from_secs(5);
pub const IRK_ITEM: &str = "magic-acc-irk";
pub const ENC_ITEM: &str = "magic-acc-enc-key";
pub const KEYS_ITEM: &str = "magic-acc-keys-v2";

pub enum Load {
    Missing,
    Open(Fleet),
    Locked,
}

pub fn encode(fleet: &Fleet) -> Vec<u8> {
    let members: Vec<_> = fleet
        .members
        .iter()
        .map(|m| json!({"address": m.address.display(), "label": m.label}))
        .collect();
    serde_json::to_vec(
        &json!({"id": fleet.id.hex(), "key": b64(fleet.key.as_bytes()), "members": members}),
    )
    .unwrap_or_default()
}

pub fn decode(bytes: &[u8]) -> Option<Fleet> {
    let v: Value = serde_json::from_slice(bytes).ok()?;
    let id = FleetId::parse_hex(v.get("id")?.as_str()?)?;
    let key: [u8; 32] = unb64(v.get("key")?.as_str()?)?.try_into().ok()?;
    let arr = v.get("members")?.as_array()?;
    if arr.len() > 32 {
        return None;
    }
    let members = arr
        .iter()
        .map(|m| {
            Some(Member {
                address: Address::parse(m.get("address")?.as_str()?)?,
                label: m.get("label")?.as_str()?.to_string(),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Fleet { id, key: GroupKey::new(key), members })
}

pub fn encode_keys(keys: &BTreeMap<Address, AccessoryKeys>) -> Vec<u8> {
    let entries: Vec<_> = keys
        .iter()
        .map(
            |(a, k)| json!({"address": a.display(), "irk": b64(&k.irk), "enc": b64(&k.encryption)}),
        )
        .collect();
    serde_json::to_vec(&json!({ "keys": entries })).unwrap_or_default()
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
    Found(Vec<u8>),
}

fn load_item(name: &str) -> Result<SecretLoad, String> {
    let bus = Connection::new_session().map_err(|e| e.to_string())?;
    let session = open_session(&bus)?;
    let (unlocked, locked) = search(&bus, name)?;
    if unlocked.is_empty() {
        return Ok(if locked.is_empty() { SecretLoad::Missing } else { SecretLoad::Locked });
    }
    let secret = get_secret(&bus, &unlocked[0], &session)?;
    Ok(if secret.is_empty() { SecretLoad::Missing } else { SecretLoad::Found(secret) })
}

pub fn load() -> Result<Load, String> {
    match load_item(ITEM)? {
        SecretLoad::Missing => Ok(Load::Missing),
        SecretLoad::Locked => Ok(Load::Locked),
        SecretLoad::Found(secret) => {
            decode(&secret).map(Load::Open).ok_or_else(|| "fleet keyring item is invalid".into())
        }
    }
}

pub(crate) struct KeyringCleared(());
pub(crate) struct KeyringStoredFleet(());

#[cfg(test)]
impl KeyringCleared {
    pub(crate) fn for_test() -> Self {
        Self(())
    }
}

pub(super) fn store(fleet: &Fleet) -> Result<KeyringStoredFleet, String> {
    store_secret(ITEM, &encode(fleet)).map(|()| KeyringStoredFleet(()))
}

pub(super) fn clear_fleet() -> Result<KeyringCleared, String> {
    let bus = Connection::new_session().map_err(|e| e.to_string())?;
    let (unlocked, locked) = search(&bus, ITEM)?;
    if !locked.is_empty() {
        return Err("fleet keyring item is locked; unlock the keyring and retry".into());
    }
    for item in unlocked {
        let proxy = bus.with_proxy(SERVICE, item, TIMEOUT);
        let (prompt,): (Path<'static>,) = proxy
            .method_call("org.freedesktop.Secret.Item", "Delete", ())
            .map_err(|e| e.to_string())?;
        if prompt.as_str() != Some("/") {
            return Err("fleet deletion requires keyring confirmation; unlock and retry".into());
        }
    }
    let (unlocked, locked) = search(&bus, ITEM)?;
    if !unlocked.is_empty() || !locked.is_empty() {
        return Err("fleet keyring item still exists; retry the reset".into());
    }
    Ok(KeyringCleared(()))
}

fn open_session(bus: &Connection) -> Result<Path<'static>, String> {
    let proxy = bus.with_proxy(SERVICE, "/org/freedesktop/secrets", TIMEOUT);
    let (_output, session): (Variant<Box<dyn RefArg>>, Path<'static>) = proxy
        .method_call(
            "org.freedesktop.Secret.Service",
            "OpenSession",
            ("plain", Variant(String::new())),
        )
        .map_err(|e| e.to_string())?;
    Ok(session)
}

pub fn load_secret(name: &str) -> Result<Option<Vec<u8>>, String> {
    match load_item(name)? {
        SecretLoad::Missing => Ok(None),
        SecretLoad::Locked => Err("keyring is locked".into()),
        SecretLoad::Found(secret) => Ok(Some(secret)),
    }
}

pub(super) fn store_secret(name: &str, bytes: &[u8]) -> Result<(), String> {
    let bus = Connection::new_session().map_err(|e| e.to_string())?;
    let session = open_session(&bus)?;
    let collection = bus.with_proxy(SERVICE, "/org/freedesktop/secrets/aliases/default", TIMEOUT);
    let secret: Secret = (session, Vec::new(), bytes.to_vec(), "application/octet-stream".into());
    let (item, prompt): (Path<'static>, Path<'static>) = collection
        .method_call(
            "org.freedesktop.Secret.Collection",
            "CreateItem",
            (properties(name), secret, true),
        )
        .map_err(|e| e.to_string())?;
    if item.as_str() == Some("/") && prompt.as_str() != Some("/") {
        return Err("keyring is locked".into());
    }
    Ok(())
}

fn search(
    bus: &Connection,
    name: &str,
) -> Result<(Vec<Path<'static>>, Vec<Path<'static>>), String> {
    bus.with_proxy(SERVICE, "/org/freedesktop/secrets", TIMEOUT)
        .method_call("org.freedesktop.Secret.Service", "SearchItems", (attributes(name),))
        .map_err(|e| e.to_string())
}

fn get_secret(
    bus: &Connection,
    item: &Path<'static>,
    session: &Path<'static>,
) -> Result<Vec<u8>, String> {
    let (secret,): (Secret,) = bus
        .with_proxy(SERVICE, item, TIMEOUT)
        .method_call("org.freedesktop.Secret.Item", "GetSecret", (session,))
        .map_err(|e| e.to_string())?;
    Ok(secret.2)
}

fn attributes(name: &str) -> HashMap<String, String> {
    HashMap::from([
        ("application".into(), KEYRING_APP.into()),
        ("name".into(), name.to_string()),
        ("xdg:schema".into(), KEYRING_SCHEMA.into()),
    ])
}

fn properties(name: &str) -> HashMap<String, Variant<Box<dyn RefArg>>> {
    HashMap::from([
        (
            "org.freedesktop.Secret.Item.Label".into(),
            Variant(Box::new(format!("FleetPods {name}")) as Box<dyn RefArg>),
        ),
        (
            "org.freedesktop.Secret.Item.Attributes".into(),
            Variant(Box::new(attributes(name)) as Box<dyn RefArg>),
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fleet_deletion_attributes_cannot_match_accessory_keys() {
        let fleet = attributes(ITEM);
        assert_eq!(fleet.get("application").map(String::as_str), Some(KEYRING_APP));
        assert_eq!(fleet.get("name").map(String::as_str), Some("fleet-v1"));
        assert_eq!(fleet.get("xdg:schema").map(String::as_str), Some(KEYRING_SCHEMA));
        for name in [IRK_ITEM, ENC_ITEM, KEYS_ITEM] {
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
    fn the_fleet_record_round_trips_without_the_secret_service() {
        let fleet = Fleet {
            id: FleetId::new([0xab; 16]),
            key: GroupKey::new([0x11; 32]),
            members: vec![Member {
                address: Address::parse("10:00:00:00:00:01").unwrap(),
                label: "gram".into(),
            }],
        };
        let bytes = encode(&fleet);
        let text = std::str::from_utf8(&bytes).unwrap();
        assert!(text.contains("\"id\":\"abababababababababababababababab\""));
        assert!(!text.contains("111111"));
        assert_eq!(decode(&bytes).unwrap().members[0].label, "gram");
        assert!(decode(br#"{"id":"zz","key":"","members":[]}"#).is_none());
    }
}
