use std::collections::HashMap;
use std::time::Duration;

use dbus::arg::{RefArg, Variant};
use dbus::blocking::stdintf::org_freedesktop_dbus::{ObjectManager, Properties};
use dbus::blocking::Connection;
use dbus::message::{Message, MessageType};

use crate::types::Address;

pub const CONTROL_SERVICE: &str = "74ec2172-0bad-4d01-8f77-997b2be0722a";
pub const A2DP_SINK: &str = "0000110b-0000-1000-8000-00805f9b34fb";
pub const HANDSFREE: &str = "0000111e-0000-1000-8000-00805f9b34fb";
pub const CONTROL_PSM: u16 = 0x1001;

pub(crate) type Props = HashMap<String, Variant<Box<dyn RefArg>>>;
type Objects = HashMap<dbus::Path<'static>, HashMap<String, Props>>;

pub(crate) fn finish_bus(mut ch: dbus::channel::Channel) -> Connection {
    ch.set_watch_enabled(true);
    Connection::from(ch)
}

pub(crate) fn open_bus(bus: dbus::channel::BusType) -> Result<Connection, String> {
    Ok(finish_bus(dbus::channel::Channel::get_private(bus).map_err(|e| e.to_string())?))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub path: String,
    pub adapter_path: String,
    pub adapter: Option<Address>,
    pub address: Address,
    pub name: String,
    pub rssi: Option<i16>,
    pub paired: bool,
    pub bonded: bool,
    pub connected: bool,
    pub services_resolved: bool,
    pub handsfree: bool,
    pub control: bool,
    pub headset: bool,
}

impl Device {
    pub fn has_pairing(&self) -> bool {
        self.paired || self.bonded
    }
}

pub fn select(devices: &[Device], configured: Option<Address>) -> Option<&Device> {
    if let Some(want) = configured {
        return devices.iter().find(|d| d.has_pairing() && d.address == want);
    }
    let mut pods: Vec<_> =
        devices.iter().filter(|d| d.has_pairing() && looks_like_pods(d)).collect();
    if pods.len() == 1 {
        return Some(pods[0]);
    }
    pods.retain(|d| d.connected);
    (pods.len() == 1).then(|| pods[0])
}

pub fn looks_like_pods(d: &Device) -> bool {
    d.control || d.name.to_ascii_lowercase().contains("airpods")
}

pub fn bdaddr(address: Address) -> [u8; 6] {
    let mut b = address.bytes();
    b.reverse();
    b
}

pub struct Bus {
    pub(crate) connection: Connection,
}

pub struct Inventory {
    pub adapters: HashMap<String, Address>,
    pub adapter_modalias: HashMap<String, String>,
    pub adapter_adv_instances: HashMap<String, u8>,
    pub devices: Vec<Device>,
    pub transports: HashMap<Address, bool>,
}

pub fn adapter_has_apple_vendor(modalias: &str) -> bool {
    modalias.to_ascii_lowercase().starts_with("bluetooth:v004c")
}

pub fn main_conf_privacy_enabled(contents: &str) -> Option<String> {
    let mut section = "";
    let mut privacy: Option<String> = None;
    for raw in contents.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = rest.trim();
            continue;
        }
        if !section.eq_ignore_ascii_case("General") {
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            if key.trim().eq_ignore_ascii_case("Privacy") {
                let value = val.split(['#', ';']).next().unwrap_or("").trim();
                privacy = (!value.is_empty() && !value.eq_ignore_ascii_case("off"))
                    .then(|| value.to_string());
            }
        }
    }
    privacy
}

