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

type Props = HashMap<String, Variant<Box<dyn RefArg>>>;
type Objects = HashMap<dbus::Path<'static>, HashMap<String, Props>>;

pub(crate) fn open_bus(bus: dbus::channel::BusType) -> Result<Connection, String> {
    let mut ch = dbus::channel::Channel::get_private(bus).map_err(|e| e.to_string())?;
    ch.set_watch_enabled(true);
    Ok(Connection::from(ch))
}

pub(crate) fn open_bus_address(address: &str) -> Result<Connection, String> {
    let mut ch = dbus::channel::Channel::open_private(address).map_err(|e| e.to_string())?;
    ch.register().map_err(|e| e.to_string())?;
    ch.set_watch_enabled(true);
    Ok(Connection::from(ch))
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
    connection: Connection,
}

pub struct Inventory {
    pub adapters: HashMap<String, Address>,
    pub devices: Vec<Device>,
    pub transports: HashMap<Address, bool>,
}

impl Bus {
    pub fn system() -> Result<Self, String> {
        open_bus(dbus::channel::BusType::System).map(|connection| Self { connection })
    }

    pub fn inventory(&self) -> Result<Inventory, String> {
        let proxy = self.connection.with_proxy("org.bluez", "/", Duration::from_secs(2));
        let objects = proxy.get_managed_objects().map_err(|e| e.to_string())?;
        let adapters = adapters_from(&objects);
        let devices = objects
            .iter()
            .filter_map(|(p, ifaces)| device_from(p, ifaces.get("org.bluez.Device1")?, &adapters))
            .collect();
        Ok(Inventory { adapters, devices, transports: transports_from(&objects) })
    }

    pub fn connected(&self, path: &str) -> Result<bool, String> {
        self.connection
            .with_proxy("org.bluez", path, Duration::from_secs(2))
            .get("org.bluez.Device1", "Connected")
            .map_err(|e| e.to_string())
    }

    pub fn enable_pairing(&self, adapter: &str) -> Result<(), String> {
        let proxy = self.connection.with_proxy("org.bluez", adapter, Duration::from_secs(2));
        if !proxy.get::<bool>("org.bluez.Adapter1", "Pairable").map_err(|e| e.to_string())? {
            proxy.set("org.bluez.Adapter1", "Pairable", true).map_err(|e| e.to_string())?;
            eprintln!("fleetpodsd: enabled Bluetooth pairing so setup can save a bond");
        }
        Ok(())
    }

    pub fn discovering(&self, adapter: &str) -> Result<bool, String> {
        self.connection
            .with_proxy("org.bluez", adapter, Duration::from_secs(2))
            .get("org.bluez.Adapter1", "Discovering")
            .map_err(|e| e.to_string())
    }

