use crate::types::Address;
use dbus::arg::{RefArg, Variant};
use dbus::blocking::stdintf::org_freedesktop_dbus::{ObjectManager, Properties};
use dbus::blocking::Connection;
use dbus::message::{Message, MessageType};
use std::{collections::HashMap, time::Duration};
pub const CONTROL_SERVICE: &str = "74ec2172-0bad-4d01-8f77-997b2be0722a";
pub const A2DP_SINK: &str = "0000110b-0000-1000-8000-00805f9b34fb";
pub const HANDSFREE: &str = "0000111e-0000-1000-8000-00805f9b34fb";
pub const CONTROL_PSM: u16 = 0x1001;
pub(crate) type Props = HashMap<String, Variant<Box<dyn RefArg>>>;
type Objects = HashMap<dbus::Path<'static>, HashMap<String, Props>>;
pub(crate) fn var<T: RefArg + 'static>(v: T) -> Variant<Box<dyn RefArg>> {
    Variant(Box::new(v))
}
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
}
impl Device {
    pub fn has_pairing(&self) -> bool {
        self.paired || self.bonded
    }
}
pub fn select(devices: &[Device], configured: Option<Address>) -> Option<&Device> {
    if let Some(w) = configured {
        return devices.iter().find(|d| d.has_pairing() && d.address == w);
    }
    let mut pods: Vec<_> =
        devices.iter().filter(|d| d.has_pairing() && looks_like_pods(d)).collect();
    if pods.len() > 1 {
        pods.retain(|d| d.connected);
    }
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
pub fn adapter_has_apple_vendor(m: &str) -> bool {
    m.to_ascii_lowercase().starts_with("bluetooth:v004c")
}
pub fn main_conf_privacy_enabled(contents: &str) -> Option<String> {
    let (mut sec, mut val) = ("", None);
    for l in contents.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with(['#', ';']))
    {
        if let Some(r) = l.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            sec = r.trim();
        } else if sec.eq_ignore_ascii_case("General") {
            if let Some((_, v)) =
                l.split_once('=').filter(|(k, _)| k.trim().eq_ignore_ascii_case("Privacy"))
            {
                let v = v.split(['#', ';']).next().unwrap_or("").trim();
                val = (!v.is_empty() && !v.eq_ignore_ascii_case("off")).then(|| v.to_string());
            }
        }
    }
    val
}
pub fn kernel_rpa_bug_affected(release: &str) -> bool {
    let mut p = release.split('.');
    let num = |s: Option<&str>| -> Option<u32> {
        s?.chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok()
    };
    let (Some(maj), Some(min)) = (num(p.next()), num(p.next())) else { return true };
    let pat = num(p.next()).unwrap_or(0);
    !(maj > 7
        || (maj == 7 && (min >= 4 || (min == 3 && pat >= 7)))
        || (maj == 6 && ((min == 18 && pat >= 66) || (min == 12 && pat >= 120))))
}
pub fn running_kernel_release() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/osrelease").ok().map(|s| s.trim().to_string())
}
pub fn bluetooth_privacy_active() -> Option<String> {
    ret!(
        std::env::var("FLEETPODS_ALLOW_PRIVACY").as_deref() == Ok("1")
            || running_kernel_release().is_some_and(|r| !kernel_rpa_bug_affected(&r)),
        None
    );
    main_conf_privacy_enabled(&std::fs::read_to_string("/etc/bluetooth/main.conf").ok()?)
}
pub(crate) fn name_owner(bus: &Connection, name: &str, ms: u64) -> Option<String> {
    bus.with_proxy("org.freedesktop.DBus", "/org/freedesktop/DBus", Duration::from_millis(ms))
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
        let (mut adapters, mut adapter_modalias, mut adapter_adv_instances, mut transports) =
            (HashMap::new(), HashMap::new(), HashMap::new(), HashMap::new());
        for (p, ifaces) in &objects {
            if let Some(ad) = ifaces.get("org.bluez.Adapter1") {
                if let Some(a) = prop_addr(ad) {
                    adapters.insert(p.to_string(), a);
                }
                if let Some(m) = prop_text(ad, "Modalias") {
                    adapter_modalias.insert(p.to_string(), m);
                }
            }
            if let Some(m) = ifaces.get("org.bluez.LEAdvertisingManager1") {
                if let Some(sup) = m.get("SupportedInstances").and_then(|v| v.0.as_u64()) {
                    let act = m.get("ActiveInstances").and_then(|v| v.0.as_u64()).unwrap_or(0);
                    let cap = ((sup.min(255) + act).min(255) as u8).max(1);
                    adapter_adv_instances.insert(p.to_string(), cap);
                }
            }
            if let Some(Notice::Transport { device: Some(d), active }) =
                ifaces.get("org.bluez.MediaTransport1").and_then(|pr| transport_notice(p, pr))
            {
                *transports.entry(d).or_insert(false) |= active;
            }
        }
        let devices = objects
            .iter()
            .filter_map(|(p, ifaces)| device_from(p, ifaces.get("org.bluez.Device1")?, &adapters))
            .collect();
        Ok(Inventory { adapters, adapter_modalias, adapter_adv_instances, devices, transports })
    }
    pub(crate) fn get_bool(&self, path: &str, iface: &str, prop: &str) -> Result<bool, String> {
        self.proxy(path).get(iface, prop).map_err(|e| e.to_string())
    }
    pub fn connected(&self, path: &str) -> Result<bool, String> {
        self.get_bool(path, "org.bluez.Device1", "Connected")
    }
    pub fn set_pairable(&self, adapter: &str, on: bool) -> Result<bool, String> {
        ret!(on && self.get_bool(adapter, "org.bluez.Adapter1", "Pairable")?, Ok(false));
        self.proxy(adapter).set("org.bluez.Adapter1", "Pairable", on).map_err(|e| e.to_string())?;
        Ok(true)
    }
    pub fn name_owner(&self, name: &str) -> Option<String> {
        name_owner(&self.connection, name, 2_000)
    }
    pub fn fd(&self) -> std::os::fd::RawFd {
        self.connection.channel().watch().fd
    }
    pub fn listen(&self) -> Result<(), String> {
        for r in [
            "type='signal',sender='org.bluez'",
            "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='org.bluez'",
            "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='org.freedesktop.login1'",
        ] {
            self.connection.add_match_no_cb(r).map_err(|e| e.to_string())?;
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
        let ch = self.connection.channel();
        let s = ch.send(message).map_err(|_| "bluetooth send failed".to_string())?;
        ch.flush();
        Ok(s)
    }
}
pub enum Notice {
    Reply { serial: u32, result: CallResult },
    Removed(String),
    AdapterRemoved(String),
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
pub fn sender_allowed(s: Option<&str>, iface: &str, bz: Option<&str>, l1: Option<&str>) -> bool {
    let Some(s) = s else { return false };
    match iface {
        "org.freedesktop.DBus" => s == "org.freedesktop.DBus",
        "org.freedesktop.login1.Manager" => l1 == Some(s),
        _ => bz == Some(s),
    }
}
pub struct VerifiedMessage(Message);
impl VerifiedMessage {
    pub fn verify(
        m: Message,
        bz: Option<&str>,
        l1: Option<&str>,
        pend: impl FnOnce(u32) -> bool,
    ) -> Option<Self> {
        let s = m.sender();
        let is_bz = bz.is_some() && s.as_deref() == bz;
        let ok = match (m.get_reply_serial(), m.msg_type()) {
            (Some(ser), _) => is_bz && pend(ser),
            (None, MessageType::Signal) => {
                sender_allowed(s.as_deref(), m.interface().as_deref().unwrap_or(""), bz, l1)
            }
            (None, MessageType::MethodCall) => is_bz,
            _ => false,
        };
        ok.then_some(Self(m))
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
    ret!(msg.msg_type() != MessageType::Signal, None);
    match (msg.interface().as_deref(), msg.member().as_deref()) {
        (Some("org.freedesktop.DBus"), Some("NameOwnerChanged")) => {
            let (name, _, new): (String, String, String) = msg.read3().ok()?;
            (name == "org.bluez").then_some(Notice::Name { present: !new.is_empty() })
        }
        (Some("org.freedesktop.login1.Manager"), Some("PrepareForSleep")) => {
            msg.read1().ok().map(Notice::Sleep)
        }
        (Some("org.freedesktop.DBus.Properties"), Some("PropertiesChanged")) => properties(&msg),
        (Some("org.freedesktop.DBus.ObjectManager"), Some("InterfacesAdded")) => added(&msg),
        (Some("org.freedesktop.DBus.ObjectManager"), Some("InterfacesRemoved")) => {
            let (path, ifaces): (dbus::Path, Vec<String>) = msg.read2().ok()?;
            let has = |i| ifaces.iter().any(|x| x == i);
            has("org.bluez.Device1").then(|| Notice::Removed(path.to_string())).or_else(|| {
                has("org.bluez.Adapter1").then(|| Notice::AdapterRemoved(path.to_string()))
            })
        }
        _ => None,
    }
}
pub fn device_from(path: &str, p: &Props, adapters: &HashMap<String, Address>) -> Option<Device> {
    let address = prop_addr(p)?;
    let adapter_path = prop_text(p, "Adapter").unwrap_or_default();
    let (handsfree, control) = uuid_flags(p);
    Some(Device {
        path: path.to_string(),
        adapter: adapters.get(&adapter_path).copied(),
        adapter_path,
        address,
        name: prop_text(p, "Name").unwrap_or_default(),
        rssi: prop_rssi(p),
        paired: flag(p, "Paired").unwrap_or(false),
        bonded: flag(p, "Bonded").unwrap_or(false),
        connected: flag(p, "Connected").unwrap_or(false),
        services_resolved: flag(p, "ServicesResolved").unwrap_or(false),
        handsfree,
        control,
    })
}
fn properties(msg: &Message) -> Option<Notice> {
    let path = msg.path()?.to_string();
    let (iface, c, _): (String, Props, Vec<String>) = msg.read3().ok()?;
    match iface.as_str() {
        "org.bluez.MediaTransport1" => c
            .get("Volume")
            .and_then(|v| v.0.as_u64())
            .map(|l| Notice::Volume { device: address_of_path(&path), level: l.min(127) as u8 })
            .or_else(|| transport_notice(&path, &c)),
        "org.bluez.Adapter1" => prop_addr(&c)
            .map(|address| Notice::Adapter { path: path.clone(), address })
            .or_else(|| {
                flag(&c, "Powered").map(|up| Notice::AdapterPower { path: path.clone(), up })
            })
            .or_else(|| {
                (flag(&c, "Discovering") == Some(false)).then_some(Notice::DiscoveryStopped(path))
            }),
        "org.bluez.Device1" => {
            let (fleet, apple) = adv_bytes(&c);
            Some(Notice::Patch(Patch {
                path,
                connected: flag(&c, "Connected"),
                services_resolved: flag(&c, "ServicesResolved"),
                paired: flag(&c, "Paired"),
                bonded: flag(&c, "Bonded"),
                name: prop_text(&c, "Name"),
                rssi: prop_rssi(&c),
                services: c.contains_key("UUIDs").then(|| uuid_flags(&c)),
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
    let has = |u: &str| {
        props
            .get("UUIDs")
            .and_then(|v| v.0.as_iter())
            .is_some_and(|mut it| it.any(|i| i.as_str().is_some_and(|s| s.eq_ignore_ascii_case(u))))
    };
    (has(HANDSFREE), has(CONTROL_SERVICE))
}
pub fn address_of_path(path: &str) -> Option<Address> {
    path.split('/')
        .find_map(|p| p.strip_prefix("dev_"))
        .and_then(|h| Address::parse(&h.replace('_', ":")))
}
fn dict_bytes(props: &Props, key: &str, matches: impl Fn(&dyn RefArg) -> bool) -> Option<Vec<u8>> {
    let mut items = props.get(key)?.0.as_iter()?;
    while let (Some(k), Some(data)) = (items.next(), items.next()) {
        if matches(k) {
            let mut out = Vec::new();
            collect_bytes(data, &mut out);
            return Some(out);
        }
    }
    None
}
fn collect_bytes(v: &dyn RefArg, out: &mut Vec<u8>) {
    if let Some(items) = v.as_iter() {
        items.for_each(|i| collect_bytes(i, out));
    } else if let Some(b) = v.as_u64().filter(|&n| n <= 255) {
        out.push(b as u8);
    }
}
fn added(msg: &Message) -> Option<Notice> {
    let (path, ifaces): (dbus::Path, HashMap<String, Props>) = msg.read2().ok()?;
    if let Some(p) = ifaces.get("org.bluez.MediaTransport1") {
        return transport_notice(&path, p);
    }
    if let Some(address) = ifaces.get("org.bluez.Adapter1").and_then(prop_addr) {
        return Some(Notice::Adapter { path: path.to_string(), address });
    }
    let props = ifaces.get("org.bluez.Device1")?;
    let (fleet, apple) = adv_bytes(props);
    Some(Notice::Upsert { device: device_from(&path, props, &HashMap::new())?, fleet, apple })
}
fn prop_rssi(props: &Props) -> Option<i16> {
    props.get("RSSI").and_then(|v| i16::try_from(v.0.as_i64()?).ok())
}
fn transport_notice(path: &str, props: &Props) -> Option<Notice> {
    let active = prop_text(props, "State")? == "active";
    Some(Notice::Transport { device: address_of_path(path), active })
}
fn flag(props: &Props, key: &str) -> Option<bool> {
    props.get(key).map(|v| v.0.as_i64().unwrap_or(0) != 0)
}
fn prop_text(props: &Props, key: &str) -> Option<String> {
    let v = &props.get(key)?.0;
    v.as_str()
        .map(str::to_string)
        .or_else(|| v.as_any().downcast_ref::<dbus::Path<'static>>().map(|p| (**p).to_string()))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn saved_bond_allows_reconnect_but_trust_alone_does_not() {
        let mut props = Props::from([
            ("Address".into(), var("40:11:22:83:AC:CD".to_string())),
            ("Name".into(), var("AirPods".to_string())),
            ("Trusted".into(), var(true)),
            ("Paired".into(), var(false)),
        ]);
        for bonded in [false, true] {
            props.insert("Bonded".into(), var(bonded));
            let p = "/org/bluez/hci0/dev_40_11_22_83_AC_CD";
            let dev = device_from(p, &props, &HashMap::new()).unwrap();
            for cfg in [None, Some(dev.address)] {
                assert_eq!(select(std::slice::from_ref(&dev), cfg).is_some(), bonded);
            }
        }
    }
    #[test]
    fn only_the_owning_service_may_send_its_signals() {
        let (bz, l1) = (Some(":1.7"), Some(":1.3"));
        for (s, i, b, ok) in [
            (Some(":1.7"), "org.freedesktop.DBus.Properties", bz, true),
            (Some(":1.3"), "org.freedesktop.login1.Manager", bz, true),
            (Some("org.freedesktop.DBus"), "org.freedesktop.DBus", bz, true),
            (Some(":1.99"), "org.freedesktop.login1.Manager", bz, false),
            (Some(":1.99"), "org.freedesktop.DBus.Properties", bz, false),
            (Some(":1.7"), "org.freedesktop.login1.Manager", bz, false),
            (None, "org.freedesktop.DBus.Properties", bz, false),
            (Some(":1.7"), "org.freedesktop.DBus.Properties", None, false),
        ] {
            assert_eq!(sender_allowed(s, i, b, l1), ok);
        }
    }
    #[test]
    fn apple_vendor_modalias_detects_device_id_004c() {
        assert!(
            adapter_has_apple_vendor("bluetooth:v004Cp0000d0000")
                && adapter_has_apple_vendor("bluetooth:v004cp1234d5678")
                && !adapter_has_apple_vendor("usb:v1D6Bp0246d0558")
                && !adapter_has_apple_vendor("")
        );
    }
    #[test]
    fn main_conf_privacy_parser_detects_active_non_off_privacy() {
        for (cfg, expect) in [
            ("[General]\nPrivacy = device\n", Some("device")),
            ("[General]\nprivacy = network/on # comment\n", Some("network/on")),
            ("[General]\nPrivacy = off ; inline comment\n", None),
            ("[General]\n#Privacy = device\n", None),
            ("[General]\nPrivacy = off\n", None),
            ("[General]\nPrivacy = device\nPrivacy = off\n", None),
            ("[LE]\nPrivacy = device\n", None),
        ] {
            assert_eq!(main_conf_privacy_enabled(cfg).as_deref(), expect);
        }
    }
    #[test]
    fn kernel_rpa_bug_affected_retires_on_patched_kernels() {
        let bad = "6.12.119-1-lts 6.18.65-1-arch 7.3.6-13-omarchy 6.19.2-arch1-1 unparseable";
        let good = "6.12.120-1-lts 6.18.66-1-arch 7.3.7-1-omarchy 7.4.0-rc1 7.4.1-arch1 8.0.0";
        assert!(bad.split_whitespace().all(kernel_rpa_bug_affected));
        assert!(!good.split_whitespace().any(kernel_rpa_bug_affected));
    }
}