/// Returns true if the running Linux kernel is affected by CVE-2026-143309
/// (null-pointer dereference in hci_adv_instance_rpa_expired when BLE
/// advertising is used with BlueZ `Privacy = device`).
/// Upstream fix ("Bluetooth: hci_core: Initialize advertising RPA work only once")
/// landed in 6.12.120+, 6.18.66+, 7.3.7+, and 7.4+.
pub fn kernel_rpa_bug_affected(release: &str) -> bool {
    let mut parts = release.split('.');
    let parse = |s: Option<&str>| -> Option<u32> {
        let digits: String = s?.chars().take_while(char::is_ascii_digit).collect();
        (!digits.is_empty()).then(|| digits.parse().ok()).flatten()
    };
    let (Some(major), Some(minor)) = (parse(parts.next()), parse(parts.next())) else {
        return true;
    };
    let patch = parse(parts.next()).unwrap_or(0);
    let fixed = major > 7
        || (major == 7 && minor >= 4)
        || (major == 7 && minor == 3 && patch >= 7)
        || (major == 6 && minor == 18 && patch >= 66)
        || (major == 6 && minor == 12 && patch >= 120);
    !fixed
}

pub fn running_kernel_release() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/osrelease").ok().map(|s| s.trim().to_string())
}

pub fn bluetooth_privacy_active() -> Option<String> {
    if std::env::var("FLEETPODS_ALLOW_PRIVACY").as_deref() == Ok("1") {
        return None;
    }
    if running_kernel_release().is_some_and(|r| !kernel_rpa_bug_affected(&r)) {
        return None;
    }
    let text = std::fs::read_to_string("/etc/bluetooth/main.conf").ok()?;
    main_conf_privacy_enabled(&text)
}

pub(crate) fn name_owner(bus: &Connection, name: &str, timeout_ms: u64) -> Option<String> {
    bus.with_proxy(
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        Duration::from_millis(timeout_ms),
    )
    .method_call::<(String,), _, _, _>("org.freedesktop.DBus", "GetNameOwner", (name,))
    .ok()
    .map(|(o,)| o)
}

impl Bus {
    fn proxy<'a>(&'a self, path: &'a str) -> dbus::blocking::Proxy<'a, &'a Connection> {
        self.connection.with_proxy("org.bluez", path, Duration::from_secs(2))
    }
    pub fn inventory(&self) -> Result<Inventory, String> {
        let objects: Objects = self.proxy("/").get_managed_objects().map_err(|e| e.to_string())?;
        let adapters: HashMap<_, _> = objects
            .iter()
            .filter_map(|(p, ifaces)| {
                Some((p.to_string(), prop_addr(ifaces.get("org.bluez.Adapter1")?)?))
            })
            .collect();
        let adapter_modalias: HashMap<_, _> = objects
            .iter()
            .filter_map(|(p, ifaces)| {
                Some((p.to_string(), prop_text(ifaces.get("org.bluez.Adapter1")?, "Modalias")?))
            })
            .collect();
        let adapter_adv_instances: HashMap<_, _> = objects
            .iter()
            .filter_map(|(p, ifaces)| {
                let mgr = ifaces.get("org.bluez.LEAdvertisingManager1")?;
                let supported =
                    mgr.get("SupportedInstances")?.0.as_u64()?.min(u8::MAX as u64) as u8;
                let active = mgr.get("ActiveInstances").and_then(|v| v.0.as_u64()).unwrap_or(0);
                // Total capacity is supported (available) + active (already registered).
                let total = (supported as u64 + active).min(u8::MAX as u64) as u8;
                Some((p.to_string(), total.max(1)))
            })
            .collect();
        let devices = objects
            .iter()
            .filter_map(|(p, ifaces)| device_from(p, ifaces.get("org.bluez.Device1")?, &adapters))
            .collect();
        let mut transports = HashMap::new();
        for (path, ifaces) in &objects {
            if let Some(Notice::Transport { device: Some(d), active }) =
                ifaces.get("org.bluez.MediaTransport1").and_then(|p| transport_notice(path, p))
            {
                *transports.entry(d).or_insert(false) |= active;
            }
        }
        Ok(Inventory { adapters, adapter_modalias, adapter_adv_instances, devices, transports })
    }
    pub(crate) fn get_bool(&self, path: &str, iface: &str, prop: &str) -> Result<bool, String> {
        self.proxy(path).get(iface, prop).map_err(|e| e.to_string())
    }
    pub fn connected(&self, path: &str) -> Result<bool, String> {
        self.get_bool(path, "org.bluez.Device1", "Connected")
    }
    pub fn enable_pairing(&self, adapter: &str) -> Result<bool, String> {
        if !self.get_bool(adapter, "org.bluez.Adapter1", "Pairable")? {
            self.proxy(adapter)
                .set("org.bluez.Adapter1", "Pairable", true)
                .map_err(|e| e.to_string())?;
            return Ok(true);
        }
        Ok(false)
    }
    pub fn disable_pairing(&self, adapter: &str) -> Result<(), String> {
        self.proxy(adapter).set("org.bluez.Adapter1", "Pairable", false).map_err(|e| e.to_string())
    }
    pub fn name_owner(&self, name: &str) -> Option<String> {
        name_owner(&self.connection, name, 2_000)
    }
    pub fn fd(&self) -> std::os::fd::RawFd {
        self.connection.channel().watch().fd
    }
    pub fn listen(&self) -> Result<(), String> {
        for rule in [
            "type='signal',sender='org.bluez'",
            "type='signal',interface='org.freedesktop.DBus',member='NameOwnerChanged'",
        ] {
            self.connection.add_match_no_cb(rule).map_err(|e| e.to_string())?;
        }
        let _ = self.connection.add_match_no_cb(
            "type='signal',sender='org.freedesktop.login1',interface='org.freedesktop.login1.Manager',member='PrepareForSleep'",
        );
        Ok(())
    }
    pub fn pop(&self) -> Option<Message> {
        self.connection.channel().pop_message()
    }
    pub fn submit(&self, message: Message) -> Result<u32, String> {
        let serial = self
            .connection
            .channel()
            .send(message)
            .map_err(|_| "bluetooth send failed".to_string())?;
        self.connection.channel().flush();
        Ok(serial)
    }
    pub fn call(&self, path: &str, method: &str, arg: Option<&str>) -> Result<u32, String> {
        let mut msg = Message::new_method_call("org.bluez", path, "org.bluez.Device1", method)?;
        if let Some(arg) = arg {
            msg = msg.append1(arg);
        }
        self.submit(msg)
    }
}

