use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use dbus::arg::{RefArg, Variant};

use crate::audio::mic::{MicConsumer, MicPath};
use crate::fleet::members::{AccessoryKeys, Fleet};
use crate::panel::ipc::{Command, FleetCommand};
use crate::pods::lifecycle::{Profiles, RequestId};
use crate::retry::{Delay, Limit, Policy, Requests, State as TaskState, Task};
use crate::step::{Effect, Input, TransportReply};
use crate::types::{Address, Clock, Generation, MonoMs};
use crate::Daemon;

use super::bluez::{self, Bus, CallResult, Device, Notice};
use super::control::{Attach, ControlLink};
use super::keyring::{self, KeyringCleared, KeyringStoredFleet, Load};
use super::os::{self, Wake, Worker};
use super::pipewire::{self, Op};
use super::players;

const ADVERTISEMENT: &str = "/org/fleetpods/advertisement";
const ADV_MIN_MS: u32 = 100;
const ADV_MAX_MS: u32 = 150;
const SCAN_CHECK: Duration = Duration::from_secs(30);
const UPDATE_SETTLE: Duration = Duration::from_secs(1);
const TX_POWER_SETTLE: Duration = Duration::from_secs(5);
const ADVERTISEMENT_POLICY: Policy = Policy {
    delay: Delay::Staged(&[5_000, 10_000, 20_000, 40_000]),
    limit: Limit::Attempts(5),
    request_timeout_ms: None,
    confirmation_timeout_ms: None,
};
const ADVERTISEMENT_XML: &str = "<node>\
<interface name=\"org.freedesktop.DBus.ObjectManager\"><method name=\"GetManagedObjects\"><arg type=\"a{oa{sa{sv}}}\" direction=\"out\"/></method></interface>\
<interface name=\"org.bluez.LEAdvertisement1\"><method name=\"Release\"/>\
<property name=\"Type\" type=\"s\" access=\"read\"/><property name=\"SecondaryChannel\" type=\"s\" access=\"read\"/>\
<property name=\"MinInterval\" type=\"u\" access=\"read\"/><property name=\"MaxInterval\" type=\"u\" access=\"read\"/>\
<property name=\"ServiceUUIDs\" type=\"as\" access=\"read\"/><property name=\"ServiceData\" type=\"a{sv}\" access=\"read\"/></interface>\
<interface name=\"org.freedesktop.DBus.Properties\">\
<method name=\"Get\"><arg name=\"interface\" type=\"s\" direction=\"in\"/><arg name=\"name\" type=\"s\" direction=\"in\"/><arg name=\"value\" type=\"v\" direction=\"out\"/></method>\
<method name=\"Set\"><arg name=\"interface\" type=\"s\" direction=\"in\"/><arg name=\"name\" type=\"s\" direction=\"in\"/><arg name=\"value\" type=\"v\" direction=\"in\"/></method>\
<method name=\"GetAll\"><arg name=\"interface\" type=\"s\" direction=\"in\"/><arg name=\"properties\" type=\"a{sv}\" direction=\"out\"/></method></interface></node>";

enum Job {
    Open { generation: Generation },
    Write { address: Address, bytes: Vec<u8> },
    ConnectTransport { address: Address, id: RequestId },
    ConnectHandsfree { address: Address, id: RequestId },
    RestartOutput { id: u64, address: Address },
    Disconnect { address: Address },
    Remove { address: Address },
    Advertise(Vec<u8>),
    ReleaseAir,
    Listen,
    StopListen,
    Follow,
    Select { address: Option<Address> },
}

enum SecretJob {
    ResetFleet(Sender<Result<KeyringCleared, String>>),
    ReplaceFleet { fleet: Fleet, reply: Sender<Result<KeyringStoredFleet, String>> },
    Fleet(Fleet),
    Item { name: String, bytes: Vec<u8> },
    Reload,
    Stop,
}

pub struct Session {
    daemon: Daemon,
    radio: Option<Worker<Job>>,
    reports: Receiver<Input>,
    reports_wake: Option<Wake>,
    reports_thread: Option<JoinHandle<()>>,
    audio: Option<pipewire::Handle>,
    players: Option<players::Handle>,
    secrets: Option<Sender<SecretJob>>,
    secret_thread: Option<JoinHandle<()>>,
    warned: bool,
    watermark: Option<PathBuf>,
    mic_path: Arc<MicPath>,
    mic_consumer: Option<MicConsumer>,
    mic_source: Option<super::micsource::Running>,
    mic_picture: Option<(bool, bool)>,
    keyring_retry_at: Option<MonoMs>,
}

