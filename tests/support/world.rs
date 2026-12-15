use std::collections::{BTreeMap, BTreeSet};

use fleetpods::audio::play::{Profile, StreamSnap};
use fleetpods::fleet::envelope::{
    open_envelope, push_rotation_link, seal_envelope, AdminKeybox, AdminKeypair, AdminRotationLink,
    AdminSession, DeviceKeypair, RosterBody, RosterMember, KDF_PROFILE_TEST_FAST,
};
use fleetpods::fleet::members::{Fleet, GroupKey};
use fleetpods::panel::ipc::{self, Incoming};
use fleetpods::pods::setup::{self, Observation, Outgoing};
use fleetpods::step::{Effect, Input};
use fleetpods::types::{Address, Clock, FleetId, Generation, MonoMs};
use fleetpods::Daemon;
use sha2::{Digest, Sha256};

use super::accessory;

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
    restorations: Vec<StreamSnap>,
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
        Self { name: name.into(), daemon, address: Some(address), ..Self::default() }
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
    revocations: BTreeMap<String, Vec<fleetpods::linux::keyring::StoredRevocation>>,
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
        w.unlock_admin("xps", "secret");
        w.enroll("xps", "mbp");
        w.run_until(12_000, |w| {
            w.enrolled("gram")
                && w.enrolled("xps")
                && w.enrolled("mbp")
                && w.saved_fleet("gram").is_some_and(|f| f.members.len() == 3)
                && w.saved_fleet("gram").map(|f| f.envelope_hash())
                    == w.saved_fleet("xps").map(|f| f.envelope_hash())
                && w.saved_fleet("mbp").map(|f| f.envelope_hash())
                    == w.saved_fleet("xps").map(|f| f.envelope_hash())
        });
        assert!(w.enrolled("gram") && w.enrolled("xps") && w.enrolled("mbp"));
        w
    }

    pub fn add_tracked_accessory(&mut self, address: Address, name: &str) {
        let name = name.to_string();
        for host in self.host_names() {
            let mut keys = BTreeMap::new();
            keys.insert(
                address,
                fleetpods::fleet::members::AccessoryKeys {
                    irk: [0x22; 16],
                    encryption: [0x33; 16],
                },
            );
            self.hosts.get_mut(&host).unwrap().daemon.restore_accessory_keys(keys);
            self.step_host(
                &host,
                Input::KnownAccessory { address, name: name.clone(), connected: false },
            );
        }
    }

    pub fn host_address(&self, host: &str) -> Address {
        self.hosts[host].addr()
    }

    pub fn iphone_address(&self) -> Address {
        self.iphone.expect("iphone address")
    }

    pub fn pods_address(&self) -> Address {
        self.pods.expect("pods address")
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

    /// Model real BlueZ BLE hardware periodic advertising (250–400ms interval) combined with
    /// receiver `PropertiesChanged("ServiceData")` deduplication: each host's active beacon
    /// keeps repeating over RF every 300ms, and any peer that has not yet received that exact
    /// payload (e.g. missed an earlier RF packet due to loss or was offline) receives it once.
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

    fn deliver_beacon_rf(&mut self, sender: &str, bytes: &[u8]) {
        let id: [u8; 8] = Sha256::digest(bytes)[..8].try_into().unwrap();
        for other in self.host_names().into_iter().filter(|o| o != sender) {
            if self
                .delivered_beacons
                .get(&(sender.to_owned(), other.clone()))
                .is_some_and(|prev| prev == bytes)
            {
                continue;
            }
            if let Some(&drop_slots) = self.drop_initial_letter_slots.get(&other) {
                let entry = self.seen_letter_slots.entry((other.clone(), id)).or_insert(0);
                *entry += 1;
                if *entry <= drop_slots {
                    self.dropped_fragments += 1;
                    continue;
                }
            }
            if let Some(&period) = self.rx_letter_keep_mod.get(&other) {
                let count = self.rx_letter_count.entry(other.clone()).or_insert(0);
                *count += 1;
                if !(*count).is_multiple_of(period) {
                    self.dropped_fragments += 1;
                    continue;
                }
            }
            self.delivered_beacons.insert((sender.to_owned(), other.clone()), bytes.to_vec());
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
        if (line.starts_with("fleet:") || line.starts_with("playback:")) && !bytes.ends_with(b"\n")
        {
            bytes.push(b'\n');
        }
        let Incoming::Ready(cmd) = ipc::push(&bytes) else {
            panic!("scenario command {line:?} failed to parse");
        };
        self.step_host(host, Input::Command(cmd)).unwrap_or_default()
    }

    pub fn create_fleet(&mut self, from: &str, to: &str, passphrase: &str) -> String {
        let addr = self.hosts[to].addr();
        let clock = Clock::new(self.mono, self.unix);
        let fleet_id = FleetId::new(
            Sha256::digest(format!("{from}:{to}:{}", self.mono).as_bytes())[..16]
                .try_into()
                .unwrap(),
        );
        let admin = AdminKeypair::generate();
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
        if ok {
            "ok".into()
        } else {
            "error: create failed".into()
        }
    }
    pub fn unlock_admin(&mut self, host: &str, passphrase: &str) -> bool {
        let clock = Clock::new(self.mono, self.unix);
        let Some(fleet) = self.hosts[host].daemon.saved_fleet() else { return false };
        let Ok((keypair, wrap_key)) =
            fleet.admin_keybox.unwrap_session(passphrase, fleet.id, fleet.admin_pk)
        else {
            return false;
        };
        let session = AdminSession { keypair, wrap_key };
        self.saved_admin.insert(host.into(), session.clone());
        let ok = self.hosts.get_mut(host).unwrap().daemon.on_admin_unlocked(session, true, clock);
        self.step_host(host, Input::Tick);
        ok
    }
    pub fn unlock_session_admin(&mut self, host: &str, passphrase: &str) -> bool {
        let clock = Clock::new(self.mono, self.unix);
        let Some(fleet) = self.hosts[host].daemon.saved_fleet() else { return false };
        let Ok((keypair, wrap_key)) =
            fleet.admin_keybox.unwrap_session(passphrase, fleet.id, fleet.admin_pk)
        else {
            return false;
        };
        let session = AdminSession { keypair, wrap_key };
        let ok = self.hosts.get_mut(host).unwrap().daemon.on_admin_unlocked(session, false, clock);
        self.step_host(host, Input::Tick);
        ok
    }
    pub fn fail_keyring_clear(&mut self, host: &str) {
        self.fail_keyring_clear.insert(host.into());
    }
    pub fn fail_revocation_persist(&mut self, host: &str, times: usize) {
        self.fail_revocation_persist.insert(host.into(), times);
    }
    pub fn clear_keyring_clear_failure(&mut self, host: &str) {
        self.fail_keyring_clear.remove(host);
    }
    pub fn clear_revocation_persist_failure(&mut self, host: &str) {
        self.fail_revocation_persist.remove(host);
    }
    pub fn remove_member_revoking(
        &mut self,
        admin_host: &str,
        target_host: &str,
        passphrase: &str,
        new_passphrase: Option<&str>,
    ) -> bool {
        self.remove_member_inner(admin_host, target_host, passphrase, new_passphrase, true)
    }
    fn remove_member_inner(
        &mut self,
        admin_host: &str,
        target_host: &str,
        passphrase: &str,
        new_passphrase: Option<&str>,
        send_revocation: bool,
    ) -> bool {
        let clock = Clock::new(self.mono, self.unix);
        let target_addr = self.hosts[target_host].addr();
        let Some(current) = self.hosts[admin_host].daemon.saved_fleet() else { return false };
        let Ok((old_admin, old_wrap_key)) =
            current.admin_keybox.unwrap_session(passphrase, current.id, current.admin_pk)
        else {
            return false;
        };
        let new_admin = AdminKeypair::generate();
        let link = AdminRotationLink::sign(current.id, &old_admin, new_admin.public());
        let chain = push_rotation_link(&current.admin_key_chain, link);
        let (keybox, next_wrap_key) = if let Some(next_pw) = new_passphrase {
            let Ok(v) =
                AdminKeybox::wrap_session(next_pw, current.id, &new_admin, KDF_PROFILE_TEST_FAST)
            else {
                return false;
            };
            v
        } else {
            let Ok(kb) = AdminKeybox::wrap_with_key(&old_wrap_key, current.id, &new_admin) else {
                return false;
            };
            (kb, old_wrap_key)
        };
        let new_session = AdminSession { keypair: new_admin.clone(), wrap_key: next_wrap_key };
        let mut key_bytes = [0u8; 32];
        key_bytes.copy_from_slice(&Sha256::digest(
            format!("rot:{}:{}", current.epoch, self.mono).as_bytes(),
        ));
        let fresh_key = GroupKey::new(key_bytes);
        let removed_pk =
            current.members.iter().find(|m| m.address == target_addr).map(|m| m.x25519_pk);
        let revocation = if send_revocation {
            let Some(pk) = removed_pk else { return false };
            let notice = fleetpods::fleet::envelope::RevocationNotice::sign(
                current.id,
                current.epoch + 1,
                target_addr,
                pk,
                &new_admin,
                chain.clone(),
            );
            notice.seal_for(pk).ok()
        } else {
            None
        };
        let members: Vec<RosterMember> = current
            .members
            .iter()
            .filter(|m| m.address != target_addr)
            .map(|m| RosterMember {
                x25519_pk: m.x25519_pk,
                address: m.address,
                label: m.label.clone(),
            })
            .collect();
        let body = RosterBody {
            fleet_id: current.id,
            epoch: current.epoch + 1,
            prev_hash: current.envelope_hash(),
            issued_at: clock.unix,
            admin_pk: new_admin.public(),
            admin_keybox: keybox,
            admin_key_chain: chain,
            members,
        };
        let raw = seal_envelope(&body, &fresh_key, &new_admin).unwrap();
        let dev = Host::dev_key(self.hosts[admin_host].addr());
        let opened = open_envelope(raw.as_bytes(), &dev).unwrap();
        let mut ring = current.old_keys.clone();
        ring.push_front(current.key.clone());
        let mut next_fleet = Fleet::from_opened(opened, ring);
        next_fleet.revoked_proofs = current.revoked_proofs.clone();
        if let Some(notice) = revocation.as_ref() {
            next_fleet.record_revoked_proof(target_addr, notice.clone());
        }
        next_fleet.prune_revoked_proofs();
        self.saved.insert(admin_host.into(), next_fleet.clone());
        self.saved_admin.insert(admin_host.into(), new_session.clone());
        self.hosts.get_mut(admin_host).unwrap().daemon.apply_rotated_for_test(
            next_fleet,
            new_session,
            Some((target_addr, revocation)),
            clock,
        );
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
    pub fn play(&mut self, host: &str) -> String {
        let now = self.unix;
        self.plays += 1;
        let tok = format!("{host}-{now}-{}", self.plays);
        self.command(host, &format!(r#"playback:{{"kind":"play","application":"Browser","time":{now},"player":"tab","token":"{tok}"}}"#))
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
            Slot::Left => Observation::Bud { bud: setup::Bud::Left, level, charging, place: None },
            Slot::Right => {
                Observation::Bud { bud: setup::Bud::Right, level, charging, place: None }
            }
        };
        self.defer_input(host, Input::Observation(obs));
    }

    pub fn ears(&mut self, host: &str, left: Option<bool>, right: Option<bool>) {
        let (h, at) = (host.to_string(), MonoMs(self.mono));
        let b = |e| match e {
            Some(true) => 0,
            Some(false) => 1,
            None => 0xff,
        };
        let packet = vec![4, 0, 4, 0, 6, 0, b(left), b(right)];
        self.defer(move |w| {
            let generation = w.hosts[&h].daemon.connection().generation;
            let clock = Clock::new(at.0, w.unix.saturating_sub(w.mono.saturating_sub(at.0)));
            let entry = w.hosts.get_mut(&h).expect("host");
            let out = entry.daemon.step(Input::Accessory { generation, packet }, clock);
            entry.effects.extend(out.effects);
        });
    }

    pub fn remote_playing(&mut self, who: &str) {
        let who = who.to_string();
        self.defer(move |w| {
            let remote = w.hosts.get(&who).map_or_else(|| w.iphone.unwrap(), Host::addr);
            for n in w.host_names() {
                let local = w.hosts[&n].addr();
                w.step_host(
                    &n,
                    Input::Observation(Observation::PodPeers {
                        peers: vec![local, remote],
                        owner: Some(remote),
                    }),
                );
                w.step_host(&n, Input::Observation(Observation::Ownership(false)));
                w.step_host(
                    &n,
                    Input::Observation(Observation::Source {
                        local: false,
                        kind: 2,
                        remote: Some(remote),
                    }),
                );
                w.step_host(
                    &n,
                    Input::Observation(Observation::PeerPlaying { address: remote, playing: true }),
                );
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

    pub fn lock_keyring(&mut self, host: &str) {
        let h = host.to_string();
        self.defer(move |w| {
            w.locked.insert(h.clone());
            w.step_host(&h, Input::KeyringLocked(true));
        });
    }

    pub fn unlock_keyring(&mut self, host: &str) {
        let h = host.to_string();
        self.defer(move |w| {
            w.locked.remove(&h);
            w.step_host(&h, Input::KeyringLocked(false));
        });
    }

    pub fn suspend(&mut self, host: &str) {
        let h = host.to_string();
        self.defer(move |w| {
            w.step_host(&h, Input::Suspend);
        });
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
            self.delivered_beacons.retain(|(s, r), _| s != host && r != host);
        } else if let Some(h) = self.offline.remove(host) {
            self.delivered_beacons.retain(|(s, r), _| s != host && r != host);
            self.hosts.insert(host.into(), h);
        }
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
        self.beacon_tx_counts.get(host).copied().unwrap_or(0)
    }
    pub fn control_tx_count(&self, host: &str) -> usize {
        self.control_tx_counts.get(host).copied().unwrap_or(0)
    }
    pub fn reset_tx_counts(&mut self) {
        self.beacon_tx_counts.clear();
        self.control_tx_counts.clear();
    }
    pub fn drop_route_frames(&mut self, host: &str, count: usize) {
        self.dropped_routes.insert(host.into(), count);
    }
    /// Drop the first `slots` 500ms BLE TX slots of every `v1` letter received by `receiver`,
    /// modeling A2DP BR/EDR BLE scan time-slicing where initial dwells miss and delivery depends
    /// on fair `check_repeats` retransmissions.
    pub fn drop_initial_letter_slots(&mut self, receiver: &str, slots: usize) {
        if slots == 0 {
            self.drop_initial_letter_slots.remove(receiver);
        } else {
            self.drop_initial_letter_slots.insert(receiver.into(), slots);
        }
    }
    /// Deliver only 1 out of every `period` `v1` letter slots to `receiver` (e.g. `period = 3`
    /// models 67% BLE scan loss from BR/EDR A2DP time-slicing).
    pub fn keep_one_of_n_letter_slots(&mut self, receiver: &str, period: usize) {
        if period <= 1 {
            self.rx_letter_keep_mod.remove(receiver);
        } else {
            self.rx_letter_keep_mod.insert(receiver.into(), period);
        }
    }
    pub fn drop_letter(&mut self, host: &str, kind: &str) {
        self.dropped_letters.insert((host.into(), kind.into()));
        for (src, _, bytes) in &self.letters {
            if src == host && letter_kind(bytes) == Some(kind) {
                self.blocked_frames.insert((
                    host.to_owned(),
                    kind.to_owned(),
                    Sha256::digest(bytes)[..8].try_into().unwrap(),
                ));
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
    pub fn revocations(&self, host: &str) -> Vec<fleetpods::linux::keyring::StoredRevocation> {
        self.revocations.get(host).cloned().unwrap_or_default()
    }
    pub fn sent_letter_count(&self, from: &str, to: &str, kind: &str) -> usize {
        let target = self.host_address(to);
        let letters = self
            .letters
            .iter()
            .filter(|(src, dst, bytes)| {
                src == from && *dst == target && letter_kind(bytes) == Some(kind)
            })
            .count();
        let beacon_proofs = if kind == "roster_confirmation" {
            self.beacon_proofs_sent.get(&(from.to_owned(), target)).copied().unwrap_or(0)
        } else {
            0
        };
        letters + beacon_proofs
    }

    pub fn replay_letter(&mut self, host: &str, kind: &str) {
        if let Some((_, to, bytes)) = self
            .letters
            .iter()
            .find(|(from, _, bytes)| from == host && letter_kind(bytes) == Some(kind))
        {
            let to = *to;
            let bytes = bytes.clone();
            for frame in
                fleetpods::fleet::radio::fragments(&bytes, self.hosts[host].addr(), to, [0xfe; 8])
            {
                self.inject(&frame);
            }
            return;
        }
        if kind == "roster_confirmation" {
            if let Some((_, frame)) =
                self.beacon_proof_frames.iter().find(|(from, _)| from == host).cloned()
            {
                self.inject(&frame);
                return;
            }
        }
        panic!("captured {kind} letter for {host}");
    }

    pub fn build_same_epoch_roster(&self, signer: &str, member_names: &[&str]) -> Fleet {
        use fleetpods::fleet::envelope::{open_envelope, seal_envelope, RosterMember};
        use fleetpods::types::UnixMs;
        let current = self.saved_fleet(signer).expect("signer has saved fleet");
        let admin = self.saved_admin.get(signer).expect("signer has saved admin");
        let mut body = current.roster_body();
        body.issued_at = UnixMs(current.issued_at.0 + 1_000);
        body.members = member_names
            .iter()
            .map(|name| {
                let h = self.hosts.get(*name).or_else(|| self.offline.get(*name)).expect("host");
                RosterMember {
                    address: h.addr(),
                    label: h.name.clone(),
                    x25519_pk: Host::dev_key(h.addr()).public(),
                }
            })
            .collect();
        let raw = seal_envelope(&body, &current.key, &admin.keypair).expect("seal same-epoch");
        let signer_addr = self.hosts[signer].addr();
        let opened =
            open_envelope(raw.as_bytes(), &Host::dev_key(signer_addr)).expect("open same-epoch");
        Fleet::from_opened(opened, current.old_keys.clone())
    }

    pub fn deliver_roster_sync(&mut self, from: &str, to: &str, fleet: &Fleet, msg_id: [u8; 8]) {
        use fleetpods::fleet::cppmsg::{self, Letter};
        let sender = self.hosts[from].addr();
        let target = self.host_address(to);
        let bytes = cppmsg::encode(
            sender,
            target,
            from,
            &Letter::RosterSync { envelope: fleet.raw_envelope.clone() },
            None,
        )
        .expect("encode roster_sync");
        for frame in fleetpods::fleet::radio::fragments(&bytes, sender, target, msg_id) {
            self.inject(&frame);
        }
    }

    pub fn status(&self, host: &str) -> serde_json::Value {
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
        self.hosts[host].daemon.audio().selected.clone()
    }
    pub fn connect_attempts(&self, host: &str) -> u32 {
        self.hosts[host].connect_attempts
    }
    pub fn restorations(&self, host: &str) -> &[StreamSnap] {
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
        let h = host.to_string();
        let app = playing_app.to_string();
        let stream = streaming.to_string();
        self.defer(move |w| {
            let iphone = w.iphone.expect("iphone");
            let local = w.hosts[&h].addr();
            w.step_host(
                &h,
                Input::Observation(Observation::PodPeers {
                    peers: vec![iphone, local],
                    owner: Some(iphone),
                }),
            );
            w.step_host(&h, Input::Observation(Observation::Ownership(false)));
            let mut body = vec![1, 0xe2];
            for text in ["playingApp", app.as_str(), "hostStreamingState", stream.as_str()] {
                let b = text.as_bytes();
                body.push(0x40 + b.len() as u8);
                body.extend_from_slice(b);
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
                    if self.dropped_letters.contains(&(name.to_owned(), kind.to_owned())) {
                        self.blocked_frames.insert((
                            name.to_owned(),
                            kind.to_owned(),
                            Sha256::digest(&bytes)[..8].try_into().unwrap(),
                        ));
                    }
                }
                self.letters.push((name.to_owned(), to, bytes));
            }
            Effect::Advertise(bytes) => {
                self.advertisements.push((name.to_owned(), bytes.clone()));
                if bytes.first() == Some(&fleetpods::fleet::beacon::VERSION) {
                    *self.beacon_tx_counts.entry(name.to_owned()).or_insert(0) += 1;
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
                *self.control_tx_counts.entry(name.to_owned()).or_insert(0) += 1;
                self.advertisements.push((name.to_owned(), bytes.clone()));
                self.deliver_ephemeral_adv(name, bytes);
            }
            Effect::AdvertiseSetup(bytes) => {
                self.advertisements.push((name.to_owned(), bytes.clone()));
                self.deliver_ephemeral_adv(name, bytes);
            }
            Effect::ReleaseAir => {
                self.hosts.get_mut(name).unwrap().active_beacon = None;
                self.delivered_beacons.retain(|(s, _), _| s != name);
            }
            Effect::Restore(s) => self.hosts.get_mut(name).unwrap().restorations.extend(s),
            Effect::ClearAdminKey { id } => {
                let ok = !self.locked.contains(name);
                if ok {
                    self.saved_admin.remove(name);
                }
                self.step_host(name, Input::AdminKeyCleared { id, ok });
            }
            Effect::ClearLegacyV1 { id } => {
                let ok = !self.locked.contains(name);
                self.step_host(name, Input::LegacyV1Cleared { id, ok });
            }
            Effect::PersistRevocation { id, ref entry } => {
                let persist_ok = if let Some(remaining) = self.fail_revocation_persist.get_mut(name)
                {
                    if *remaining > 0 {
                        *remaining -= 1;
                        false
                    } else {
                        true
                    }
                } else {
                    true
                };
                if persist_ok {
                    fleetpods::linux::keyring::upsert_revocation(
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
                let input = if self.locked.contains(name) {
                    Input::KeyringWriteResult {
                        id,
                        ok: false,
                        admin_persisted: false,
                        legacy_v1_clear_needed: false,
                    }
                } else {
                    self.saved.insert(name.into(), (**fleet).clone());
                    let admin_persisted = if let Some(admin) = admin {
                        self.saved_admin.insert(name.into(), (**admin).clone());
                        true
                    } else {
                        false
                    };
                    Input::KeyringWriteResult {
                        id,
                        ok: true,
                        admin_persisted,
                        legacy_v1_clear_needed: false,
                    }
                };
                self.step_host(name, input);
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
        let keys = fleetpods::fleet::crypto::FleetKeys {
            id: fleet.id.bytes(),
            key: *fleet.key.as_bytes(),
        };
        let Some(mut decoded) = fleetpods::fleet::beacon::FleetBeacon::decode(
            &bytes,
            &keys,
            None,
            fleetpods::types::UnixMs(self.unix),
        ) else {
            return bytes;
        };
        if decoded.proofs.is_empty() {
            return bytes;
        }
        for entry in &decoded.proofs {
            if let Some(member) = fleet.member_at(entry.target_idx) {
                *self.beacon_proofs_sent.entry((sender.to_owned(), member.address)).or_insert(0) +=
                    1;
            }
        }
        self.beacon_proof_frames.push((sender.to_owned(), bytes.clone()));
        if self.dropped_letters.contains(&(sender.to_owned(), "roster_confirmation".to_owned())) {
            self.dropped_fragments += decoded.proofs.len();
            decoded.proofs.clear();
            if let Some(stripped) = decoded.encode(&keys) {
                return stripped;
            }
        }
        bytes
    }

    fn deliver_ephemeral_adv(&mut self, name: &str, bytes: Vec<u8>) {
        if bytes.first() == Some(&fleetpods::fleet::route::VERSION) {
            if let Some(left) = self.dropped_routes.get_mut(name).filter(|l| **l > 0) {
                *left -= 1;
                self.dropped_fragments += 1;
                return;
            }
        }
        if bytes.first() == Some(&1)
            && bytes.len() > fleetpods::fleet::radio::HEADER
            && self.blocked_frames.iter().any(|(h, _, hash)| h == name && hash == &bytes[23..31])
        {
            self.dropped_fragments += 1;
            return;
        }
        let msg_id = (bytes.first() == Some(&1) && bytes.len() > fleetpods::fleet::radio::HEADER)
            .then(|| <[u8; 8]>::try_from(&bytes[13..21]).unwrap());
        for other in self.host_names().into_iter().filter(|o| o != name) {
            if let (Some(id), Some(&drop_slots)) =
                (msg_id, self.drop_initial_letter_slots.get(&other))
            {
                let entry = self.seen_letter_slots.entry((other.clone(), id)).or_insert(0);
                *entry += 1;
                if *entry <= drop_slots {
                    self.dropped_fragments += 1;
                    continue;
                }
            }
            if let (Some(_), Some(&period)) = (msg_id, self.rx_letter_keep_mod.get(&other)) {
                let count = self.rx_letter_count.entry(other.clone()).or_insert(0);
                *count += 1;
                if !(*count).is_multiple_of(period) {
                    self.dropped_fragments += 1;
                    continue;
                }
            }
            self.step_host(&other, Input::Advertisement(bytes.clone()));
        }
    }

    fn answer_accessory(&mut self, name: &str, generation: Generation, bytes: &[u8]) {
        const MIC_STOP: [u8; 12] =
            [0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x00, 0x00, 0x02, 0x00, 0x03, 0x01];
        if bytes == fleetpods::audio::mic::start_command() {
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
                .filter(|(_, h)| {
                    h.daemon.connection().stage() == fleetpods::pods::link::Stage::Ready
                })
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
            if let Some(target_addr) = fleetpods::types::Address::new([
                bytes[11], bytes[10], bytes[9], bytes[8], bytes[7], bytes[6],
            ]) {
                if let Some((target, gen)) = self.hosts.iter().find_map(|(n, h)| {
                    (h.addr() == target_addr
                        && h.daemon.connection().stage() == fleetpods::pods::link::Stage::Ready)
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
        if self.hosts[name].daemon.audio().selected.is_none() {
            self.step_host(name, Input::Profiles(default_profiles()));
            self.step_host(name, Input::ActivateAudio);
        }
        self.step_host(name, Input::Bluez(true));
        self.step_host(name, Input::ControlSocket { up: true, generation });
    }

    fn restart_host(&mut self, name: &str) {
        let Some(prev) = self.hosts.remove(name) else { return };
        self.delivered_beacons.retain(|(s, r), _| s != name && r != name);
        let mut next = Host::new(&prev.name, prev.addr(), self.pods.unwrap());
        let revocations = self.revocations.get(name).cloned().unwrap_or_default();
        next.daemon.restore_revocations(revocations.clone());
        if let Some(fleet) = self.saved.get(name).cloned() {
            let dev_key = Host::dev_key(prev.addr());
            if fleetpods::linux::keyring::fleet_is_revoked(&fleet, &dev_key, &revocations) {
                if !self.locked.contains(name) {
                    self.saved.remove(name);
                    self.saved_admin.remove(name);
                }
            } else {
                let pk = fleet.admin_pk;
                let admin =
                    self.saved_admin.get(name).filter(|s| s.keypair.public() == pk).cloned();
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

pub fn default_profiles() -> Vec<Profile> {
    vec![
        profile("a2dp-sink-aac", "High Fidelity Playback (A2DP Sink, codec AAC)", 80, 0),
        profile("a2dp-sink-sbc_xq", "High Fidelity Playback (A2DP Sink, codec SBC-XQ)", 10, 0),
        profile("headset-head-unit-msbc", "Headset Head Unit (HSP/HFP, codec mSBC)", 100, 1),
    ]
}

fn letter_kind(bytes: &[u8]) -> Option<&'static str> {
    if bytes.first() != Some(&fleetpods::fleet::cppmsg::WIRE_V2) {
        return None;
    }
    Some(match *bytes.get(1)? {
        1 => "join_request",
        2 => "invite",
        3 => "ready",
        4 => "offer",
        5 => "response",
        6 => "grant",
        7 => "saved",
        8 => "commit",
        9 => "done",
        10 => "dismiss",
        11 => "cancel",
        12 => "code_rejected",
        13 => "roster_sync",
        14 => "roster_ack",
        16 => "revoked",
        17 => "roster_challenge",
        18 => "roster_confirmation",
        _ => return None,
    })
}

fn text(value: &serde_json::Value, path: &[&str]) -> String {
    path.iter().fold(value, |c, k| &c[*k]).as_str().unwrap_or("").into()
}

pub fn profile(name: &str, description: &str, priority: i32, sources: u32) -> Profile {
    Profile {
        name: name.into(),
        description: description.into(),
        priority,
        available: true,
        sinks: 1,
        sources,
    }
}