pub enum Notice {
    Reply { serial: u32, result: CallResult },
    Removed(String),
    Transport { device: Option<Address>, active: bool },
    Volume { device: Option<Address>, level: u8 },
    Upsert { device: Device, fleet: Option<Vec<u8>>, apple: Option<Vec<u8>> },
    Adapter { path: String, address: Address },
    Name { present: bool },
    Sleep(bool),
    AdapterPower { path: String, up: bool },
    DiscoveryStopped(String),
    Patch(Patch),
}

pub enum CallResult {
    Done,
    Failed { name: String, message: String },
}

pub struct Patch {
    pub path: String,
    pub connected: Option<bool>,
    pub services_resolved: Option<bool>,
    pub paired: Option<bool>,
    pub bonded: Option<bool>,
    pub name: Option<String>,
    pub rssi: Option<i16>,
    pub services: Option<(bool, bool)>,
    pub fleet: Option<Vec<u8>>,
    pub apple: Option<Vec<u8>>,
}

pub fn sender_allowed(
    sender: Option<&str>,
    interface: &str,
    bluez_owner: Option<&str>,
    login1_owner: Option<&str>,
) -> bool {
    let Some(sender) = sender else { return false };
    match interface {
        "org.freedesktop.DBus" => sender == "org.freedesktop.DBus",
        "org.freedesktop.login1.Manager" => login1_owner.is_some_and(|o| sender == o),
        _ => bluez_owner.is_some_and(|o| sender == o),
    }
}

pub struct VerifiedMessage(Message);

impl VerifiedMessage {
    pub fn verify(
        message: Message,
        bluez_owner: Option<&str>,
        login1_owner: Option<&str>,
        pending_serial: impl FnOnce(u32) -> bool,
    ) -> Option<Self> {
        let sender = message.sender();
        let trusted = match message.get_reply_serial() {
            Some(serial) => {
                bluez_owner.is_some() && sender.as_deref() == bluez_owner && pending_serial(serial)
            }
            None => match message.msg_type() {
                MessageType::Signal => sender_allowed(
                    sender.as_deref(),
                    message.interface().as_deref().unwrap_or(""),
                    bluez_owner,
                    login1_owner,
                ),
                MessageType::MethodCall => {
                    bluez_owner.is_some() && sender.as_deref() == bluez_owner
                }
                _ => false,
            },
        };
        trusted.then_some(Self(message))
    }
    pub fn message(&self) -> &Message {
        &self.0
    }
}