    pub fn name_owner(&self, name: &str) -> Option<String> {
        let proxy = self.connection.with_proxy(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            Duration::from_secs(2),
        );
        proxy
            .method_call::<(String,), _, _, _>("org.freedesktop.DBus", "GetNameOwner", (name,))
            .ok()
            .map(|(o,)| o)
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

    pub fn pull(&self) -> Result<(), String> {
        self.connection
            .channel()
            .read_write(Some(Duration::ZERO))
            .map_err(|_| "bluez read failed".into())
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

    pub fn remove_device(&self, adapter: &str, device: &str) -> Result<u32, String> {
        let path = dbus::Path::new(device).map_err(|e| e.to_string())?;
        let msg =
            Message::new_method_call("org.bluez", adapter, "org.bluez.Adapter1", "RemoveDevice")?
                .append1(path);
        self.submit(msg)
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
    pub uuids: Option<Vec<String>>,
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
        let sender = message.sender().map(|v| v.to_string());
        let trusted = match message.get_reply_serial() {
            Some(serial) => {
                bluez_owner.is_some() && sender.as_deref() == bluez_owner && pending_serial(serial)
            }
            None => match message.msg_type() {
                MessageType::Signal => {
                    let iface = message.interface().map(|v| v.to_string()).unwrap_or_default();
                    sender_allowed(sender.as_deref(), &iface, bluez_owner, login1_owner)
                }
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
    let iface = msg.interface().map(|v| v.to_string()).unwrap_or_default();
    let member = msg.member().map(|v| v.to_string()).unwrap_or_default();
    match (iface.as_str(), member.as_str()) {
        ("org.freedesktop.DBus", "NameOwnerChanged") => {
            let (name, _old, new): (String, String, String) = msg.read3().ok()?;
            (name == "org.bluez").then_some(Notice::Name { present: !new.is_empty() })
        }
        ("org.freedesktop.login1.Manager", "PrepareForSleep") => {
            msg.read1().ok().map(Notice::Sleep)
        }
        ("org.freedesktop.DBus.Properties", "PropertiesChanged") => properties(&msg),
        ("org.freedesktop.DBus.ObjectManager", "InterfacesAdded") => added(&msg),
        ("org.freedesktop.DBus.ObjectManager", "InterfacesRemoved") => {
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
    let address = prop_text(props, "Address").and_then(|t| Address::parse(&t))?;
    let adapter_path = prop_text(props, "Adapter").unwrap_or_default();
    let uuids = prop_strings(props, "UUIDs");
    Some(Device {
        path: path.to_string(),
        adapter: adapters.get(&adapter_path).copied(),
        adapter_path,
        address,
        name: prop_text(props, "Name").unwrap_or_default(),
        rssi: prop_rssi(props),
        paired: prop_bool(props, "Paired"),
        bonded: prop_bool(props, "Bonded"),
        connected: prop_bool(props, "Connected"),
        services_resolved: prop_bool(props, "ServicesResolved"),
        handsfree: uuids.iter().any(|u| u.eq_ignore_ascii_case(HANDSFREE)),
        control: uuids.iter().any(|u| u.eq_ignore_ascii_case(CONTROL_SERVICE)),
        headset: is_headset(props),
    })
}

fn properties(msg: &Message) -> Option<Notice> {
    let path = msg.path()?.to_string();
    let (iface, changed, _): (String, Props, Vec<String>) = msg.read3().ok()?;
    match iface.as_str() {
        "org.bluez.MediaTransport1" => {
            trace_transport(&path, &changed, "event");
            if let Some(level) = changed.get("Volume").and_then(|v| v.0.as_u64()) {
                return Some(Notice::Volume {
                    device: address_of_path(&path),
                    level: level.min(127) as u8,
                });
            }
            transport_notice(&path, &changed)
        }
        "org.bluez.Adapter1" => {
            if let Some(address) = prop_text(&changed, "Address").and_then(|t| Address::parse(&t)) {
                Some(Notice::Adapter { path, address })
            } else if let Some(up) = flag(&changed, "Powered") {
                Some(Notice::AdapterPower { path, up })
            } else {
                (flag(&changed, "Discovering") == Some(false))
                    .then_some(Notice::DiscoveryStopped(path))
            }
        }
        "org.bluez.Device1" => Some(Notice::Patch(Patch {
            path,
            connected: flag(&changed, "Connected"),
            services_resolved: flag(&changed, "ServicesResolved"),
            paired: flag(&changed, "Paired"),
            bonded: flag(&changed, "Bonded"),
            name: prop_text(&changed, "Name"),
            rssi: prop_rssi(&changed),
            uuids: changed.get("UUIDs").map(|_| prop_strings(&changed, "UUIDs")),
            fleet: fleet_service_data(changed.get("ServiceData").map(|v| v.0.as_ref())),
            apple: apple_payload(&changed),
        })),
        _ => None,
    }
}

pub fn address_of_path(path: &str) -> Option<Address> {
    path.split('/')
        .find_map(|part| part.strip_prefix("dev_"))
        .and_then(|hex| Address::parse(&hex.replace('_', ":")))
}

fn apple_payload(props: &Props) -> Option<Vec<u8>> {
    let mut items = props.get("ManufacturerData")?.0.as_iter()?;
    while let (Some(id), Some(data)) = (items.next(), items.next()) {
        if id.as_u64() == Some(0x004C) {
            return Some(byte_list(data));
        }
    }
    None
}

fn byte_list(value: &dyn RefArg) -> Vec<u8> {
    fn collect(v: &dyn RefArg, out: &mut Vec<u8>) {
        match v.as_iter() {
            Some(items) => items.for_each(|i| collect(i, out)),
            None => {
                if let Some(b) = v.as_u64().filter(|n| *n <= u64::from(u8::MAX)) {
                    out.push(b as u8);
                }
            }
        }
    }
    let mut out = Vec::new();
    collect(value, &mut out);
    out
}

fn fleet_service_data(value: Option<&dyn RefArg>) -> Option<Vec<u8>> {
    let mut items = value?.as_iter()?;
    let uuid = crate::fleet::wire::FLEET_SERVICE_UUID;
    while let (Some(key), Some(data)) = (items.next(), items.next()) {
        if key.as_str().is_some_and(|k| k.eq_ignore_ascii_case(uuid)) {
            return Some(byte_list(data));
        }
    }
    None
}

fn added(msg: &Message) -> Option<Notice> {
    let (path, ifaces): (dbus::Path, HashMap<String, Props>) = msg.read2().ok()?;
    if let Some(props) = ifaces.get("org.bluez.MediaTransport1") {
        trace_transport(&path, props, "snapshot");
        return transport_notice(&path, props);
    }
    if let Some(props) = ifaces.get("org.bluez.Adapter1") {
        if let Some(address) = prop_text(props, "Address").and_then(|t| Address::parse(&t)) {
            return Some(Notice::Adapter { path: path.to_string(), address });
        }
    }
    let props = ifaces.get("org.bluez.Device1")?;
    Some(Notice::Upsert {
        device: device_from(&path, props, &HashMap::new())?,
        fleet: fleet_service_data(props.get("ServiceData").map(|v| v.0.as_ref())),
        apple: apple_payload(props),
    })
}

fn trace_transport(path: &str, props: &Props, kind: &str) {
    if let Some(volume) = props.get("Volume").and_then(|v| v.0.as_u64()) {
        eprintln!(
            "fleetpodsd: media {kind} source=bluez transport={path:?} volume={volume} scale=0..127"
        );
    }
    if let Some(state) = prop_text(props, "State") {
        eprintln!("fleetpodsd: media {kind} source=bluez transport={path:?} state={state:?}");
    }
}

fn transport_notice(path: &str, props: &Props) -> Option<Notice> {
    let state = prop_text(props, "State")?;
    Some(Notice::Transport { device: address_of_path(path), active: state == "active" })
}

fn transports_from(objects: &Objects) -> HashMap<Address, bool> {
    let mut transports = HashMap::new();
    for (path, ifaces) in objects {
        if let Some(Notice::Transport { device: Some(d), active }) =
            ifaces.get("org.bluez.MediaTransport1").and_then(|p| transport_notice(path, p))
        {
            *transports.entry(d).or_insert(false) |= active;
        }
    }
    transports
}

fn adapters_from(objects: &Objects) -> HashMap<String, Address> {
    objects
        .iter()
        .filter_map(|(p, ifaces)| {
            let addr = prop_text(ifaces.get("org.bluez.Adapter1")?, "Address")
                .and_then(|t| Address::parse(&t))?;
            Some((p.to_string(), addr))
        })
        .collect()
}

fn is_headset(props: &Props) -> bool {
    let modalias = prop_text(props, "Modalias").unwrap_or_default();
    let product =
        modalias.split('p').nth(1).and_then(|r| u32::from_str_radix(&r[..r.len().min(4)], 16).ok());
    matches!(product, Some(0x200a | 0x201f | 0x202d))
        || prop_text(props, "Name").is_some_and(|n| n.contains("AirPods Max"))
}

fn flag(props: &Props, key: &str) -> Option<bool> {
    props.get(key).map(|_| prop_bool(props, key))
}

fn prop_rssi(props: &Props) -> Option<i16> {
    i16::try_from(props.get("RSSI")?.0.as_i64()?).ok()
}

fn prop_text(props: &Props, key: &str) -> Option<String> {
    let v = props.get(key)?;
    v.0.as_str()
        .map(str::to_string)
        .or_else(|| v.0.as_any().downcast_ref::<dbus::Path<'static>>().map(|p| (**p).to_string()))
}

fn prop_bool(props: &Props, key: &str) -> bool {
    props.get(key).and_then(|v| v.0.as_i64()).unwrap_or(0) != 0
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
        assert!(sender_allowed(Some(":1.7"), "org.freedesktop.DBus.Properties", bluez, login1));
        assert!(sender_allowed(Some(":1.3"), "org.freedesktop.login1.Manager", bluez, login1));
        assert!(sender_allowed(
            Some("org.freedesktop.DBus"),
            "org.freedesktop.DBus",
            bluez,
            login1
        ));
        assert!(!sender_allowed(Some(":1.99"), "org.freedesktop.login1.Manager", bluez, login1));
        assert!(!sender_allowed(Some(":1.99"), "org.freedesktop.DBus.Properties", bluez, login1));
        assert!(!sender_allowed(Some(":1.7"), "org.freedesktop.login1.Manager", bluez, login1));
        assert!(!sender_allowed(None, "org.freedesktop.DBus.Properties", bluez, login1));
        assert!(!sender_allowed(Some(":1.7"), "org.freedesktop.DBus.Properties", None, login1));
    }
}
