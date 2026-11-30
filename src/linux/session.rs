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

use crate::audio::queue::{MicConsumer, MicPath};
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
use super::pipewire::{self, Op};
use super::players;
use super::wake::Wake;

const ADVERTISEMENT: &str = "/org/fleetpods/advertisement";
const ADV_MIN_MS: u32 = 100;
const ADV_MAX_MS: u32 = 150;
const SCAN_CHECK: Duration = Duration::from_secs(30);
const UPDATE_SETTLE: Duration = Duration::from_secs(1);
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
    Stop,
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
    radio: Option<Radio>,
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

struct Radio {
    jobs: Sender<Job>,
    wake: Wake,
    thread: Option<JoinHandle<()>>,
}

impl Radio {
    fn send(&self, job: Job) {
        let _ = self.jobs.send(job);
        self.wake.poke();
    }

    fn stop(&mut self) {
        self.send(Job::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Radio {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Session {
    pub fn start(name: impl Into<String>) -> Self {
        let (reports_tx, reports_rx, reports_wake, reports_thread) = waking_reports();
        let configured = configured_accessory();
        let radio = spawn_radio(reports_tx.clone(), configured);
        let audio = pipewire::spawn(reports_tx.clone());
        let players = players::spawn(reports_tx.clone());
        let (secrets, secret_thread) = spawn_secrets(reports_tx);
        let mut daemon = Daemon::new(name);
        daemon.load_apple_names();
        let mic_path = Arc::clone(&daemon.mic_path);
        let mic_consumer = daemon.take_mic_consumer();
        match keyring::load() {
            Ok(Load::Open(fleet)) => daemon.restore_fleet(fleet),
            Ok(Load::Missing) => {}
            Ok(Load::Locked) => {
                eprintln!("fleetpodsd: the keyring is locked; the fleet loads once it is unlocked");
                daemon.set_keyring_locked(true);
                daemon.mark_secrets_unavailable();
            }
            Err(err) => {
                eprintln!(
                    "fleetpodsd: keyring is not available; retrying every five seconds: {err}"
                );
                daemon.set_keyring_locked(true);
                daemon.mark_secrets_unavailable();
            }
        }
        if let Some(keys) = load_accessory_keys() {
            daemon.set_accessory_key_map(keys);
        }
        Self {
            daemon,
            radio,
            reports: reports_rx,
            reports_wake,
            reports_thread,
            audio,
            players,
            secrets,
            secret_thread,
            warned: false,
            watermark: None,
            mic_path,
            mic_consumer,
            mic_source: None,
            mic_picture: None,
            keyring_retry_at: None,
        }
    }

    pub fn use_roster_file(&mut self, path: &Path) {
        self.watermark = Some(path.to_path_buf());
        if let Ok(bytes) = fs::read(path) {
            self.daemon.import_roster_watermark(&bytes);
        }
        if let Ok(bytes) = fs::read(path.with_file_name("activity.preference")) {
            self.daemon.activity_preference.restore(&bytes);
        }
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
                self.daemon.restore_invitation(save);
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
                let out = self.daemon.step(Input::Command(cmd), now);
                self.perform(&out.effects);
                out.reply
            }
            other => {
                let out = self.daemon.step(Input::Command(other), now);
                self.perform(&out.effects);
                self.observe_microphone(now);
                out.reply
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
        let worker = self
            .secrets
            .as_ref()
            .ok_or_else(|| format!("error: keyring worker unavailable; {action}\n"))?;
        worker
            .send(make(reply))
            .map_err(|_| format!("error: keyring worker unavailable; {action}\n"))?;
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
        let out = self.daemon.step(Input::Tick, now);
        self.perform(&out.effects);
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
        let out = self.daemon.step(Input::Tick, now);
        self.perform(&out.effects);
        format!(
            "Removed {} from this machine's fleet. AirPods pairing preserved.\n",
            address.display()
        )
    }

    fn drain_prior_keyring_reports(&mut self, now: Clock) {
        for input in self.reports.try_iter().collect::<Vec<_>>() {
            match input {
                Input::KeyringStored | Input::KeyringFailed => continue,
                Input::KeyringUnlocked { keys, .. } => {
                    if !self.daemon.membership().any_accessory_keys() {
                        if let Some(keys) = keys {
                            self.daemon.set_accessory_key_map(keys);
                        }
                    }
                    continue;
                }
                other => {
                    let out = self.daemon.step(other, now);
                    self.perform(&out.effects);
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
            let out = self.daemon.step(input, now);
            self.perform(&out.effects);
        }
        let out = self.daemon.step(Input::Tick, now);
        self.perform(&out.effects);
        self.observe_microphone(now);
        if !self.daemon.keyring_locked() {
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
            let out = self.daemon.step(Input::Microphone { streaming: pic.0, muted: pic.1 }, now);
            self.perform(&out.effects);
        }
    }

    pub fn status(&self, now: Clock) -> String {
        self.daemon.status_line(now)
    }

    pub fn shutdown(&mut self) {
        self.park_microphone();
        if let Some(r) = &self.radio {
            r.send(Job::Stop);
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
        if let Some(t) = self.secret_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.reports_thread.take() {
            let _ = t.join();
        }
    }

    fn perform(&mut self, effects: &[Effect]) {
        let mut ops = Vec::new();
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
                other => {
                    self.flush_audio(&mut ops);
                    self.perform_one(other);
                }
            }
        }
        self.flush_audio(&mut ops);
    }

    fn perform_one(&mut self, effect: &Effect) {
        match effect {
            Effect::OpenLink { generation } => self.radio(Job::Open { generation: *generation }),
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
                if let Some(a) = &self.audio {
                    a.send(vec![Op::DefaultSource(crate::audio::mic::SOURCE_NAME.into())]);
                }
            }
            Effect::HideMicrophone => self.park_microphone(),
            Effect::WriteControl { accessory, bytes, .. } => {
                self.radio(Job::Write { address: *accessory, bytes: bytes.clone() })
            }
            Effect::SelectProfile { id, card, profile } => {
                if let Some(a) = &self.audio {
                    a.send(vec![Op::Profile {
                        id: *id,
                        card: card.clone(),
                        name: profile.clone(),
                    }]);
                }
            }
            Effect::ConnectTransport { accessory, id } => {
                self.radio(Job::ConnectTransport { address: *accessory, id: *id })
            }
            Effect::ConnectHandsfree { accessory, id } => {
                self.radio(Job::ConnectHandsfree { address: *accessory, id: *id })
            }
            Effect::RestartOutput { id, accessory, card, .. } => match (card, &self.audio) {
                (Some((card, profile)), Some(a)) => a.send(vec![Op::Refresh {
                    card: card.clone(),
                    name: profile.clone(),
                    restart: *id,
                }]),
                _ => self.radio(Job::RestartOutput { id: *id, address: *accessory }),
            },
            Effect::PausePlayers(names) => {
                if let Some(p) = &self.players {
                    p.pause(names.clone());
                }
            }
            Effect::SuspendOutput { name } => {
                if let Some(a) = &self.audio {
                    a.send(vec![Op::Suspend(name.clone())]);
                }
            }
            Effect::ResumePlayers(names) => {
                if let Some(p) = &self.players {
                    p.play(names.clone());
                }
            }
            Effect::Disconnect { accessory } => self.radio(Job::Disconnect { address: *accessory }),
            Effect::RemoveDevice { accessory } => self.radio(Job::Remove { address: *accessory }),
            Effect::WriteSecret { name, bytes } => {
                self.secret(SecretJob::Item { name: name.clone(), bytes: bytes.clone() });
            }
            Effect::WriteKeyring(fleet) => self.secret(SecretJob::Fleet(fleet.clone())),
            Effect::Advertise(bytes) => self.radio(Job::Advertise(bytes.clone())),
            Effect::ReleaseAir => self.radio(Job::ReleaseAir),
            Effect::Listen => self.radio(Job::Listen),
            Effect::StopListen => self.radio(Job::StopListen),
            Effect::StoreWatermark(bytes) => {
                if let Some(path) = &self.watermark {
                    store_state(path, bytes);
                }
            }
            Effect::StoreActivity(bytes) => {
                if let Some(path) = &self.watermark {
                    store_state(&path.with_file_name("activity.preference"), bytes);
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

    fn park_microphone(&mut self) {
        if let Some(running) = self.mic_source.take() {
            if let Some(consumer) = running.stop() {
                self.mic_consumer = Some(consumer);
            }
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
        match &self.radio {
            Some(r) => r.send(job),
            None => eprintln!("fleetpodsd: bluetooth worker is not running"),
        }
    }

    fn secret(&mut self, job: SecretJob) {
        if self.secrets.as_ref().is_none_or(|s| s.send(job).is_err()) {
            eprintln!("fleetpodsd: keyring thread is not running");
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
    let (raw_tx, raw_rx) = mpsc::channel();
    let Ok((wake, relay_wake)) = Wake::pair() else { return (raw_tx, raw_rx, None, None) };
    let (tx, rx) = mpsc::channel();
    match thread::Builder::new().name("fleetpods-reports".into()).spawn(move || {
        while let Ok(input) = raw_rx.recv() {
            if tx.send(input).is_err() {
                break;
            }
            relay_wake.poke();
        }
    }) {
        Ok(t) => (raw_tx, rx, Some(wake), Some(t)),
        Err(_) => {
            let (raw_tx, raw_rx) = mpsc::channel();
            (raw_tx, raw_rx, None, None)
        }
    }
}

fn spawn_radio(reports: Sender<Input>, configured: Option<Address>) -> Option<Radio> {
    let (jobs_tx, jobs_rx) = mpsc::channel();
    let (wake, thread_wake) = Wake::pair().ok()?;
    let thread = thread::Builder::new()
        .name("fleetpods-bluez".into())
        .spawn(move || worker(jobs_rx, reports, configured, thread_wake))
        .ok()?;
    Some(Radio { jobs: jobs_tx, wake, thread: Some(thread) })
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
    if thread.is_some() {
        (Some(tx), thread)
    } else {
        (None, None)
    }
}

fn worker(
    jobs: Receiver<Job>,
    reports: Sender<Input>,
    mut configured: Option<Address>,
    wake: Wake,
) {
    let bus = match Bus::system() {
        Ok(bus) => bus,
        Err(err) => {
            eprintln!("fleetpodsd: bluetooth is unavailable: {err}");
            while !matches!(jobs.recv(), Ok(Job::Stop) | Err(_)) {}
            return;
        }
    };
    if let Err(err) = bus.listen() {
        eprintln!("fleetpodsd: bluetooth signals are unavailable: {err}");
    }
    let mut live = Live::default();
    let mut bluez_owner = bus.name_owner("org.bluez");
    let mut login1_owner = bus.name_owner("org.freedesktop.login1");
    if let Ok(inv) = bus.inventory() {
        remember_inventory(&reports, configured, &mut live, inv);
        sync(&reports, configured, &mut live);
    }
    loop {
        let timeout = poll_timeout(&live, Instant::now());
        let polled_socket = live.link.identity();
        let (dbus_ready, socket_ready) = wait(&wake, &bus, &live.link, timeout);
        expire_calls(&reports, &mut live);
        if live.link.connect_expired(Instant::now()) {
            eprintln!("fleetpodsd: control socket connect timed out; retrying");
            drop_socket(&mut live, &reports);
            let _ = reports.send(Input::LinkFailed { generation: live.generation, busy: false });
        }
        let mut stop = false;
        while let Ok(job) = jobs.try_recv() {
            if !handle_job(&bus, &reports, &mut configured, &mut live, job) {
                stop = true;
                break;
            }
        }
        if stop {
            break;
        }
        if dbus_ready {
            if bus.pull().is_err() {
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
                    eprintln!("fleetpodsd: ignored bus message from untrusted sender (interface={iface} member={member})");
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
            on_socket(&reports, &mut live);
        } else if socket_ready {
            eprintln!("fleetpodsd: discarded readiness for a replaced control socket");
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
        busy: profile_busy(live, true),
    };
    if live.reported_profiles != Some(profiles) {
        live.reported_profiles = Some(profiles);
        let _ = reports.send(Input::BluetoothProfiles(profiles));
    }
}

fn profile_busy(live: &Live, include_handsfree: bool) -> bool {
    live.calls.iter().any(|c| {
        matches!(
            c.kind,
            CallKind::Profile { .. }
                | CallKind::RestartDisconnect { .. }
                | CallKind::RestartConnect { .. }
        ) || (include_handsfree && matches!(c.kind, CallKind::Handsfree { .. }))
    })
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
    } else if profile_busy(live, handsfree) {
        Some(TransportReply::Busy)
    } else {
        let res = match live.paths.get(&address).cloned() {
            Some(path) => enqueue(
                bus,
                live,
                &path,
                "ConnectProfile",
                Some(if handsfree { bluez::HANDSFREE } else { bluez::A2DP_SINK }),
                if handsfree { CallKind::Handsfree { id } } else { CallKind::Profile { id } },
            ),
            None => Err(format!("no BlueZ device for {address}")),
        };
        if let Err(err) = res {
            eprintln!("fleetpodsd: profile request failed: {err}");
            Some(TransportReply::Failed)
        } else {
            None
        }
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
    Unregister(RequestId),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Air {
    current: Vec<u8>,
    registered: bool,
    update_after_registration: bool,
    updated_at: Option<Instant>,
    wanted: bool,
    want_scan: bool,
    scanned: bool,
    scan_checked_at: Option<Instant>,
    scan_retry_at: Option<Instant>,
    pairing_until: Option<Instant>,
    pairing_prepare_at: Option<Instant>,
    foreign_pairing: BTreeSet<Address>,
    foreign_pairing_until: Option<Instant>,
    advertisement: Task,
    removal: Option<Task>,
    requests: Requests,
    clock_origin: Instant,
    scan_transport: Option<&'static str>,
}

impl Default for Air {
    fn default() -> Self {
        Self {
            current: Vec::new(),
            registered: false,
            update_after_registration: false,
            updated_at: None,
            wanted: false,
            want_scan: false,
            scanned: false,
            scan_checked_at: None,
            scan_retry_at: None,
            pairing_until: None,
            pairing_prepare_at: None,
            foreign_pairing: BTreeSet::new(),
            foreign_pairing_until: None,
            advertisement: Task::new(ADVERTISEMENT_POLICY),
            removal: None,
            requests: Requests::default(),
            clock_origin: Instant::now(),
            scan_transport: None,
        }
    }
}

#[cfg(feature = "formal")]
pub mod formal_air {
    pub use super::AdvertisementAction as Action;
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum InFlight {
        Register(RequestId),
        Unregister(RequestId),
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
    pub struct AdvMachine {
        air: Air,
    }

    impl AdvMachine {
        pub fn new() -> Self {
            Self::default()
        }
        fn at(&self, now: MonoMs) -> Instant {
            self.air.clock_origin + Duration::from_millis(now.0)
        }
        fn calls(&self, in_flight: Option<InFlight>) -> Vec<PendingCall> {
            let sent = self.air.clock_origin;
            match in_flight {
                Some(InFlight::Register(id)) => {
                    vec![PendingCall { serial: 1, kind: CallKind::Advertise { id }, sent }]
                }
                Some(InFlight::Unregister(id)) => {
                    vec![PendingCall { serial: 1, kind: CallKind::Unadvertise { id }, sent }]
                }
                None => Vec::new(),
            }
        }
        pub fn request(&mut self, bytes: Vec<u8>) {
            self.air.request_advertisement(bytes);
        }
        pub fn release(&mut self) {
            self.air.release_advertisement();
        }
        pub fn can_update(&self, in_flight: Option<InFlight>) -> bool {
            self.air.can_update_advertisement(&self.calls(in_flight))
        }
        pub fn note_update_sent(&mut self, now: MonoMs) {
            self.air.updated_at = Some(self.at(now));
        }
        pub fn defer_update(&mut self) {
            self.air.update_after_registration = true;
        }
        pub fn take_deferred_update(&mut self) -> bool {
            std::mem::take(&mut self.air.update_after_registration)
        }
        pub fn advance(&mut self, now: MonoMs, in_flight: Option<InFlight>) -> Option<Action> {
            let (at, calls) = (self.at(now), self.calls(in_flight));
            self.air.advance_advertisement(at, &calls)
        }
        pub fn register_reply(&mut self, id: RequestId, accepted: bool, now: MonoMs) {
            let at = self.at(now);
            self.air.advertisement_reply(id, accepted, at);
        }
        pub fn register_timeout(&mut self, id: RequestId, now: MonoMs) {
            let at = self.at(now);
            self.air.advertisement_reply(id, false, at);
            self.air.retire_advertisement();
        }
        pub fn unregister_reply(&mut self, id: RequestId, removed: bool, now: MonoMs) {
            let at = self.at(now);
            self.air.advertisement_removal_reply(id, removed, at);
        }
        pub fn release_callback(&mut self) {
            self.air.advertisement_removed();
        }
        pub fn bluez_restarted(&mut self) {
            self.air.advertisement_removed();
            self.air.advertisement.reset();
        }
        pub fn registered(&self) -> bool {
            self.air.registered
        }
        pub fn wanted(&self) -> bool {
            self.air.wanted
        }
        pub fn budget(&self) -> u32 {
            self.air.advertisement.budget().0
        }
        pub fn payload(&self) -> &[u8] {
            &self.air.current
        }
    }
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

    fn monotonic(&self, now: Instant) -> MonoMs {
        MonoMs(now.saturating_duration_since(self.clock_origin).as_millis() as u64)
    }

    fn request_advertisement(&mut self, bytes: Vec<u8>) {
        if !self.wanted {
            self.advertisement.reset();
        }
        self.current = bytes;
        self.wanted = true;
    }

    fn can_update_advertisement(&self, calls: &[PendingCall]) -> bool {
        self.registered && !has_adv_call(calls)
    }

    fn updates_settle_at(&self, now: Instant) -> Option<Instant> {
        self.updated_at.map(|at| at + UPDATE_SETTLE).filter(|u| now < *u)
    }

    fn release_advertisement(&mut self) {
        self.wanted = false;
        self.update_after_registration = false;
        self.advertisement.reset();
    }

    fn advance_advertisement(
        &mut self,
        now: Instant,
        calls: &[PendingCall],
    ) -> Option<AdvertisementAction> {
        if has_adv_call(calls) {
            return None;
        }
        if (!self.wanted || self.pairing_paused(now)) && self.registered {
            self.retire_advertisement();
        }
        if self.removal.is_some() && self.updates_settle_at(now).is_some() {
            return None;
        }
        let at = self.monotonic(now);
        if let Some(removal) = &mut self.removal {
            return removal
                .launch(&mut self.requests, Generation(0), at)
                .map(AdvertisementAction::Unregister);
        }
        if !self.wanted || self.pairing_paused(now) || self.registered {
            return None;
        }
        self.advertisement
            .launch(&mut self.requests, Generation(0), at)
            .map(AdvertisementAction::Register)
    }

    fn advertisement_reply(&mut self, id: RequestId, accepted: bool, now: Instant) {
        let current = self.advertisement.reply(id, accepted, self.monotonic(now));
        if accepted {
            self.registered = true;
            if !current {
                self.retire_advertisement();
            }
        }
    }

    fn retire_advertisement(&mut self) {
        self.removal.get_or_insert_with(|| Task::new(ADVERTISEMENT_POLICY));
    }

    fn advertisement_removal_reply(&mut self, id: RequestId, removed: bool, now: Instant) {
        let at = self.monotonic(now);
        if self.removal.as_mut().is_some_and(|t| t.reply(id, removed, at)) && removed {
            self.advertisement_removed();
        }
    }

    fn advertisement_removed(&mut self) {
        self.registered = false;
        self.update_after_registration = false;
        self.removal = None;
        if matches!(
            self.advertisement.state(),
            TaskState::Succeeded { .. } | TaskState::Running { .. }
        ) {
            self.advertisement.reset();
        }
    }

    fn advertisement_wake(&self, now: Instant) -> Option<Instant> {
        if let Some(removal) = &self.removal {
            let due = match removal.state() {
                TaskState::Backoff { until } | TaskState::Deferred { until } => {
                    self.clock_origin + Duration::from_millis(until.0)
                }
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
        match self.advertisement.state() {
            TaskState::Backoff { until } | TaskState::Deferred { until } => {
                Some(self.clock_origin + Duration::from_millis(until.0))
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
        self.scan_transport = if accepted { transport } else { None };
        self.scan_retry_at = (!accepted).then_some(now + Duration::from_secs(1));
    }
}

fn has_adv_call(calls: &[PendingCall]) -> bool {
    calls
        .iter()
        .any(|c| matches!(c.kind, CallKind::Advertise { .. } | CallKind::Unadvertise { .. }))
}

fn has_scan_call(calls: &[PendingCall]) -> bool {
    calls.iter().any(|c| {
        matches!(
            c.kind,
            CallKind::StartDiscovery | CallKind::StopDiscovery | CallKind::ScanFilter { .. }
        )
    })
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
    if live.adapter_path.is_some() && !has_adv_call(&live.calls) {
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
) -> bool {
    match job {
        Job::Stop => {
            release_air(bus, live);
            return false;
        }
        Job::Open { generation } => {
            if live.generation != generation {
                close_control(live, reports);
            }
            live.defer_attach = false;
            live.generation = generation;
            live.socket_for = None;
            begin_open(bus, reports, *configured, live);
        }
        Job::Follow => {
            live.defer_attach = false;
            sync(reports, *configured, live);
        }
        Job::Select { address } => {
            if *configured != address {
                *configured = address;
                if live.accessory != address {
                    close_control(live, reports);
                    live.accessory = None;
                    live.name.clear();
                    live.bonded = None;
                    live.connected = None;
                    live.reported_profiles = None;
                    live.defer_attach = false;
                }
                sync(reports, *configured, live);
            }
        }
        Job::ConnectTransport { address, id } => {
            connect_profile(bus, reports, live, address, id, false)
        }
        Job::ConnectHandsfree { address, id } => {
            connect_profile(bus, reports, live, address, id, true)
        }
        Job::RestartOutput { id, address } => {
            let res = match live.paths.get(&address).cloned() {
                Some(path) => enqueue(
                    bus,
                    live,
                    &path,
                    "DisconnectProfile",
                    Some(bluez::A2DP_SINK),
                    CallKind::RestartDisconnect { id, address },
                ),
                None => Err(format!("no BlueZ device for {address}")),
            };
            if let Err(err) = res {
                eprintln!("fleetpodsd: A2DP restart failed: {err}");
                let _ = reports.send(Input::OutputRestarted { id, ok: false });
            }
        }
        Job::Disconnect { address } => {
            eprintln!(
                "fleetpodsd: local disconnect requested address={address} generation={}",
                live.generation.0
            );
            let res = live
                .paths
                .get(&address)
                .cloned()
                .ok_or_else(|| "device path unavailable".to_owned())
                .and_then(|path| {
                    enqueue(
                        bus,
                        live,
                        &path,
                        "Disconnect",
                        None,
                        CallKind::Disconnect { address, generation: live.generation },
                    )
                });
            if let Err(err) = res {
                eprintln!("fleetpodsd: BlueZ disconnect of {address} failed: {err}");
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
            close_control(live, reports);
            match (live.paths.get(&address).cloned(), live.adapter_path.clone()) {
                (Some(dev), Some(adapter)) => match bus.remove_device(&adapter, &dev) {
                    Ok(serial) => live.calls.push(PendingCall {
                        serial,
                        kind: CallKind::Remove,
                        sent: Instant::now(),
                    }),
                    Err(err) => eprintln!("fleetpodsd: forget {address} failed: {err}"),
                },
                _ => eprintln!("fleetpodsd: no BlueZ device to forget {address}"),
            }
        }
        Job::Advertise(bytes) => {
            live.air.request_advertisement(bytes);
            if !update_advertisement(bus, live) {
                live.air.update_after_registration = true;
            }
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
        Job::ReleaseAir => release_advertisement(bus, live),
        Job::Write { address, bytes } => {
            if live.held != Some(address) || !live.link.is_open() {
                eprintln!("fleetpodsd: control socket for {address} is not open");
            } else if let Err(err) = live.link.send(&bytes) {
                eprintln!("fleetpodsd: control write failed: {err}");
                drop_socket(live, reports);
            } else {
                let _ = read_socket(live, reports);
            }
        }
    }
    true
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
        if let Err(err) = attach_control(live, device.address, reports) {
            eprintln!("fleetpodsd: {err}");
            let _ = reports.send(Input::LinkFailed { generation: live.generation, busy: false });
        }
    }
    match bus.connected(&device.path) {
        Ok(up) => {
            if let Some(d) = live.devices.iter_mut().find(|d| d.address == device.address) {
                d.connected = up;
            }
            if up {
                note_connected(live, reports, true);
            }
        }
        Err(err) => eprintln!("fleetpodsd: could not read Connected for {}: {err}", device.address),
    }
}

fn enqueue(
    bus: &Bus,
    live: &mut Live,
    path: &str,
    method: &str,
    arg: Option<&str>,
    kind: CallKind,
) -> Result<(), String> {
    let serial = bus.call(path, method, arg)?;
    live.calls.push(PendingCall { serial, kind, sent: Instant::now() });
    Ok(())
}

fn submit_call(
    bus: &Bus,
    live: &mut Live,
    msg: dbus::Message,
    kind: CallKind,
) -> Result<(), String> {
    let serial = bus.submit(msg)?;
    live.calls.push(PendingCall { serial, kind, sent: Instant::now() });
    Ok(())
}

fn expire_calls(reports: &Sender<Input>, live: &mut Live) {
    let now = Instant::now();
    for call in std::mem::take(&mut live.calls) {
        if call.sent.elapsed() < Duration::from_secs(25) {
            live.calls.push(call);
            continue;
        }
        match call.kind {
            CallKind::ScanFilter { transport } => {
                eprintln!("fleetpodsd: Bluetooth discovery filter timed out; retrying");
                live.air.scan_filter_result(transport, false, now);
            }
            CallKind::Advertise { id } => {
                live.air.advertisement_reply(id, false, now);
                live.air.retire_advertisement();
            }
            CallKind::Unadvertise { id } => live.air.advertisement_removal_reply(id, false, now),
            CallKind::StopDiscovery => {
                eprintln!("fleetpodsd: Bluetooth discovery stop timed out; retrying");
            }
            CallKind::StartDiscovery => {
                eprintln!("fleetpodsd: Bluetooth discovery start timed out; retrying");
                live.air.scan_result(false, now);
            }
            CallKind::Profile { id } => {
                eprintln!("fleetpodsd: AirPods audio profile request went unanswered");
                let _ = reports.send(Input::TransportReply { id, reply: TransportReply::TimedOut });
            }
            CallKind::Handsfree { id } => {
                eprintln!("fleetpodsd: optional hands-free setup timed out");
                let _ = reports.send(Input::HandsfreeReply { id, ok: false });
            }
            CallKind::RestartDisconnect { id, .. } | CallKind::RestartConnect { id } => {
                let _ = reports.send(Input::OutputRestarted { id, ok: false });
            }
            CallKind::Disconnect { address, generation } => {
                eprintln!("fleetpodsd: Bluetooth release timed out address={address}");
                let _ =
                    reports.send(Input::LinkReleased { accessory: address, generation, ok: false });
            }
            CallKind::Remove => {}
        }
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
                live.adapter = Some(address);
                live.adapter_path = Some(path.clone());
                let _ = reports.send(Input::Controller(address));
            }
            for dev in &mut live.devices {
                if dev.adapter_path == path {
                    dev.adapter = Some(address);
                }
            }
            sync(reports, configured, live);
        }
        Notice::Name { present: false } => {
            live.restoring_bluez = true;
            live.bluez_back_pending = false;
            live.defer_attach = true;
            reset_bluez_state(reports, live);
            let _ = reports.send(Input::BluezLost);
            note_connected(live, reports, false);
        }
        Notice::Name { present: true } => {
            live.bluez_back_pending = true;
            reset_bluez_state(reports, live);
            eprintln!("fleetpodsd: bluetoothd returned; resyncing inventory");
            bluez_returned(reports, configured, live, bus.inventory().ok());
        }
        Notice::Sleep(sleeping) => {
            let _ = reports.send(if sleeping { Input::Suspend } else { Input::Resume });
            if sleeping {
                live.defer_attach = true;
                close_control(live, reports);
            }
        }
        Notice::AdapterPower { path, up } => {
            if live.adapter_path.as_deref() == Some(path.as_str()) {
                if !up {
                    live.air.scan_result(false, Instant::now());
                    live.defer_attach = true;
                    close_control(live, reports);
                }
                let _ = reports.send(Input::AdapterPower(up));
            }
        }
        Notice::DiscoveryStopped(path) => {
            if live.adapter_path.as_deref() == Some(path.as_str()) {
                if live.air.want_scan {
                    eprintln!("fleetpodsd: Bluetooth discovery stopped; restarting");
                }
                live.air.scan_result(false, Instant::now());
            }
        }
        Notice::Transport { device, active } => {
            if let Some(accessory) =
                device.filter(|_| device == live.accessory || device == configured)
            {
                let _ = reports.send(Input::Transport { accessory, active });
            }
        }
        Notice::Volume { device, level } => {
            if let Some(accessory) =
                device.filter(|_| device == live.accessory || device == configured)
            {
                let _ = reports.send(Input::Volume { accessory, level });
            }
        }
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
                dev.connected = c;
                if !c {
                    dev.services_resolved = false;
                }
            }
            if let Some(r) = patch.services_resolved {
                dev.services_resolved = r;
            }
            if let Some(p) = patch.paired {
                dev.paired = p;
            }
            if let Some(b) = patch.bonded {
                dev.bonded = b;
            }
            if let Some(r) = patch.rssi {
                dev.rssi = Some(r);
            }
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
    let failed = match &result {
        CallResult::Done => None,
        CallResult::Failed { name, .. }
            if name.ends_with("InProgress")
                || name.ends_with("AlreadyConnected")
                || (matches!(call.kind, CallKind::Disconnect { .. })
                    && name.ends_with("NotConnected")) =>
        {
            None
        }
        CallResult::Failed { name, message } => Some(format!("{name}: {message}")),
    };
    let status_text = |r: &CallResult| match r {
        CallResult::Done => "connected".to_string(),
        CallResult::Failed { name, message } => format!("{name}: {message}"),
    };
    match call.kind {
        CallKind::ScanFilter { transport } => {
            live.air.scan_filter_result(
                transport,
                matches!(&result, CallResult::Done),
                Instant::now(),
            );
            if let CallResult::Failed { name, message } = &result {
                eprintln!(
                    "fleetpodsd: Bluetooth discovery filter failed: {name}: {message}; retrying"
                );
            }
            if live.air.scanned
                && ((!live.air.want_scan && !live.air.wanted)
                    || live.air.pairing_paused(Instant::now()))
            {
                stop_discovery(bus, live);
            }
        }
        CallKind::StartDiscovery => {
            let accepted = matches!(&result, CallResult::Done)
                || matches!(&result, CallResult::Failed { name, .. } if name.ends_with("InProgress"));
            live.air.scan_result(accepted, Instant::now());
            if accepted {
                eprintln!(
                    "fleetpodsd: Bluetooth discovery {}",
                    if matches!(&result, CallResult::Done) { "started" } else { "already running" }
                );
                if (!live.air.want_scan && !live.air.wanted)
                    || live.air.pairing_paused(Instant::now())
                {
                    stop_discovery(bus, live);
                }
            } else if let CallResult::Failed { name, message } = &result {
                eprintln!("fleetpodsd: Bluetooth discovery failed: {name}: {message}; retrying");
            }
        }
        CallKind::StopDiscovery => {
            let stopped = matches!(&result, CallResult::Done)
                || matches!(&result, CallResult::Failed { name, message }
                    if name.ends_with("NotReady")
                        || (name.ends_with("Failed") && message == "No discovery started"));
            if stopped {
                live.air.scan_result(false, Instant::now());
                live.air.scan_transport = None;
                set_scan_filter(bus, live, None);
                eprintln!("fleetpodsd: Bluetooth discovery released");
            } else if let Some(err) = failed {
                eprintln!("fleetpodsd: Bluetooth discovery stop failed: {err}");
            }
        }
        CallKind::RestartDisconnect { id, address } => {
            if let Some(err) = failed {
                eprintln!("fleetpodsd: A2DP reset disconnect: {err}");
            }
            let res = match live.paths.get(&address).cloned() {
                Some(path) => enqueue(
                    bus,
                    live,
                    &path,
                    "ConnectProfile",
                    Some(bluez::A2DP_SINK),
                    CallKind::RestartConnect { id },
                ),
                None => Err(format!("no BlueZ device for {address}")),
            };
            if let Err(err) = res {
                eprintln!("fleetpodsd: A2DP reset reconnect: {err}");
                let _ = reports.send(Input::OutputRestarted { id, ok: false });
            }
        }
        CallKind::RestartConnect { id } => {
            if let Some(err) = &failed {
                eprintln!("fleetpodsd: A2DP reset reconnect: {err}");
            }
            let _ = reports.send(Input::OutputRestarted { id, ok: failed.is_none() });
        }
        CallKind::Advertise { id } => {
            let accepted = match &result {
                CallResult::Done => true,
                CallResult::Failed { name, .. } if name.ends_with("AlreadyExists") => true,
                CallResult::Failed { name, message } => {
                    eprintln!("fleetpodsd: fleet advertisement failed: {name}: {message}");
                    false
                }
            };
            live.air.advertisement_reply(id, accepted, Instant::now());
            if std::mem::take(&mut live.air.update_after_registration) {
                update_advertisement(bus, live);
            }
        }
        CallKind::Unadvertise { id } => {
            let removed = matches!(&result, CallResult::Done)
                || matches!(&result, CallResult::Failed { name, .. } if name.ends_with("DoesNotExist"));
            if !removed {
                eprintln!(
                    "fleetpodsd: fleet advertisement removal failed; keeping cleanup pending"
                );
            }
            live.air.advertisement_removal_reply(id, removed, Instant::now());
        }
        CallKind::Disconnect { address, generation } => {
            let ok = matches!(&result, CallResult::Done)
                || matches!(&result, CallResult::Failed { name, .. } if name.ends_with("NotConnected"));
            eprintln!(
                "fleetpodsd: Bluetooth release completed address={address} generation={} ok={ok}",
                generation.0
            );
            let _ = reports.send(Input::LinkReleased { accessory: address, generation, ok });
            if let Some(err) = failed {
                eprintln!("fleetpodsd: bluetooth disconnect failed: {err}");
            }
        }
        CallKind::Profile { id } => {
            eprintln!(
                "fleetpodsd: AirPods audio profile reply after {} ms: {}",
                call.sent.elapsed().as_millis(),
                status_text(&result)
            );
            if let Some(err) = &failed {
                eprintln!("fleetpodsd: bluetooth call failed: {err}");
            }
            let reply = match &result {
                CallResult::Failed { name, message }
                    if name.ends_with("InProgress") || message.contains("br-connection-busy") =>
                {
                    TransportReply::Busy
                }
                _ if failed.is_some() => TransportReply::Failed,
                _ => TransportReply::Connected,
            };
            let _ = reports.send(Input::TransportReply { id, reply });
        }
        CallKind::Handsfree { id } => {
            let _ =
                reports.send(Input::HandsfreeReply { id, ok: matches!(result, CallResult::Done) });
            eprintln!(
                "fleetpodsd: hands-free profile reply after {} ms: {}",
                call.sent.elapsed().as_millis(),
                status_text(&result)
            );
        }
        CallKind::Remove => {
            if let Some(err) = failed {
                eprintln!("fleetpodsd: bluetooth call failed: {err}");
            }
        }
    }
}

fn on_socket(reports: &Sender<Input>, live: &mut Live) {
    if live.link.connecting() {
        match live.link.finish_connect() {
            Ok(false) => {}
            Ok(true) => {
                announce_socket(live, reports);
                let _ = read_socket(live, reports);
            }
            Err(err) => {
                eprintln!("fleetpodsd: control socket failed: {err}");
                drop_socket(live, reports);
                let _ =
                    reports.send(Input::LinkFailed { generation: live.generation, busy: false });
            }
        }
        return;
    }
    let _ = read_socket(live, reports);
}

fn reset_bluez_state(reports: &Sender<Input>, live: &mut Live) {
    for call in std::mem::take(&mut live.calls) {
        match call.kind {
            CallKind::Profile { id } => {
                let _ = reports.send(Input::TransportReply { id, reply: TransportReply::Failed });
            }
            CallKind::Handsfree { id } => {
                let _ = reports.send(Input::HandsfreeReply { id, ok: false });
            }
            CallKind::RestartDisconnect { id, .. } | CallKind::RestartConnect { id } => {
                let _ = reports.send(Input::OutputRestarted { id, ok: false });
            }
            CallKind::Disconnect { address, generation } => {
                let _ =
                    reports.send(Input::LinkReleased { accessory: address, generation, ok: false });
            }
            _ => {}
        }
    }
    live.air.advertisement_removed();
    live.air.advertisement.reset();
    live.air.scan_transport = None;
    live.air.scan_result(false, Instant::now());
    live.air.foreign_pairing.clear();
    live.air.foreign_pairing_until = None;
    live.devices.clear();
    live.paths.clear();
    live.adapters.clear();
    live.reported_profiles = None;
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
    live.adapters = inventory.adapters;
    live.devices = inventory.devices;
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
                close_control(live, reports);
                live.name.clear();
                live.bonded = None;
                live.paths.remove(&address);
                live.defer_attach = false;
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
        live.adapter = Some(adapter);
        live.adapter_path = Some(device.adapter_path.clone());
        let _ = reports.send(Input::Controller(adapter));
    }
    if live.accessory != Some(device.address) || live.name != device.name {
        live.accessory = Some(device.address);
        live.name = device.name.clone();
        let _ = reports.send(Input::Paired { address: device.address, name: device.name.clone() });
    }
    if live.bonded != Some((device.address, device.bonded)) {
        live.bonded = Some((device.address, device.bonded));
        if device.bonded && live.air.pairing_paused(Instant::now()) {
            live.air.pairing_until = Some(Instant::now() + Duration::from_secs(5));
        }
        let _ = reports.send(Input::Bonded { address: device.address, saved: device.bonded });
        eprintln!(
            "fleetpodsd: Bluetooth pairing address={} paired={} bonded={}",
            device.address, device.paired, device.bonded
        );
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
    match bus.enable_pairing(adapter) {
        Ok(()) => live.air.pairing_prepare_at = live.air.pairing_until,
        Err(err) => {
            eprintln!("fleetpodsd: could not enable Bluetooth pairing: {err}");
            live.air.pairing_prepare_at = Some(now + Duration::from_secs(5));
        }
    }
}

fn observe_foreign_pairing_devices(live: &mut Live, configured: Option<Address>, now: Instant) {
    let mut present = HashSet::new();
    let devices: Vec<_> = live
        .devices
        .iter()
        .filter(|d| {
            (d.control || d.handsfree || d.headset)
                && Some(d.address) != configured
                && live.accessory != Some(d.address)
        })
        .map(|d| (d.address, d.connected, d.has_pairing()))
        .collect();
    for (addr, connected, bonded) in devices {
        present.insert(addr);
        live.air.observe_foreign_pairing(addr, connected, bonded, now);
    }
    for addr in live
        .air
        .foreign_pairing
        .iter()
        .filter(|a| !present.contains(a))
        .copied()
        .collect::<Vec<_>>()
    {
        live.air.observe_foreign_pairing(addr, false, false, now);
    }
}

fn service_advertisement(bus: &Bus, live: &mut Live) {
    if live.adapter_path.is_none() {
        return;
    }
    match live.air.advance_advertisement(Instant::now(), &live.calls) {
        Some(AdvertisementAction::Register(id)) => register_advertisement(bus, live, id),
        Some(AdvertisementAction::Unregister(id)) => unregister_advertisement(bus, live, id),
        None => {}
    }
}

fn tear_down_socket(live: &mut Live, reports: &Sender<Input>, defer_attach: bool, log_close: bool) {
    if defer_attach {
        live.defer_attach = true;
    }
    let open = live.link.fd().is_some();
    if open && log_close {
        eprintln!("fleetpodsd: locally closing control generation={}", live.generation.0);
    }
    live.link.close();
    live.held = None;
    if open {
        live.socket_for = None;
        let _ = reports.send(Input::ControlSocket { up: false, generation: live.generation });
    }
}

fn close_control(live: &mut Live, reports: &Sender<Input>) {
    tear_down_socket(live, reports, false, true);
}

fn drop_socket(live: &mut Live, reports: &Sender<Input>) {
    tear_down_socket(live, reports, true, false);
    note_connected(live, reports, false);
}

fn note_connected(live: &mut Live, reports: &Sender<Input>, up: bool) {
    if live.connected == Some(up) {
        return;
    }
    eprintln!(
        "fleetpodsd: Bluetooth connection changed up={up} generation={} control_open={}",
        live.generation.0,
        live.link.is_open()
    );
    live.connected = Some(up);
    let _ = reports.send(Input::Bluez(up));
    if !up && live.link.fd().is_some() {
        tear_down_socket(live, reports, true, false);
    }
}

fn attach_control(
    live: &mut Live,
    address: Address,
    reports: &Sender<Input>,
) -> Result<(), String> {
    if !(live.held == Some(address) && (live.link.is_open() || live.link.connecting())) {
        live.link.close();
        live.held = None;
        live.socket_for = None;
        eprintln!("fleetpodsd: starting control socket generation={}", live.generation.0);
    }
    match live.link.attach(address) {
        Ok(Attach::Up) => {
            live.held = Some(address);
            announce_socket(live, reports);
            Ok(())
        }
        Ok(Attach::Connecting) => {
            live.held = Some(address);
            Ok(())
        }
        Err(err) => Err(format!("control socket to {address} failed: {err}")),
    }
}

fn announce_socket(live: &mut Live, reports: &Sender<Input>) {
    if live.socket_for != Some(live.generation) {
        eprintln!("fleetpodsd: control socket ready generation={}", live.generation.0);
        let _ = reports.send(Input::ControlSocket { up: true, generation: live.generation });
        live.socket_for = Some(live.generation);
    }
}

fn read_socket(live: &mut Live, reports: &Sender<Input>) -> Result<(), String> {
    let packets = live.link.read_packets().map_err(|err| {
        eprintln!(
            "fleetpodsd: control read ended generation={} address={:?} error={err}",
            live.generation.0, live.held
        );
        live.defer_attach = true;
        live.held = None;
        live.socket_for = None;
        let _ = reports.send(Input::ControlSocket { up: false, generation: live.generation });
        err.to_string()
    })?;
    for packet in packets {
        let _ = reports.send(Input::Accessory { generation: live.generation, packet });
    }
    Ok(())
}

fn release_advertisement(bus: &Bus, live: &mut Live) {
    live.air.release_advertisement();
    service_advertisement(bus, live);
}

fn release_air(bus: &Bus, live: &mut Live) {
    release_advertisement(bus, live);
    live.air.want_scan = false;
    if live.air.scanned {
        stop_discovery(bus, live);
    }
    live.air.scanned = false;
}

fn unregister_advertisement(bus: &Bus, live: &mut Live, id: RequestId) {
    if live.calls.iter().any(|c| matches!(c.kind, CallKind::Unadvertise { .. })) {
        return;
    }
    let (Some(path), Ok(object)) = (live.adapter_path.clone(), dbus::Path::new(ADVERTISEMENT))
    else {
        return;
    };
    let Ok(msg) = dbus::Message::new_method_call(
        "org.bluez",
        &path,
        "org.bluez.LEAdvertisingManager1",
        "UnregisterAdvertisement",
    ) else {
        return;
    };
    if let Err(err) = submit_call(bus, live, msg.append1(object), CallKind::Unadvertise { id }) {
        eprintln!("fleetpodsd: fleet advertisement removal submit failed: {err}");
        live.air.advertisement_removal_reply(id, false, Instant::now());
    }
}

fn stop_discovery(bus: &Bus, live: &mut Live) {
    if live
        .calls
        .iter()
        .any(|c| matches!(c.kind, CallKind::StopDiscovery | CallKind::ScanFilter { .. }))
    {
        return;
    }
    let Some(path) = live.adapter_path.clone() else { return };
    if let Ok(msg) =
        dbus::Message::new_method_call("org.bluez", &path, "org.bluez.Adapter1", "StopDiscovery")
    {
        let _ = submit_call(bus, live, msg, CallKind::StopDiscovery);
    }
}

fn set_scan_filter(bus: &Bus, live: &mut Live, transport: Option<&'static str>) {
    let Some(path) = live.adapter_path.clone() else { return };
    let mut filter: HashMap<String, Variant<Box<dyn RefArg>>> = HashMap::new();
    if let Some(t) = transport {
        filter.insert("Transport".into(), Variant(Box::new(t.to_string())));
        filter.insert("DuplicateData".into(), Variant(Box::new(true)));
    }
    if let Ok(msg) = dbus::Message::new_method_call(
        "org.bluez",
        &path,
        "org.bluez.Adapter1",
        "SetDiscoveryFilter",
    ) {
        if let Err(err) =
            submit_call(bus, live, msg.append1(filter), CallKind::ScanFilter { transport })
        {
            eprintln!("fleetpodsd: Bluetooth discovery filter submit failed: {err}; retrying");
            live.air.scan_filter_result(transport, false, Instant::now());
        }
    }
}

fn verify_scan(bus: &Bus, live: &mut Live) {
    let now = Instant::now();
    let check_due = live.air.want_scan
        && live.air.scanned
        && live.air.scan_checked_at.is_none_or(|at| now.duration_since(at) >= SCAN_CHECK);
    if !check_due || live.air.pairing_paused(now) || has_scan_call(&live.calls) {
        return;
    }
    let Some(path) = live.adapter_path.as_deref() else { return };
    live.air.scan_checked_at = Some(now);
    if matches!(bus.discovering(path), Ok(false)) {
        eprintln!("fleetpodsd: Bluetooth discovery stopped without notice; restarting");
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
    if has_scan_call(&live.calls) {
        return;
    }
    let Some(path) = live.adapter_path.clone() else { return };
    let transport = if live.accessory.is_some() { "le" } else { "auto" };
    let due = (!live.air.scanned || live.air.scan_transport != Some(transport))
        && live.air.scan_retry_at.is_none_or(|at| now >= at);
    if !due {
        return;
    }
    if live.air.scan_transport != Some(transport) {
        set_scan_filter(bus, live, Some(transport));
        return;
    }
    if let Ok(msg) =
        dbus::Message::new_method_call("org.bluez", &path, "org.bluez.Adapter1", "StartDiscovery")
    {
        if let Err(err) = submit_call(bus, live, msg, CallKind::StartDiscovery) {
            eprintln!("fleetpodsd: Bluetooth discovery request failed: {err}; retrying");
            live.air.scan_result(false, Instant::now());
        }
    }
}

fn register_advertisement(bus: &Bus, live: &mut Live, id: RequestId) {
    let (Some(path), Ok(object)) = (live.adapter_path.clone(), dbus::Path::new(ADVERTISEMENT))
    else {
        return;
    };
    let Ok(msg) = dbus::Message::new_method_call(
        "org.bluez",
        &path,
        "org.bluez.LEAdvertisingManager1",
        "RegisterAdvertisement",
    ) else {
        return;
    };
    let opts: HashMap<String, Variant<Box<dyn RefArg>>> = HashMap::new();
    if let Err(err) = submit_call(bus, live, msg.append2(object, opts), CallKind::Advertise { id })
    {
        eprintln!("fleetpodsd: fleet advertisement submit failed: {err}");
        live.air.advertisement_reply(id, false, Instant::now());
    }
}

fn update_advertisement(bus: &Bus, live: &mut Live) -> bool {
    if !live.air.can_update_advertisement(&live.calls) {
        return false;
    }
    let mut services = HashMap::new();
    services.insert(
        crate::fleet::wire::FLEET_SERVICE_UUID.to_string(),
        Variant(live.air.current.clone()),
    );
    let mut changed: HashMap<String, Variant<Box<dyn RefArg>>> = HashMap::new();
    changed.insert("ServiceData".into(), Variant(Box::new(services)));
    if let Ok(msg) = dbus::Message::new_signal(
        ADVERTISEMENT,
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
    ) {
        let _ =
            bus.submit(msg.append3("org.bluez.LEAdvertisement1", changed, Vec::<String>::new()));
    }
    live.air.updated_at = Some(Instant::now());
    true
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
    let err = |name: &str, text: &str| {
        msg.error(
            &dbus::strings::ErrorName::new(name).unwrap(),
            &std::ffi::CString::new(text).unwrap(),
        )
    };
    let reply = match (iface.as_str(), member.as_str()) {
        ("org.freedesktop.DBus.ObjectManager", "GetManagedObjects") => {
            let ifaces = HashMap::from([(
                "org.bluez.LEAdvertisement1".to_string(),
                adv_props(&live.air.current),
            )]);
            let objs = HashMap::from([(dbus::Path::new(ADVERTISEMENT).unwrap(), ifaces)]);
            msg.method_return().append1(objs)
        }
        ("org.freedesktop.DBus.Properties", "GetAll") => match msg.read1::<String>() {
            Ok(name) => msg.method_return().append1(if name == "org.bluez.LEAdvertisement1" {
                adv_props(&live.air.current)
            } else {
                HashMap::new()
            }),
            Err(_) => err("org.freedesktop.DBus.Error.InvalidArgs", "Expected interface name"),
        },
        ("org.freedesktop.DBus.Properties", "Get") => match msg.read2::<String, String>() {
            Ok((name, prop)) if name == "org.bluez.LEAdvertisement1" => {
                match adv_prop(&prop, &live.air.current) {
                    Some(v) => msg.method_return().append1(v),
                    None => err(
                        "org.freedesktop.DBus.Error.UnknownProperty",
                        "Unknown advertisement property",
                    ),
                }
            }
            Ok(_) => {
                err("org.freedesktop.DBus.Error.UnknownProperty", "Unknown advertisement property")
            }
            Err(_) => err(
                "org.freedesktop.DBus.Error.InvalidArgs",
                "Expected interface and property name",
            ),
        },
        ("org.freedesktop.DBus.Introspectable", "Introspect") => {
            msg.method_return().append1(ADVERTISEMENT_XML)
        }
        ("org.bluez.LEAdvertisement1", "Release") => msg.method_return(),
        _ => err("org.freedesktop.DBus.Error.UnknownMethod", "Unknown advertisement method"),
    };
    let _ = bus.submit(reply);
    true
}

fn adv_prop(name: &str, payload: &[u8]) -> Option<Variant<Box<dyn RefArg>>> {
    let uuid = crate::fleet::wire::FLEET_SERVICE_UUID.to_string();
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

fn adv_props(payload: &[u8]) -> HashMap<String, Variant<Box<dyn RefArg>>> {
    ["Type", "SecondaryChannel", "MinInterval", "MaxInterval", "ServiceUUIDs", "ServiceData"]
        .into_iter()
        .filter_map(|n| Some((n.into(), adv_prop(n, payload)?)))
        .collect()
}

fn accessory_file() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        })?;
    Some(base.join("fleetpods/accessory"))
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
                eprintln!("fleetpodsd: could not save the selected accessory: {err}");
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
        let mic_path = Arc::clone(&daemon.mic_path);
        let mic_consumer = daemon.take_mic_consumer();
        let mut s = Session {
            daemon,
            radio: None,
            reports: inbox,
            reports_wake: None,
            reports_thread: None,
            audio: None,
            players: None,
            secrets: Some(jobs),
            secret_thread: None,
            warned: false,
            watermark: None,
            mic_path,
            mic_consumer,
            mic_source: None,
            mic_picture: None,
            keyring_retry_at: Some(MonoMs(1)),
        };
        let acc = Address::parse("02:00:00:00:00:09").unwrap();
        let keys = AccessoryKeys { irk: [3; 16], encryption: [4; 16] };
        s.daemon.set_accessory_keys(acc, keys.clone());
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
        assert_eq!(s.daemon.membership().accessory_keys(acc), Some(&keys));
        t.join().unwrap();
    }
}