pub fn interpret(verified: VerifiedMessage) -> Option<Notice> {
    let mut msg = verified.0;
    if let Some(serial) = msg.get_reply_serial() {
        let result = match msg.as_result() {
            Ok(_) => CallResult::Done,
            Err(e) => CallResult::Failed {
                name: e.name().unwrap_or("").to_string(),
                message: e.message().unwrap_or("").to_string(),
            },
        };
        return Some(Notice::Reply { serial, result });
    }
    if msg.msg_type() != MessageType::Signal {
        return None;
    }
    match (msg.interface().as_deref(), msg.member().as_deref()) {
        (Some("org.freedesktop.DBus"), Some("NameOwnerChanged")) => {
            let (name, _old, new): (String, String, String) = msg.read3().ok()?;
            (name == "org.bluez").then_some(Notice::Name { present: !new.is_empty() })
        }
        (Some("org.freedesktop.login1.Manager"), Some("PrepareForSleep")) => {
            msg.read1().ok().map(Notice::Sleep)
        }
        (Some("org.freedesktop.DBus.Properties"), Some("PropertiesChanged")) => properties(&msg),
        (Some("org.freedesktop.DBus.ObjectManager"), Some("InterfacesAdded")) => added(&msg),
        (Some("org.freedesktop.DBus.ObjectManager"), Some("InterfacesRemoved")) => {
            let (path, ifaces): (dbus::Path, Vec<String>) = msg.read2().ok()?;
            ifaces
                .iter()
                .any(|i| i == "org.bluez.Device1")
                .then(|| Notice::Removed(path.to_string()))
        }
        _ => None,
    }
}

pub fn device_from(
    path: &str,
    props: &Props,
    adapters: &HashMap<String, Address>,
) -> Option<Device> {
    let address = prop_addr(props)?;
    let adapter_path = prop_text(props, "Adapter").unwrap_or_default();
    let (handsfree, control) = uuid_flags(props);
    let modalias = prop_text(props, "Modalias").unwrap_or_default();
    let product =
        modalias.split('p').nth(1).and_then(|r| u32::from_str_radix(&r[..r.len().min(4)], 16).ok());
    let name = prop_text(props, "Name").unwrap_or_default();
    let headset = matches!(product, Some(0x200a | 0x201f | 0x202d)) || name.contains("AirPods Max");
    Some(Device {
        path: path.to_string(),
        adapter: adapters.get(&adapter_path).copied(),
        adapter_path,
        address,
        name,
        rssi: prop_rssi(props),
        paired: flag(props, "Paired").unwrap_or(false),
        bonded: flag(props, "Bonded").unwrap_or(false),
        connected: flag(props, "Connected").unwrap_or(false),
        services_resolved: flag(props, "ServicesResolved").unwrap_or(false),
        handsfree,
        control,
        headset,
    })
}

fn properties(msg: &Message) -> Option<Notice> {
    let path = msg.path()?.to_string();
    let (iface, changed, _): (String, Props, Vec<String>) = msg.read3().ok()?;
    match iface.as_str() {
        "org.bluez.MediaTransport1" => {
            if let Some(level) = changed.get("Volume").and_then(|v| v.0.as_u64()) {
                return Some(Notice::Volume {
                    device: address_of_path(&path),
                    level: level.min(127) as u8,
                });
            }
            transport_notice(&path, &changed)
        }
        "org.bluez.Adapter1" => {
            if let Some(address) = prop_addr(&changed) {
                Some(Notice::Adapter { path, address })
            } else if let Some(up) = flag(&changed, "Powered") {
                Some(Notice::AdapterPower { path, up })
            } else {
                (flag(&changed, "Discovering") == Some(false))
                    .then_some(Notice::DiscoveryStopped(path))
            }
        }
        "org.bluez.Device1" => {
            let (fleet, apple) = adv_bytes(&changed);
            Some(Notice::Patch(Patch {
                path,
                connected: flag(&changed, "Connected"),
                services_resolved: flag(&changed, "ServicesResolved"),
                paired: flag(&changed, "Paired"),
                bonded: flag(&changed, "Bonded"),
                name: prop_text(&changed, "Name"),
                rssi: prop_rssi(&changed),
                services: changed.contains_key("UUIDs").then(|| uuid_flags(&changed)),
                fleet,
                apple,
            }))
        }
        _ => None,
    }
}