impl Session {
    fn shell(mut daemon: Daemon, reports: Receiver<Input>) -> Self {
        let mic_path = Arc::clone(&daemon.mic_path);
        let mic_consumer = daemon.mic_ring.consumer.take();
        Self {
            daemon,
            radio: None,
            reports,
            reports_wake: None,
            reports_thread: None,
            audio: None,
            players: None,
            secrets: None,
            secret_thread: None,
            warned: false,
            watermark: None,
            mic_path,
            mic_consumer,
            mic_source: None,
            mic_picture: None,
            keyring_retry_at: None,
        }
    }
    pub fn start(name: impl Into<String>) -> Self {
        let (reports_tx, reports_rx, reports_wake, reports_thread) = waking_reports();
        let configured = configured_accessory();
        let r_tx = reports_tx.clone();
        let radio = Worker::spawn("fleetpods-bluez", move |jobs, wake| {
            worker(jobs, r_tx, configured, wake)
        });
        let audio = pipewire::spawn(reports_tx.clone());
        let players = players::spawn(reports_tx.clone());
        let (secrets, secret_thread) = spawn_secrets(reports_tx);
        let mut daemon = Daemon::new(name);
        daemon.apple_labels = crate::devices::load();
        match keyring::load() {
            Ok(Load::Open(fleet)) => daemon.restore_fleet(fleet),
            Ok(Load::Missing) => {}
            other => {
                if let Err(err) = other {
                    eprintln!("fleetpodsd: keyring unavailable; retrying: {err}");
                }
                daemon.keyring_locked = true;
                daemon.membership.store = crate::fleet::members::Store::Unavailable;
            }
        }
        if let Some(keys) = load_accessory_keys() {
            daemon.membership.accessory_keys.extend(keys);
        }
        let mut s = Self::shell(daemon, reports_rx);
        (
            s.radio,
            s.reports_wake,
            s.reports_thread,
            s.audio,
            s.players,
            s.secrets,
            s.secret_thread,
        ) = (radio, reports_wake, reports_thread, audio, players, secrets, secret_thread);
        s
    }
    pub fn use_roster_file(&mut self, path: &Path) {
        self.watermark = Some(path.to_path_buf());
        if let Ok(b) = fs::read(path) {
            self.daemon.import_roster_watermark(&b);
        }
        if let Ok(b) = fs::read(path.with_file_name("activity.preference")) {
            self.daemon.activity_preference.restore(&b);
        }
    }
    fn step_and_perform(&mut self, input: Input, now: Clock) -> Option<String> {
        let out = self.daemon.step(input, now);
        self.perform(&out.effects);
        out.reply
    }
    pub fn command(&mut self, command: Command, now: Clock) -> Option<String> {
        match command {
            Command::FleetReset => Some(self.reset_fleet(now)),
            Command::Fleet(Ok(FleetCommand::Remove { address })) => {
                Some(self.remove_fleet_member(address, now))
            }
            Command::Fleet(Ok(FleetCommand::LeaveInvitation { id })) => {
                let save = match self.daemon.take_invitation(id) {
                    Ok(save) => save,
                    Err(e) => return Some(e.into()),
                };
                let res = self.reset_fleet(now);
                (self.daemon.enrollment, self.daemon.offer, self.daemon.pake) = save;
                Some(if res.starts_with("error:") { res } else { "ok\n".into() })
            }
            Command::Fleet(Ok(FleetCommand::Join { address, name, leave: true })) => {
                if let Err(e) = self.daemon.check_rejoin(address) {
                    return Some(e.into());
                }
                let res = self.reset_fleet(now);
                if res.starts_with("error:") {
                    return Some(res);
                }
                let cmd = Command::Fleet(Ok(FleetCommand::Join { address, name, leave: false }));
                self.step_and_perform(Input::Command(cmd), now)
            }
            other => {
                let reply = self.step_and_perform(Input::Command(other), now);
                self.observe_microphone(now);
                reply
            }
        }
    }
    fn secret_rpc<T>(
        &self,
        make: impl FnOnce(Sender<Result<T, String>>) -> SecretJob,
        action: &str,
        fail: &str,
    ) -> Result<T, String> {
        let (reply, done) = mpsc::channel();
        let unavail = || format!("error: keyring worker unavailable; {action}\n");
        self.secrets.as_ref().ok_or_else(unavail)?.send(make(reply)).map_err(|_| unavail())?;
        match done.recv() {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(format!("error: {fail}: {e}\n")),
            Err(_) => Err(format!("error: keyring worker stopped during {fail}\n")),
        }
    }
    fn reset_fleet(&mut self, now: Clock) -> String {
        let cleared = match self.secret_rpc(
            SecretJob::ResetFleet,
            "fleet was not reset",
            "fleet reset failed",
        ) {
            Ok(c) => c,
            Err(e) => return e,
        };
        self.daemon.reset_fleet(cleared);
        self.keyring_retry_at = None;
        self.radio(Job::ReleaseAir);
        self.drain_prior_keyring_reports(now);
        self.step_and_perform(Input::Tick, now);
        "Fleet reset on this machine. AirPods pairing preserved.\n".into()
    }
    fn remove_fleet_member(&mut self, address: Address, now: Clock) -> String {
        let fleet = match self.daemon.fleet_without(address) {
            Ok(Some(f)) => f,
            Ok(None) => return "Device is not a member of this machine's fleet.\n".into(),
            Err(e) => return format!("error: {e}\n"),
        };
        let stored = match self.secret_rpc(
            |reply| SecretJob::ReplaceFleet { fleet, reply },
            "member was not removed",
            "fleet member removal failed",
        ) {
            Ok(s) => s,
            Err(e) => return e,
        };
        self.daemon.remove_fleet_member(address, stored);
        self.drain_prior_keyring_reports(now);
        self.step_and_perform(Input::Tick, now);
        format!(
            "Removed {} from this machine's fleet. AirPods pairing preserved.\n",
            address.display()
        )
    }
    fn drain_prior_keyring_reports(&mut self, now: Clock) {
        for input in self.reports.try_iter().collect::<Vec<_>>() {
            match input {
                Input::KeyringStored | Input::KeyringFailed => {}
                Input::KeyringUnlocked { keys: Some(keys), .. }
                    if self.daemon.membership.accessory_keys.is_empty() =>
                {
                    self.daemon.membership.accessory_keys.extend(keys);
                }
                Input::KeyringUnlocked { .. } => {}
                other => {
                    self.step_and_perform(other, now);
                }
            }
        }
    }
    pub fn wake_fd(&self) -> Option<std::os::fd::RawFd> {
        self.reports_wake.as_ref().map(Wake::raw)
    }
    pub fn poll(&mut self, now: Clock) {
        if let Some(wake) = &self.reports_wake {
            wake.drain();
        }
        while let Ok(input) = self.reports.try_recv() {
            self.step_and_perform(input, now);
        }
        self.step_and_perform(Input::Tick, now);
        self.observe_microphone(now);
        if !self.daemon.keyring_locked {
            self.keyring_retry_at = None;
        } else if self.keyring_retry_at.is_none_or(|at| now.mono.saturating_since(at) >= 5_000) {
            self.keyring_retry_at = Some(now.mono);
            self.secret(SecretJob::Reload);
        }
    }
    fn observe_microphone(&mut self, now: Clock) {
        let pic = (
            self.mic_path.streaming.load(Ordering::Relaxed),
            self.mic_path.muted.load(Ordering::Relaxed),
        );
        if self.mic_picture != Some(pic) {
            self.mic_picture = Some(pic);
            self.step_and_perform(Input::Microphone { streaming: pic.0, muted: pic.1 }, now);
        }
    }
    pub fn status(&self, now: Clock) -> String {
        self.daemon.status_line(now)
    }
    pub fn shutdown(&mut self) {
        self.park_microphone();
        if let Some(r) = &self.radio {
            r.signal_stop();
        }
        if let Some(a) = &mut self.audio {
            a.stop();
        }
        if let Some(p) = &mut self.players {
            p.stop();
        }
        if let Some(s) = self.secrets.take() {
            let _ = s.send(SecretJob::Stop);
        }
        if let Some(r) = &mut self.radio {
            r.stop();
        }
        for t in [self.secret_thread.take(), self.reports_thread.take()].into_iter().flatten() {
            let _ = t.join();
        }
    }
    fn perform(&mut self, effects: &[Effect]) {
        let mut ops = Vec::new();
        let send_players = |p: &Option<players::Handle>, verb: &'static str, names: &[String]| {
            if let (Some(p), false) = (p, names.is_empty()) {
                p.send((verb, names.to_vec()));
            }
        };
        for effect in effects {
            match effect {
                Effect::MuteStreams(s) => ops.extend(s.iter().copied().map(Op::Mute)),
                Effect::SetDefaultSink { name } => ops.push(Op::Default(name.clone())),
                Effect::StartOutput { id, name } => {
                    ops.push(Op::StartOutput { id: *id, name: name.clone() })
                }
                Effect::MoveStreams(m) => {
                    ops.extend(
                        m.streams.iter().map(|&stream| Op::Move { sink: m.sink.clone(), stream }),
                    );
                }
                Effect::Restore(s) => ops.extend(s.iter().cloned().map(Op::Restore)),
                Effect::RecheckAudio => ops.push(Op::RecheckAudio),
                Effect::SelectProfile { id, card, profile } => {
                    ops.push(Op::Profile { id: *id, card: card.clone(), name: profile.clone() })
                }
                Effect::SuspendOutput { name } => ops.push(Op::Suspend(name.clone())),
                Effect::RestartOutput { id, card: Some((card, profile)), .. }
                    if self.audio.is_some() =>
                {
                    ops.push(Op::Refresh {
                        card: card.clone(),
                        name: profile.clone(),
                        restart: *id,
                    });
                }
                other => {
                    self.flush_audio(&mut ops);
                    match other {
                        Effect::OpenLink { generation } => {
                            self.radio(Job::Open { generation: *generation })
                        }
                        Effect::SelectAccessory { accessory } => {
                            store_configured_accessory(*accessory);
                            self.radio(Job::Select { address: *accessory });
                        }
                        Effect::FollowLink => self.radio(Job::Follow),
                        Effect::ShowMicrophone { address, rate, description } => {
                            self.park_microphone();
                            if let Some(consumer) = self.mic_consumer.take() {
                                match super::micsource::Running::start(
                                    Arc::clone(&self.mic_path),
                                    consumer,
                                    *address,
                                    *rate,
                                    description.clone(),
                                ) {
                                    Ok(r) => self.mic_source = Some(r),
                                    Err(c) => self.mic_consumer = Some(c),
                                }
                            }
                            ops.push(Op::DefaultSource(crate::audio::mic::SOURCE_NAME.into()));
                        }
                        Effect::HideMicrophone => self.park_microphone(),
                        Effect::WriteControl { accessory, bytes, .. } => {
                            self.radio(Job::Write { address: *accessory, bytes: bytes.clone() })
                        }
                        Effect::ConnectTransport { accessory, id } => {
                            self.radio(Job::ConnectTransport { address: *accessory, id: *id })
                        }
                        Effect::ConnectHandsfree { accessory, id } => {
                            self.radio(Job::ConnectHandsfree { address: *accessory, id: *id })
                        }
                        Effect::RestartOutput { id, accessory, .. } => {
                            self.radio(Job::RestartOutput { id: *id, address: *accessory })
                        }
                        Effect::PausePlayers(n) => send_players(&self.players, "Pause", n),
                        Effect::ResumePlayers(n) => send_players(&self.players, "Play", n),
                        Effect::Disconnect { accessory } => {
                            self.radio(Job::Disconnect { address: *accessory })
                        }
                        Effect::RemoveDevice { accessory } => {
                            self.radio(Job::Remove { address: *accessory })
                        }
                        Effect::WriteSecret { name, bytes } => {
                            self.secret(SecretJob::Item {
                                name: name.clone(),
                                bytes: bytes.clone(),
                            });
                        }
                        Effect::WriteKeyring(fleet) => self.secret(SecretJob::Fleet(fleet.clone())),
                        Effect::Advertise(bytes) => self.radio(Job::Advertise(bytes.clone())),
                        Effect::ReleaseAir => self.radio(Job::ReleaseAir),
                        Effect::Listen => self.radio(Job::Listen),
                        Effect::StopListen => self.radio(Job::StopListen),
                        Effect::StoreWatermark(b) => {
                            if let Some(p) = &self.watermark {
                                store_state(p, b);
                            }
                        }
                        Effect::StoreActivity(b) => {
                            if let Some(p) = &self.watermark {
                                store_state(&p.with_file_name("activity.preference"), b);
                            }
                        }
                        Effect::StoreDevices(labels) => {
                            if let Err(err) = crate::devices::store(labels) {
                                eprintln!("fleetpodsd: could not save device names: {err}");
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        self.flush_audio(&mut ops);
    }
    fn park_microphone(&mut self) {
        if let Some(consumer) = self.mic_source.take().and_then(|r| r.stop()) {
            self.mic_consumer = Some(consumer);
        }
        self.mic_path.streaming.store(false, Ordering::Relaxed);
        self.mic_path.muted.store(false, Ordering::Relaxed);
        self.mic_path.format_ok.store(false, Ordering::Relaxed);
        self.mic_picture = Some((false, false));
    }
    fn flush_audio(&mut self, ops: &mut Vec<Op>) {
        if ops.is_empty() {
            return;
        }
        match &self.audio {
            Some(audio) => audio.send(std::mem::take(ops)),
            None => {
                ops.clear();
                if !std::mem::replace(&mut self.warned, true) {
                    eprintln!("fleetpodsd: PipeWire is not attached");
                }
            }
        }
    }
    fn radio(&mut self, job: Job) {
        if let Some(r) = &self.radio {
            r.send(job);
        }
    }
    fn secret(&mut self, job: SecretJob) {
        if let Some(s) = &self.secrets {
            let _ = s.send(job);
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn store_state(path: &Path, bytes: &[u8]) {
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("tmp");
    let Ok(mut file) = fs::File::create(&tmp) else { return };
    if file.write_all(bytes).is_err() {
        return;
    }
    let _ = file.sync_all();
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    let _ = fs::rename(&tmp, path);
}

fn load_accessory_keys() -> Option<BTreeMap<Address, AccessoryKeys>> {
    if let Some(map) = keyring::load_secret(keyring::KEYS_ITEM)
        .ok()
        .flatten()
        .and_then(|b| keyring::decode_keys(&b))
        .filter(|m| !m.is_empty())
    {
        return Some(map);
    }
    let address = configured_accessory()?;
    let irk = keyring::load_secret(keyring::IRK_ITEM).ok().flatten()?;
    let enc = keyring::load_secret(keyring::ENC_ITEM).ok().flatten()?;
    Some(BTreeMap::from([(
        address,
        AccessoryKeys {
            irk: irk.as_slice().try_into().ok()?,
            encryption: enc.as_slice().try_into().ok()?,
        },
    )]))
}

enum CallKind {
    ScanFilter { transport: Option<&'static str> },
    StartDiscovery,
    StopDiscovery,
    Disconnect { address: Address, generation: Generation },
    Profile { id: RequestId },
    Handsfree { id: RequestId },
    Advertise { id: RequestId },
    Unadvertise { id: RequestId },
    Remove,
    RestartDisconnect { id: u64, address: Address },
    RestartConnect { id: u64 },
}

struct PendingCall {
    serial: u32,
    kind: CallKind,
    sent: Instant,
}

fn waking_reports() -> (Sender<Input>, Receiver<Input>, Option<Wake>, Option<JoinHandle<()>>) {
    if let Ok((wake, relay_wake)) = Wake::pair() {
        let ((raw_tx, raw_rx), (tx, rx)) = (mpsc::channel(), mpsc::channel());
        if let Ok(t) = thread::Builder::new().name("fleetpods-reports".into()).spawn(move || {
            while let Ok(input) = raw_rx.recv() {
                if tx.send(input).is_err() {
                    break;
                }
                relay_wake.poke();
            }
        }) {
            return (raw_tx, rx, Some(wake), Some(t));
        }
    }
    let (tx, rx) = mpsc::channel();
    (tx, rx, None, None)
}

fn spawn_secrets(reports: Sender<Input>) -> (Option<Sender<SecretJob>>, Option<JoinHandle<()>>) {
    let (tx, rx) = mpsc::channel();
    let thread = thread::Builder::new()
        .name("fleetpods-keyring".into())
        .spawn(move || {
            while let Ok(job) = rx.recv() {
                match job {
                    SecretJob::Stop => break,
                    SecretJob::ResetFleet(r) => {
                        let _ = r.send(keyring::clear_fleet());
                    }
                    SecretJob::ReplaceFleet { fleet, reply } => {
                        let _ = reply.send(keyring::store(&fleet));
                    }
                    SecretJob::Fleet(fleet) => {
                        let input = match keyring::store(&fleet) {
                            Ok(_) => Input::KeyringStored,
                            Err(err) => {
                                eprintln!("fleetpodsd: could not store the fleet: {err}");
                                Input::KeyringFailed
                            }
                        };
                        let _ = reports.send(input);
                    }
                    SecretJob::Item { name, bytes } => {
                        if let Err(err) = keyring::store_secret(&name, &bytes) {
                            eprintln!("fleetpodsd: could not store {name}: {err}");
                        }
                    }
                    SecretJob::Reload => {
                        let fleet = match keyring::load() {
                            Ok(Load::Open(f)) => Some(f),
                            Ok(Load::Missing) => None,
                            Ok(Load::Locked) | Err(_) => continue,
                        };
                        let _ = reports
                            .send(Input::KeyringUnlocked { fleet, keys: load_accessory_keys() });
                    }
                }
            }
        })
        .ok();
    (thread.is_some().then_some(tx), thread)
}

fn worker(
    jobs: Receiver<Option<Job>>,
    reports: Sender<Input>,
    mut configured: Option<Address>,
    wake: Wake,
) {
    let bus = match bluez::open_bus(dbus::channel::BusType::System) {
        Ok(connection) => Bus { connection },
        Err(err) => {
            eprintln!("fleetpodsd: bluetooth is unavailable: {err}");
            while matches!(jobs.recv(), Ok(Some(_))) {}
            return;
        }
    };
    let _ = bus.listen();
    let mut live = Live::default();
    let (mut bluez_owner, mut login1_owner) =
        (bus.name_owner("org.bluez"), bus.name_owner("org.freedesktop.login1"));
    if let Ok(inv) = bus.inventory() {
        remember_inventory(&reports, configured, &mut live, inv);
        sync(&reports, configured, &mut live);
    }
    loop {
        let timeout = poll_timeout(&live, Instant::now());
        let polled_socket = live.link.identity();
        let (dbus_ready, socket_ready) = wait(&wake, &bus, &live.link, timeout);
        let now = Instant::now();
        for call in std::mem::take(&mut live.calls) {
            if call.sent.elapsed() < Duration::from_secs(25) {
                live.calls.push(call);
            } else {
                fail_call(call.kind, true, &reports, &mut live, now);
            }
        }
        if matches!(
            live.link.state,
            crate::linux::control::LinkState::Connecting { since, .. }
                if since.elapsed() >= crate::linux::control::CONNECT_DEADLINE
        ) {
            drop_socket(&mut live, &reports);
            let _ = reports.send(Input::LinkFailed { generation: live.generation, busy: false });
        }
        let mut stop = false;
        while let Ok(item) = jobs.try_recv() {
            match item {
                Some(job) => handle_job(&bus, &reports, &mut configured, &mut live, job),
                None => {
                    release_air(&bus, &mut live);
                    stop = true;
                    break;
                }
            }
        }
        if stop {
            break;
        }
        if dbus_ready {
            if bus.connection.channel().read_write(Some(Duration::ZERO)).is_err() {
                eprintln!("fleetpodsd: bluetooth bus closed");
                release_air(&bus, &mut live);
                break;
            }
            while let Some(msg) = bus.pop() {
                let iface = msg.interface().map(|v| v.to_string()).unwrap_or_default();
                let member = msg.member().map(|v| v.to_string()).unwrap_or_default();
                let Some(verified) = bluez::VerifiedMessage::verify(
                    msg,
                    bluez_owner.as_deref(),
                    login1_owner.as_deref(),
                    |serial| live.calls.iter().any(|c| c.serial == serial),
                ) else {
                    eprintln!("fleetpodsd: ignored untrusted bus message ({iface}.{member})");
                    continue;
                };
                if iface == "org.freedesktop.DBus" && member == "NameOwnerChanged" {
                    bluez_owner = bus.name_owner("org.bluez");
                    login1_owner = bus.name_owner("org.freedesktop.login1");
                }
                if serve_advertisement(&bus, &mut live, verified.message()) {
                    continue;
                }
                if let Some(notice) = bluez::interpret(verified) {
                    on_notice(&bus, &reports, configured, &mut live, notice);
                }
            }
        }
        if socket_ready && polled_socket == live.link.identity() {
            if live.link.connecting() {
                match live.link.finish_connect() {
                    Ok(false) => {}
                    Ok(true) => {
                        announce_socket(&mut live, &reports);
                        let _ = read_socket(&mut live, &reports);
                    }
                    Err(_) => {
                        drop_socket(&mut live, &reports);
                        let _ = reports
                            .send(Input::LinkFailed { generation: live.generation, busy: false });
                    }
                }
            } else {
                let _ = read_socket(&mut live, &reports);
            }
        }
        report_profiles(&reports, &mut live);
        if live.bluez_back_pending {
            bluez_returned(&reports, configured, &mut live, bus.inventory().ok());
        }
        observe_foreign_pairing_devices(&mut live, configured, Instant::now());
        if live.air.want_scan {
            verify_scan(&bus, &mut live);
            ensure_scan(&bus, &mut live);
        }
        service_advertisement(&bus, &mut live);
    }
    live.link.close();
}

#[derive(Default)]
struct Live {
    link: ControlLink,
    devices: Vec<Device>,
    adapters: HashMap<String, Address>,
    paths: HashMap<Address, String>,
    adapter: Option<Address>,
    accessory: Option<Address>,
    bonded: Option<(Address, bool)>,
    name: String,
    connected: Option<bool>,
    held: Option<Address>,
    generation: Generation,
    socket_for: Option<Generation>,
    calls: Vec<PendingCall>,
    adapter_path: Option<String>,
    defer_attach: bool,
    restoring_bluez: bool,
    bluez_back_pending: bool,
    reported_profiles: Option<Profiles>,
    air: Air,
    known_reported: HashMap<Address, (String, bool)>,
}

impl Live {
    fn has_call(&self, f: impl Fn(&CallKind) -> bool) -> bool {
        self.calls.iter().any(|c| f(&c.kind))
    }
    fn push_call(&mut self, serial: u32, kind: CallKind) {
        self.calls.push(PendingCall { serial, kind, sent: Instant::now() });
    }
    fn has_adv_call(&self) -> bool {
        self.has_call(|k| matches!(k, CallKind::Advertise { .. } | CallKind::Unadvertise { .. }))
    }
    fn has_scan_call(&self) -> bool {
        self.has_call(|k| {
            matches!(
                k,
                CallKind::StartDiscovery | CallKind::StopDiscovery | CallKind::ScanFilter { .. }
            )
        })
    }
    fn profile_busy(&self, include_handsfree: bool) -> bool {
        self.has_call(|k| {
            matches!(
                k,
                CallKind::Profile { .. }
                    | CallKind::RestartDisconnect { .. }
                    | CallKind::RestartConnect { .. }
            ) || (include_handsfree && matches!(k, CallKind::Handsfree { .. }))
        })
    }
}

fn report_profiles(reports: &Sender<Input>, live: &mut Live) {
    let Some(address) = live.accessory else {
        live.reported_profiles = None;
        return;
    };
    let dev = live.devices.iter().find(|d| d.address == address);
    let profiles = Profiles {
        accessory: address,
        connected: live.connected == Some(true) && live.held == Some(address),
        services_resolved: dev.is_some_and(|d| d.connected && d.services_resolved),
        handsfree: dev.is_some_and(|d| d.handsfree),
        busy: live.profile_busy(true),
    };
    if live.reported_profiles != Some(profiles) {
        live.reported_profiles = Some(profiles);
        let _ = reports.send(Input::BluetoothProfiles(profiles));
    }
}

fn connect_profile(
    bus: &Bus,
    reports: &Sender<Input>,
    live: &mut Live,
    address: Address,
    id: RequestId,
    handsfree: bool,
) {
    let failure = if id.generation != live.generation || live.held != Some(address) {
        Some(TransportReply::Failed)
    } else if live.profile_busy(handsfree) {
        Some(TransportReply::Busy)
    } else {
        let (uuid, kind) = if handsfree {
            (bluez::HANDSFREE, CallKind::Handsfree { id })
        } else {
            (bluez::A2DP_SINK, CallKind::Profile { id })
        };
        device_call(bus, live, address, "ConnectProfile", Some(uuid), kind)
            .is_err()
            .then_some(TransportReply::Failed)
    };
    if let Some(reply) = failure {
        let _ = reports.send(if handsfree {
            Input::HandsfreeReply { id, ok: false }
        } else {
            Input::TransportReply { id, reply }
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AdvertisementAction {
    Register(RequestId),
    Update,
    Unregister(RequestId),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ClockOrigin(Instant);
impl Default for ClockOrigin {
    fn default() -> Self {
        Self(Instant::now())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct AdvTask(Task);
impl Default for AdvTask {
    fn default() -> Self {
        Self(Task::new(ADVERTISEMENT_POLICY))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Air {
    pub current: Vec<u8>,
    pub registered: bool,
    pub pending_update: bool,
    pub updated_at: Option<Instant>,
    pub tx_power_reported: bool,
    pub wanted: bool,
    want_scan: bool,
    scanned: bool,
    scan_checked_at: Option<Instant>,
    scan_retry_at: Option<Instant>,
    pairing_until: Option<Instant>,
    pairing_prepare_at: Option<Instant>,
    foreign_pairing: BTreeSet<Address>,
    foreign_pairing_until: Option<Instant>,
    advertisement: AdvTask,
    removal: Option<Task>,
    requests: Requests,
    clock_origin: ClockOrigin,
    scan_transport: Option<&'static str>,
}

#[cfg(feature = "formal")]
pub mod formal_air {
    pub use super::{AdvertisementAction as Action, Air};
}

impl Air {
    fn pairing_paused(&self, now: Instant) -> bool {
        self.pairing_until.is_some_and(|u| now < u)
            || self.foreign_pairing_until.is_some_and(|u| now < u)
    }
    fn observe_foreign_pairing(
        &mut self,
        address: Address,
        connected: bool,
        bonded: bool,
        now: Instant,
    ) {
        if bonded {
            if self.foreign_pairing.remove(&address) {
                self.foreign_pairing_until = Some(now + Duration::from_secs(5));
            }
        } else if connected {
            self.foreign_pairing.insert(address);
            self.foreign_pairing_until = Some(now + Duration::from_secs(15));
        } else if self.foreign_pairing.remove(&address) && self.foreign_pairing.is_empty() {
            self.foreign_pairing_until = Some(now + Duration::from_secs(10));
        }
    }
    pub fn instant(&self, now: MonoMs) -> Instant {
        self.clock_origin.0 + Duration::from_millis(now.0)
    }
    pub fn budget(&self) -> u32 {
        self.advertisement.0.budget().0
    }
    pub fn reset_advertisement(&mut self) {
        self.advertisement.0.reset();
        self.tx_power_reported = false;
    }
    fn monotonic(&self, now: Instant) -> MonoMs {
        MonoMs(now.saturating_duration_since(self.clock_origin.0).as_millis() as u64)
    }
    pub fn request_advertisement(&mut self, bytes: Vec<u8>) {
        if !self.wanted {
            self.advertisement.0.reset();
        }
        if self.registered
            && self.removal.as_ref().is_some_and(|t| matches!(t.state(), TaskState::Idle))
        {
            self.removal = None;
        }
        if self.current != bytes {
            self.pending_update = true;
        }
        (self.current, self.wanted) = (bytes, true);
    }
    pub fn note_refresh_settled(&mut self) {
        (self.tx_power_reported, self.updated_at) = (true, None);
    }
    fn updates_settle_at(&self, now: Instant) -> Option<Instant> {
        let settle = if self.tx_power_reported { TX_POWER_SETTLE } else { UPDATE_SETTLE };
        self.updated_at.map(|at| at + settle).filter(|u| now < *u)
    }
    pub fn release_advertisement(&mut self) {
        (self.wanted, self.pending_update) = (false, false);
        self.advertisement.0.reset();
    }
    pub fn advance_advertisement(
        &mut self,
        now: Instant,
        in_flight: bool,
    ) -> Option<AdvertisementAction> {
        if in_flight {
            return None;
        }
        if (!self.wanted || self.pairing_paused(now)) && self.registered {
            self.retire_advertisement();
        }
        if self.removal.is_some() {
            if self.updates_settle_at(now).is_some() {
                return None;
            }
            let at = self.monotonic(now);
            return self
                .removal
                .as_mut()?
                .launch(&mut self.requests, Generation(0), at)
                .map(AdvertisementAction::Unregister);
        }
        if !self.wanted || self.pairing_paused(now) {
            return None;
        }
        if self.registered {
            if self.pending_update && self.updates_settle_at(now).is_none() {
                self.pending_update = false;
                self.updated_at = Some(now);
                return Some(AdvertisementAction::Update);
            }
            return None;
        }
        let at = self.monotonic(now);
        self.advertisement.0.launch(&mut self.requests, Generation(0), at).map(|id| {
            self.pending_update = false;
            AdvertisementAction::Register(id)
        })
    }
    pub fn advertisement_reply(&mut self, id: RequestId, accepted: bool, now: Instant) {
        let current = self.advertisement.0.reply(id, accepted, self.monotonic(now));
        if accepted {
            self.registered = true;
            if !current {
                self.retire_advertisement();
            }
        }
    }
    pub fn retire_advertisement(&mut self) {
        self.removal.get_or_insert_with(|| Task::new(ADVERTISEMENT_POLICY));
    }
    pub fn advertisement_removal_reply(&mut self, id: RequestId, removed: bool, now: Instant) {
        let at = self.monotonic(now);
        if self.removal.as_mut().is_some_and(|t| t.reply(id, removed, at)) && removed {
            self.advertisement_removed();
        }
    }
    pub fn advertisement_removed(&mut self) {
        (self.registered, self.pending_update, self.removal, self.updated_at) =
            (false, false, None, None);
        if matches!(
            self.advertisement.0.state(),
            TaskState::Succeeded { .. } | TaskState::Running { .. }
        ) {
            self.advertisement.0.reset();
        }
    }
    fn advertisement_wake(&self, now: Instant) -> Option<Instant> {
        if let Some(removal) = &self.removal {
            let due = match removal.state() {
                TaskState::Backoff { until } | TaskState::Deferred { until } => self.instant(until),
                TaskState::Idle => now,
                _ => return None,
            };
            return Some(self.updates_settle_at(now).map_or(due, |s| due.max(s)));
        }
        if !self.wanted {
            return None;
        }
        if self.pairing_paused(now) {
            return self.pairing_until.into_iter().chain(self.foreign_pairing_until).max();
        }
        if self.registered {
            return self.pending_update.then(|| self.updates_settle_at(now)).flatten();
        }
        match self.advertisement.0.state() {
            TaskState::Backoff { until } | TaskState::Deferred { until } => {
                Some(self.instant(until))
            }
            _ => None,
        }
    }
    fn scan_result(&mut self, accepted: bool, now: Instant) {
        self.scanned = accepted;
        self.scan_checked_at = accepted.then_some(now);
        self.scan_retry_at = (!accepted).then_some(now + Duration::from_secs(1));
    }
    fn scan_filter_result(
        &mut self,
        transport: Option<&'static str>,
        accepted: bool,
        now: Instant,
    ) {
        self.scan_transport = accepted.then_some(transport).flatten();
        self.scan_retry_at = (!accepted).then_some(now + Duration::from_secs(1));
    }
}

fn poll_timeout(live: &Live, now: Instant) -> i32 {
    let mut timeout: Option<i32> = None;
    let mut cap = |ms: i32| timeout = Some(timeout.map_or(ms, |cur| cur.min(ms)));
    if !live.calls.is_empty() || live.bluez_back_pending || live.link.connecting() {
        cap(1_000);
    }
    if live.air.want_scan {
        cap(if live.air.scanned && live.air.scan_retry_at.is_none() {
            SCAN_CHECK.as_millis() as i32
        } else {
            1_000
        });
    }
    if live.adapter_path.is_some() && !live.has_adv_call() {
        if let Some(at) = live.air.advertisement_wake(now) {
            cap(at.saturating_duration_since(now).as_millis().clamp(1, i32::MAX as u128) as i32);
        }
    }
    timeout.unwrap_or(-1)
}

fn wait(wake: &Wake, bus: &Bus, link: &ControlLink, timeout_ms: i32) -> (bool, bool) {
    let mut fds = vec![
        libc::pollfd { fd: wake.raw(), events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: bus.fd(), events: libc::POLLIN, revents: 0 },
    ];
    let socket_at = link.fd().map(|fd| {
        let events = if link.connecting() { libc::POLLOUT } else { libc::POLLIN };
        fds.push(libc::pollfd { fd, events, revents: 0 });
        fds.len() - 1
    });
    unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
    wake.drain();
    (
        fds[1].revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) != 0,
        socket_at.is_some_and(|i| fds[i].revents != 0),
    )
}

fn handle_job(
    bus: &Bus,
    reports: &Sender<Input>,
    configured: &mut Option<Address>,
    live: &mut Live,
    job: Job,
) {
    match job {
        Job::Open { generation } => {
            if live.generation != generation {
                tear_down_socket(live, reports, false);
            }
            (live.defer_attach, live.generation, live.socket_for) = (false, generation, None);
            begin_open(bus, reports, *configured, live);
        }
        Job::Follow => {
            live.defer_attach = false;
            sync(reports, *configured, live);
        }
        Job::Select { address } if *configured != address => {
            *configured = address;
            if live.accessory != address {
                tear_down_socket(live, reports, false);
                live.name.clear();
                (
                    live.accessory,
                    live.bonded,
                    live.connected,
                    live.reported_profiles,
                    live.defer_attach,
                ) = (None, None, None, None, false);
            }
            sync(reports, *configured, live);
        }
        Job::Select { .. } => {}
        Job::ConnectTransport { address, id } => {
            connect_profile(bus, reports, live, address, id, false)
        }
        Job::ConnectHandsfree { address, id } => {
            connect_profile(bus, reports, live, address, id, true)
        }
        Job::RestartOutput { id, address } => {
            let kind = CallKind::RestartDisconnect { id, address };
            if device_call(bus, live, address, "DisconnectProfile", Some(bluez::A2DP_SINK), kind)
                .is_err()
            {
                let _ = reports.send(Input::OutputRestarted { id, ok: false });
            }
        }
        Job::Disconnect { address } => {
            let kind = CallKind::Disconnect { address, generation: live.generation };
            if device_call(bus, live, address, "Disconnect", None, kind).is_err() {
                let _ = reports.send(Input::LinkReleased {
                    accessory: address,
                    generation: live.generation,
                    ok: false,
                });
            }
            if live.held == Some(address) {
                drop_socket(live, reports);
            }
        }
        Job::Remove { address } => {
            tear_down_socket(live, reports, false);
            if let (Some(dev), Some(adapter)) =
                (live.paths.get(&address).cloned(), live.adapter_path.clone())
            {
                if let Ok(serial) = bus.remove_device(&adapter, &dev) {
                    live.push_call(serial, CallKind::Remove);
                }
            }
        }
        Job::Advertise(bytes) => {
            live.air.request_advertisement(bytes);
            service_advertisement(bus, live);
            ensure_scan(bus, live);
        }
        Job::Listen => {
            live.air.want_scan = true;
            ensure_scan(bus, live);
        }
        Job::StopListen => {
            live.air.want_scan = false;
            if live.air.scanned {
                stop_discovery(bus, live);
            }
        }
        Job::ReleaseAir => {
            live.air.release_advertisement();
            service_advertisement(bus, live);
        }
        Job::Write { address, bytes } => {
            if live.held == Some(address) && live.link.is_open() {
                if live.link.send(&bytes).is_err() {
                    drop_socket(live, reports);
                } else {
                    let _ = read_socket(live, reports);
                }
            }
        }
    }
}

fn begin_open(bus: &Bus, reports: &Sender<Input>, configured: Option<Address>, live: &mut Live) {
    let Some(device) = bluez::select(&live.devices, configured).cloned() else {
        let _ = reports.send(Input::LinkFailed { generation: live.generation, busy: false });
        return;
    };
    if let Some(adapter) = device.adapter {
        note_device(live, reports, adapter, &device);
    } else {
        live.paths.insert(device.address, device.path.clone());
    }
    if live.link.is_open() {
        announce_socket(live, reports);
    } else if !live.link.connecting() {
        if live.held != Some(device.address) {
            live.link.close();
            (live.held, live.socket_for) = (None, None);
        }
        match live.link.attach(device.address) {
            Ok(Attach::Up) => {
                live.held = Some(device.address);
                announce_socket(live, reports);
            }
            Ok(Attach::Connecting) => live.held = Some(device.address),
            Err(_) => {
                let _ =
                    reports.send(Input::LinkFailed { generation: live.generation, busy: false });
            }
        }
    }
    if let Ok(up) = bus.connected(&device.path) {
        if let Some(d) = live.devices.iter_mut().find(|d| d.address == device.address) {
            d.connected = up;
        }
        if up {
            note_connected(live, reports, true);
        }
    }
}

fn device_call(
    bus: &Bus,
    live: &mut Live,
    address: Address,
    method: &str,
    arg: Option<&str>,
    kind: CallKind,
) -> Result<(), String> {
    let path = live.paths.get(&address).cloned().ok_or_else(|| format!("no device {address}"))?;
    live.push_call(bus.call(&path, method, arg)?, kind);
    Ok(())
}

fn submit_call(
    bus: &Bus,
    live: &mut Live,
    msg: dbus::Message,
    kind: CallKind,
) -> Result<(), String> {
    live.push_call(bus.submit(msg)?, kind);
    Ok(())
}

fn fail_call(
    kind: CallKind,
    timed_out: bool,
    reports: &Sender<Input>,
    live: &mut Live,
    now: Instant,
) {
    match kind {
        CallKind::ScanFilter { transport } if timed_out => {
            live.air.scan_filter_result(transport, false, now);
        }
        CallKind::Advertise { id } if timed_out => {
            live.air.advertisement_reply(id, false, now);
            live.air.retire_advertisement();
        }
        CallKind::Unadvertise { id } if timed_out => {
            live.air.advertisement_removal_reply(id, false, now);
        }
        CallKind::StartDiscovery if timed_out => live.air.scan_result(false, now),
        CallKind::Profile { id } => {
            let reply = if timed_out { TransportReply::TimedOut } else { TransportReply::Failed };
            let _ = reports.send(Input::TransportReply { id, reply });
        }
        CallKind::Handsfree { id } => {
            let _ = reports.send(Input::HandsfreeReply { id, ok: false });
        }
        CallKind::RestartDisconnect { id, .. } | CallKind::RestartConnect { id } => {
            let _ = reports.send(Input::OutputRestarted { id, ok: false });
        }
        CallKind::Disconnect { address, generation } => {
            let _ = reports.send(Input::LinkReleased { accessory: address, generation, ok: false });
        }
        _ => {}
    }
}

fn on_notice(
    bus: &Bus,
    reports: &Sender<Input>,
    configured: Option<Address>,
    live: &mut Live,
    notice: Notice,
) {
    match notice {
        Notice::Reply { serial, result } => on_reply(bus, reports, live, serial, result),
        Notice::Removed(path) => {
            if live.accessory.and_then(|a| live.paths.get(&a)).map(String::as_str) == Some(&path) {
                live.restoring_bluez = false;
            }
            live.paths.retain(|_, known| known != &path);
            live.devices.retain(|d| d.path != path);
            sync(reports, configured, live);
        }
        Notice::Upsert { mut device, fleet, apple } => {
            observe_pairing(bus, live, apple.as_deref());
            report_advertisement(reports, Some(device.address), fleet, apple);
            let _ = reports.send(Input::NearbyMetadata {
                address: device.address,
                name: device.name.clone(),
                rssi: device.rssi,
            });
            if device.adapter.is_none() {
                device.adapter = live.adapters.get(&device.adapter_path).copied();
            }
            if let Some(slot) = live.devices.iter_mut().find(|k| k.path == device.path) {
                *slot = device;
            } else {
                live.devices.push(device);
            }
            sync(reports, configured, live);
        }
        Notice::Adapter { path, address } => {
            live.adapters.insert(path.clone(), address);
            if live.adapter.is_none() {
                (live.adapter, live.adapter_path) = (Some(address), Some(path.clone()));
                let _ = reports.send(Input::Controller(address));
            }
            for dev in &mut live.devices {
                if dev.adapter_path == path {
                    dev.adapter = Some(address);
                }
            }
            sync(reports, configured, live);
        }
        Notice::Name { present } => {
            (live.restoring_bluez, live.bluez_back_pending) = (!present, present);
            reset_bluez_state(reports, live);
            if present {
                bluez_returned(reports, configured, live, bus.inventory().ok());
            } else {
                live.defer_attach = true;
                let _ = reports.send(Input::BluezLost);
                note_connected(live, reports, false);
            }
        }
        Notice::Sleep(sleeping) => {
            let _ = reports.send(if sleeping { Input::Suspend } else { Input::Resume });
            if sleeping {
                live.defer_attach = true;
                tear_down_socket(live, reports, false);
            }
        }
        Notice::AdapterPower { path, up }
            if live.adapter_path.as_deref() == Some(path.as_str()) =>
        {
            if !up {
                live.air.scan_result(false, Instant::now());
                live.defer_attach = true;
                tear_down_socket(live, reports, false);
            }
            let _ = reports.send(Input::AdapterPower(up));
        }
        Notice::DiscoveryStopped(path) if live.adapter_path.as_deref() == Some(path.as_str()) => {
            live.air.scan_result(false, Instant::now());
        }
        Notice::AdapterPower { .. } | Notice::DiscoveryStopped(_) => {}
        Notice::Transport { device: Some(accessory), active }
            if Some(accessory) == live.accessory || Some(accessory) == configured =>
        {
            let _ = reports.send(Input::Transport { accessory, active });
        }
        Notice::Volume { device: Some(accessory), level }
            if Some(accessory) == live.accessory || Some(accessory) == configured =>
        {
            let _ = reports.send(Input::Volume { accessory, level });
        }
        Notice::Transport { .. } | Notice::Volume { .. } => {}
        Notice::Patch(patch) => {
            observe_pairing(bus, live, patch.apple.as_deref());
            report_advertisement(
                reports,
                bluez::address_of_path(&patch.path),
                patch.fleet,
                patch.apple,
            );
            let Some(dev) = live.devices.iter_mut().find(|d| d.path == patch.path) else { return };
            if let Some(c) = patch.connected {
                (dev.connected, dev.services_resolved) = (c, c && dev.services_resolved);
            }
            dev.services_resolved = patch.services_resolved.unwrap_or(dev.services_resolved);
            dev.paired = patch.paired.unwrap_or(dev.paired);
            dev.bonded = patch.bonded.unwrap_or(dev.bonded);
            dev.rssi = patch.rssi.or(dev.rssi);
            if let Some(n) = patch.name {
                dev.name = n;
            }
            if let Some(uuids) = patch.uuids {
                dev.handsfree = uuids.iter().any(|u| u.eq_ignore_ascii_case(bluez::HANDSFREE));
                dev.control = uuids.iter().any(|u| u.eq_ignore_ascii_case(bluez::CONTROL_SERVICE));
            }
            let _ = reports.send(Input::NearbyMetadata {
                address: dev.address,
                name: dev.name.clone(),
                rssi: patch.rssi,
            });
            sync(reports, configured, live);
        }
    }
}

fn report_advertisement(
    reports: &Sender<Input>,
    address: Option<Address>,
    fleet: Option<Vec<u8>>,
    apple: Option<Vec<u8>>,
) {
    if let Some(bytes) = fleet.filter(|b| !b.is_empty()) {
        let _ = reports.send(Input::Advertisement(bytes));
    }
    if let (Some(address), Some(payload)) = (address, apple.filter(|b| !b.is_empty())) {
        let _ = reports.send(Input::Proximity { address, payload });
    }
}

fn on_reply(bus: &Bus, reports: &Sender<Input>, live: &mut Live, serial: u32, result: CallResult) {
    let Some(idx) = live.calls.iter().position(|c| c.serial == serial) else { return };
    let call = live.calls.remove(idx);
    let now = Instant::now();
    let ok_or = |suffix: &str| {
        matches!(&result, CallResult::Done)
            || matches!(&result, CallResult::Failed { name, .. } if name.ends_with(suffix))
    };
    let failed = !(ok_or("InProgress")
        || ok_or("AlreadyConnected")
        || (matches!(call.kind, CallKind::Disconnect { .. }) && ok_or("NotConnected")));
    let should_stop_scan = |air: &Air| (!air.want_scan && !air.wanted) || air.pairing_paused(now);
    match call.kind {
        CallKind::ScanFilter { transport } => {
            live.air.scan_filter_result(transport, matches!(&result, CallResult::Done), now);
            if live.air.scanned && should_stop_scan(&live.air) {
                stop_discovery(bus, live);
            }
        }
        CallKind::StartDiscovery => {
            let accepted = ok_or("InProgress");
            live.air.scan_result(accepted, now);
            if accepted && should_stop_scan(&live.air) {
                stop_discovery(bus, live);
            }
        }
        CallKind::StopDiscovery => {
            let stopped = ok_or("NotReady")
                || matches!(&result, CallResult::Failed { name, message }
                    if name.ends_with("Failed") && message == "No discovery started");
            if stopped {
                live.air.scan_result(false, now);
                live.air.scan_transport = None;
                set_scan_filter(bus, live, None);
            }
        }
        CallKind::RestartDisconnect { id, address } => {
            let kind = CallKind::RestartConnect { id };
            if device_call(bus, live, address, "ConnectProfile", Some(bluez::A2DP_SINK), kind)
                .is_err()
            {
                let _ = reports.send(Input::OutputRestarted { id, ok: false });
            }
        }
        CallKind::RestartConnect { id } => {
            let _ = reports.send(Input::OutputRestarted { id, ok: !failed });
        }
        CallKind::Advertise { id } => {
            live.air.advertisement_reply(id, ok_or("AlreadyExists"), now);
        }
        CallKind::Unadvertise { id } => {
            live.air.advertisement_removal_reply(id, ok_or("DoesNotExist"), now);
        }
        CallKind::Disconnect { address, generation } => {
            let _ = reports.send(Input::LinkReleased {
                accessory: address,
                generation,
                ok: ok_or("NotConnected"),
            });
        }
        CallKind::Profile { id } => {
            let reply = match &result {
                CallResult::Failed { name, message }
                    if name.ends_with("InProgress") || message.contains("br-connection-busy") =>
                {
                    TransportReply::Busy
                }
                _ if failed => TransportReply::Failed,
                _ => TransportReply::Connected,
            };
            let _ = reports.send(Input::TransportReply { id, reply });
        }
        CallKind::Handsfree { id } => {
            let _ =
                reports.send(Input::HandsfreeReply { id, ok: matches!(result, CallResult::Done) });
        }
        CallKind::Remove => {}
    }
}

fn reset_bluez_state(reports: &Sender<Input>, live: &mut Live) {
    let now = Instant::now();
    for call in std::mem::take(&mut live.calls) {
        fail_call(call.kind, false, reports, live, now);
    }
    live.air.advertisement_removed();
    live.air.reset_advertisement();
    live.air.scan_result(false, now);
    (live.air.scan_transport, live.air.foreign_pairing_until, live.reported_profiles) =
        (None, None, None);
    live.air.foreign_pairing.clear();
    live.devices.clear();
    live.paths.clear();
    live.adapters.clear();
    report_known_accessories(reports, live);
}

fn bluez_returned(
    reports: &Sender<Input>,
    configured: Option<Address>,
    live: &mut Live,
    inventory: Option<bluez::Inventory>,
) {
    if let Some(inv) = inventory {
        remember_inventory(reports, configured, live, inv);
        sync(reports, configured, live);
    } else if live.bluez_back_pending {
        return;
    }
    live.bluez_back_pending = false;
    let _ = reports.send(Input::BluezBack);
}

fn remember_inventory(
    reports: &Sender<Input>,
    configured: Option<Address>,
    live: &mut Live,
    inventory: bluez::Inventory,
) {
    (live.adapters, live.devices) = (inventory.adapters, inventory.devices);
    let selected = bluez::select(&live.devices, configured)
        .and_then(|d| d.adapter.map(|a| (d.adapter_path.clone(), a)))
        .or_else(|| live.adapters.iter().min_by_key(|(p, _)| *p).map(|(p, a)| (p.clone(), *a)));
    if let Some((path, address)) = selected {
        live.adapter_path = Some(path);
        if live.adapter != Some(address) {
            live.adapter = Some(address);
            let _ = reports.send(Input::Controller(address));
        }
    }
    if let Some(dev) = bluez::select(&live.devices, configured) {
        let active = inventory.transports.get(&dev.address).copied().unwrap_or(false);
        let _ = reports.send(Input::Transport { accessory: dev.address, active });
    }
}

fn report_known_accessories(reports: &Sender<Input>, live: &mut Live) {
    live.known_reported.retain(|addr, (name, connected)| {
        if live.accessory == Some(*addr) {
            return false;
        }
        if live
            .devices
            .iter()
            .any(|d| d.address == *addr && d.has_pairing() && bluez::looks_like_pods(d))
        {
            return true;
        }
        if *connected {
            let _ = reports.send(Input::KnownAccessory {
                address: *addr,
                name: name.clone(),
                connected: false,
            });
        }
        false
    });
    for dev in &live.devices {
        if !dev.has_pairing() || !bluez::looks_like_pods(dev) || live.accessory == Some(dev.address)
        {
            continue;
        }
        let state = (dev.name.clone(), dev.connected);
        if live.known_reported.get(&dev.address) != Some(&state) {
            live.known_reported.insert(dev.address, state);
            let _ = reports.send(Input::KnownAccessory {
                address: dev.address,
                name: dev.name.clone(),
                connected: dev.connected,
            });
        }
    }
}

fn sync(reports: &Sender<Input>, configured: Option<Address>, live: &mut Live) {
    observe_foreign_pairing_devices(live, configured, Instant::now());
    report_known_accessories(reports, live);
    if live.accessory.is_some_and(|a| live.devices.iter().any(|d| d.address == a)) {
        live.restoring_bluez = false;
    }
    let Some(device) = bluez::select(&live.devices, configured).cloned() else {
        if !live.restoring_bluez {
            if let Some(address) = live.accessory.take() {
                tear_down_socket(live, reports, false);
                live.name.clear();
                (live.bonded, live.defer_attach) = (None, false);
                live.paths.remove(&address);
                let _ = reports.send(Input::Unpaired { address });
            }
        }
        note_connected(live, reports, false);
        return;
    };
    live.restoring_bluez = false;
    if let Some(adapter) = device.adapter {
        note_device(live, reports, adapter, &device);
    } else {
        live.paths.insert(device.address, device.path.clone());
    }
    if !device.connected {
        note_connected(live, reports, false);
        return;
    }
    note_connected(live, reports, true);
    if live.defer_attach {
        return;
    }
    if !live.link.is_open() && !live.link.connecting() {
        live.defer_attach = true;
        let _ = reports.send(Input::AttachAvailable { generation: live.generation });
    } else if live.link.is_open() {
        announce_socket(live, reports);
    }
}

fn note_device(live: &mut Live, reports: &Sender<Input>, adapter: Address, device: &Device) {
    live.paths.insert(device.address, device.path.clone());
    if live.adapter != Some(adapter) {
        (live.adapter, live.adapter_path) = (Some(adapter), Some(device.adapter_path.clone()));
        let _ = reports.send(Input::Controller(adapter));
    }
    if live.accessory != Some(device.address) || live.name != device.name {
        (live.accessory, live.name) = (Some(device.address), device.name.clone());
        let _ = reports.send(Input::Paired { address: device.address, name: device.name.clone() });
    }
    if live.bonded != Some((device.address, device.bonded)) {
        live.bonded = Some((device.address, device.bonded));
        if device.bonded && live.air.pairing_paused(Instant::now()) {
            live.air.pairing_until = Some(Instant::now() + Duration::from_secs(5));
        }
        let _ = reports.send(Input::Bonded { address: device.address, saved: device.bonded });
    }
}

fn observe_pairing(bus: &Bus, live: &mut Live, payload: Option<&[u8]>) {
    let now = Instant::now();
    let bonded = live.bonded.is_some_and(|(_, saved)| saved);
    if !bonded && payload.and_then(crate::pods::air::pairing_model).is_some() {
        if !live.air.pairing_paused(now) {
            live.air.pairing_prepare_at = None;
        }
        live.air.pairing_until = Some(now + Duration::from_secs(120));
    }
    if live.air.pairing_paused(now) {
        if live.air.scanned {
            stop_discovery(bus, live);
        }
        service_advertisement(bus, live);
    }
    if bonded
        || !live.air.pairing_paused(now)
        || live.air.pairing_prepare_at.is_some_and(|at| now < at)
    {
        return;
    }
    let Some(adapter) = live.adapter_path.as_deref() else { return };
    live.air.pairing_prepare_at = match bus.enable_pairing(adapter) {
        Ok(()) => live.air.pairing_until,
        Err(_) => Some(now + Duration::from_secs(5)),
    };
}

fn observe_foreign_pairing_devices(live: &mut Live, configured: Option<Address>, now: Instant) {
    let mut present = HashSet::new();
    for dev in &live.devices {
        if (dev.control || dev.handsfree || dev.headset)
            && Some(dev.address) != configured
            && live.accessory != Some(dev.address)
        {
            present.insert(dev.address);
            live.air.observe_foreign_pairing(dev.address, dev.connected, dev.has_pairing(), now);
        }
    }
    let gone: Vec<_> =
        live.air.foreign_pairing.iter().filter(|a| !present.contains(a)).copied().collect();
    for addr in gone {
        live.air.observe_foreign_pairing(addr, false, false, now);
    }
}

fn service_advertisement(bus: &Bus, live: &mut Live) {
    if live.adapter_path.is_none() {
        return;
    }
    let Some(action) = live.air.advance_advertisement(Instant::now(), live.has_adv_call()) else {
        return;
    };
    if matches!(action, AdvertisementAction::Update) {
        emit_advertisement_update(bus, &live.air.current);
        return;
    }
    let Ok(obj) = dbus::Path::new(ADVERTISEMENT) else { return };
    let (method, kind, reg) = match action {
        AdvertisementAction::Register(id) => {
            ("RegisterAdvertisement", CallKind::Advertise { id }, true)
        }
        AdvertisementAction::Unregister(id)
            if !live.has_call(|k| matches!(k, CallKind::Unadvertise { .. })) =>
        {
            ("UnregisterAdvertisement", CallKind::Unadvertise { id }, false)
        }
        AdvertisementAction::Update | AdvertisementAction::Unregister(_) => return,
    };
    let Some(msg) = adapter_msg(live, "org.bluez.LEAdvertisingManager1", method) else { return };
    let msg = if reg {
        msg.append2(obj, HashMap::<String, Variant<Box<dyn RefArg>>>::new())
    } else {
        msg.append1(obj)
    };
    if submit_call(bus, live, msg, kind).is_err() {
        match action {
            AdvertisementAction::Register(id) => {
                live.air.advertisement_reply(id, false, Instant::now())
            }
            AdvertisementAction::Unregister(id) => {
                live.air.advertisement_removal_reply(id, false, Instant::now())
            }
            AdvertisementAction::Update => {}
        }
    }
}

fn tear_down_socket(live: &mut Live, reports: &Sender<Input>, defer_attach: bool) {
    live.defer_attach |= defer_attach;
    let open = live.link.fd().is_some();
    live.link.close();
    live.held = None;
    if open {
        live.socket_for = None;
        let _ = reports.send(Input::ControlSocket { up: false, generation: live.generation });
    }
}

fn drop_socket(live: &mut Live, reports: &Sender<Input>) {
    tear_down_socket(live, reports, true);
    note_connected(live, reports, false);
}

fn note_connected(live: &mut Live, reports: &Sender<Input>, up: bool) {
    if live.connected == Some(up) {
        return;
    }
    live.connected = Some(up);
    let _ = reports.send(Input::Bluez(up));
    if !up && live.link.fd().is_some() {
        tear_down_socket(live, reports, true);
    }
}

fn announce_socket(live: &mut Live, reports: &Sender<Input>) {
    if live.socket_for != Some(live.generation) {
        let _ = reports.send(Input::ControlSocket { up: true, generation: live.generation });
        live.socket_for = Some(live.generation);
    }
}

fn read_socket(live: &mut Live, reports: &Sender<Input>) -> Result<(), String> {
    let packets = live.link.read_packets().map_err(|err| {
        (live.defer_attach, live.held, live.socket_for) = (true, None, None);
        let _ = reports.send(Input::ControlSocket { up: false, generation: live.generation });
        err.to_string()
    })?;
    for packet in packets {
        let _ = reports.send(Input::Accessory { generation: live.generation, packet });
    }
    Ok(())
}

fn release_air(bus: &Bus, live: &mut Live) {
    live.air.release_advertisement();
    service_advertisement(bus, live);
    live.air.want_scan = false;
    if std::mem::take(&mut live.air.scanned) {
        stop_discovery(bus, live);
    }
}

fn adapter_msg(live: &Live, iface: &str, method: &str) -> Option<dbus::Message> {
    dbus::Message::new_method_call("org.bluez", live.adapter_path.as_deref()?, iface, method).ok()
}

fn stop_discovery(bus: &Bus, live: &mut Live) {
    if !live.has_call(|k| matches!(k, CallKind::StopDiscovery | CallKind::ScanFilter { .. })) {
        if let Some(msg) = adapter_msg(live, "org.bluez.Adapter1", "StopDiscovery") {
            let _ = submit_call(bus, live, msg, CallKind::StopDiscovery);
        }
    }
}

fn set_scan_filter(bus: &Bus, live: &mut Live, transport: Option<&'static str>) {
    let Some(msg) = adapter_msg(live, "org.bluez.Adapter1", "SetDiscoveryFilter") else { return };
    let mut filter: HashMap<String, Variant<Box<dyn RefArg>>> = HashMap::new();
    if let Some(t) = transport {
        filter.insert("Transport".into(), Variant(Box::new(t.to_string())));
        filter.insert("DuplicateData".into(), Variant(Box::new(true)));
    }
    if submit_call(bus, live, msg.append1(filter), CallKind::ScanFilter { transport }).is_err() {
        live.air.scan_filter_result(transport, false, Instant::now());
    }
}

fn verify_scan(bus: &Bus, live: &mut Live) {
    let now = Instant::now();
    let due = live.air.want_scan
        && live.air.scanned
        && live.air.scan_checked_at.is_none_or(|at| now.duration_since(at) >= SCAN_CHECK);
    if !due || live.air.pairing_paused(now) || live.has_scan_call() {
        return;
    }
    let Some(path) = live.adapter_path.as_deref() else { return };
    live.air.scan_checked_at = Some(now);
    if matches!(bus.get_bool(path, "org.bluez.Adapter1", "Discovering"), Ok(false)) {
        stop_discovery(bus, live);
    }
}

fn ensure_scan(bus: &Bus, live: &mut Live) {
    let now = Instant::now();
    if live.air.pairing_paused(now) {
        if live.air.scanned {
            stop_discovery(bus, live);
        }
        return;
    }
    if live.has_scan_call() || live.adapter_path.is_none() {
        return;
    }
    let transport = if live.accessory.is_some() { "le" } else { "auto" };
    if (live.air.scanned && live.air.scan_transport == Some(transport))
        || live.air.scan_retry_at.is_some_and(|at| now < at)
    {
        return;
    }
    if live.air.scan_transport != Some(transport) {
        set_scan_filter(bus, live, Some(transport));
    } else if let Some(msg) = adapter_msg(live, "org.bluez.Adapter1", "StartDiscovery") {
        if submit_call(bus, live, msg, CallKind::StartDiscovery).is_err() {
            live.air.scan_result(false, Instant::now());
        }
    }
}

fn emit_advertisement_update(bus: &Bus, payload: &[u8]) {
    let services = HashMap::from([(
        crate::fleet::crypto::FLEET_SERVICE_UUID.to_string(),
        Variant(payload.to_vec()),
    )]);
    let changed: HashMap<String, Variant<Box<dyn RefArg>>> =
        HashMap::from([("ServiceData".into(), Variant(Box::new(services) as Box<dyn RefArg>))]);
    if let Ok(msg) = dbus::Message::new_signal(
        ADVERTISEMENT,
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
    ) {
        let _ =
            bus.submit(msg.append3("org.bluez.LEAdvertisement1", changed, Vec::<String>::new()));
    }
}

fn serve_advertisement(bus: &Bus, live: &mut Live, msg: &dbus::Message) -> bool {
    if msg.path().map(|p| p.to_string()).as_deref() != Some(ADVERTISEMENT)
        || msg.msg_type() != dbus::message::MessageType::MethodCall
    {
        return false;
    }
    let iface = msg.interface().map(|v| v.to_string()).unwrap_or_default();
    let member = msg.member().map(|v| v.to_string()).unwrap_or_default();
    if member == "Release" {
        live.air.advertisement_removed();
    }
    let err = |code: &str, text: &str| {
        msg.error(
            &dbus::strings::ErrorName::new(format!("org.freedesktop.DBus.Error.{code}")).unwrap(),
            &std::ffi::CString::new(text).unwrap(),
        )
    };
    let adv_iface = "org.bluez.LEAdvertisement1";
    let props = || {
        ["Type", "SecondaryChannel", "MinInterval", "MaxInterval", "ServiceUUIDs", "ServiceData"]
            .into_iter()
            .filter_map(|n| Some((n.into(), adv_prop(n, &live.air.current)?)))
            .collect::<HashMap<String, Variant<Box<dyn RefArg>>>>()
    };
    let reply = match (iface.as_str(), member.as_str()) {
        ("org.freedesktop.DBus.ObjectManager", "GetManagedObjects") => {
            let objs = HashMap::from([(
                dbus::Path::new(ADVERTISEMENT).unwrap(),
                HashMap::from([(adv_iface.to_string(), props())]),
            )]);
            msg.method_return().append1(objs)
        }
        ("org.freedesktop.DBus.Properties", "GetAll") => match msg.read1::<String>() {
            Ok(n) => {
                msg.method_return().append1(if n == adv_iface { props() } else { HashMap::new() })
            }
            Err(_) => err("InvalidArgs", "Expected interface name"),
        },
        ("org.freedesktop.DBus.Properties", "Get") => match msg.read2::<String, String>() {
            Ok((n, p)) if n == adv_iface => adv_prop(&p, &live.air.current).map_or_else(
                || err("UnknownProperty", "Unknown property"),
                |v| msg.method_return().append1(v),
            ),
            Ok(_) => err("UnknownProperty", "Unknown property"),
            Err(_) => err("InvalidArgs", "Expected interface/property"),
        },
        ("org.freedesktop.DBus.Properties", "Set") => {
            if let Ok((n, p, _)) = msg.read3::<String, String, Variant<Box<dyn RefArg>>>() {
                if n == adv_iface && p == "TxPower" {
                    live.air.note_refresh_settled();
                }
            }
            msg.method_return()
        }
        ("org.freedesktop.DBus.Introspectable", "Introspect") => {
            msg.method_return().append1(ADVERTISEMENT_XML)
        }
        ("org.bluez.LEAdvertisement1", "Release") => msg.method_return(),
        _ => err("UnknownMethod", "Unknown method"),
    };
    let _ = bus.submit(reply);
    true
}

fn adv_prop(name: &str, payload: &[u8]) -> Option<Variant<Box<dyn RefArg>>> {
    let uuid = crate::fleet::crypto::FLEET_SERVICE_UUID.to_string();
    match name {
        "Type" => Some(Variant(Box::new("broadcast".to_string()))),
        "SecondaryChannel" => Some(Variant(Box::new("1M".to_string()))),
        "MinInterval" => Some(Variant(Box::new(ADV_MIN_MS))),
        "MaxInterval" => Some(Variant(Box::new(ADV_MAX_MS))),
        "ServiceUUIDs" => Some(Variant(Box::new(vec![uuid]))),
        "ServiceData" => {
            Some(Variant(Box::new(HashMap::from([(uuid, Variant(payload.to_vec()))]))))
        }
        _ => None,
    }
}

fn accessory_file() -> Option<PathBuf> {
    Some(os::xdg_dir("XDG_CONFIG_HOME", ".config")?.join("fleetpods/accessory"))
}

fn configured_accessory() -> Option<Address> {
    Address::parse(fs::read_to_string(accessory_file()?).ok()?.lines().next()?.trim())
}

fn store_configured_accessory(address: Option<Address>) {
    let Some(path) = accessory_file() else { return };
    match address {
        Some(addr) => {
            if let Some(p) = path.parent() {
                let _ = fs::create_dir_all(p);
            }
            if let Err(err) = fs::write(&path, format!("{}\n", addr.display())) {
                eprintln!("fleetpodsd: could not save selected accessory: {err}");
            }
        }
        None => {
            let _ = fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod fleet_reset_tests {
    use super::*;
    use crate::fleet::members::{GroupKey, Member};
    use crate::types::FleetId;

    fn fleet() -> Fleet {
        Fleet {
            id: FleetId::new([1; 16]),
            key: GroupKey::new([2; 32]),
            members: vec![Member {
                address: Address::parse("02:00:00:00:00:01").unwrap(),
                label: "test-peer".into(),
            }],
        }
    }

    #[test]
    fn fleet_reset_requires_keyring_confirmation_and_preserves_accessory_keys() {
        let (_reports, inbox) = mpsc::channel();
        let (jobs, worker) = mpsc::channel();
        let mut daemon = Daemon::new("test-host");
        daemon.restore_fleet(fleet());
        let mut s = Session::shell(daemon, inbox);
        (s.secrets, s.keyring_retry_at) = (Some(jobs), Some(MonoMs(1)));
        let acc = Address::parse("02:00:00:00:00:09").unwrap();
        let keys = AccessoryKeys { irk: [3; 16], encryption: [4; 16] };
        s.daemon.membership.accessory_keys.insert(acc, keys.clone());
        let t = thread::spawn(move || {
            let Ok(SecretJob::ResetFleet(r)) = worker.recv() else { panic!() };
            r.send(Err("locked".into())).unwrap();
            let Ok(SecretJob::ResetFleet(r)) = worker.recv() else { panic!() };
            r.send(Ok(keyring::KeyringCleared::for_test())).unwrap();
        });
        assert!(s
            .command(Command::FleetReset, Clock::new(100, 100))
            .unwrap()
            .starts_with("error:"));
        assert_eq!(s.daemon.saved_fleet(), Some(fleet()));
        assert!(s
            .command(Command::FleetReset, Clock::new(200, 200))
            .unwrap()
            .starts_with("Fleet reset"));
        assert!(s.daemon.saved_fleet().is_none());
        assert_eq!(s.daemon.membership.accessory_keys.get(&acc), Some(&keys));
        t.join().unwrap();
    }

    #[test]
    fn advertisement_paces_updates_cancels_unstarted_removal_and_settles_on_tx_power() {
        let mut air = Air::default();
        let t0 = air.clock_origin.0;
        air.request_advertisement(vec![1]);
        let Some(AdvertisementAction::Register(id)) = air.advance_advertisement(t0, false) else {
            panic!("expected Register");
        };
        air.note_refresh_settled();
        air.advertisement_reply(id, true, t0);
        assert_eq!(air.advance_advertisement(t0, false), None);

        // First payload change emits Update immediately; rapid second change waits for TxPower/5s.
        air.request_advertisement(vec![2]);
        assert_eq!(air.advance_advertisement(t0, false), Some(AdvertisementAction::Update));
        air.request_advertisement(vec![3]);
        assert_eq!(air.advance_advertisement(t0 + Duration::from_millis(500), false), None);

        // Release arms removal during settle, then a new request cancels the unstarted removal.
        air.release_advertisement();
        assert_eq!(air.advance_advertisement(t0 + Duration::from_millis(600), false), None);
        air.request_advertisement(vec![4]);
        assert_eq!(air.advance_advertisement(t0 + Duration::from_secs(2), false), None);

        // TxPower Set immediately settles the refresh so Update fires without waiting 5s.
        air.note_refresh_settled();
        assert_eq!(
            air.advance_advertisement(t0 + Duration::from_secs(2), false),
            Some(AdvertisementAction::Update)
        );
        // Unregister still waits up to 5s while TxPower hasn't answered, then retires cleanly.
        air.release_advertisement();
        assert_eq!(air.advance_advertisement(t0 + Duration::from_secs(5), false), None);
        assert!(matches!(
            air.advance_advertisement(t0 + Duration::from_secs(7), false),
            Some(AdvertisementAction::Unregister(_))
        ));
    }
}
