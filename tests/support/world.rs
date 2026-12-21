use fleetpods::{
    audio::{mic, route::*},
    fleet::{beacon, cppmsg, envelope::*, members::*, radio, route},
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
use std::ops::{Index, IndexMut};
const UNIX_ORIGIN: u64 = 1_700_000_000_000;
#[derive(Clone, Copy)]
pub enum Slot {
    Left,
    Right,
    Case,
}
type Op = Box<dyn FnOnce(&mut World)>;
#[derive(Default)]
pub struct Host {
    pub daemon: Daemon,
    address: Option<Address>,
    pub connect_attempts: u32,
    opened: Option<Generation>,
    pub selected_profile: Option<String>,
    default_sink: String,
    players_primed: bool,
    pub restorations: Vec<StreamTarget>,
    pub samples: u64,
    pub mic_shown: bool,
    pub mic_starts: usize,
    pub mic_stops: usize,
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
        Self { daemon, address: Some(address), default_sink: "speakers".into(), ..Self::default() }
    }
    pub fn addr(&self) -> Address {
        self.address.expect("host address")
    }
}
#[derive(Default)]
pub struct NetFaults {
    pub fail_keyring_clear: BTreeSet<String>,
    pub fail_revocation_persist: BTreeMap<String, usize>,
    pub dropped_routes: BTreeMap<String, usize>,
    pub drop_initial_slots: BTreeMap<String, usize>,
    pub rx_keep_mod: BTreeMap<String, usize>,
    pub dropped_fragments: usize,
    pub beacon_tx: BTreeMap<String, usize>,
    pub control_tx: BTreeMap<String, usize>,
    pub ads: Vec<(String, Vec<u8>)>,
    connect_faults: BTreeSet<String>,
    dropped_letters: BTreeSet<(String, String)>,
    blocked_frames: BTreeSet<(String, String, [u8; 8])>,
    letters: Vec<(String, Address, Vec<u8>)>,
    seen_slots: BTreeMap<(String, [u8; 8]), usize>,
    rx_count: BTreeMap<String, usize>,
    delivered_beacons: BTreeMap<(String, String), Vec<u8>>,
    beacon_proofs_sent: BTreeMap<(String, Address), usize>,
    beacon_proof_frames: Vec<(String, Vec<u8>)>,
}
impl NetFaults {
    pub fn reset_tx(&mut self) {
        self.beacon_tx.clear();
        self.control_tx.clear();
    }
    fn should_drop_rx(&mut self, rx: &str, id: Option<[u8; 8]>) -> bool {
        let Some(id) = id else { return false };
        let drop_init = self.drop_initial_slots.get(rx).filter(|&&n| n > 0).is_some_and(|&n| {
            let e = self.seen_slots.entry((rx.into(), id)).or_insert(0);
            *e += 1;
            *e <= n
        });
        let drop_mod = !drop_init
            && self.rx_keep_mod.get(rx).filter(|&&p| p > 1).is_some_and(|&p| {
                let c = self.rx_count.entry(rx.into()).or_insert(0);
                *c += 1;
                !(*c).is_multiple_of(p)
            });
        self.dropped_fragments += usize::from(drop_init || drop_mod);
        drop_init || drop_mod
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
    case_open: bool,
    pub net: NetFaults,
    pub saved: BTreeMap<String, Fleet>,
    saved_admin: BTreeMap<String, AdminSession>,
    pub revocations: BTreeMap<String, Vec<StoredRevocation>>,
    locked: BTreeSet<String>,
    plays: u64,
}
impl Index<&str> for World {
    type Output = Host;
    fn index(&self, h: &str) -> &Host {
        &self.hosts[h]
    }
}
impl IndexMut<&str> for World {
    fn index_mut(&mut self, h: &str) -> &mut Host {
        self.hosts.get_mut(h).expect("host")
    }
}
fn sha8(bytes: &[u8]) -> [u8; 8] {
    Sha256::digest(bytes)[..8].try_into().unwrap()
}
fn rev_bytes(addr: Address) -> [u8; 6] {
    let mut b = addr.bytes();
    b.reverse();
    b
}
impl World {
    fn with_hosts(spec: &[(&str, u8)]) -> Self {
        let mut w = Self { unix: UNIX_ORIGIN, ..Self::default() };
        for &(name, mark) in spec {
            w.add_host(name, mark);
        }
        w
    }
    pub fn single() -> Self {
        Self::with_hosts(&[("gram", 0x10)])
    }
    pub fn pair() -> Self {
        Self::with_hosts(&[("gram", 0x10), ("xps", 0x20)])
    }
    pub fn trio() -> Self {
        Self::with_hosts(&[("gram", 0x10), ("xps", 0x20), ("mbp", 0x40)])
    }
    pub fn joined_pair() -> Self {
        let mut w = Self::pair();
        w.enroll("gram", "xps");
        assert!(w.enrolled("gram") && w.enrolled("xps"));
        w
    }
    pub fn joined_trio() -> Self {
        let mut w = Self::trio().case(false);
        w.enroll("gram", "xps");
        w.unlock_admin("xps", "secret", true);
        w.enroll("xps", "mbp");
        w.wait(12_000, |w| {
            ["gram", "xps", "mbp"].into_iter().all(|n| w.enrolled(n) && w.members(n) == 3)
                && w.hash("gram") == w.hash("xps")
                && w.hash("mbp") == w.hash("xps")
        });
        w
    }
    pub fn case(mut self, open: bool) -> Self {
        self.set_case(open);
        self
    }
    pub fn settled(mut self) -> Self {
        self.settle();
        self
    }
    pub fn pods(&self) -> Address {
        Address::new([0xA0, 0, 0, 0, 0, 0x03]).unwrap()
    }
    pub fn iphone(&self) -> Address {
        Address::new([0x30, 0, 0, 0, 0, 0x04]).unwrap()
    }
    fn clock(&self) -> Clock {
        Clock::new(self.mono, self.unix)
    }
    pub fn add_host(&mut self, name: &str, mark: u8) {
        let addr = Address::new([mark, 0, 0, 0, 0, 0x01]).unwrap();
        self.hosts.insert(name.into(), Host::new(name, addr, self.pods()));
    }
    pub fn add_tracked_accessory(&mut self, address: Address, name: &str) {
        let k = AccessoryKeys { irk: [0x22; 16], encryption: [0x33; 16] };
        let keys = BTreeMap::from([(address, k)]);
        for h in self.host_names() {
            self[&h].daemon.restore_accessory_keys(keys.clone());
            let inp = Input::KnownAccessory { address, name: name.into(), connected: false };
            self.step_host(&h, inp);
        }
    }
    pub fn connect(&mut self, host: &str, ms: u64) -> &mut Self {
        self.cmd(host, "connect");
        self.run_for(ms)
    }
    pub fn pod_peers(
        &mut self,
        host: &str,
        peers: Vec<Address>,
        owner: Option<Address>,
    ) -> &mut Self {
        self.defer_input(host, Input::Observation(Observation::PodPeers { peers, owner }))
    }
    pub fn enroll(&mut self, from: &str, to: &str) -> &mut Self {
        self.invite(from, to);
        self.run_until(12_000, |w| {
            w.fleet_str(from, "code").is_some() && w.phase(to) == "incoming"
        });
        if let Some(code) = self.fleet_str(from, "code") {
            self.submit(to, from, &code);
            self.run_until(12_000, |w| {
                w.phases(&[from, to]) == ["success", "success"]
                    && w.enrolled(from)
                    && w.enrolled(to)
            });
        }
        self
    }
    pub fn open_case_on(&mut self, host: &str) -> &mut Self {
        self.case_open = true;
        self.step_host(host, Input::Lid { open: true });
        self
    }
    fn defer_host(&mut self, host: &str, f: impl FnOnce(&mut Self, &str) + 'static) -> &mut Self {
        let h = host.to_string();
        self.pending.push(Box::new(move |w| f(w, &h)));
        self
    }
    pub fn defer_input(&mut self, host: &str, input: Input) -> &mut Self {
        self.defer_host(host, move |w, h| {
            w.step_host(h, input);
        })
    }
    pub fn advance(&mut self, ms: u64) -> &mut Self {
        self.mono += ms;
        self.unix += ms;
        self
    }
    pub fn step_ms(&mut self, ms: u64) -> &mut Self {
        self.advance(ms).settle()
    }
    pub fn settle(&mut self) -> &mut Self {
        for op in std::mem::take(&mut self.pending) {
            op(self);
        }
        self.drain();
        let mut due = Vec::new();
        for (n, h) in &mut self.hosts {
            if let Some((b, last)) =
                h.active_beacon.as_mut().filter(|(_, l)| self.mono.saturating_sub(*l) >= 300)
            {
                *last = self.mono;
                due.push((n.clone(), b.clone()));
            }
        }
        for (s, b) in due {
            self.deliver_beacon_rf(&s, &b);
        }
        self.drain();
        for name in self.host_names() {
            self.step_host(&name, Input::Tick);
        }
        self.drain();
        for op in std::mem::take(&mut self.mic_pending) {
            op(self);
        }
        self.drain();
        self.net.connect_faults.clear();
        self
    }
    fn deliver_beacon_rf(&mut self, sender: &str, bytes: &[u8]) {
        let id = Some(sha8(bytes));
        for other in self.host_names().into_iter().filter(|o| o != sender) {
            let key = (sender.into(), other.clone());
            if self.net.delivered_beacons.get(&key).is_some_and(|p| p == bytes)
                || self.net.should_drop_rx(&other, id)
            {
                continue;
            }
            self.net.delivered_beacons.insert(key, bytes.to_vec());
            self.step_host(&other, Input::Advertisement(bytes.to_vec()));
        }
    }
    pub fn run_for(&mut self, ms: u64) -> &mut Self {
        self.run_until(ms, |_| false);
        self
    }
    pub fn run_until(&mut self, max_ms: u64, pred: impl Fn(&Self) -> bool) -> bool {
        self.settle();
        let end = self.mono + max_ms;
        while !pred(self) && self.mono < end {
            self.step_ms((end - self.mono).min(100));
        }
        pred(self)
    }
    #[track_caller]
    pub fn wait(&mut self, max_ms: u64, pred: impl Fn(&Self) -> bool) -> &mut Self {
        assert!(self.run_until(max_ms, pred), "condition not met within {max_ms}ms");
        self
    }
    pub fn cmd(&mut self, host: &str, line: &str) -> String {
        let buf = if line.starts_with("fleet:") && !line.ends_with('\n') {
            format!("{line}\n")
        } else {
            line.into()
        };
        let Incoming::Ready(cmd) = ipc::push(buf.as_bytes()) else { panic!("cmd {line:?} failed") };
        self.step_host(host, Input::Command(cmd)).unwrap_or_default()
    }
    pub fn fleet_cmd(&mut self, host: &str, action: &str, extra: &str) -> String {
        self.cmd(host, &format!(r#"fleet:{{"action":"{action}"{extra}}}"#))
    }
    pub fn fleet_id(&mut self, host: &str, action: &str) -> String {
        let id = self.fleet_str(host, "id").unwrap_or_default();
        self.fleet_cmd(host, action, &format!(r#","id":"{id}""#))
    }
    pub fn unlock_admin(&mut self, host: &str, passphrase: &str, persist: bool) -> bool {
        let clock = self.clock();
        let Some(fleet) = self[host].daemon.saved_fleet() else { return false };
        let Ok((keypair, wrap_key)) =
            fleet.admin_keybox.unwrap_session(passphrase, fleet.id, fleet.admin_pk)
        else {
            return false;
        };
        let session = AdminSession { keypair, wrap_key };
        if persist {
            self.saved_admin.insert(host.into(), session.clone());
        }
        let ok = self[host].daemon.on_admin_unlocked(session, persist, clock);
        self.step_host(host, Input::Tick);
        ok
    }
    pub fn remove_member_revoking(
        &mut self,
        admin: &str,
        target: &str,
        pass: &str,
        new_pass: Option<&str>,
    ) -> bool {
        let (clock, target_addr) = (self.clock(), self[target].addr());
        let Some(cur) = self[admin].daemon.saved_fleet() else { return false };
        let key: [u8; 32] =
            Sha256::digest(format!("rot:{}:{}", cur.epoch, self.mono).as_bytes()).into();
        let dev = Host::dev_key(self[admin].addr());
        let plan = RotationPlan {
            device_key: &dev,
            unlocked_admin: None,
            remove: Some(target_addr),
            passphrase: Some(pass),
            new_passphrase: new_pass,
            kdf_profile: KDF_PROFILE_TEST_FAST,
            fresh_key: GroupKey::new(key),
            now_unix: clock.unix,
            prune_chain: false,
            prune_revocation_chain: false,
            sign_revocation: true,
        };
        let Ok((next, session, rev)) = cur.rotate(plan) else { return false };
        self.saved.insert(admin.into(), next.clone());
        self.saved_admin.insert(admin.into(), session.clone());
        let d = &mut self[admin].daemon;
        d.apply_rotated(next, Some(session), true, false, false, Some((target_addr, rev)), clock);
        self.step_host(admin, Input::Tick);
        true
    }
    pub fn invite(&mut self, from: &str, to: &str) -> String {
        let addr = self[to].addr();
        if !self.enrolled(from) {
            let (clock, digest) =
                (self.clock(), Sha256::digest(format!("{from}:{to}:{}", self.mono).as_bytes()));
            let (id, admin) =
                (FleetId::new(digest[..16].try_into().unwrap()), AdminKeypair::generate());
            let (kb, wk) =
                AdminKeybox::wrap_session("secret", id, &admin, KDF_PROFILE_TEST_FAST).unwrap();
            let s = AdminSession { keypair: admin, wrap_key: wk };
            let ok = self[from].daemon.begin_create_fleet(addr, to, id, s, kb, true, clock);
            self.step_host(from, Input::Tick);
            return (if ok { "ok" } else { "error: create failed" }).into();
        }
        self.fleet_cmd(from, "invite", &format!(r#","address":"{}","name":"{to}""#, addr.display()))
    }
    pub fn submit(&mut self, host: &str, inviter: &str, code: &str) -> String {
        let id = self
            .fleet_str(host, "id")
            .or_else(|| self.fleet_str(inviter, "id"))
            .unwrap_or_default();
        self.fleet_cmd(host, "submit", &format!(r#","id":"{id}","code":"{code}""#))
    }
    pub fn play(&mut self, host: &str) -> &mut Self {
        if !std::mem::replace(&mut self[host].players_primed, true) {
            self.step_host(host, Input::Players(vec![]));
        }
        let idle = Input::Command(Command::DeskIdle { idle: false, at: UnixMs(self.unix) });
        self.step_host(host, idle);
        self.plays += 1;
        let service = format!("org.mpris.MediaPlayer2.tab-{}", self.plays);
        self.step_host(host, Input::Player { service, playing: Some(true) });
        self
    }
    pub fn set_case(&mut self, open: bool) -> &mut Self {
        self.pending.push(Box::new(move |w| {
            w.case_open = open;
            for n in w.host_names() {
                w.step_host(&n, Input::Lid { open });
            }
        }));
        self
    }
    pub fn fail_connect(&mut self, host: &str) -> &mut Self {
        self.defer_host(host, |w, h| {
            w.net.connect_faults.insert(h.into());
        })
    }
    pub fn battery(&mut self, host: &str, slot: Slot, level: u8, charging: bool) -> &mut Self {
        let obs = match slot {
            Slot::Case => Observation::CaseBattery { level, charging },
            Slot::Left => Observation::BudBattery { bud: Bud::Left, level, charging },
            Slot::Right => Observation::BudBattery { bud: Bud::Right, level, charging },
        };
        self.defer_input(host, Input::Observation(obs))
    }
    pub fn ears(&mut self, host: &str, left: Option<bool>, right: Option<bool>) -> &mut Self {
        let (at, b) = (MonoMs(self.mono), |e: Option<bool>| e.map_or(0xff, |v| u8::from(!v)));
        let packet = vec![4, 0, 4, 0, 6, 0, b(left), b(right)];
        self.defer_host(host, move |w, h| {
            let generation = w[h].daemon.connection().generation;
            let clock = Clock::new(at.0, w.unix.saturating_sub(w.mono.saturating_sub(at.0)));
            let fx = w[h].daemon.step(Input::Accessory { generation, packet }, clock).effects;
            w[h].effects.extend(fx);
        })
    }
    pub fn remote_playing(&mut self, who: &str) -> &mut Self {
        let who = who.to_string();
        self.pending.push(Box::new(move |w| {
            let remote = w.hosts.get(&who).map_or_else(|| w.iphone(), Host::addr);
            for n in w.host_names() {
                let local = w[&n].addr();
                for obs in [
                    Observation::PodPeers { peers: vec![local, remote], owner: Some(remote) },
                    Observation::Ownership(false),
                    Observation::Source { local: false, kind: 2, remote: Some(remote) },
                    Observation::PeerPlaying { address: remote, playing: true },
                ] {
                    w.step_host(&n, Input::Observation(obs));
                }
            }
        }));
        self
    }
    pub fn iphone_owns_with_relay(&mut self, host: &str, streaming: bool) -> &mut Self {
        self.defer_host(host, move |w, h| {
            let (iphone, local) = (w.iphone(), w[h].addr());
            for obs in [
                Observation::PodPeers { peers: vec![iphone, local], owner: Some(iphone) },
                Observation::Ownership(false),
            ] {
                w.step_host(h, Input::Observation(obs));
            }
            let mut packet = setup::media_information(local, iphone, "iPhone", streaming);
            packet[4] = 0x11;
            let generation = w[h].daemon.connection().generation;
            w.step_host(h, Input::Accessory { generation, packet });
        })
    }
    pub fn inject(&mut self, bytes: &[u8]) -> &mut Self {
        let bytes = bytes.to_vec();
        self.pending.push(Box::new(move |w| {
            for n in w.host_names() {
                w.step_host(&n, Input::Advertisement(bytes.clone()));
            }
        }));
        self
    }
    pub fn set_keyring_locked(&mut self, host: &str, locked: bool) -> &mut Self {
        self.defer_host(host, move |w, h| {
            let _ = if locked { w.locked.insert(h.into()) } else { w.locked.remove(h) };
            w.step_host(h, Input::KeyringLocked(locked));
        })
    }
    pub fn resume(&mut self, host: &str) -> &mut Self {
        self.defer_host(host, |w, h| {
            w.net.delivered_beacons.retain(|(_, r), _| r != h);
            w.step_host(h, Input::Resume);
        })
    }
    pub fn set_offline(&mut self, host: &str, offline: bool) -> &mut Self {
        let (src, dst) = if offline {
            (&mut self.hosts, &mut self.offline)
        } else {
            (&mut self.offline, &mut self.hosts)
        };
        if let Some(h) = src.remove(host) {
            dst.insert(host.into(), h);
        }
        self.net.delivered_beacons.retain(|(s, r), _| s != host && r != host);
        self
    }
    pub fn restart(&mut self, host: &str) -> &mut Self {
        self.defer_host(host, Self::restart_host)
    }
    pub fn mic(&mut self, host: &str, clients: u32, muted: bool, tone_ms: u64) -> &mut Self {
        let h = host.to_string();
        self.mic_pending.push(Box::new(move |w| {
            w.step_host(&h, Input::Microphone { streaming: clients > 0, muted });
            w[&h].samples =
                if w[&h].daemon.microphone().capturing() { tone_ms.saturating_mul(64) } else { 0 };
        }));
        self
    }
    pub fn drop_letter(&mut self, host: &str, kind: &str, drop: bool) -> &mut Self {
        let key = (host.into(), kind.into());
        if drop {
            self.net.dropped_letters.insert(key);
            for (src, _, b) in &self.net.letters {
                if src == host && letter_kind(b) == Some(kind) {
                    self.net.blocked_frames.insert((host.into(), kind.into(), sha8(b)));
                }
            }
        } else {
            self.net.dropped_letters.remove(&key);
            self.net.blocked_frames.retain(|(h, k, _)| !(h == host && k == kind));
        }
        self
    }
    pub fn sent(&self, from: &str, to: &str, kind: &str) -> usize {
        let dst = self[to].addr();
        let n = self
            .net
            .letters
            .iter()
            .filter(|(s, d, b)| s == from && *d == dst && letter_kind(b) == Some(kind))
            .count();
        let p = self.net.beacon_proofs_sent.get(&(from.into(), dst)).copied().unwrap_or(0);
        n + if kind == "roster_confirmation" { p } else { 0 }
    }
    pub fn replay_letter(&mut self, host: &str, kind: &str) -> &mut Self {
        let found =
            self.net.letters.iter().find(|(f, _, b)| f == host && letter_kind(b) == Some(kind));
        if let Some((_, to, b)) = found.cloned() {
            for frame in radio::fragments(&b, self[host].addr(), to, [0xfe; 8]) {
                self.inject(&frame);
            }
        } else if kind == "roster_confirmation" {
            let pf = self.net.beacon_proof_frames.iter().find(|(f, _)| f == host).cloned();
            self.inject(&pf.expect("captured proof").1);
        } else {
            panic!("captured {kind} letter for {host}");
        }
        self
    }
    pub fn build_same_epoch_roster(&self, signer: &str, names: &[&str]) -> Fleet {
        let cur = self.saved[signer].clone();
        let members = names
            .iter()
            .map(|&n| {
                let a = self.hosts.get(n).or_else(|| self.offline.get(n)).expect("host").addr();
                RosterMember { address: a, label: n.into(), x25519_pk: Host::dev_key(a).public() }
            })
            .collect();
        let body = RosterBody { issued_at: UnixMs(cur.issued_at.0 + 1_000), members, ..cur.body };
        let (kp, dev) = (&self.saved_admin[signer].keypair, Host::dev_key(self[signer].addr()));
        Fleet::seal(&body, &cur.key, kp, &dev, cur.old_keys).expect("seal")
    }
    pub fn deliver_roster_sync(&mut self, from: &str, to: &str, f: &Fleet, id: [u8; 8]) {
        let letter = cppmsg::Letter::RosterSync { envelope: f.raw_envelope.clone() };
        let b = cppmsg::encode(from, &letter, None).unwrap();
        for frame in radio::fragments(&b, self[from].addr(), self[to].addr(), id) {
            self.inject(&frame);
        }
    }
    pub fn status(&self, host: &str) -> Value {
        self[host].daemon.status_value(self.clock())
    }
    pub fn val(&self, host: &str, path: &str) -> Value {
        path.split('.').fold(self.status(host), |v, k| v[k].clone())
    }
    pub fn str_at(&self, host: &str, path: &str) -> String {
        self.val(host, path).as_str().unwrap_or("").into()
    }
    pub fn fleet_str(&self, host: &str, key: &str) -> Option<String> {
        let s = self.str_at(host, &format!("fleet.{key}"));
        (!s.is_empty()).then_some(s)
    }
    pub fn phase(&self, host: &str) -> String {
        self.str_at(host, "fleet.phase")
    }
    pub fn phases(&self, hosts: &[&str]) -> Vec<String> {
        hosts.iter().map(|h| self.phase(h)).collect()
    }
    pub fn stage(&self, host: &str) -> String {
        self.str_at(host, "control_connection.stage")
    }
    pub fn holder(&self, host: &str) -> String {
        self.str_at(host, "audio_owner.holder")
    }
    pub fn enrolled(&self, host: &str) -> bool {
        self.val(host, "fleet.enrolled") == true
    }
    pub fn reval(&self, host: &str) -> bool {
        self.val(host, "fleet.revalidating") == true
    }
    pub fn hash(&self, host: &str) -> Option<[u8; 32]> {
        self.saved.get(host).map(Fleet::envelope_hash)
    }
    pub fn members(&self, host: &str) -> usize {
        self.saved.get(host).map_or(0, |f| f.members.len())
    }
    pub fn epoch(&self, host: &str) -> u32 {
        self.saved.get(host).map_or(0, |f| f.epoch)
    }
    pub fn roster_peers(&self, host: &str) -> Vec<String> {
        let v = self.val(host, "fleet.roster.peers");
        v.as_array().into_iter().flatten().filter_map(|x| x.as_str().map(str::to_string)).collect()
    }
    pub fn selected_accessory(&self, host: &str) -> Option<String> {
        let st = self.status(host);
        let a = st["accessories"].as_array()?.iter().find(|a| a["selected"] == true)?;
        a["address"].as_str().map(str::to_string)
    }
    pub fn seat_up(&self, host: &str) -> bool {
        let s = self.status(host);
        s["connected"] == true || s["bluez_connected"] == true
    }
    pub fn has_device(&self, host: &str, label: &str, discovered: bool) -> bool {
        let st = self.status(host);
        let mut devs = st["devices"].as_array().into_iter().flatten();
        devs.any(|d| d["label"] == label && (d["discovered"] == true) == discovered)
    }
    fn host_names(&self) -> Vec<String> {
        self.hosts.keys().cloned().collect()
    }
    fn step_host(&mut self, name: &str, input: Input) -> Option<String> {
        let clock = self.clock();
        let out = self[name].daemon.step(input, clock);
        self[name].effects.extend(out.effects);
        out.reply
    }
    fn push_audio_graph(&mut self, name: &str, card: &str, active: Option<&str>) {
        let def = self[name].default_sink.clone();
        self.step_host(name, Input::Audio(card_graph(self.pods(), card, active, &def)));
    }
    fn drain(&mut self) {
        for _ in 0..32 {
            let mut batch = Vec::new();
            for n in self.host_names() {
                batch.extend(
                    std::mem::take(&mut self[&n].effects).into_iter().map(|e| (n.clone(), e)),
                );
            }
            if batch.is_empty() {
                return;
            }
            for (name, effect) in batch {
                self.run_effect(&name, effect);
            }
        }
        panic!("effects did not settle");
    }
    fn set_players(&mut self, name: &str, ps: Vec<String>, playing: bool) {
        for service in ps {
            self.step_host(name, Input::Player { service, playing: Some(playing) });
        }
    }
    fn run_effect(&mut self, name: &str, effect: Effect) {
        match effect {
            Effect::OpenLink { generation } => self.run_open(name, generation),
            Effect::Send { to, bytes } => {
                let drop =
                    |k: &&str| self.net.dropped_letters.contains(&(name.into(), (*k).into()));
                if let Some(k) = letter_kind(&bytes).filter(drop) {
                    self.net.blocked_frames.insert((name.into(), k.into(), sha8(&bytes)));
                }
                self.net.letters.push((name.into(), to, bytes));
            }
            Effect::Advertise(b) if b.first() == Some(&beacon::VERSION) => {
                self.net.ads.push((name.into(), b.clone()));
                *self.net.beacon_tx.entry(name.into()).or_insert(0) += 1;
                let wire = self.observe_and_filter_beacon(name, b);
                self[name].active_beacon = Some((wire.clone(), self.mono));
                self.net.delivered_beacons.retain(|(s, _), _| s != name);
                self.deliver_beacon_rf(name, &wire);
            }
            Effect::AdvertiseControl(b) => {
                *self.net.control_tx.entry(name.into()).or_insert(0) += 1;
                self.deliver_ephemeral_adv(name, b);
            }
            Effect::Advertise(b) | Effect::AdvertiseSetup(b) => self.deliver_ephemeral_adv(name, b),
            Effect::ReleaseAir => {
                self[name].active_beacon = None;
                self.net.delivered_beacons.retain(|(s, _), _| s != name);
            }
            Effect::Restore(s) => self[name].restorations.extend(s),
            Effect::PausePlayers(ps) => self.set_players(name, ps, false),
            Effect::ResumePlayers(ps) => self.set_players(name, ps, true),
            Effect::SelectProfile { id, card, profile } => {
                self[name].selected_profile = Some(profile.clone());
                self.step_host(name, Input::ProfileResult { id, ok: true });
                self.push_audio_graph(name, &card, Some(&profile));
            }
            Effect::SetDefaultSink { name: sink } => {
                self[name].default_sink = sink;
                let active = self[name].selected_profile.clone();
                self.push_audio_graph(name, "bluez_card.pods", active.as_deref());
            }
            Effect::StartOutput { id, .. } => {
                self.step_host(name, Input::OutputStarted { id, ok: true });
                self.step_host(name, Input::Transport { accessory: self.pods(), active: true });
            }
            Effect::DeleteKeyringItem { id, item } => {
                let ok = !self.locked.contains(name);
                if ok && item == KeyringCleanup::AdminKey {
                    self.saved_admin.remove(name);
                }
                self.step_host(name, Input::KeyringItemDeleted { id, item, ok });
            }
            Effect::PersistRevocation { id, entry } => {
                let persist_ok = self.net.fail_revocation_persist.get_mut(name).is_none_or(|r| {
                    let ok = *r == 0;
                    *r = r.saturating_sub(1);
                    ok
                });
                if persist_ok {
                    let list = self.revocations.entry(name.into()).or_default();
                    keyring::upsert_revocation(list, *entry);
                }
                let clear_ok =
                    !self.locked.contains(name) && !self.net.fail_keyring_clear.contains(name);
                if clear_ok {
                    self.saved.remove(name);
                    self.saved_admin.remove(name);
                }
                self.step_host(name, Input::RevocationPersisted { id, ok: persist_ok && clear_ok });
            }
            Effect::WriteKeyring { id, fleet, admin } => {
                let ok = !self.locked.contains(name);
                let admin_persisted = ok && admin.is_some();
                if ok {
                    self.saved.insert(name.into(), *fleet);
                    if let Some(a) = admin {
                        self.saved_admin.insert(name.into(), *a);
                    }
                }
                let r =
                    Input::KeyringWriteResult { id, ok, admin_persisted, clear_legacy_v1: false };
                self.step_host(name, r);
            }
            Effect::WriteControl { generation, bytes, .. } => {
                self.answer_accessory(name, generation, &bytes)
            }
            Effect::Disconnect { accessory } => {
                let generation = self[name].daemon.connection().generation;
                self.step_host(name, Input::ControlSocket { up: false, generation });
                self.step_host(name, Input::Bluez(false));
                self.step_host(name, Input::LinkReleased { accessory, generation, ok: true });
            }
            Effect::ShowMicrophone { .. } | Effect::HideMicrophone => {
                self[name].mic_shown = matches!(effect, Effect::ShowMicrophone { .. });
            }
            Effect::StoreWatermark(b) => self[name].watermark = Some(b),
            Effect::StoreActivity(b) => self[name].activity = Some(b),
            _ => {}
        }
    }
    fn observe_and_filter_beacon(&mut self, sender: &str, bytes: Vec<u8>) -> Vec<u8> {
        let Some(fleet) = self.saved.get(sender).cloned() else { return bytes };
        let keys = fleet.keys();
        let Some(mut dec) = beacon::FleetBeacon::decode(&bytes, &keys, None, UnixMs(self.unix))
        else {
            return bytes;
        };
        if dec.proofs.is_empty() {
            return bytes;
        }
        for e in &dec.proofs {
            if let Some(m) = fleet.member_at(e.target_idx) {
                *self.net.beacon_proofs_sent.entry((sender.into(), m.address)).or_insert(0) += 1;
            }
        }
        self.net.beacon_proof_frames.push((sender.into(), bytes.clone()));
        if self.net.dropped_letters.contains(&(sender.into(), "roster_confirmation".into())) {
            self.net.dropped_fragments += dec.proofs.len();
            dec.proofs.clear();
            return dec.encode(&keys).unwrap_or(bytes);
        }
        bytes
    }
    fn deliver_ephemeral_adv(&mut self, name: &str, bytes: Vec<u8>) {
        self.net.ads.push((name.into(), bytes.clone()));
        if bytes.first() == Some(&route::VERSION) {
            if let Some(left) = self.net.dropped_routes.get_mut(name).filter(|l| **l > 0) {
                *left -= 1;
                self.net.dropped_fragments += 1;
                return;
            }
        }
        let is_v1 = bytes.first() == Some(&1) && bytes.len() > radio::HEADER;
        let bf = &self.net.blocked_frames;
        if is_v1 && bf.iter().any(|(h, _, hash)| h == name && hash == &bytes[23..31]) {
            self.net.dropped_fragments += 1;
            return;
        }
        let msg_id = is_v1.then(|| <[u8; 8]>::try_from(&bytes[13..21]).unwrap());
        for other in self.host_names().into_iter().filter(|o| o != name) {
            if !self.net.should_drop_rx(&other, msg_id) {
                self.step_host(&other, Input::Advertisement(bytes.clone()));
            }
        }
    }
    fn answer_accessory(&mut self, name: &str, generation: Generation, bytes: &[u8]) {
        const MIC_STOP: [u8; 12] = [0x04, 0, 0x04, 0, 0x58, 0, 0, 0, 0x02, 0, 0x03, 0x01];
        let ready = |hosts: &BTreeMap<String, Host>| -> Vec<_> {
            hosts
                .iter()
                .filter(|(_, h)| h.daemon.connection().stage() == Stage::Ready)
                .map(|(n, h)| (n.clone(), h.addr(), h.daemon.connection().generation))
                .collect()
        };
        if bytes == mic::start_command() {
            self[name].mic_starts += 1;
        } else if bytes == MIC_STOP {
            self[name].mic_stops += 1;
        } else if bytes == [4, 0, 4, 0, 9, 0, 6, 1, 0, 0, 0] {
            let mut src = vec![4, 0, 4, 0, 0x0e, 0];
            src.extend(rev_bytes(self[name].addr()));
            src.push(2);
            for (t, _, g) in ready(&self.hosts) {
                let own = vec![4, 0, 4, 0, 9, 0, 6, u8::from(t == name), 0, 0, 0];
                self.step_host(&t, Input::Accessory { generation: g, packet: own });
                self.step_host(&t, Input::Accessory { generation: g, packet: src.clone() });
            }
        } else if bytes.len() >= 12 && bytes.starts_with(&[4, 0, 4, 0, 0x10, 0]) {
            let dst = Address::new([bytes[11], bytes[10], bytes[9], bytes[8], bytes[7], bytes[6]]);
            if let Some((t, _, g)) =
                dst.and_then(|a| ready(&self.hosts).into_iter().find(|r| r.1 == a))
            {
                let mut rel = bytes.to_vec();
                rel[4] = 0x11;
                rel[6..12].copy_from_slice(&rev_bytes(self[name].addr()));
                self.step_host(&t, Input::Accessory { generation: g, packet: rel });
            }
        } else if let Some(kind) = setup::classify_outgoing(bytes) {
            let pkts: &[&[u8]] = match kind {
                Outgoing::Handshake => &[&[1, 0, 4, 0, 1]],
                Outgoing::Features => &[&[4, 0, 4, 0, 0x2b, 0, 1]],
                Outgoing::Notifications => &[
                    &[4, 0, 4, 0, 4, 0, 3, 4, 1, 80, 2, 1, 2, 1, 60, 1, 1, 8, 1, 40, 2, 1],
                    &[4, 0, 4, 0, 6, 0, 0, 2],
                ],
            };
            for &p in pkts {
                self.step_host(name, Input::Accessory { generation, packet: p.to_vec() });
            }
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
        if self.net.connect_faults.remove(name) {
            self.step_host(name, Input::LinkFailed { generation, busy: false });
        } else if self.case_open && !reconnect {
            let active = self[name].selected_profile.clone().unwrap_or_else(|| "off".into());
            self.push_audio_graph(name, "bluez_card.pods", Some(&active));
            self.step_host(name, Input::Bluez(true));
            self.step_host(name, Input::ControlSocket { up: true, generation });
        }
    }
    fn restart_host(&mut self, name: &str) {
        let Some(prev) = self.hosts.remove(name) else { return };
        self.net.delivered_beacons.retain(|(s, r), _| s != name && r != name);
        let mut next = Host::new(name, prev.addr(), self.pods());
        let revs = self.revocations.get(name).cloned().unwrap_or_default();
        next.daemon.restore_revocations(revs.clone());
        if let Some(fleet) = self.saved.get(name).cloned() {
            if keyring::fleet_is_revoked(&fleet, &Host::dev_key(prev.addr()), &revs) {
                if !self.locked.contains(name) {
                    self.saved.remove(name);
                    self.saved_admin.remove(name);
                }
            } else {
                let adm =
                    self.saved_admin.get(name).filter(|s| s.keypair.public() == fleet.admin_pk);
                next.daemon.restore_saved_fleet(fleet, adm.cloned());
            }
        }
        if let Some(w) = &prev.watermark {
            next.daemon.import_roster_watermark(w);
        }
        if let Some(a) = &prev.activity {
            next.daemon.restore_activity_preference(a);
        }
        if self.locked.contains(name) {
            next.daemon.step(Input::KeyringLocked(true), self.clock());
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
    let profiles =
        ["off", "a2dp-sink-aac", "a2dp-sink-sbc_xq", "headset-head-unit-msbc"].map(str::to_string);
    let c = Card {
        name: card.into(),
        address: Some(pods),
        active: active.map(str::to_string),
        profiles: profiles.to_vec(),
    };
    Graph { default_sink: def.into(), sinks, streams: Vec::new(), cards: vec![c] }
}
fn letter_kind(bytes: &[u8]) -> Option<&'static str> {
    (bytes.first() == Some(&cppmsg::WIRE_V2))
        .then(|| {
            ",join_request,invite,ready,offer,response,grant,saved,commit,done,dismiss,\
             cancel,code_rejected,roster_sync,roster_ack,,revoked,roster_challenge,\
             roster_confirmation"
                .split(',')
                .nth(*bytes.get(1)? as usize)
                .filter(|s| !s.is_empty())
        })
        .flatten()
}