fn adv_bytes(props: &Props) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    (
        dict_bytes(props, "ServiceData", |k| {
            k.as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(crate::fleet::crypto::FLEET_SERVICE_UUID))
        }),
        dict_bytes(props, "ManufacturerData", |k| k.as_u64() == Some(0x004C)),
    )
}

fn prop_addr(props: &Props) -> Option<Address> {
    prop_text(props, "Address").and_then(|t| Address::parse(&t))
}

fn uuid_flags(props: &Props) -> (bool, bool) {
    let uuids = prop_strings(props, "UUIDs");
    (
        uuids.iter().any(|u| u.eq_ignore_ascii_case(HANDSFREE)),
        uuids.iter().any(|u| u.eq_ignore_ascii_case(CONTROL_SERVICE)),
    )
}

pub fn address_of_path(path: &str) -> Option<Address> {
    path.split('/')
        .find_map(|part| part.strip_prefix("dev_"))
        .and_then(|hex| Address::parse(&hex.replace('_', ":")))
}

fn dict_bytes(
    props: &Props,
    key: &str,
    matches_key: impl Fn(&dyn RefArg) -> bool,
) -> Option<Vec<u8>> {
    let mut items = props.get(key)?.0.as_iter()?;
    while let (Some(k), Some(data)) = (items.next(), items.next()) {
        if matches_key(k) {
            let mut out = Vec::new();
            collect_bytes(data, &mut out);
            return Some(out);
        }
    }
    None
}

fn collect_bytes(v: &dyn RefArg, out: &mut Vec<u8>) {
    match v.as_iter() {
        Some(items) => items.for_each(|i| collect_bytes(i, out)),
        None => {
            if let Some(b) = v.as_u64().filter(|n| *n <= u64::from(u8::MAX)) {
                out.push(b as u8);
            }
        }
    }
}

fn added(msg: &Message) -> Option<Notice> {
    let (path, ifaces): (dbus::Path, HashMap<String, Props>) = msg.read2().ok()?;
    if let Some(props) = ifaces.get("org.bluez.MediaTransport1") {
        return transport_notice(&path, props);
    }
    if let Some(props) = ifaces.get("org.bluez.Adapter1") {
        if let Some(address) = prop_addr(props) {
            return Some(Notice::Adapter { path: path.to_string(), address });
        }
    }
    let props = ifaces.get("org.bluez.Device1")?;
    let (fleet, apple) = adv_bytes(props);
    Some(Notice::Upsert { device: device_from(&path, props, &HashMap::new())?, fleet, apple })
}

fn prop_rssi(props: &Props) -> Option<i16> {
    props.get("RSSI").and_then(|v| i16::try_from(v.0.as_i64()?).ok())
}

fn transport_notice(path: &str, props: &Props) -> Option<Notice> {
    Some(Notice::Transport {
        device: address_of_path(path),
        active: prop_text(props, "State")? == "active",
    })
}

fn flag(props: &Props, key: &str) -> Option<bool> {
    props.get(key).map(|v| v.0.as_i64().unwrap_or(0) != 0)
}

