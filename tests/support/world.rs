use super::accessory;
use fleetpods::{
    audio::{
        mic,
        route::{Card, Graph, Output, StreamTarget},
    },
    fleet::{
        beacon, cppmsg, crypto,
        envelope::{
            open_envelope, seal_envelope, AdminKeybox, AdminKeypair, AdminSession, DeviceKeypair,
            RosterBody, RosterMember, KDF_PROFILE_TEST_FAST,
        },
        members::{AccessoryKeys, Fleet, GroupKey, RotationPlan},
        radio, route,
    },
    linux::keyring::{self, StoredRevocation},
    panel::ipc::{self, Command, Incoming},
    pods::{
        link::Stage,
        setup::{self, Bud, Observation, Outgoing},
    },
    step::{Effect, Input, KeyringCleanup},
    types::{Address, Clock, FleetId, Generation, MonoMs, UnixMs},
    Daemon,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
const UNIX_ORIGIN: u64 = 1_700_000_000_000;
#[derive(Clone, Copy)]
pub enum Slot {
    Left,
    Right,
    Case,
}
type Op = Box<dyn FnOnce(&mut World)>;
#[derive(Default)]
struct Host {
    name: String,
    daemon: Daemon,
    address: Option<Address>,
    connect_attempts: u32,
    opened: Option<Generation>,
    selected_profile: Option<String>,
    default_sink: String,
    players_primed: bool,
    restorations: Vec<StreamTarget>,
    samples: u64,
    mic_shown: bool,
    mic_starts: usize,
    mic_stops: usize,
    effects: Vec<Effect>,
    watermark: Option<Vec<u8>>,
    activity: Option<Vec<u8>>,
    active_beacon: Option<(Vec<u8>, u64)>,
}
impl Host {
    fn dev_key(address: Address) -> DeviceKeypair {
        let mut seed = [0x5a; 32];
        seed[4..10].copy_from_slice(&address.bytes());
        DeviceKeypair::from_secret(seed)
    }
    fn new(name: &str, address: Address, pods: Address) -> Self {
        let mut daemon = Daemon::new(name);
        daemon.set_device_key(Self::dev_key(address));
        daemon.set_local_address(Some(address));
        daemon.set_air_channels(3);
        daemon.select_accessory(Some(pods));
        daemon.set_identity("AirPods Pro", "A3064");
        Self {
            name: name.into(),
            daemon,
            address: Some(address),
            default_sink: "speakers".into(),
            ..Self::default()
        }
    }
    fn addr(&self) -> Address {
        self.address.expect("host address")
    }
}
#[derive(Default)]
pub struct World {
    mono: u64,
    unix: u64,
    hosts: BTreeMap<String, Host>,
    offline: BTreeMap<String, Host>,
    pending: Vec<Op>,
    mic_pending: Vec<Op>,
    pods: Option<Address>,
    iphone: Option<Address>,
    case_open: bool,
    faults: BTreeSet<String>,
    saved: BTreeMap<String, Fleet>,
    saved_admin: BTreeMap<String, AdminSession>,
    revocations: BTreeMap<String, Vec<StoredRevocation>>,
    fail_keyring_clear: BTreeSet<String>,
    fail_revocation_persist: BTreeMap<String, usize>,
    locked: BTreeSet<String>,
    plays: u64,
    dropped_letters: BTreeSet<(String, String)>,
    blocked_frames: BTreeSet<(String, String, [u8; 8])>,
    letters: Vec<(String, Address, Vec<u8>)>,
    dropped_fragments: usize,
    dropped_routes: BTreeMap<String, usize>,
    drop_initial_letter_slots: BTreeMap<String, usize>,
    seen_letter_slots: BTreeMap<(String, [u8; 8]), usize>,
    rx_letter_keep_mod: BTreeMap<String, usize>,
    rx_letter_count: BTreeMap<String, usize>,
    advertisements: Vec<(String, Vec<u8>)>,
    delivered_beacons: BTreeMap<(String, String), Vec<u8>>,
    beacon_tx_counts: BTreeMap<String, usize>,
    control_tx_counts: BTreeMap<String, usize>,
    beacon_proofs_sent: BTreeMap<(String, Address), usize>,
    beacon_proof_frames: Vec<(String, Vec<u8>)>,
}
fn sha8(bytes: &[u8]) -> [u8; 8] {
    Sha256::digest(bytes)[..8].try_into().unwrap()
}
impl World {
    pub fn single() -> Self {
        let mut w = Self {
            unix: UNIX_ORIGIN,
            pods: Address::new([0xA0, 0, 0, 0, 0, 0x03]),
            iphone: Address::new([0x30, 0, 0, 0, 0, 0x04]),
            ..Self::default()
        };
        w.add_host("gram", 0x10);
        w
    }
    pub fn pair() -> Self {
        let mut w = Self::single();
        w.add_host("xps", 0x20);
        w
    }
    pub fn trio() -> Self {
        let mut w = Self::pair();
        w.add_host("mbp", 0x40);
        w
    }
    pub fn joined_pair() -> Self {
        let mut w = Self::pair();
        w.enroll("gram", "xps");
        assert!(w.enrolled("gram") && w.enrolled("xps"));
        w
    }
    pub fn joined_trio() -> Self {
        let mut w = Self::trio();
        w.set_case(false);
        w.enroll("gram", "xps");
        w.unlock_admin("xps", "secret", true);
        w.enroll("xps", "mbp");
        w.run_until(12_000, |w| {
            let h = |n| w.saved_fleet(n).map(|f| (f.members.len(), f.envelope_hash()));
            ["gram", "xps", "mbp"].into_iter().all(|n| w.enrolled(n))
                && h("gram").is_some_and(|(n, _)| n == 3)
                && h("gram") == h("xps")
                && h("mbp") == h("xps")
        });
        assert!(w.enrolled("gram") && w.enrolled("xps") && w.enrolled("mbp"));
        w
    }
    pub fn add_tracked_accessory(&mut self, address: Address, name: &str) {
        let keys =
            BTreeMap::from([(address, AccessoryKeys { irk: [0x22; 16], encryption: [0x33; 16] })]);
        for host in self.host_names() {
            self.hosts.get_mut(&host).unwrap().daemon.restore_accessory_keys(keys.clone());
            self.step_host(
                &host,
                Input::KnownAccessory { address, name: name.into(), connected: false },
            );
        }
    }
    pub fn host_address(&self, host: &str) -> Address {
        self.hosts[host].addr()
    }
    pub fn iphone_address(&self) -> Address {
        self.iphone.expect("iphone")
    }
    pub fn pods_address(&self) -> Address {
        self.pods.expect("pods")
    }
    pub fn connect(&mut self, host: &str, ms: u64) {
        self.command(host, "connect");
        if ms == 0 {
            self.settle();
        } else {
            self.run_for(ms);
        }
    }
    pub fn pod_peers(&mut self, host: &str, peers: Vec<Address>, owner: Option<Address>) {
        self.defer_input(host, Input::Observation(Observation::PodPeers { peers, owner }));
    }
    pub fn selected_accessory(&self, host: &str) -> Option<String> {
        self.status(host)["accessories"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|a| a["selected"] == true)
            .and_then(|a| a["address"].as_str())
            .map(str::to_string)
    }
    pub fn start_mic(&mut self, host: &str, millis: u64) {
        self.mic(host, 1, false);
        self.tone(host, millis);
    }
    pub fn enroll(&mut self, from: &str, to: &str) {
        self.invite(from, to);
        self.run_until(12_000, |w| {
            w.fleet_str(from, "code").is_some() && w.phase(to) == "incoming"
        });
        if let Some(code) = self.fleet_str(from, "code") {
            self.submit(to, from, &code);
            self.run_until(12_000, |w| {
                w.phase(from) == "success"
                    && w.phase(to) == "success"
                    && w.enrolled(from)
                    && w.enrolled(to)
            });
        }
    }
    pub fn open_case_on(&mut self, host: &str) {
        self.case_open = true;
        self.step_host(host, Input::Lid { open: true });
    }
    pub fn add_host(&mut self, name: &str, mark: u8) {
        let addr = Address::new([mark, 0, 0, 0, 0, 0x01]).unwrap();
        self.hosts.insert(name.into(), Host::new(name, addr, self.pods.unwrap()));
    }
    fn defer(&mut self, f: impl FnOnce(&mut Self) + 'static) {
        self.pending.push(Box::new(f));
    }
    pub fn defer_input(&mut self, host: &str, input: Input) {
        let h = host.to_string();
        self.defer(move |w| {
            w.step_host(&h, input);
        });
    }
    fn defer_mic(&mut self, f: impl FnOnce(&mut Self) + 'static) {
        self.mic_pending.push(Box::new(f));
    }
    pub fn advance(&mut self, ms: u64) {
        self.mono += ms;
        self.unix += ms;
    }
    pub fn step_ms(&mut self, ms: u64) {
        self.advance(ms);
        self.settle();
    }
    pub fn settle(&mut self) {
        for op in std::mem::take(&mut self.pending) {
            op(self);
        }
        self.drain();
        self.rebroadcast_hardware_beacons();
        self.drain();
        for name in self.host_names() {
            self.step_host(&name, Input::Tick);
        }
        self.drain();
        for op in std::mem::take(&mut self.mic_pending) {
            op(self);
        }
        self.drain();
        self.faults.clear();
    }
    fn rebroadcast_hardware_beacons(&mut self) {
        let mut due = Vec::new();
        for (name, host) in &mut self.hosts {
            if let Some((bytes, last_rf)) = host.active_beacon.as_mut() {
                if self.mono.saturating_sub(*last_rf) >= 300 {
                    *last_rf = self.mono;
                    due.push((name.clone(), bytes.clone()));
                }
            }
        }
        for (sender, bytes) in due {
            self.deliver_beacon_rf(&sender, &bytes);
        }
    }
    fn should_drop_rx(&mut self, receiver: &str, id: Option<[u8; 8]>) -> bool {
        if let (Some(id), Some(&drop_slots)) = (id, self.drop_initial_letter_slots.get(receiver)) {
            let entry = self.seen_letter_slots.entry((receiver.into(), id)).or_insert(0);
            *entry += 1;
            if *entry <= drop_slots {
                self.dropped_fragments += 1;
                return true;
            }
        }
        if let (Some(_), Some(&period)) = (id, self.rx_letter_keep_mod.get(receiver)) {
            let count = self.rx_letter_count.entry(receiver.into()).or_insert(0);
            *count += 1;
            if !(*count).is_multiple_of(period) {
                self.dropped_fragments += 1;
                return true;
            }
        }
        false
    }
    fn deliver_beacon_rf(&mut self, sender: &str, bytes: &[u8]) {
        let id = Some(sha8(bytes));
        for other in self.host_names().into_iter().filter(|o| o != sender) {
            if self
                .delivered_beacons
                .get(&(sender.into(), other.clone()))
                .is_some_and(|p| p == bytes)
                || self.should_drop_rx(&other, id)
            {
                continue;
            }
            self.delivered_beacons.insert((sender.into(), other.clone()), bytes.to_vec());
            self.step_host(&other, Input::Advertisement(bytes.to_vec()));
        }
    }
    pub fn run_for(&mut self, ms: u64) {
        self.settle();
        let end = self.mono + ms;
        while self.mono < end {
            self.step_ms((end - self.mono).min(100));
        }
    }
    pub fn run_until(&mut self, max_ms: u64, pred: impl Fn(&Self) -> bool) -> bool {
        self.settle();
        if pred(self) {
            return true;
        }
        let end = self.mono + max_ms;
        while self.mono < end {
            self.step_ms((end - self.mono).min(100));
            if pred(self) {
                return true;
            }
        }
        false
    }
    pub fn command(&mut self, host: &str, line: &str) -> String {
        let mut bytes = line.as_bytes().to_vec();
        if line.starts_with("fleet:") && !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        let Incoming::Ready(cmd) = ipc::push(&bytes) else {
            panic!("command {line:?} failed");
        };
        self.step_host(host, Input::Command(cmd)).unwrap_or_default()
    }
    pub fn create_fleet(&mut self, from: &str, to: &str, passphrase: &str) -> String {
        let (addr, clock) = (self.hosts[to].addr(), Clock::new(self.mono, self.unix));
        let digest = Sha256::digest(format!("{from}:{to}:{}", self.mono).as_bytes());
        let (fleet_id, admin) =
            (FleetId::new(digest[..16].try_into().unwrap()), AdminKeypair::generate());
        let Ok((keybox, wrap_key)) =
            AdminKeybox::wrap_session(passphrase, fleet_id, &admin, KDF_PROFILE_TEST_FAST)
        else {
            return "error: invalid passphrase".into();
        };
        let session = AdminSession { keypair: admin, wrap_key };
        let ok = self
            .hosts
            .get_mut(from)
            .unwrap()
            .daemon
            .begin_create_fleet(addr, to, fleet_id, session, keybox, true, clock);
        self.step_host(from, Input::Tick);
        (if ok { "ok" } else { "error: create failed" }).into()
    }
    pub fn unlock_admin(&mut self, host: &str, passphrase: &str, persist: bool) -> bool {
        let clock = Clock::new(self.mono, self.unix);
        let Some(fleet) = self.hosts[host].daemon.saved_fleet() else { return false };
        let Ok((keypair, wrap_key)) =
            fleet.admin_keybox.unwrap_session(passphrase, fleet.id, fleet.admin_pk)
        else {
            return false;
        };
        let session = AdminSession { keypair, wrap_key };
        if persist {
            self.saved_admin.insert(host.into(), session.clone());
        }
        let ok =
            self.hosts.get_mut(host).unwrap().daemon.on_admin_unlocked(session, persist, clock);
        self.step_host(host, Input::Tick);
        ok
    }
    pub fn set_fail_keyring_clear(&mut self, host: &str, fail: bool) {
        let _ = if fail {
            self.fail_keyring_clear.insert(host.into())
        } else {
            self.fail_keyring_clear.remove(host)
        };
    }
    pub fn set_fail_revocation_persist(&mut self, host: &str, times: usize) {
        let _ = if times > 0 {
            self.fail_revocation_persist.insert(host.into(), times)
        } else {
            self.fail_revocation_persist.remove(host)
        };
    }
    pub fn remove_member_revoking(
        &mut self,
        admin_host: &str,
        target_host: &str,
        passphrase: &str,
        new_passphrase: Option<&str>,
    ) -> bool {
        let (clock, target_addr) =
            (Clock::new(self.mono, self.unix), self.hosts[target_host].addr());
        let Some(current) = self.hosts[admin_host].daemon.saved_fleet() else { return false };
        let key_bytes: [u8; 32] =
            Sha256::digest(format!("rot:{}:{}", current.epoch, self.mono).as_bytes()).into();
        let dev = Host::dev_key(self.hosts[admin_host].addr());
        let Ok((next, session, rev)) = current.rotate(RotationPlan {
            device_key: &dev,
            unlocked_admin: None,
            remove: Some(target_addr),
            passphrase: Some(passphrase),
            new_passphrase,
            kdf_profile: KDF_PROFILE_TEST_FAST,
            fresh_key: GroupKey::new(key_bytes),
            now_unix: clock.unix,
            prune_chain: false,
            prune_revocation_chain: false,
            sign_revocation: true,
        }) else {
            return false;
        };
        self.saved.insert(admin_host.into(), next.clone());
        self.saved_admin.insert(admin_host.into(), session.clone());
        let d = &mut self.hosts.get_mut(admin_host).unwrap().daemon;
        d.apply_rotated(next, Some(session), true, false, false, Some((target_addr, rev)), clock);
        self.step_host(admin_host, Input::Tick);
        true
    }
    pub fn invite(&mut self, from: &str, to: &str) -> String {
        if !self.enrolled(from) {
            return self.create_fleet(from, to, "secret");
        }
        let addr = self.hosts[to].addr().display();
        self.command(
            from,
            &format!(r#"fleet:{{"action":"invite","address":"{addr}","name":"{to}"}}"#),
        )
    }
    pub fn submit(&mut self, host: &str, inviter: &str, code: &str) -> String {
        let id = self
            .fleet_str(host, "id")
            .or_else(|| self.fleet_str(inviter, "id"))
            .unwrap_or_default();
        self.command(host, &format!(r#"fleet:{{"action":"submit","id":"{id}","code":"{code}"}}"#))
    }
    pub fn cancel(&mut self, host: &str) -> String {
        let id = self.fleet_str(host, "id").unwrap_or_default();
        self.command(host, &format!(r#"fleet:{{"action":"cancel","id":"{id}"}}"#))
    }
    pub fn dismiss(&mut self, host: &str) -> String {
        let id = self.fleet_str(host, "id").unwrap();
        self.command(host, &format!(r#"fleet:{{"action":"dismiss","id":"{id}"}}"#))
    }
    pub fn play(&mut self, host: &str) {
        if !self.hosts[host].players_primed {
            self.hosts.get_mut(host).unwrap().players_primed = true;
            self.step_host(host, Input::Players(vec![]));
        }
        self.step_host(
            host,
            Input::Command(Command::DeskIdle { idle: false, at: UnixMs(self.unix) }),
        );
        self.plays += 1;
        let service = format!("org.mpris.MediaPlayer2.tab-{}", self.plays);
        self.step_host(host, Input::Player { service, playing: Some(true) });
    }
    pub fn set_case(&mut self, open: bool) {
        self.defer(move |w| {
            w.case_open = open;
            for n in w.host_names() {
                w.step_host(&n, Input::Lid { open });
            }
        });
    }
    pub fn fail_connect(&mut self, host: &str) {
        let h = host.to_string();
        self.defer(move |w| {
            w.faults.insert(h);
        });
    }
    pub fn battery(&mut self, host: &str, slot: Slot, level: u8, charging: bool) {
        let obs = match slot {
            Slot::Case => Observation::CaseBattery { level, charging },
            Slot::Left => Observation::BudBattery { bud: Bud::Left, level, charging },
            Slot::Right => Observation::BudBattery { bud: Bud::Right, level, charging },
        };
        self.defer_input(host, Input::Observation(obs));
    }
    pub fn ears(&mut self, host: &str, left: Option<bool>, right: Option<bool>) {
        let (h, at) = (host.to_string(), MonoMs(self.mono));
        let b = |e: Option<bool>| e.map_or(0xff, |v| u8::from(!v));
        let packet = vec![4, 0, 4, 0, 6, 0, b(left), b(right)];
        self.defer(move |w| {
            let generation = w.hosts[&h].daemon.connection().generation;
            let clock = Clock::new(at.0, w.unix.saturating_sub(w.mono.saturating_sub(at.0)));
            let e = w.hosts.get_mut(&h).expect("host");
            e.effects.extend(e.daemon.step(Input::Accessory { generation, packet }, clock).effects);
        });
    }
    pub fn remote_playing(&mut self, who: &str) {
        let who = who.to_string();
        self.defer(move |w| {
            let remote = w.hosts.get(&who).map_or_else(|| w.iphone.unwrap(), Host::addr);
            for n in w.host_names() {
                let local = w.hosts[&n].addr();
                for obs in [
                    Observation::PodPeers { peers: vec![local, remote], owner: Some(remote) },
                    Observation::Ownership(false),
                    Observation::Source { local: false, kind: 2, remote: Some(remote) },
                    Observation::PeerPlaying { address: remote, playing: true },
                ] {
                    w.step_host(&n, Input::Observation(obs));
                }
            }
        });
    }
    pub fn inject(&mut self, bytes: &[u8]) {
        let bytes = bytes.to_vec();
        self.defer(move |w| {
            for n in w.host_names() {
                w.step_host(&n, Input::Advertisement(bytes.clone()));
            }
        });
    }
    pub fn set_keyring_locked(&mut self, host: &str, locked: bool) {
        let h = host.to_string();
        self.defer(move |w| {
            if locked {
                w.locked.insert(h.clone());
            } else {
                w.locked.remove(&h);
            }
            w.step_host(&h, Input::KeyringLocked(locked));
        });
    }
    pub fn suspend(&mut self, host: &str) {
        self.defer_input(host, Input::Suspend);
    }
    pub fn resume(&mut self, host: &str) {
        let h = host.to_string();
        self.defer(move |w| {
            w.delivered_beacons.retain(|(_, r), _| r != &h);
            w.step_host(&h, Input::Resume);
        });
    }
    pub fn set_offline(&mut self, host: &str, offline: bool) {
        if offline {
            if let Some(h) = self.hosts.remove(host) {
                self.offline.insert(host.into(), h);
            }
        } else if let Some(h) = self.offline.remove(host) {
            self.hosts.insert(host.into(), h);
        }
        self.delivered_beacons.retain(|(s, r), _| s != host && r != host);
    }
    pub fn restart(&mut self, host: &str) {
        let h = host.to_string();
        self.defer(move |w| w.restart_host(&h));
    }
    pub fn mic(&mut self, host: &str, clients: u32, muted: bool) {
        let h = host.to_string();
        self.defer_mic(move |w| {
            w.step_host(&h, Input::Microphone { streaming: clients > 0, muted });
            if !w.hosts[&h].daemon.microphone().capturing() {
                w.hosts.get_mut(&h).unwrap().samples = 0;
            }
        });
    }
    pub fn tone(&mut self, host: &str, millis: u64) {
        let h = host.to_string();
        self.defer_mic(move |w| {
            let e = w.hosts.get_mut(&h).expect("host");
            e.samples =
                if e.daemon.microphone().capturing() { millis.saturating_mul(64) } else { 0 };
        });
    }
    pub fn advertisements(&self, host: &str) -> Vec<Vec<u8>> {
        self.advertisements.iter().filter(|(n, _)| n == host).map(|(_, b)| b.clone()).collect()
    }
    pub fn set_air_channels(&mut self, host: &str, channels: u8) {
        self.hosts.get_mut(host).expect("host").daemon.set_air_channels(channels);
    }
    pub fn beacon_tx_count(&self, host: &str) -> usize {
        *self.beacon_tx_counts.get(host).unwrap_or(&0)
    }
    pub fn control_tx_count(&self, host: &str) -> usize {
        *self.control_tx_counts.get(host).unwrap_or(&0)
    }
    pub fn reset_tx_counts(&mut self) {
        self.beacon_tx_counts.clear();
        self.control_tx_counts.clear();
    }
    pub fn drop_route_frames(&mut self, host: &str, count: usize) {
        self.dropped_routes.insert(host.into(), count);
    }
    pub fn drop_initial_letter_slots(&mut self, receiver: &str, slots: usize) {
        let _ = if slots == 0 {
            self.drop_initial_letter_slots.remove(receiver)
        } else {
            self.drop_initial_letter_slots.insert(receiver.into(), slots)
        };
    }
    pub fn keep_one_of_n_letter_slots(&mut self, receiver: &str, period: usize) {
        let _ = if period <= 1 {
            self.rx_letter_keep_mod.remove(receiver)
        } else {
            self.rx_letter_keep_mod.insert(receiver.into(), period)
        };
    }
    pub fn drop_letter(&mut self, host: &str, kind: &str) {
        self.dropped_letters.insert((host.into(), kind.into()));
        for (src, _, bytes) in &self.letters {
            if src == host && letter_kind(bytes) == Some(kind) {
                self.blocked_frames.insert((host.into(), kind.into(), sha8(bytes)));
            }
        }
    }
    pub fn allow_letter(&mut self, host: &str, kind: &str) {
        self.dropped_letters.remove(&(host.into(), kind.into()));
        self.blocked_frames.retain(|(h, k, _)| !(h == host && k == kind));
    }
    pub fn dropped_fragments(&self) -> usize {
        self.dropped_fragments
    }
    pub fn saved_fleet(&self, host: &str) -> Option<Fleet> {
        self.saved.get(host).cloned()
    }
    pub fn revocations(&self, host: &str) -> Vec<StoredRevocation> {
        self.revocations.get(host).cloned().unwrap_or_default()
    }
    pub fn sent_letter_count(&self, from: &str, to: &str, kind: &str) -> usize {
        let target = self.host_address(to);
        let letters = self
            .letters
            .iter()
            .filter(|(s, d, b)| s == from && *d == target && letter_kind(b) == Some(kind))
            .count();
        let proofs = if kind == "roster_confirmation" {
            *self.beacon_proofs_sent.get(&(from.into(), target)).unwrap_or(&0)
        } else {
            0
        };
        letters + proofs
    }
    pub fn replay_letter(&mut self, host: &str, kind: &str) {
        if let Some((_, to, bytes)) =
            self.letters.iter().find(|(f, _, b)| f == host && letter_kind(b) == Some(kind)).cloned()
        {
            for frame in radio::fragments(&bytes, self.hosts[host].addr(), to, [0xfe; 8]) {
                self.inject(&frame);
            }
            return;
        }
        if kind == "roster_confirmation" {
            if let Some((_, frame)) =
                self.beacon_proof_frames.iter().find(|(f, _)| f == host).cloned()
            {
                self.inject(&frame);
                return;
            }
        }
        panic!("captured {kind} letter for {host}");
    }
    pub fn build_same_epoch_roster(&self, signer: &str, member_names: &[&str]) -> Fleet {
        let current = self.saved_fleet(signer).expect("signer fleet");
        let admin = self.saved_admin.get(signer).expect("signer admin");
        let body = RosterBody {
            id: current.id,
            epoch: current.epoch,
            prev_hash: current.prev_hash,
            issued_at: UnixMs(current.issued_at.0 + 1_000),
            admin_pk: current.admin_pk,
            admin_keybox: current.admin_keybox.clone(),
            admin_key_chain: current.admin_key_chain.clone(),
            members: member_names
                .iter()
                .map(|name| {
                    let h =
                        self.hosts.get(*name).or_else(|| self.offline.get(*name)).expect("host");
                    RosterMember {
                        address: h.addr(),
                        label: h.name.clone(),
                        x25519_pk: Host::dev_key(h.addr()).public(),
                    }
                })
                .collect(),
        };
        let raw = seal_envelope(&body, &current.key, &admin.keypair).expect("seal");
        let opened =
            open_envelope(raw.as_bytes(), &Host::dev_key(self.hosts[signer].addr())).expect("open");
        Fleet::from_opened(opened, current.old_keys.clone())
    }
    pub fn deliver_roster_sync(&mut self, from: &str, to: &str, fleet: &Fleet, msg_id: [u8; 8]) {
        let (sender, target) = (self.hosts[from].addr(), self.host_address(to));
        let bytes = cppmsg::encode(
            from,
            &cppmsg::Letter::RosterSync { envelope: fleet.raw_envelope.clone() },
            None,
        )
        .unwrap();
        for frame in radio::fragments(&bytes, sender, target, msg_id) {
            self.inject(&frame);
        }
    }
    pub fn status(&self, host: &str) -> Value {
        self.hosts[host].daemon.status_value(Clock::new(self.mono, self.unix))
    }
    pub fn fleet_str(&self, host: &str, key: &str) -> Option<String> {
        self.status(host)["fleet"][key].as_str().filter(|s| !s.is_empty()).map(str::to_string)
    }
    pub fn phase(&self, host: &str) -> String {
        text(&self.status(host), &["fleet", "phase"])
    }
    pub fn stage(&self, host: &str) -> String {
        text(&self.status(host), &["control_connection", "stage"])
    }
    pub fn enrolled(&self, host: &str) -> bool {
        self.status(host)["fleet"]["enrolled"] == true
    }
    pub fn seat_up(&self, host: &str) -> bool {
        let s = self.status(host);
        s["connected"] == true || s["bluez_connected"] == true
    }
    pub fn has_device(&self, host: &str, label: &str, discovered: bool) -> bool {
        self.status(host)["devices"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|d| d["label"] == label && (d["discovered"] == true) == discovered)
    }
    pub fn holder(&self, host: &str) -> String {
        text(&self.status(host), &["audio_owner", "holder"])
    }
    pub fn selected_profile(&self, host: &str) -> Option<String> {
        self.hosts[host].selected_profile.clone()
    }
    pub fn connect_attempts(&self, host: &str) -> u32 {
        self.hosts[host].connect_attempts
    }
    pub fn restorations(&self, host: &str) -> &[StreamTarget] {
        &self.hosts[host].restorations
    }
    pub fn mic_samples(&self, host: &str) -> u64 {
        self.hosts[host].samples
    }
    pub fn mic_shown(&self, host: &str) -> bool {
        self.hosts[host].mic_shown
    }
    pub fn mic_starts(&self, host: &str) -> usize {
        self.hosts[host].mic_starts
    }
    pub fn mic_stops(&self, host: &str) -> usize {
        self.hosts[host].mic_stops
    }
    pub fn iphone_owns_with_relay(&mut self, host: &str, playing_app: &str, streaming: &str) {
        let (h, app, stream) = (host.to_string(), playing_app.to_string(), streaming.to_string());
        self.defer(move |w| {
            let (iphone, local) = (w.iphone.expect("iphone"), w.hosts[&h].addr());
            w.step_host(
                &h,
                Input::Observation(Observation::PodPeers {
                    peers: vec![iphone, local],
                    owner: Some(iphone),
                }),
            );
            w.step_host(&h, Input::Observation(Observation::Ownership(false)));
            let mut body = vec![1, 0xe2];
            for t in ["playingApp", app.as_str(), "hostStreamingState", stream.as_str()] {
                body.push(0x40 + t.len() as u8);
                body.extend_from_slice(t.as_bytes());
            }
            let mut packet = vec![4, 0, 4, 0, 0x11, 0];
            packet.extend(iphone.bytes().into_iter().rev());
            packet.extend((body.len() as u16).to_le_bytes());
            packet.extend(body);
            let generation = w.hosts[&h].daemon.connection().generation;
            w.step_host(&h, Input::Accessory { generation, packet });
        });
    }
    fn host_names(&self) -> Vec<String> {
        self.hosts.keys().cloned().collect()
    }
    fn step_host(&mut self, name: &str, input: Input) -> Option<String> {
        let clock = Clock::new(self.mono, self.unix);
        let host = self.hosts.get_mut(name).expect("host");
        let outcome = host.daemon.step(input, clock);
        host.effects.extend(outcome.effects);
        outcome.reply
    }
    fn push_audio_graph(&mut self, name: &str, card: &str, active: Option<&str>) {
        let def = self.hosts[name].default_sink.clone();
        self.step_host(name, Input::Audio(card_graph(self.pods.unwrap(), card, active, &def)));
    }
    fn drain(&mut self) {
        for _ in 0..32 {
            let batch: Vec<_> = self
                .host_names()
                .into_iter()
                .flat_map(|n| {
                    std::mem::take(&mut self.hosts.get_mut(&n).unwrap().effects)
                        .into_iter()
                        .map(move |e| (n.clone(), e))
                })
                .collect();
            if batch.is_empty() {
                return;
            }
            for (name, effect) in batch {
                self.run_effect(&name, effect);
            }
        }
        panic!("effects did not settle");
    }
    fn run_effect(&mut self, name: &str, effect: Effect) {
        match effect {
            Effect::OpenLink { generation } => self.run_open(name, generation),
            Effect::Send { to, bytes } => {
                if let Some(kind) = letter_kind(&bytes) {
                    if self.dropped_letters.contains(&(name.into(), kind.into())) {
                        self.blocked_frames.insert((name.into(), kind.into(), sha8(&bytes)));
                    }
                }
                self.letters.push((name.into(), to, bytes));
            }
            Effect::Advertise(bytes) => {
                self.advertisements.push((name.into(), bytes.clone()));
                if bytes.first() == Some(&beacon::VERSION) {
                    *self.beacon_tx_counts.entry(name.into()).or_insert(0) += 1;
                    let wire = self.observe_and_filter_beacon(name, bytes);
                    self.hosts.get_mut(name).unwrap().active_beacon =
                        Some((wire.clone(), self.mono));
                    self.delivered_beacons.retain(|(s, _), _| s != name);
                    self.deliver_beacon_rf(name, &wire);
                    return;
                }
                self.deliver_ephemeral_adv(name, bytes);
            }
            Effect::AdvertiseControl(bytes) => {
                *self.control_tx_counts.entry(name.into()).or_insert(0) += 1;
                self.advertisements.push((name.into(), bytes.clone()));
                self.deliver_ephemeral_adv(name, bytes);
            }
            Effect::AdvertiseSetup(bytes) => {
                self.advertisements.push((name.into(), bytes.clone()));
                self.deliver_ephemeral_adv(name, bytes);
            }
            Effect::ReleaseAir => {
                self.hosts.get_mut(name).unwrap().active_beacon = None;
                self.delivered_beacons.retain(|(s, _), _| s != name);
            }
            Effect::Restore(s) => self.hosts.get_mut(name).unwrap().restorations.extend(s),
            Effect::PausePlayers(ps) => {
                for service in ps {
                    self.step_host(name, Input::Player { service, playing: Some(false) });
                }
            }
            Effect::ResumePlayers(ps) => {
                for service in ps {
                    self.step_host(name, Input::Player { service, playing: Some(true) });
                }
            }
            Effect::SelectProfile { id, card, profile } => {
                self.hosts.get_mut(name).unwrap().selected_profile = Some(profile.clone());
                self.step_host(name, Input::ProfileResult { id, ok: true });
                self.push_audio_graph(name, &card, Some(&profile));
            }
            Effect::SetDefaultSink { name: sink } => {
                let h = self.hosts.get_mut(name).unwrap();
                h.default_sink = sink;
                let active = h.selected_profile.clone();
                self.push_audio_graph(name, "bluez_card.pods", active.as_deref());
            }
            Effect::StartOutput { id, .. } => {
                self.step_host(name, Input::OutputStarted { id, ok: true });
                if let Some(accessory) = self.pods {
                    self.step_host(name, Input::Transport { accessory, active: true });
                }
            }
            Effect::DeleteKeyringItem { id, item } => {
                let ok = !self.locked.contains(name);
                if ok && item == KeyringCleanup::AdminKey {
                    self.saved_admin.remove(name);
                }
                self.step_host(name, Input::KeyringItemDeleted { id, item, ok });
            }
            Effect::PersistRevocation { id, ref entry } => {
                let persist_ok = self.fail_revocation_persist.get_mut(name).is_none_or(|r| {
                    if *r > 0 {
                        *r -= 1;
                        false
                    } else {
                        true
                    }
                });
                if persist_ok {
                    keyring::upsert_revocation(
                        self.revocations.entry(name.into()).or_default(),
                        (**entry).clone(),
                    );
                }
                let clear_ok =
                    !self.locked.contains(name) && !self.fail_keyring_clear.contains(name);
                if clear_ok {
                    self.saved.remove(name);
                    self.saved_admin.remove(name);
                }
                self.step_host(name, Input::RevocationPersisted { id, ok: persist_ok && clear_ok });
            }
            Effect::WriteKeyring { id, ref fleet, ref admin } => {
                let (ok, admin_persisted) = if self.locked.contains(name) {
                    (false, false)
                } else {
                    self.saved.insert(name.into(), (**fleet).clone());
                    let ap = admin.as_ref().is_some_and(|a| {
                        self.saved_admin.insert(name.into(), (**a).clone());
                        true
                    });
                    (true, ap)
                };
                self.step_host(
                    name,
                    Input::KeyringWriteResult { id, ok, admin_persisted, clear_legacy_v1: false },
                );
            }
            Effect::WriteControl { generation, bytes, .. } => {
                self.answer_accessory(name, generation, &bytes)
            }
            Effect::Disconnect { accessory } => {
                let generation = self.hosts[name].daemon.connection().generation;
                self.step_host(name, Input::ControlSocket { up: false, generation });
                self.step_host(name, Input::Bluez(false));
                self.step_host(name, Input::LinkReleased { accessory, generation, ok: true });
            }
            Effect::ShowMicrophone { .. } => self.hosts.get_mut(name).unwrap().mic_shown = true,
            Effect::HideMicrophone => self.hosts.get_mut(name).unwrap().mic_shown = false,
            Effect::StoreWatermark(b) => self.hosts.get_mut(name).unwrap().watermark = Some(b),
            Effect::StoreActivity(b) => self.hosts.get_mut(name).unwrap().activity = Some(b),
            _ => {}
        }
    }
    fn observe_and_filter_beacon(&mut self, sender: &str, bytes: Vec<u8>) -> Vec<u8> {
        let Some(fleet) = self.saved.get(sender).cloned() else { return bytes };
        let keys = crypto::FleetKeys { id: fleet.id.bytes(), key: *fleet.key.as_bytes() };
        let Some(mut dec) = beacon::FleetBeacon::decode(&bytes, &keys, None, UnixMs(self.unix))
        else {
            return bytes;
        };
        if dec.proofs.is_empty() {
            return bytes;
        }
        for e in &dec.proofs {
            if let Some(m) = fleet.member_at(e.target_idx) {
                *self.beacon_proofs_sent.entry((sender.into(), m.address)).or_insert(0) += 1;
            }
        }
        self.beacon_proof_frames.push((sender.into(), bytes.clone()));
        if self.dropped_letters.contains(&(sender.into(), "roster_confirmation".into())) {
            self.dropped_fragments += dec.proofs.len();
            dec.proofs.clear();
            if let Some(stripped) = dec.encode(&keys) {
                return stripped;
            }
        }
        bytes
    }
    fn deliver_ephemeral_adv(&mut self, name: &str, bytes: Vec<u8>) {
        if bytes.first() == Some(&route::VERSION) {
            if let Some(left) = self.dropped_routes.get_mut(name).filter(|l| **l > 0) {
                *left -= 1;
                self.dropped_fragments += 1;
                return;
            }
        }
        let is_v1 = bytes.first() == Some(&1) && bytes.len() > radio::HEADER;
        if is_v1
            && self.blocked_frames.iter().any(|(h, _, hash)| h == name && hash == &bytes[23..31])
        {
            self.dropped_fragments += 1;
            return;
        }
        let msg_id = is_v1.then(|| <[u8; 8]>::try_from(&bytes[13..21]).unwrap());
        for other in self.host_names().into_iter().filter(|o| o != name) {
            if !self.should_drop_rx(&other, msg_id) {
                self.step_host(&other, Input::Advertisement(bytes.clone()));
            }
        }
    }
    fn answer_accessory(&mut self, name: &str, generation: Generation, bytes: &[u8]) {
        const MIC_STOP: [u8; 12] = [0x04, 0, 0x04, 0, 0x58, 0, 0, 0, 0x02, 0, 0x03, 0x01];
        if bytes == mic::start_command() {
            self.hosts.get_mut(name).unwrap().mic_starts += 1;
            return;
        }
        if bytes == MIC_STOP {
            self.hosts.get_mut(name).unwrap().mic_stops += 1;
            return;
        }
        if bytes == [4, 0, 4, 0, 9, 0, 6, 1, 0, 0, 0] {
            let mut source = vec![4, 0, 4, 0, 0x0e, 0];
            source.extend(self.hosts[name].addr().bytes().into_iter().rev());
            source.push(2);
            let ready: Vec<_> = self
                .hosts
                .iter()
                .filter(|(_, h)| h.daemon.connection().stage() == Stage::Ready)
                .map(|(n, h)| (n.clone(), h.daemon.connection().generation))
                .collect();
            for (target, gen) in ready {
                let own = vec![4, 0, 4, 0, 9, 0, 6, u8::from(target == name), 0, 0, 0];
                self.step_host(&target, Input::Accessory { generation: gen, packet: own });
                self.step_host(
                    &target,
                    Input::Accessory { generation: gen, packet: source.clone() },
                );
            }
            return;
        }
        if bytes.len() >= 12 && bytes.starts_with(&[4, 0, 4, 0, 0x10, 0]) {
            if let Some(addr) =
                Address::new([bytes[11], bytes[10], bytes[9], bytes[8], bytes[7], bytes[6]])
            {
                if let Some((target, gen)) = self.hosts.iter().find_map(|(n, h)| {
                    (h.addr() == addr && h.daemon.connection().stage() == Stage::Ready)
                        .then(|| (n.clone(), h.daemon.connection().generation))
                }) {
                    let mut relayed = bytes.to_vec();
                    relayed[4] = 0x11;
                    relayed[6..12].copy_from_slice(
                        &self.hosts[name].addr().bytes().into_iter().rev().collect::<Vec<_>>(),
                    );
                    self.step_host(&target, Input::Accessory { generation: gen, packet: relayed });
                }
            }
            return;
        }
        let Some(kind) = setup::classify_outgoing(bytes) else { return };
        let packets = match kind {
            Outgoing::Handshake => vec![accessory::handshake_ack()],
            Outgoing::Features => vec![accessory::features_ack()],
            Outgoing::Notifications => vec![accessory::sample_battery(), accessory::sample_ears()],
        };
        for packet in packets {
            self.step_host(name, Input::Accessory { generation, packet });
        }
    }
    fn run_open(&mut self, name: &str, generation: Generation) {
        let Some(host) = self.hosts.get_mut(name) else { return };
        let c = host.daemon.connection();
        if !c.stage().is_opening() || c.generation != generation {
            return;
        }
        let reconnect = c.apple_reconnect();
        if host.opened != Some(generation) {
            host.connect_attempts += 1;
            host.opened = Some(generation);
        }
        if self.faults.remove(name) {
            self.step_host(name, Input::LinkFailed { generation, busy: false });
            return;
        }
        if !self.case_open || reconnect {
            return;
        }
        let active = self.hosts[name].selected_profile.clone().unwrap_or_else(|| "off".into());
        self.push_audio_graph(name, "bluez_card.pods", Some(&active));
        self.step_host(name, Input::Bluez(true));
        self.step_host(name, Input::ControlSocket { up: true, generation });
    }
    fn restart_host(&mut self, name: &str) {
        let Some(prev) = self.hosts.remove(name) else { return };
        self.delivered_beacons.retain(|(s, r), _| s != name && r != name);
        let mut next = Host::new(&prev.name, prev.addr(), self.pods.unwrap());
        let revs = self.revocations.get(name).cloned().unwrap_or_default();
        next.daemon.restore_revocations(revs.clone());
        if let Some(fleet) = self.saved.get(name).cloned() {
            if keyring::fleet_is_revoked(&fleet, &Host::dev_key(prev.addr()), &revs) {
                if !self.locked.contains(name) {
                    self.saved.remove(name);
                    self.saved_admin.remove(name);
                }
            } else {
                let admin = self
                    .saved_admin
                    .get(name)
                    .filter(|s| s.keypair.public() == fleet.admin_pk)
                    .cloned();
                next.daemon.restore_saved_fleet(fleet, admin);
            }
        }
        if let Some(w) = &prev.watermark {
            next.daemon.import_roster_watermark(w);
        }
        if let Some(a) = &prev.activity {
            next.daemon.restore_activity_preference(a);
        }
        if self.locked.contains(name) {
            next.daemon.step(Input::KeyringLocked(true), Clock::new(self.mono, self.unix));
        }
        (next.restorations, next.watermark, next.activity) =
            (prev.restorations, prev.watermark, prev.activity);
        self.hosts.insert(name.into(), next);
    }
}
pub fn card_graph(pods: Address, card: &str, active: Option<&str>, def: &str) -> Graph {
    let mut sinks = vec![Output::simple("speakers", None, None)];
    if active.is_some_and(|p| p.starts_with("a2dp-sink")) {
        sinks.push(Output::simple("pods", Some(pods), active.map(str::to_string)));
    }
    let profiles = ["off", "a2dp-sink-aac", "a2dp-sink-sbc_xq", "headset-head-unit-msbc"]
        .map(str::to_string)
        .to_vec();
    Graph {
        default_sink: def.into(),
        sinks,
        streams: Vec::new(),
        cards: vec![Card {
            name: card.into(),
            address: Some(pods),
            active: active.map(str::to_string),
            profiles,
        }],
    }
}
fn letter_kind(bytes: &[u8]) -> Option<&'static str> {
    if bytes.first() != Some(&cppmsg::WIRE_V2) {
        return None;
    }
    const NAMES: &[&str] = &[
        "",
        "join_request",
        "invite",
        "ready",
        "offer",
        "response",
        "grant",
        "saved",
        "commit",
        "done",
        "dismiss",
        "cancel",
        "code_rejected",
        "roster_sync",
        "roster_ack",
        "",
        "revoked",
        "roster_challenge",
        "roster_confirmation",
    ];
    NAMES.get(*bytes.get(1)? as usize).copied().filter(|s| !s.is_empty())
}
fn text(value: &Value, path: &[&str]) -> String {
    path.iter().fold(value, |c, k| &c[*k]).as_str().unwrap_or("").into()
}