fn prop_text(props: &Props, key: &str) -> Option<String> {
    let v = props.get(key)?;
    v.0.as_str()
        .map(str::to_string)
        .or_else(|| v.0.as_any().downcast_ref::<dbus::Path<'static>>().map(|p| (**p).to_string()))
}

fn prop_strings(props: &Props, key: &str) -> Vec<String> {
    props
        .get(key)
        .and_then(|v| v.0.as_iter())
        .map(|items| items.filter_map(|i| i.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_bond_allows_reconnect_but_trust_alone_does_not() {
        let path = "/org/bluez/hci0/dev_40_11_22_83_AC_CD";
        let mut props = Props::new();
        props.insert("Address".into(), Variant(Box::new("40:11:22:83:AC:CD".to_string())));
        props.insert("Name".into(), Variant(Box::new("AirPods".to_string())));
        props.insert("Trusted".into(), Variant(Box::new(true)));
        props.insert("Paired".into(), Variant(Box::new(false)));
        for bonded in [false, true] {
            props.insert("Bonded".into(), Variant(Box::new(bonded)));
            let dev = device_from(path, &props, &HashMap::new()).unwrap();
            for configured in [None, Some(dev.address)] {
                assert_eq!(select(std::slice::from_ref(&dev), configured).is_some(), bonded);
            }
        }
    }

    #[test]
    fn only_the_owning_service_may_send_its_signals() {
        let (bluez, login1) = (Some(":1.7"), Some(":1.3"));
        for (sender, iface, bo, expect) in [
            (Some(":1.7"), "org.freedesktop.DBus.Properties", bluez, true),
            (Some(":1.3"), "org.freedesktop.login1.Manager", bluez, true),
            (Some("org.freedesktop.DBus"), "org.freedesktop.DBus", bluez, true),
            (Some(":1.99"), "org.freedesktop.login1.Manager", bluez, false),
            (Some(":1.99"), "org.freedesktop.DBus.Properties", bluez, false),
            (Some(":1.7"), "org.freedesktop.login1.Manager", bluez, false),
            (None, "org.freedesktop.DBus.Properties", bluez, false),
            (Some(":1.7"), "org.freedesktop.DBus.Properties", None, false),
        ] {
            assert_eq!(sender_allowed(sender, iface, bo, login1), expect);
        }
    }

    #[test]
    fn apple_vendor_modalias_detects_device_id_004c() {
        assert!(adapter_has_apple_vendor("bluetooth:v004Cp0000d0000"));
        assert!(adapter_has_apple_vendor("bluetooth:v004cp1234d5678"));
        assert!(!adapter_has_apple_vendor("usb:v1D6Bp0246d0558"));
        assert!(!adapter_has_apple_vendor(""));
    }

    #[test]
    fn main_conf_privacy_parser_detects_active_non_off_privacy() {
        assert_eq!(
            main_conf_privacy_enabled("[General]\nPrivacy = device\n"),
            Some("device".into())
        );
        assert_eq!(
            main_conf_privacy_enabled("[General]\nprivacy = network/on # comment\n"),
            Some("network/on".into())
        );
        assert_eq!(main_conf_privacy_enabled("[General]\nPrivacy = off ; inline comment\n"), None);
        assert_eq!(main_conf_privacy_enabled("[General]\n#Privacy = device\n"), None);
        assert_eq!(main_conf_privacy_enabled("[General]\nPrivacy = off\n"), None);
        assert_eq!(main_conf_privacy_enabled("[General]\nPrivacy = device\nPrivacy = off\n"), None);
        assert_eq!(main_conf_privacy_enabled("[LE]\nPrivacy = device\n"), None);
    }

    #[test]
    fn kernel_rpa_bug_affected_retires_on_patched_kernels() {
        for affected in [
            "6.12.119-1-lts",
            "6.18.65-1-arch",
            "7.3.6-13-omarchy",
            "6.19.2-arch1-1",
            "unparseable",
        ] {
            assert!(kernel_rpa_bug_affected(affected), "expected {affected} to be affected");
        }
        for fixed in [
            "6.12.120-1-lts",
            "6.18.66-1-arch",
            "7.3.7-1-omarchy",
            "7.4.0-rc1",
            "7.4.1-arch1",
            "8.0.0",
        ] {
            assert!(!kernel_rpa_bug_affected(fixed), "expected {fixed} to be patched");
        }
    }
}
