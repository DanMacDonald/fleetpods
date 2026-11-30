use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::panel::ipc::Command;
use crate::pods::lifecycle::{Profiles, RequestId};
use crate::retry::{Delay, Limit, Policy, Requests, State as TaskState, Task};
use crate::step::{Effect, Input, TransportReply};
use crate::types::{Address, Clock, Generation, MonoMs};
use crate::Daemon;

use super::bluez::{self, Bus, CallResult, Device, Notice};
use super::control::{Attach, ControlLink};
use super::keyring::{self, Load};
use super::pipewire::{self, Op};
use super::players;
use super::wake::Wake;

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
    mic_path: std::sync::Arc<crate::audio::queue::MicPath>,
    mic_consumer: Option<crate::audio::queue::MicConsumer>,
    mic_source: Option<super::micsource::Running>,
    mic_picture: Option<(bool, bool)>,
    keyring_retry_at: Option<crate::types::MonoMs>,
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
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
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
        let mic_path = std::sync::Arc::clone(&daemon.mic_path);
        let mic_consumer = daemon.take_mic_consumer();
        remember_fleet(&mut daemon);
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

    pub fn use_roster_file(&mut self, path: &std::path::Path) {
        self.watermark = Some(path.to_path_buf());
        if let Ok(bytes) = std::fs::read(path) {
            self.daemon.import_roster_watermark(&bytes);
        }
        if let Ok(bytes) = std::fs::read(path.with_file_name("activity.preference")) {
            self.daemon.activity_preference.restore(&bytes);
        }
    }

    pub fn command(&mut self, command: Command, now: Clock) -> Option<String> {
        if command == Command::FleetReset {
            return Some(self.reset_fleet(now));
        }
        if let Command::Fleet(Ok(crate::panel::ipc::FleetCommand::Remove { address })) = command {
            return Some(self.remove_fleet_member(address, now));
        }
        if let Command::Fleet(Ok(crate::panel::ipc::FleetCommand::LeaveInvitation { id })) = command
        {
            let save = match self.daemon.take_invitation(id) {
                Ok(save) => save,
                Err(error) => return Some(error.into()),
            };
            let result = self.reset_fleet(now);
            self.daemon.restore_invitation(save);
            return Some(if result.starts_with("error:") { result } else { "ok\n".into() });
        }
        if let Command::Fleet(Ok(crate::panel::ipc::FleetCommand::Join {
            address,
            ref name,
            leave: true,
        })) = command
        {
            if let Err(error) = self.daemon.check_rejoin(address) {
                return Some(error.into());
            }
            let result = self.reset_fleet(now);
            if result.starts_with("error:") {
                return Some(result);
            }
            let outcome = self.daemon.step(
                Input::Command(Command::Fleet(Ok(crate::panel::ipc::FleetCommand::Join {
                    address,
                    name: name.clone(),
                    leave: false,
                }))),
                now,
            );
            self.perform(&outcome.effects, now);
            return outcome.reply;
        }
        let outcome = self.daemon.step(Input::Command(command), now);
        self.perform(&outcome.effects, now);
        self.observe_microphone(now);
        outcome.reply
    }

    fn reset_fleet(&mut self, now: Clock) -> String {
        let (reply, done) = mpsc::channel();
        let Some(worker) = &self.secrets else {
            return "error: keyring worker unavailable; fleet was not reset\n".into();
        };
        if worker.send(SecretJob::ResetFleet(reply)).is_err() {
            return "error: keyring worker unavailable; fleet was not reset\n".into();
        }
        let cleared = match done.recv() {
            Ok(Ok(cleared)) => cleared,
            Ok(Err(err)) => return format!("error: fleet reset failed: {err}\n"),
            Err(_) => return "error: keyring worker stopped during fleet reset\n".into(),
        };
        self.daemon.reset_fleet(cleared);
        self.keyring_retry_at = None;
        self.radio(Job::ReleaseAir);
        self.drain_prior_keyring_reports(now);
        let outcome = self.daemon.step(Input::Tick, now);
        self.perform(&outcome.effects, now);
        "Fleet reset on this machine. AirPods pairing preserved.\n".into()
    }

    fn remove_fleet_member(&mut self, address: Address, now: Clock) -> String {
        let fleet = match self.daemon.fleet_without(address) {
            Ok(Some(fleet)) => fleet,
            Ok(None) => return "Device is not a member of this machine's fleet.\n".into(),
            Err(error) => return format!("error: {error}\n"),
        };
        let (reply, done) = mpsc::channel();
        let Some(worker) = &self.secrets else {
            return "error: keyring worker unavailable; member was not removed\n".into();
        };
        if worker.send(SecretJob::ReplaceFleet { fleet, reply }).is_err() {
            return "error: keyring worker unavailable; member was not removed\n".into();
        }
        let stored = match done.recv() {
            Ok(Ok(stored)) => stored,
            Ok(Err(err)) => return format!("error: fleet member removal failed: {err}\n"),
            Err(_) => return "error: keyring worker stopped during member removal\n".into(),
        };
        self.daemon.remove_fleet_member(address, stored);
        self.drain_prior_keyring_reports(now);
        let outcome = self.daemon.step(Input::Tick, now);
        self.perform(&outcome.effects, now);
        format!(
            "Removed {} from this machine's fleet. AirPods pairing preserved.\n",
            address.display()
        )
    }

    fn drain_prior_keyring_reports(&mut self, now: Clock) {
        let pending: Vec<_> = self.reports.try_iter().collect();
        for input in pending {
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
                _ => {}
            }
            let outcome = self.daemon.step(input, now);
            self.perform(&outcome.effects, now);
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
            let outcome = self.daemon.step(input, now);
            self.perform(&outcome.effects, now);
        }
        let outcome = self.daemon.step(Input::Tick, now);
        self.perform(&outcome.effects, now);
        self.observe_microphone(now);
        self.retry_locked_keyring(now);
    }

    fn retry_locked_keyring(&mut self, now: Clock) {
        const RETRY_MS: u64 = 5_000;
        if !self.daemon.keyring_locked() {
            self.keyring_retry_at = None;
            return;
        }
        if self.keyring_retry_at.is_some_and(|at| now.mono.saturating_since(at) < RETRY_MS) {
            return;
        }
        self.keyring_retry_at = Some(now.mono);
        self.secret(SecretJob::Reload);
    }

    fn observe_microphone(&mut self, now: Clock) {
        use std::sync::atomic::Ordering;
        let picture = (
            self.mic_path.streaming.load(Ordering::Relaxed),
            self.mic_path.muted.load(Ordering::Relaxed),
        );
        if self.mic_picture == Some(picture) {
            return;
        }
        self.mic_picture = Some(picture);
        let outcome =
            self.daemon.step(Input::Microphone { streaming: picture.0, muted: picture.1 }, now);
        self.perform(&outcome.effects, now);
    }

    pub fn status(&self, now: Clock) -> String {
        self.daemon.status_line(now)
    }

    pub fn shutdown(&mut self) {
        self.park_microphone();
        if let Some(radio) = &self.radio {
            radio.send(Job::Stop);
        }
        if let Some(audio) = &mut self.audio {
            audio.stop();
        }
        if let Some(players) = &mut self.players {
            players.stop();
        }
        if let Some(secrets) = self.secrets.take() {
            let _ = secrets.send(SecretJob::Stop);
        }
        if let Some(radio) = &mut self.radio {
            radio.stop();
        }
        if let Some(thread) = self.secret_thread.take() {
            let _ = thread.join();
        }
        if let Some(thread) = self.reports_thread.take() {
            let _ = thread.join();
        }
    }

    fn perform(&mut self, effects: &[Effect], _now: Clock) {
        let mut ops = Vec::new();
        for effect in effects {
            match effect {
                Effect::MuteStreams(streams) => {
                    ops.extend(streams.iter().copied().map(Op::Mute));
                }
                Effect::SetDefaultSink { name } => ops.push(Op::Default(name.clone())),
                Effect::StartOutput { id, name } => {
                    ops.push(Op::StartOutput { id: *id, name: name.clone() })
                }
                Effect::MoveStreams(move_streams) => {
                    for stream in &move_streams.streams {
                        ops.push(Op::Move { sink: move_streams.sink.clone(), stream: *stream });
                    }
                }
                Effect::Restore(streams) => {
                    ops.extend(streams.iter().cloned().map(Op::Restore));
                }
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
                        std::sync::Arc::clone(&self.mic_path),
                        consumer,
                        *address,
                        *rate,
                        description.clone(),
                    ) {
                        Ok(running) => self.mic_source = Some(running),
                        Err(consumer) => self.mic_consumer = Some(consumer),
                    }
                }
                if let Some(audio) = &self.audio {
                    audio.send(vec![pipewire::Op::DefaultSource(
                        crate::audio::mic::SOURCE_NAME.into(),
                    )]);
                }
            }
            Effect::HideMicrophone => self.park_microphone(),
            Effect::WriteControl { accessory, bytes, .. } => {
                self.radio(Job::Write { address: *accessory, bytes: bytes.clone() })
            }
            Effect::SelectProfile { id, card, profile } => {
                if let Some(audio) = &self.audio {
                    audio.send(vec![pipewire::Op::Profile {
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
                (Some((card, profile)), Some(audio)) => audio.send(vec![pipewire::Op::Refresh {
                    card: card.clone(),
                    name: profile.clone(),
                    restart: *id,
                }]),
                _ => self.radio(Job::RestartOutput { id: *id, address: *accessory }),
            },

            Effect::PausePlayers(names) => {
                if let Some(players) = &self.players {
                    players.pause(names.clone());
                }
            }
            Effect::SuspendOutput { name } => {
                if let Some(audio) = &self.audio {
                    audio.send(vec![Op::Suspend(name.clone())]);
                }
            }
            Effect::ResumePlayers(names) => {
                if let Some(players) = &self.players {
                    players.play(names.clone());
                }
            }
            Effect::Disconnect { accessory } => self.radio(Job::Disconnect { address: *accessory }),
            Effect::RemoveDevice { accessory } => self.radio(Job::Remove { address: *accessory }),
            Effect::WriteSecret { name, bytes } => {
                self.secret(SecretJob::Item { name: name.clone(), bytes: bytes.clone() });
            }
            Effect::WriteKeyring(fleet) => self.secret(SecretJob::Fleet(fleet.clone())),
            Effect::Send { .. } | Effect::Announce(_) => {}
            Effect::Advertise(bytes) => self.radio(Job::Advertise(bytes.clone())),
            Effect::ReleaseAir => self.radio(Job::ReleaseAir),
            Effect::Listen => self.radio(Job::Listen),
            Effect::StopListen => self.radio(Job::StopListen),
            Effect::StoreWatermark(bytes) => self.store_watermark(bytes),
            Effect::StoreActivity(bytes) => {
                if let Some(path) = &self.watermark {
                    Self::store_state(&path.with_file_name("activity.preference"), bytes);
                }
            }
            Effect::StoreDevices(labels) => {
                if let Err(err) = crate::devices::store(labels) {
                    eprintln!("fleetpodsd: could not save device names: {err}");
                }
            }
            Effect::MuteStreams(_)
            | Effect::StartOutput { .. }
            | Effect::SetDefaultSink { .. }
            | Effect::MoveStreams(_)
            | Effect::Restore(_)
            | Effect::RecheckAudio => {}
        }
    }

    fn park_microphone(&mut self) {
        use std::sync::atomic::Ordering;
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
        match self.audio.as_ref() {
            Some(audio) => audio.send(std::mem::take(ops)),
            None => {
                ops.clear();
                if !self.warned {
                    eprintln!("fleetpodsd: PipeWire is not attached");
                    self.warned = true;
                }
            }
        }
    }

    fn radio(&mut self, job: Job) {
        match self.radio.as_ref() {
            Some(radio) => radio.send(job),
            None => eprintln!("fleetpodsd: bluetooth worker is not running"),
        }
    }

    fn store_watermark(&self, bytes: &[u8]) {
        let Some(path) = &self.watermark else {
            return;
        };
        Self::store_state(path, bytes);
    }

    fn store_state(path: &std::path::Path, bytes: &[u8]) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("tmp");
        let Ok(mut file) = std::fs::File::create(&tmp) else {
            return;
        };
        if file.write_all(bytes).is_err() {
            return;
        }
        let _ = file.sync_all();
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        let _ = std::fs::rename(&tmp, path);
    }

    fn secret(&mut self, job: SecretJob) {
        if self.secrets.as_ref().is_none_or(|secrets| secrets.send(job).is_err()) {
            eprintln!("fleetpodsd: keyring thread is not running");
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn remember_fleet(daemon: &mut Daemon) {
    restore_saved_fleet(daemon, keyring::load());
    if let Some(keys) = load_accessory_keys() {
        daemon.set_accessory_key_map(keys);
    }
}

fn restore_saved_fleet(daemon: &mut Daemon, loaded: Result<Load, String>) {
    match loaded {
        Ok(Load::Open(fleet)) => daemon.restore_fleet(fleet),
        Ok(Load::Missing) => {}
        Ok(Load::Locked) => {
            eprintln!("fleetpodsd: the keyring is locked; the fleet loads once it is unlocked");
            daemon.set_keyring_locked(true);
            daemon.mark_secrets_unavailable();
        }
        Err(err) => {
            eprintln!("fleetpodsd: keyring is not available; retrying every five seconds: {err}");
            daemon.set_keyring_locked(true);
            daemon.mark_secrets_unavailable();
        }
    }
}

fn load_accessory_keys(
) -> Option<std::collections::BTreeMap<Address, crate::fleet::members::AccessoryKeys>> {
    if let Some(bytes) = keyring::load_secret(keyring::KEYS_ITEM).ok().flatten() {
        if let Some(map) = keyring::decode_keys(&bytes) {
            if !map.is_empty() {
                return Some(map);
            }
        }
    }
    let address = configured_accessory()?;
    let irk = keyring::load_secret(keyring::IRK_ITEM).ok().flatten()?;
    let encryption = keyring::load_secret(keyring::ENC_ITEM).ok().flatten()?;
    let mut map = std::collections::BTreeMap::new();
    map.insert(
        address,
        crate::fleet::members::AccessoryKeys {
            irk: irk.as_slice().try_into().ok()?,
            encryption: encryption.as_slice().try_into().ok()?,
        },
    );
    Some(map)
}

enum SecretJob {
    ResetFleet(Sender<Result<keyring::KeyringCleared, String>>),
    ReplaceFleet {
        fleet: crate::fleet::members::Fleet,
        reply: Sender<Result<keyring::KeyringStoredFleet, String>>,
    },
    Fleet(crate::fleet::members::Fleet),
    Item {
        name: String,
        bytes: Vec<u8>,
    },
    Reload,
    Stop,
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
    let Ok((wake, relay_wake)) = Wake::pair() else {
        return (raw_tx, raw_rx, None, None);
    };
    let (tx, rx) = mpsc::channel();
    let relay = thread::Builder::new().name("fleetpods-reports".into()).spawn(move || {
        while let Ok(input) = raw_rx.recv() {
            if tx.send(input).is_err() {
                break;
            }
            relay_wake.poke();
        }
    });
    match relay {
        Ok(thread) => (raw_tx, rx, Some(wake), Some(thread)),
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
        .spawn(move || secret_thread(rx, reports))
        .ok();
    if thread.is_some() {
        (Some(tx), thread)
    } else {
        (None, None)
    }
}

fn secret_thread(jobs: Receiver<SecretJob>, reports: Sender<Input>) {
    while let Ok(job) = jobs.recv() {
        match job {
            SecretJob::Stop => break,
            SecretJob::ResetFleet(reply) => {
                let _ = reply.send(keyring::clear_fleet());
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
                    Ok(Load::Open(fleet)) => Some(fleet),
                    Ok(Load::Missing) => None,
                    Ok(Load::Locked) | Err(_) => continue,
                };
                let keys = load_accessory_keys();
                let _ = reports.send(Input::KeyringUnlocked { fleet, keys });
            }
        }
    }
}

fn worker(jobs: Receiver<Job>, reports: Sender<Input>, configured: Option<Address>, wake: Wake) {
    let mut configured = configured;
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
    if let Ok(inventory) = bus.inventory() {
        remember_inventory(&reports, configured, &mut live, inventory);
        sync(&reports, configured, &mut live);
    }
    loop {
        let timeout = poll_timeout(&live, Instant::now());
        let polled_socket = live.link.identity();
        let (dbus_ready, socket_ready) = wait(&wake, &bus, &live.link, timeout);
        expire_calls(&reports, &mut live);
        expire_connect(&reports, &mut live);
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
            while let Some(message) = bus.pop() {
                let interface =
                    message.interface().map(|value| value.to_string()).unwrap_or_default();
                let member = message.member().map(|value| value.to_string()).unwrap_or_default();
                let Some(verified) = bluez::VerifiedMessage::verify(
                    message,
                    bluez_owner.as_deref(),
                    login1_owner.as_deref(),
                    |serial| live.calls.iter().any(|call| call.serial == serial),
                ) else {
                    eprintln!(
                        "fleetpodsd: ignored bus message from untrusted sender (interface={interface} member={member})"
                    );
                    continue;
                };
                if interface == "org.freedesktop.DBus" && member == "NameOwnerChanged" {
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

impl Default for Live {
    fn default() -> Self {
        Self {
            link: ControlLink::new(),
            devices: Vec::new(),
            adapters: HashMap::new(),
            paths: HashMap::new(),
            adapter: None,
            accessory: None,
            bonded: None,
            name: String::new(),
            connected: None,
            held: None,
            generation: Generation(0),
            socket_for: None,
            calls: Vec::new(),
            adapter_path: None,
            defer_attach: false,
            restoring_bluez: false,
            bluez_back_pending: false,
            reported_profiles: None,
            air: Air::default(),
            known_reported: HashMap::new(),
        }
    }
}

fn report_profiles(reports: &Sender<Input>, live: &mut Live) {
    let Some(address) = live.accessory else {
        live.reported_profiles = None;
        return;
    };
    let device = live.devices.iter().find(|d| d.address == address);
    let profiles = Profiles {
        accessory: address,
        connected: live.connected == Some(true) && live.held == Some(address),
        services_resolved: device.is_some_and(|d| d.connected && d.services_resolved),
        handsfree: device.is_some_and(|d| d.handsfree),
        busy: profile_busy(live, true),
    };
    if live.reported_profiles != Some(profiles) {
        live.reported_profiles = Some(profiles);
        let _ = reports.send(Input::BluetoothProfiles(profiles));
    }
}

fn profile_busy(live: &Live, include_handsfree: bool) -> bool {
    live.calls.iter().any(|call| {
        matches!(
            call.kind,
            CallKind::Profile { .. }
                | CallKind::RestartDisconnect { .. }
                | CallKind::RestartConnect { .. }
        ) || (include_handsfree && matches!(call.kind, CallKind::Handsfree { .. }))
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
        let result = match live.paths.get(&address).cloned() {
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
        if let Err(err) = result {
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

const SCAN_CHECK: Duration = Duration::from_secs(30);
const UPDATE_SETTLE: Duration = Duration::from_secs(1);
const ADVERTISEMENT_POLICY: Policy = Policy {
    delay: Delay::Staged(&[5_000, 10_000, 20_000, 40_000]),
    limit: Limit::Attempts(5),
    request_timeout_ms: None,
    confirmation_timeout_ms: None,
};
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
    use super::*;

    pub use super::AdvertisementAction as Action;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum InFlight {
        Register(RequestId),
        Unregister(RequestId),
    }

    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    pub struct AdvMachine {
        air: Air,
    }

    impl AdvMachine {
        pub fn new() -> Self {
            Self { air: Air::default() }
        }

        fn at(&self, now: MonoMs) -> Instant {
            self.air.clock_origin + Duration::from_millis(now.0)
        }

        fn calls(in_flight: Option<InFlight>, origin: Instant) -> Vec<PendingCall> {
            match in_flight {
                Some(InFlight::Register(id)) => {
                    vec![PendingCall { serial: 1, kind: CallKind::Advertise { id }, sent: origin }]
                }
                Some(InFlight::Unregister(id)) => vec![PendingCall {
                    serial: 1,
                    kind: CallKind::Unadvertise { id },
                    sent: origin,
                }],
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
            let calls = Self::calls(in_flight, self.air.clock_origin);
            self.air.can_update_advertisement(&calls)
        }

        pub fn note_update_sent(&mut self, now: MonoMs) {
            let at = self.at(now);
            self.air.note_update_sent(at);
        }

        pub fn defer_update(&mut self) {
            self.air.update_after_registration = true;
        }

        pub fn take_deferred_update(&mut self) -> bool {
            std::mem::take(&mut self.air.update_after_registration)
        }

        pub fn advance(&mut self, now: MonoMs, in_flight: Option<InFlight>) -> Option<Action> {
            let at = self.at(now);
            let calls = Self::calls(in_flight, self.air.clock_origin);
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

        pub fn set_pairing(&mut self, until: Option<MonoMs>) {
            self.air.pairing_until = until.map(|t| self.at(t));
        }

        pub fn registered(&self) -> bool {
            self.air.registered
        }

        pub fn wanted(&self) -> bool {
            self.air.wanted
        }

        pub fn removal_pending(&self) -> bool {
            self.air.removal.is_some()
        }

        pub fn update_settle_pending(&self, now: MonoMs) -> bool {
            self.air.updates_settle_at(self.at(now)).is_some()
        }

        pub fn budget(&self) -> u32 {
            self.air.advertisement.budget().0
        }

        pub fn state(&self) -> TaskState {
            self.air.advertisement.state()
        }

        pub fn payload(&self) -> &[u8] {
            &self.air.current
        }
    }

    impl Default for AdvMachine {
        fn default() -> Self {
            Self::new()
        }
    }
}

impl Air {
    fn pairing_paused(&self, now: Instant) -> bool {
        self.pairing_until.is_some_and(|until| now < until)
            || self.foreign_pairing_until.is_some_and(|until| now < until)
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
            return;
        }
        if connected {
            self.foreign_pairing.insert(address);
            self.foreign_pairing_until = Some(now + Duration::from_secs(15));
            return;
        }
        if self.foreign_pairing.remove(&address) && self.foreign_pairing.is_empty() {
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
        self.registered
            && !calls.iter().any(|call| {
                matches!(call.kind, CallKind::Advertise { .. } | CallKind::Unadvertise { .. })
            })
    }

    fn note_update_sent(&mut self, now: Instant) {
        self.updated_at = Some(now);
    }

    fn updates_settle_at(&self, now: Instant) -> Option<Instant> {
        self.updated_at.map(|at| at + UPDATE_SETTLE).filter(|until| now < *until)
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
        if calls.iter().any(|call| matches!(call.kind, CallKind::Unadvertise { .. })) {
            return None;
        }
        if calls.iter().any(|call| matches!(call.kind, CallKind::Advertise { .. })) {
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
        if self.removal.as_mut().is_some_and(|task| task.reply(id, removed, at)) && removed {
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
            return Some(self.updates_settle_at(now).map_or(due, |settle| due.max(settle)));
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

    fn observe_pairing(&mut self, paired: bool, payload: Option<&[u8]>, now: Instant) {
        if !paired && payload.and_then(crate::pods::air::pairing_model).is_some() {
            if !self.pairing_paused(now) {
                self.pairing_prepare_at = None;
            }
            self.pairing_until = Some(now + Duration::from_secs(120));
        }
    }

    fn pairing_completed(&mut self, now: Instant) {
        if self.pairing_paused(now) {
            self.pairing_until = Some(now + Duration::from_secs(5));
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

    fn scan_check_due(&self, now: Instant) -> bool {
        self.want_scan
            && self.scanned
            && self.scan_checked_at.is_none_or(|at| now.duration_since(at) >= SCAN_CHECK)
    }

    fn scan_due(&self, transport: &str, now: Instant) -> bool {
        (!self.scanned || self.scan_transport != Some(transport))
            && !self.pairing_paused(now)
            && self.scan_retry_at.is_none_or(|at| now >= at)
    }
}

fn poll_timeout(live: &Live, now: Instant) -> i32 {
    let mut timeout = (!live.calls.is_empty()).then_some(1_000);
    if live.bluez_back_pending {
        timeout = Some(timeout.map_or(1_000, |current| current.min(1_000)));
    }
    if live.link.connecting() {
        timeout = Some(timeout.map_or(1_000, |current| current.min(1_000)));
    }
    if live.air.want_scan {
        let scan = if live.air.scanned && live.air.scan_retry_at.is_none() {
            SCAN_CHECK.as_millis() as i32
        } else {
            1_000
        };
        timeout = Some(timeout.map_or(scan, |current| current.min(scan)));
    }
    if live.adapter_path.is_some()
        && !live.calls.iter().any(|call| {
            matches!(call.kind, CallKind::Advertise { .. } | CallKind::Unadvertise { .. })
        })
    {
        if let Some(at) = live.air.advertisement_wake(now) {
            let wait =
                at.saturating_duration_since(now).as_millis().clamp(1, i32::MAX as u128) as i32;
            timeout = Some(timeout.map_or(wait, |current| current.min(wait)));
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
    unsafe {
        libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms);
    }
    wake.drain();
    let dbus_ready = fds[1].revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) != 0;
    let socket_ready = socket_at.is_some_and(|index| fds[index].revents != 0);
    (dbus_ready, socket_ready)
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
            false
        }
        Job::Open { generation } => {
            if live.generation != generation {
                close_control(live, reports);
            }
            live.defer_attach = false;
            live.generation = generation;
            live.socket_for = None;
            begin_open(bus, reports, *configured, live);
            true
        }
        Job::Follow => {
            live.defer_attach = false;
            sync(reports, *configured, live);
            true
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
            true
        }
        Job::ConnectTransport { address, id } => {
            connect_profile(bus, reports, live, address, id, false);
            true
        }
        Job::ConnectHandsfree { address, id } => {
            connect_profile(bus, reports, live, address, id, true);
            true
        }
        Job::RestartOutput { id, address } => {
            let result = match live.paths.get(&address).cloned() {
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
            if let Err(err) = result {
                eprintln!("fleetpodsd: A2DP restart failed: {err}");
                let _ = reports.send(Input::OutputRestarted { id, ok: false });
            }
            true
        }
        Job::Disconnect { address } => {
            eprintln!(
                "fleetpodsd: local disconnect requested address={address} generation={}",
                live.generation.0
            );
            let result = live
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
            if let Err(err) = result {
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
            true
        }
        Job::Remove { address } => {
            close_control(live, reports);
            match (live.paths.get(&address).cloned(), live.adapter_path.clone()) {
                (Some(device), Some(adapter)) => {
                    if let Err(err) = enqueue_remove(bus, live, &adapter, &device) {
                        eprintln!("fleetpodsd: forget {address} failed: {err}");
                    }
                }
                _ => eprintln!("fleetpodsd: no BlueZ device to forget {address}"),
            }
            true
        }
        Job::Advertise(bytes) => {
            live.air.request_advertisement(bytes);
            if !update_advertisement(bus, live) {
                live.air.update_after_registration = true;
            }
            ensure_scan(bus, live);
            true
        }
        Job::Listen => {
            live.air.want_scan = true;
            ensure_scan(bus, live);
            true
        }
        Job::StopListen => {
            live.air.want_scan = false;
            if live.air.scanned {
                stop_discovery(bus, live);
            }
            true
        }
        Job::ReleaseAir => {
            release_advertisement(bus, live);
            true
        }
        Job::Write { address, bytes } => {
            if live.held != Some(address) || !live.link.is_open() {
                eprintln!("fleetpodsd: control socket for {address} is not open");
                return true;
            }
            if let Err(err) = live.link.send(&bytes) {
                eprintln!("fleetpodsd: control write failed: {err}");
                drop_socket(live, reports);
            } else {
                let _ = read_socket(live, reports);
            }
            true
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
        if let Err(err) = attach_control(live, device.address, reports) {
            eprintln!("fleetpodsd: {err}");
            let _ = reports.send(Input::LinkFailed { generation: live.generation, busy: false });
        }
    }
    let _ = radio_is_up(bus, live, device.address, &device.path, reports);
}

fn radio_is_up(
    bus: &Bus,
    live: &mut Live,
    address: Address,
    path: &str,
    reports: &Sender<Input>,
) -> bool {
    let up = match bus.connected(path) {
        Ok(up) => up,
        Err(err) => {
            eprintln!("fleetpodsd: could not read Connected for {address}: {err}");
            return false;
        }
    };
    if let Some(device) = live.devices.iter_mut().find(|device| device.address == address) {
        device.connected = up;
    }
    if up {
        note_connected(live, reports, true);
    }
    up
}

fn enqueue_remove(bus: &Bus, live: &mut Live, adapter: &str, device: &str) -> Result<(), String> {
    let serial = bus.remove_device(adapter, device)?;
    live.calls.push(PendingCall { serial, kind: CallKind::Remove, sent: Instant::now() });
    Ok(())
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

fn expire_calls(reports: &Sender<Input>, live: &mut Live) {
    let pending = std::mem::take(&mut live.calls);
    let mut keep = Vec::new();
    for call in pending {
        if call.sent.elapsed() < Duration::from_secs(25) {
            keep.push(call);
            continue;
        }
        match call.kind {
            CallKind::ScanFilter { transport } => {
                eprintln!("fleetpodsd: Bluetooth discovery filter timed out; retrying");
                live.air.scan_filter_result(transport, false, Instant::now());
            }
            CallKind::Advertise { id } => {
                live.air.advertisement_reply(id, false, Instant::now());
                live.air.retire_advertisement();
            }
            CallKind::Unadvertise { id } => {
                live.air.advertisement_removal_reply(id, false, Instant::now());
            }
            _ => {}
        }
        if matches!(call.kind, CallKind::StopDiscovery) {
            eprintln!("fleetpodsd: Bluetooth discovery stop timed out; retrying");
        }
        if matches!(call.kind, CallKind::StartDiscovery) {
            eprintln!("fleetpodsd: Bluetooth discovery start timed out; retrying");
            live.air.scan_result(false, Instant::now());
        }
        if let CallKind::Profile { id } = call.kind {
            eprintln!("fleetpodsd: AirPods audio profile request went unanswered");
            let _ = reports.send(Input::TransportReply { id, reply: TransportReply::TimedOut });
        }
        if let CallKind::Handsfree { id } = call.kind {
            eprintln!("fleetpodsd: optional hands-free setup timed out");
            let _ = reports.send(Input::HandsfreeReply { id, ok: false });
        }
        if let CallKind::RestartDisconnect { id, .. } | CallKind::RestartConnect { id } = call.kind
        {
            let _ = reports.send(Input::OutputRestarted { id, ok: false });
        }
        if let CallKind::Disconnect { address, generation } = call.kind {
            eprintln!("fleetpodsd: Bluetooth release timed out address={address}");
            let _ = reports.send(Input::LinkReleased { accessory: address, generation, ok: false });
        }
    }
    live.calls = keep;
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
            device_removed(reports, configured, live, &path);
        }
        Notice::Upsert { mut device, fleet, apple } => {
            observe_pairing(bus, live, apple.as_deref());
            report_advertisement(reports, Some(device.address), fleet, apple);
            report_nearby_metadata(reports, &device, device.rssi);
            if device.adapter.is_none() {
                device.adapter = live.adapters.get(&device.adapter_path).copied();
            }
            if let Some(slot) = live.devices.iter_mut().find(|known| known.path == device.path) {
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
            for device in &mut live.devices {
                if device.adapter_path == path {
                    device.adapter = Some(address);
                }
            }
            sync(reports, configured, live);
        }
        Notice::Name { present: false } => note_bluez_left(reports, live),
        Notice::Name { present: true } => {
            note_bluez_returned(reports, live);
            bluez_returned(reports, configured, live, bus.inventory().ok());
        }
        Notice::Sleep(sleeping) => report_sleep(reports, live, sleeping),
        Notice::AdapterPower { path, up } => report_adapter_power(reports, live, &path, up),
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
            let Some(device) = live.devices.iter_mut().find(|device| device.path == patch.path)
            else {
                return;
            };
            if let Some(connected) = patch.connected {
                device.connected = connected;
                if !connected {
                    device.services_resolved = false;
                }
            }
            if let Some(resolved) = patch.services_resolved {
                device.services_resolved = resolved;
            }
            if let Some(paired) = patch.paired {
                device.paired = paired;
            }
            if let Some(bonded) = patch.bonded {
                device.bonded = bonded;
            }
            if let Some(rssi) = patch.rssi {
                device.rssi = Some(rssi);
            }
            if let Some(name) = patch.name {
                device.name = name;
            }
            if let Some(uuids) = patch.uuids {
                device.handsfree =
                    uuids.iter().any(|uuid| uuid.eq_ignore_ascii_case(bluez::HANDSFREE));
                device.control =
                    uuids.iter().any(|uuid| uuid.eq_ignore_ascii_case(bluez::CONTROL_SERVICE));
            }
            report_nearby_metadata(reports, device, patch.rssi);
            sync(reports, configured, live);
        }
    }
}

fn report_nearby_metadata(reports: &Sender<Input>, device: &Device, rssi: Option<i16>) {
    let _ = reports.send(Input::NearbyMetadata {
        address: device.address,
        name: device.name.clone(),
        rssi,
    });
}

fn report_advertisement(
    reports: &Sender<Input>,
    address: Option<Address>,
    fleet: Option<Vec<u8>>,
    apple: Option<Vec<u8>>,
) {
    if let Some(bytes) = fleet.filter(|bytes| !bytes.is_empty()) {
        let _ = reports.send(Input::Advertisement(bytes));
    }
    if let (Some(address), Some(payload)) = (address, apple.filter(|bytes| !bytes.is_empty())) {
        let _ = reports.send(Input::Proximity { address, payload });
    }
}

fn profile_reply(result: &CallResult, failed: bool) -> TransportReply {
    match result {
        CallResult::Failed { name, message }
            if name.ends_with("InProgress") || message.contains("br-connection-busy") =>
        {
            TransportReply::Busy
        }
        _ if failed => TransportReply::Failed,
        _ => TransportReply::Connected,
    }
}

fn on_reply(bus: &Bus, reports: &Sender<Input>, live: &mut Live, serial: u32, result: CallResult) {
    let Some(index) = live.calls.iter().position(|call| call.serial == serial) else {
        return;
    };
    let call = live.calls.remove(index);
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
    match call.kind {
        CallKind::ScanFilter { transport } => {
            let accepted = matches!(&result, CallResult::Done);
            live.air.scan_filter_result(transport, accepted, Instant::now());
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
                if matches!(&result, CallResult::Done) {
                    eprintln!("fleetpodsd: Bluetooth discovery started");
                } else {
                    eprintln!("fleetpodsd: Bluetooth discovery already running");
                }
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
            } else if let Some(error) = failed {
                eprintln!("fleetpodsd: Bluetooth discovery stop failed: {error}");
            }
        }
        CallKind::RestartDisconnect { id, address } => {
            if let Some(err) = failed {
                eprintln!("fleetpodsd: A2DP reset disconnect: {err}");
            }
            let result = match live.paths.get(&address).cloned() {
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
            if let Err(err) = result {
                eprintln!("fleetpodsd: A2DP reset reconnect: {err}");
                let _ = reports.send(Input::OutputRestarted { id, ok: false });
            }
        }
        CallKind::RestartConnect { id } => {
            let ok = failed.is_none();
            if let Some(err) = failed {
                eprintln!("fleetpodsd: A2DP reset reconnect: {err}");
            }
            let _ = reports.send(Input::OutputRestarted { id, ok });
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
                match &result {
                    CallResult::Done => "connected".to_string(),
                    CallResult::Failed { name, message } => format!("{name}: {message}"),
                }
            );
            if let Some(err) = &failed {
                eprintln!("fleetpodsd: bluetooth call failed: {err}");
            }
            let reply = profile_reply(&result, failed.is_some());
            let _ = reports.send(Input::TransportReply { id, reply });
        }
        CallKind::Handsfree { id } => {
            let _ =
                reports.send(Input::HandsfreeReply { id, ok: matches!(result, CallResult::Done) });
            eprintln!(
                "fleetpodsd: hands-free profile reply after {} ms: {}",
                call.sent.elapsed().as_millis(),
                match result {
                    CallResult::Done => "connected".to_string(),
                    CallResult::Failed { name, message } => format!("{name}: {message}"),
                }
            );
        }
        CallKind::Remove => {
            if let Some(err) = failed {
                eprintln!("fleetpodsd: bluetooth call failed: {err}");
            }
        }
    }
}

fn expire_connect(reports: &Sender<Input>, live: &mut Live) {
    if live.link.connect_expired(Instant::now()) {
        eprintln!("fleetpodsd: control socket connect timed out; retrying");
        drop_socket(live, reports);
        let _ = reports.send(Input::LinkFailed { generation: live.generation, busy: false });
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

fn note_bluez_left(reports: &Sender<Input>, live: &mut Live) {
    live.restoring_bluez = true;
    live.bluez_back_pending = false;
    live.air.scan_result(false, Instant::now());
    live.air.advertisement_removed();
    live.air.advertisement.reset();
    live.air.scan_transport = None;
    live.air.foreign_pairing.clear();
    live.air.foreign_pairing_until = None;
    fail_restarted_calls(reports, live);
    live.defer_attach = true;
    live.devices.clear();
    live.paths.clear();
    live.adapters.clear();
    live.reported_profiles = None;
    report_known_accessories(reports, live);
    let _ = reports.send(Input::BluezLost);
    note_connected(live, reports, false);
}

fn note_bluez_returned(reports: &Sender<Input>, live: &mut Live) {
    fail_restarted_calls(reports, live);
    live.air.advertisement_removed();
    live.air.advertisement.reset();
    live.air.scan_transport = None;
    live.air.scan_result(false, Instant::now());
    live.air.foreign_pairing.clear();
    live.air.foreign_pairing_until = None;
    live.bluez_back_pending = true;
    live.devices.clear();
    live.paths.clear();
    live.adapters.clear();
    live.reported_profiles = None;
    report_known_accessories(reports, live);
    eprintln!("fleetpodsd: bluetoothd returned; resyncing inventory");
}

fn report_adapter_power(reports: &Sender<Input>, live: &mut Live, path: &str, up: bool) {
    if live.adapter_path.as_deref() != Some(path) {
        return;
    }
    if !up {
        live.air.scan_result(false, Instant::now());
        live.defer_attach = true;
        close_control(live, reports);
    }
    let _ = reports.send(Input::AdapterPower(up));
}

fn bluez_returned(
    reports: &Sender<Input>,
    configured: Option<Address>,
    live: &mut Live,
    inventory: Option<bluez::Inventory>,
) {
    if let Some(inventory) = inventory {
        remember_inventory(reports, configured, live, inventory);
        sync(reports, configured, live);
    } else if live.bluez_back_pending {
        return;
    }
    live.bluez_back_pending = false;
    let _ = reports.send(Input::BluezBack);
}

fn fail_restarted_calls(reports: &Sender<Input>, live: &mut Live) {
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
            CallKind::StartDiscovery
            | CallKind::StopDiscovery
            | CallKind::ScanFilter { .. }
            | CallKind::Advertise { .. }
            | CallKind::Unadvertise { .. }
            | CallKind::Remove => {}
        }
    }
}

fn device_removed(
    reports: &Sender<Input>,
    configured: Option<Address>,
    live: &mut Live,
    path: &str,
) {
    if live.accessory.and_then(|address| live.paths.get(&address)).map(String::as_str) == Some(path)
    {
        live.restoring_bluez = false;
    }
    live.paths.retain(|_, known| known != path);
    live.devices.retain(|device| device.path != path);
    sync(reports, configured, live);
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
        .and_then(|device| device.adapter.map(|address| (device.adapter_path.clone(), address)))
        .or_else(|| {
            live.adapters
                .iter()
                .min_by_key(|(path, _)| *path)
                .map(|(path, address)| (path.clone(), *address))
        });
    if let Some((path, address)) = selected {
        live.adapter_path = Some(path);
        if live.adapter != Some(address) {
            live.adapter = Some(address);
            let _ = reports.send(Input::Controller(address));
        }
    }
    if let Some(device) = bluez::select(&live.devices, configured) {
        let active = inventory.transports.get(&device.address).copied().unwrap_or(false);
        let _ = reports.send(Input::Transport { accessory: device.address, active });
    }
}

fn report_known_accessories(reports: &Sender<Input>, live: &mut Live) {
    live.known_reported.retain(|address, (name, connected)| {
        if live.accessory == Some(*address) {
            return false;
        }
        if live.devices.iter().any(|device| {
            device.address == *address && device.has_pairing() && bluez::looks_like_pods(device)
        }) {
            return true;
        }
        if *connected {
            let _ = reports.send(Input::KnownAccessory {
                address: *address,
                name: name.clone(),
                connected: false,
            });
        }
        false
    });
    for device in &live.devices {
        if !device.has_pairing() || !bluez::looks_like_pods(device) {
            continue;
        }
        if live.accessory == Some(device.address) {
            continue;
        }
        let state = (device.name.clone(), device.connected);
        if live.known_reported.get(&device.address) != Some(&state) {
            live.known_reported.insert(device.address, state);
            let _ = reports.send(Input::KnownAccessory {
                address: device.address,
                name: device.name.clone(),
                connected: device.connected,
            });
        }
    }
}

fn sync(reports: &Sender<Input>, configured: Option<Address>, live: &mut Live) {
    observe_foreign_pairing_devices(live, configured, Instant::now());
    report_known_accessories(reports, live);
    if live.accessory.is_some_and(|address| live.devices.iter().any(|d| d.address == address)) {
        live.restoring_bluez = false;
    }
    let Some(device) = bluez::select(&live.devices, configured).cloned() else {
        if live.restoring_bluez {
            note_connected(live, reports, false);
            return;
        }
        if let Some(address) = live.accessory.take() {
            close_control(live, reports);
            live.name.clear();
            live.bonded = None;
            live.paths.remove(&address);
            live.defer_attach = false;
            let _ = reports.send(Input::Unpaired { address });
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
        if device.bonded {
            live.air.pairing_completed(Instant::now());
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
    live.air.observe_pairing(bonded, payload, now);
    if live.air.pairing_paused(now) {
        yield_pairing_window(bus, live);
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
    let mut present = std::collections::HashSet::new();
    let devices: Vec<(Address, bool, bool)> = live
        .devices
        .iter()
        .filter(|device| {
            (device.control || device.handsfree || device.headset)
                && Some(device.address) != configured
                && live.accessory != Some(device.address)
        })
        .map(|device| (device.address, device.connected, device.has_pairing()))
        .collect();
    for (address, connected, bonded) in devices {
        present.insert(address);
        live.air.observe_foreign_pairing(address, connected, bonded, now);
    }
    let vanished: Vec<Address> = live
        .air
        .foreign_pairing
        .iter()
        .filter(|address| !present.contains(address))
        .copied()
        .collect();
    for address in vanished {
        live.air.observe_foreign_pairing(address, false, false, now);
    }
}

fn yield_pairing_window(bus: &Bus, live: &mut Live) {
    if live.air.scanned {
        stop_discovery(bus, live);
    }
    service_advertisement(bus, live);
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
        live.defer_attach = true;
        live.link.close();
        live.held = None;
        live.socket_for = None;
        let _ = reports.send(Input::ControlSocket { up: false, generation: live.generation });
    }
}

fn attach_control(
    live: &mut Live,
    address: Address,
    reports: &Sender<Input>,
) -> Result<(), String> {
    let same = live.held == Some(address) && (live.link.is_open() || live.link.connecting());
    if !same {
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

fn report_sleep(reports: &Sender<Input>, live: &mut Live, sleeping: bool) {
    let _ = reports.send(if sleeping { Input::Suspend } else { Input::Resume });
    if sleeping {
        live.defer_attach = true;
        close_control(live, reports);
    }
}

fn close_control(live: &mut Live, reports: &Sender<Input>) {
    let open = live.link.fd().is_some();
    if open {
        eprintln!("fleetpodsd: locally closing control generation={}", live.generation.0);
    }
    live.link.close();
    live.held = None;
    if open {
        live.socket_for = None;
        let _ = reports.send(Input::ControlSocket { up: false, generation: live.generation });
    }
}

fn drop_socket(live: &mut Live, reports: &Sender<Input>) {
    live.defer_attach = true;
    let open = live.link.fd().is_some();
    live.link.close();
    live.held = None;
    if open {
        live.socket_for = None;
        let _ = reports.send(Input::ControlSocket { up: false, generation: live.generation });
    }
    note_connected(live, reports, false);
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

const ADVERTISEMENT: &str = "/org/fleetpods/advertisement";
/// BlueZ 5.87 reads these as milliseconds. The previous daemon uses this
/// 1M interval, and that is the channel the other laptop scans.
const ADV_MIN_MS: u32 = 100;
const ADV_MAX_MS: u32 = 150;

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
    if live.calls.iter().any(|call| matches!(call.kind, CallKind::Unadvertise { .. })) {
        return;
    }
    let Some(path) = live.adapter_path.clone() else {
        return;
    };
    let Ok(object) = dbus::Path::new(ADVERTISEMENT) else {
        return;
    };
    let Ok(message) = dbus::Message::new_method_call(
        "org.bluez",
        &path,
        "org.bluez.LEAdvertisingManager1",
        "UnregisterAdvertisement",
    ) else {
        return;
    };
    let now = Instant::now();
    match bus.submit(message.append1(object)) {
        Ok(serial) => {
            live.calls.push(PendingCall { serial, kind: CallKind::Unadvertise { id }, sent: now })
        }
        Err(err) => {
            eprintln!("fleetpodsd: fleet advertisement removal submit failed: {err}");
            live.air.advertisement_removal_reply(id, false, now);
        }
    }
}

fn stop_discovery(bus: &Bus, live: &mut Live) {
    if live
        .calls
        .iter()
        .any(|call| matches!(call.kind, CallKind::StopDiscovery | CallKind::ScanFilter { .. }))
    {
        return;
    }
    let Some(path) = live.adapter_path.as_deref() else {
        return;
    };
    let Ok(message) =
        dbus::Message::new_method_call("org.bluez", path, "org.bluez.Adapter1", "StopDiscovery")
    else {
        return;
    };
    if let Ok(serial) = bus.submit(message) {
        live.calls.push(PendingCall {
            serial,
            kind: CallKind::StopDiscovery,
            sent: Instant::now(),
        });
    }
}

fn set_scan_filter(bus: &Bus, live: &mut Live, transport: Option<&'static str>) {
    let Some(path) = live.adapter_path.as_deref() else { return };
    let mut filter: HashMap<String, dbus::arg::Variant<Box<dyn dbus::arg::RefArg>>> =
        HashMap::new();
    if let Some(transport) = transport {
        filter.insert("Transport".into(), dbus::arg::Variant(Box::new(transport.to_string())));
        filter.insert("DuplicateData".into(), dbus::arg::Variant(Box::new(true)));
    }
    if let Ok(message) = dbus::Message::new_method_call(
        "org.bluez",
        path,
        "org.bluez.Adapter1",
        "SetDiscoveryFilter",
    ) {
        match bus.submit(message.append1(filter)) {
            Ok(serial) => live.calls.push(PendingCall {
                serial,
                kind: CallKind::ScanFilter { transport },
                sent: Instant::now(),
            }),
            Err(err) => {
                eprintln!("fleetpodsd: Bluetooth discovery filter submit failed: {err}; retrying");
                live.air.scan_filter_result(transport, false, Instant::now());
            }
        }
    }
}

/// BlueZ can stop scanning while still holding this client's discovery
/// session, without this client seeing a `Discovering` change. Another
/// StartDiscovery then only answers InProgress, so trusting `scanned` left
/// the daemon deaf to case and ear reports. Release the session and start
/// a new one instead.
fn verify_scan(bus: &Bus, live: &mut Live) {
    let now = Instant::now();
    if !live.air.scan_check_due(now)
        || live.air.pairing_paused(now)
        || live.calls.iter().any(|call| {
            matches!(
                call.kind,
                CallKind::StartDiscovery | CallKind::StopDiscovery | CallKind::ScanFilter { .. }
            )
        })
    {
        return;
    }
    let Some(path) = live.adapter_path.as_deref() else { return };
    match bus.discovering(path) {
        Ok(true) => live.air.scan_checked_at = Some(now),
        Ok(false) => {
            eprintln!("fleetpodsd: Bluetooth discovery stopped without notice; restarting");
            live.air.scan_checked_at = Some(now);
            stop_discovery(bus, live);
        }
        Err(_) => live.air.scan_checked_at = Some(now),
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
    if live.calls.iter().any(|call| {
        matches!(
            call.kind,
            CallKind::StartDiscovery | CallKind::StopDiscovery | CallKind::ScanFilter { .. }
        )
    }) {
        return;
    }
    let Some(path) = live.adapter_path.clone() else { return };
    let transport = if live.accessory.is_some() { "le" } else { "auto" };
    if !live.air.scan_due(transport, now) {
        return;
    }
    if live.air.scan_transport != Some(transport) {
        set_scan_filter(bus, live, Some(transport));
        return;
    }
    if let Ok(message) =
        dbus::Message::new_method_call("org.bluez", &path, "org.bluez.Adapter1", "StartDiscovery")
    {
        match bus.submit(message) {
            Ok(serial) => live.calls.push(PendingCall {
                serial,
                kind: CallKind::StartDiscovery,
                sent: Instant::now(),
            }),
            Err(err) => {
                eprintln!("fleetpodsd: Bluetooth discovery request failed: {err}; retrying");
                live.air.scan_result(false, Instant::now());
            }
        }
    }
}

fn register_advertisement(bus: &Bus, live: &mut Live, id: RequestId) {
    let Some(path) = live.adapter_path.clone() else {
        return;
    };
    let Ok(object) = dbus::Path::new(ADVERTISEMENT) else {
        return;
    };
    let Ok(message) = dbus::Message::new_method_call(
        "org.bluez",
        &path,
        "org.bluez.LEAdvertisingManager1",
        "RegisterAdvertisement",
    ) else {
        return;
    };
    let options: HashMap<String, dbus::arg::Variant<Box<dyn dbus::arg::RefArg>>> = HashMap::new();
    let now = Instant::now();
    match bus.submit(message.append2(object, options)) {
        Ok(serial) => {
            live.calls.push(PendingCall { serial, kind: CallKind::Advertise { id }, sent: now })
        }
        Err(err) => {
            eprintln!("fleetpodsd: fleet advertisement submit failed: {err}");
            live.air.advertisement_reply(id, false, now);
        }
    }
}

fn update_advertisement(bus: &Bus, live: &mut Live) -> bool {
    if !live.air.can_update_advertisement(&live.calls) {
        return false;
    }
    let _ = emit_service_data(bus, &live.air.current);
    live.air.note_update_sent(Instant::now());
    true
}

fn emit_service_data(bus: &Bus, payload: &[u8]) -> Result<(), String> {
    let mut services = HashMap::new();
    services.insert(
        crate::fleet::wire::FLEET_SERVICE_UUID.to_string(),
        dbus::arg::Variant(payload.to_vec()),
    );
    let mut changed: HashMap<String, dbus::arg::Variant<Box<dyn dbus::arg::RefArg>>> =
        HashMap::new();
    changed.insert("ServiceData".into(), dbus::arg::Variant(Box::new(services)));
    let message = dbus::Message::new_signal(
        ADVERTISEMENT,
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
    )?;
    bus.submit(message.append3("org.bluez.LEAdvertisement1", changed, Vec::<String>::new()))?;
    Ok(())
}

fn serve_advertisement(bus: &Bus, live: &mut Live, message: &dbus::Message) -> bool {
    if message.path().map(|path| path.to_string()).as_deref() != Some(ADVERTISEMENT) {
        return false;
    }
    if message.msg_type() != dbus::message::MessageType::MethodCall {
        return false;
    }
    let member = message.member().map(|member| member.to_string()).unwrap_or_default();
    if member == "Release" {
        live.air.advertisement_removed();
    }
    if let Some(reply) = advertisement_reply(&live.air.current, message) {
        let _ = bus.submit(reply);
    }
    true
}

fn advertisement_reply(payload: &[u8], message: &dbus::Message) -> Option<dbus::Message> {
    let interface = message.interface().map(|name| name.to_string()).unwrap_or_default();
    let member = message.member().map(|name| name.to_string()).unwrap_or_default();
    let error = |name: &str, text: &str| {
        Some(message.error(
            &dbus::strings::ErrorName::new(name).unwrap(),
            &std::ffi::CString::new(text).unwrap(),
        ))
    };
    match (interface.as_str(), member.as_str()) {
        ("org.freedesktop.DBus.ObjectManager", "GetManagedObjects") => {
            let interfaces = HashMap::from([(
                "org.bluez.LEAdvertisement1".to_string(),
                advertisement_properties(payload),
            )]);
            let objects = HashMap::from([(dbus::Path::new(ADVERTISEMENT).unwrap(), interfaces)]);
            Some(message.method_return().append1(objects))
        }
        ("org.freedesktop.DBus.Properties", "GetAll") => {
            let Ok(name) = message.read1::<String>() else {
                return error("org.freedesktop.DBus.Error.InvalidArgs", "Expected interface name");
            };
            let properties = if name == "org.bluez.LEAdvertisement1" {
                advertisement_properties(payload)
            } else {
                HashMap::new()
            };
            Some(message.method_return().append1(properties))
        }
        ("org.freedesktop.DBus.Properties", "Get") => {
            let Ok((name, property)) = message.read2::<String, String>() else {
                return error(
                    "org.freedesktop.DBus.Error.InvalidArgs",
                    "Expected interface and property name",
                );
            };
            if name == "org.bluez.LEAdvertisement1" {
                if let Some(value) = advertisement_property(&property, payload) {
                    return Some(message.method_return().append1(value));
                }
            }
            error("org.freedesktop.DBus.Error.UnknownProperty", "Unknown advertisement property")
        }
        ("org.freedesktop.DBus.Introspectable", "Introspect") => {
            Some(message.method_return().append1(ADVERTISEMENT_XML))
        }
        ("org.bluez.LEAdvertisement1", "Release") => Some(message.method_return()),
        _ => error("org.freedesktop.DBus.Error.UnknownMethod", "Unknown advertisement method"),
    }
}

fn advertisement_property(
    name: &str,
    payload: &[u8],
) -> Option<dbus::arg::Variant<Box<dyn dbus::arg::RefArg>>> {
    let uuid = crate::fleet::wire::FLEET_SERVICE_UUID.to_string();
    match name {
        "Type" => Some(dbus::arg::Variant(Box::new("broadcast".to_string()))),
        "SecondaryChannel" => Some(dbus::arg::Variant(Box::new("1M".to_string()))),
        "MinInterval" => Some(dbus::arg::Variant(Box::new(ADV_MIN_MS))),
        "MaxInterval" => Some(dbus::arg::Variant(Box::new(ADV_MAX_MS))),
        "ServiceUUIDs" => Some(dbus::arg::Variant(Box::new(vec![uuid]))),
        "ServiceData" => {
            let mut services = HashMap::new();
            services.insert(uuid, dbus::arg::Variant(payload.to_vec()));
            Some(dbus::arg::Variant(Box::new(services)))
        }
        _ => None,
    }
}

fn advertisement_properties(
    payload: &[u8],
) -> HashMap<String, dbus::arg::Variant<Box<dyn dbus::arg::RefArg>>> {
    let uuid = crate::fleet::wire::FLEET_SERVICE_UUID.to_string();
    let mut services = HashMap::new();
    services.insert(uuid.clone(), dbus::arg::Variant(payload.to_vec()));
    let mut properties: HashMap<String, dbus::arg::Variant<Box<dyn dbus::arg::RefArg>>> =
        HashMap::new();
    properties.insert(
        "Type".into(),
        dbus::arg::Variant(Box::new("broadcast".to_string()) as Box<dyn dbus::arg::RefArg>),
    );
    properties.insert(
        "SecondaryChannel".into(),
        dbus::arg::Variant(Box::new("1M".to_string()) as Box<dyn dbus::arg::RefArg>),
    );
    properties.insert(
        "MinInterval".into(),
        dbus::arg::Variant(Box::new(ADV_MIN_MS) as Box<dyn dbus::arg::RefArg>),
    );
    properties.insert(
        "MaxInterval".into(),
        dbus::arg::Variant(Box::new(ADV_MAX_MS) as Box<dyn dbus::arg::RefArg>),
    );
    properties.insert(
        "ServiceUUIDs".into(),
        dbus::arg::Variant(Box::new(vec![uuid]) as Box<dyn dbus::arg::RefArg>),
    );
    properties.insert(
        "ServiceData".into(),
        dbus::arg::Variant(Box::new(services) as Box<dyn dbus::arg::RefArg>),
    );
    properties
}

const ADVERTISEMENT_XML: &str = concat!(
    "<node>",
    "<interface name=\"org.freedesktop.DBus.ObjectManager\">",
    "<method name=\"GetManagedObjects\"><arg type=\"a{oa{sa{sv}}}\" direction=\"out\"/></method>",
    "</interface>",
    "<interface name=\"org.bluez.LEAdvertisement1\">",
    "<method name=\"Release\"/>",
    "<property name=\"Type\" type=\"s\" access=\"read\"/>",
    "<property name=\"SecondaryChannel\" type=\"s\" access=\"read\"/>",
    "<property name=\"MinInterval\" type=\"u\" access=\"read\"/>",
    "<property name=\"MaxInterval\" type=\"u\" access=\"read\"/>",
    "<property name=\"ServiceUUIDs\" type=\"as\" access=\"read\"/>",
    "<property name=\"ServiceData\" type=\"a{sv}\" access=\"read\"/>",
    "</interface>",
    "<interface name=\"org.freedesktop.DBus.Properties\">",
    "<method name=\"Get\">",
    "<arg name=\"interface\" type=\"s\" direction=\"in\"/>",
    "<arg name=\"name\" type=\"s\" direction=\"in\"/>",
    "<arg name=\"value\" type=\"v\" direction=\"out\"/>",
    "</method>",
    "<method name=\"GetAll\">",
    "<arg name=\"interface\" type=\"s\" direction=\"in\"/>",
    "<arg name=\"properties\" type=\"a{sv}\" direction=\"out\"/>",
    "</method>",
    "</interface>",
    "</node>"
);

fn accessory_file() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
        })?;
    Some(base.join("fleetpods/accessory"))
}

fn configured_accessory() -> Option<Address> {
    let text = fs::read_to_string(accessory_file()?).ok()?;
    Address::parse(text.lines().next()?.trim())
}

fn store_configured_accessory(address: Option<Address>) {
    let Some(path) = accessory_file() else {
        return;
    };
    match address {
        Some(address) => {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Err(err) = fs::write(&path, format!("{}\n", address.display())) {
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
    use crate::fleet::members::{AccessoryKeys, Fleet, GroupKey, Member};
    use crate::types::{FleetId, MonoMs};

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

    // No live radio, audio, socket or Secret Service is opened by these tests.
    fn session(reports: Receiver<Input>, jobs: Sender<SecretJob>) -> Session {
        let mut daemon = Daemon::new("test-host");
        daemon.restore_fleet(fleet());
        let mic_path = std::sync::Arc::clone(&daemon.mic_path);
        let mic_consumer = daemon.take_mic_consumer();
        Session {
            daemon,
            radio: None,
            reports,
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
        }
    }

    #[test]
    fn locked_and_failed_startup_reads_retry_until_membership_is_restored() {
        for loaded in [Ok(Load::Locked), Err("Secret Service is not ready".into())] {
            let (reports, rx) = mpsc::channel();
            let (jobs, worker) = mpsc::channel();
            let mut session = session(rx, jobs);
            session.daemon = Daemon::new("test-host");
            session.keyring_retry_at = None;
            restore_saved_fleet(&mut session.daemon, loaded);

            let status = session.daemon.status_value(Clock::new(1000, 1000));
            assert_eq!(status["fleet"]["waiting_for_keyring"], true);
            assert_eq!(status["fleet"]["enrolled"], false);
            assert!(session.daemon.keyring_locked());
            assert!(session.daemon.saved_fleet().is_none());

            session.retry_locked_keyring(Clock::new(1000, 1000));
            assert!(matches!(worker.try_recv(), Ok(SecretJob::Reload)));
            session.retry_locked_keyring(Clock::new(5999, 5999));
            assert!(worker.try_recv().is_err(), "no busy-loop while waiting");
            session.retry_locked_keyring(Clock::new(6000, 6000));
            assert!(matches!(worker.try_recv(), Ok(SecretJob::Reload)));
            session.retry_locked_keyring(Clock::new(11000, 11000));
            assert!(matches!(worker.try_recv(), Ok(SecretJob::Reload)));

            reports.send(Input::KeyringUnlocked { fleet: Some(fleet()), keys: None }).unwrap();
            session.poll(Clock::new(16000, 16000));
            assert_eq!(session.daemon.saved_fleet(), Some(fleet()));
            let status = session.daemon.status_value(Clock::new(16000, 16000));
            assert_eq!(status["fleet"]["waiting_for_keyring"], false);
            assert_eq!(status["fleet"]["enrolled"], true);
            assert!(!session.daemon.keyring_locked());
            assert!(session.keyring_retry_at.is_none());
            assert!(worker.try_recv().is_err(), "successful recovery stops retries");
        }
    }

    #[test]
    fn successful_startup_reads_do_not_wait_for_the_keyring() {
        for loaded in [Ok(Load::Missing), Ok(Load::Open(fleet()))] {
            let (_reports, rx) = mpsc::channel();
            let (jobs, worker) = mpsc::channel();
            let mut session = session(rx, jobs);
            session.daemon = Daemon::new("test-host");
            restore_saved_fleet(&mut session.daemon, loaded);
            session.retry_locked_keyring(Clock::new(6000, 6000));
            assert!(worker.try_recv().is_err());
            assert!(!session.daemon.keyring_locked());
            assert_eq!(
                session.daemon.status_value(Clock::new(6000, 6000))["fleet"]["waiting_for_keyring"],
                false
            );
        }
    }

    #[test]
    fn leaving_for_an_incoming_invitation_preserves_its_offer_and_errors_are_non_destructive() {
        for saved in [false, true] {
            let (_tx, rx) = mpsc::channel();
            let (jobs, worker) = mpsc::channel();
            let mut session = session(rx, jobs);
            let local = Address::parse("02:00:00:00:00:02").unwrap();
            let peer = Address::parse("02:00:00:00:00:01").unwrap();
            let id = crate::types::InvitationId::new([6; 16]);
            let now = Clock::new(1000, 1000);
            session.daemon.set_local_address(Some(local));
            assert!(session.daemon.receive_invite(peer, "gram", id, now));
            assert!(session.daemon.enrollment.offer(id, 0));
            session.daemon.offer = Some(vec![1, 2, 3]);
            let old = session.daemon.saved_fleet();
            let thread = std::thread::spawn(move || {
                let Ok(SecretJob::ResetFleet(reply)) = worker.recv() else {
                    panic!("expected reset")
                };
                reply
                    .send(if saved {
                        Ok(keyring::KeyringCleared::for_test())
                    } else {
                        Err("keyring locked".into())
                    })
                    .unwrap();
            });
            let reply = session
                .command(
                    Command::Fleet(Ok(crate::panel::ipc::FleetCommand::LeaveInvitation { id })),
                    now,
                )
                .unwrap();
            thread.join().unwrap();
            assert_eq!(session.daemon.enrollment.id(), Some(id));
            assert_eq!(session.daemon.enrollment.phase(), crate::fleet::enroll::Phase::Incoming);
            assert_eq!(session.daemon.offer, Some(vec![1, 2, 3]));
            if saved {
                assert_eq!(reply, "ok\n");
                assert!(session.daemon.saved_fleet().is_none());
            } else {
                assert!(reply.starts_with("error:"));
                assert_eq!(session.daemon.saved_fleet(), old);
            }
        }
    }

    #[test]
    fn leave_and_join_waits_for_confirmed_deletion_and_preserves_pairing_keys() {
        for saved in [false, true] {
            let (tx, rx) = mpsc::channel();
            let (jobs, worker) = mpsc::channel();
            let mut session = session(rx, jobs);
            let local = Address::parse("02:00:00:00:00:02").unwrap();
            session.daemon.set_local_address(Some(local));
            let keys = AccessoryKeys { irk: [3; 16], encryption: [4; 16] };
            session
                .daemon
                .set_accessory_keys(Address::parse("02:00:00:00:00:09").unwrap(), keys.clone());
            let old = session.daemon.saved_fleet();
            let thread = std::thread::spawn(move || {
                let Ok(SecretJob::ResetFleet(reply)) = worker.recv() else {
                    panic!("expected reset")
                };
                // Earlier asynchronous snapshots must not restore the old fleet.
                tx.send(Input::KeyringStored).unwrap();
                reply
                    .send(if saved {
                        Ok(keyring::KeyringCleared::for_test())
                    } else {
                        Err("keyring locked".into())
                    })
                    .unwrap();
            });
            let reply = session
                .command(
                    Command::Fleet(Ok(crate::panel::ipc::FleetCommand::Join {
                        address: Address::parse("02:00:00:00:00:01").unwrap(),
                        name: "gram".into(),
                        leave: true,
                    })),
                    Clock::new(1000, 1000),
                )
                .unwrap();
            thread.join().unwrap();
            assert_eq!(
                session
                    .daemon
                    .membership
                    .accessory_keys(Address::parse("02:00:00:00:00:09").unwrap()),
                Some(&keys)
            );
            if saved {
                assert_eq!(reply, "ok\n");
                assert!(session.daemon.saved_fleet().is_none());
                assert_eq!(
                    session.daemon.enrollment.phase(),
                    crate::fleet::enroll::Phase::WaitingOffer
                );
            } else {
                assert!(reply.starts_with("error:"));
                assert_eq!(session.daemon.saved_fleet(), old);
                assert_eq!(session.daemon.enrollment.phase(), crate::fleet::enroll::Phase::Idle);
            }
        }
    }

    #[test]
    fn reset_waits_behind_writes_and_discards_their_fleet_replies_but_preserves_keys() {
        let (reports, inbox) = mpsc::channel();
        let (jobs, worker) = mpsc::channel();
        let mut session = session(inbox, jobs.clone());
        let keys = AccessoryKeys { irk: [3; 16], encryption: [4; 16] };
        let expected_keys = keys.clone();
        jobs.send(SecretJob::Fleet(fleet())).unwrap();
        jobs.send(SecretJob::Reload).unwrap();
        let thread = thread::spawn(move || {
            assert!(matches!(worker.recv(), Ok(SecretJob::Fleet(_))));
            reports.send(Input::KeyringStored).unwrap();
            assert!(matches!(worker.recv(), Ok(SecretJob::Reload)));
            reports
                .send(Input::KeyringUnlocked {
                    fleet: Some(fleet()),
                    keys: Some(std::collections::BTreeMap::from([(
                        Address::parse("02:00:00:00:00:09").unwrap(),
                        keys,
                    )])),
                })
                .unwrap();
            let Ok(SecretJob::ResetFleet(reply)) = worker.recv() else {
                panic!("expected reset after writes")
            };
            reply.send(Ok(keyring::KeyringCleared::for_test())).unwrap();
            let Ok(SecretJob::ResetFleet(reply)) = worker.recv() else {
                panic!("expected repeated reset")
            };
            reply.send(Ok(keyring::KeyringCleared::for_test())).unwrap();
        });
        let now = Clock::new(100, 1_700_000_000_000);
        for _ in 0..2 {
            let reply = session.command(Command::FleetReset, now).unwrap();
            assert!(reply.starts_with("Fleet reset on this machine."));
            assert!(session.daemon.saved_fleet().is_none());
            assert_eq!(
                session
                    .daemon
                    .membership()
                    .accessory_keys(Address::parse("02:00:00:00:00:09").unwrap()),
                Some(&expected_keys)
            );
            assert!(session.keyring_retry_at.is_none());
        }
        thread.join().unwrap();
    }

    #[test]
    fn reset_failure_keeps_membership_and_does_not_consume_pending_reports() {
        let (reports, inbox) = mpsc::channel();
        let (jobs, worker) = mpsc::channel();
        let mut session = session(inbox, jobs);
        let thread = thread::spawn(move || {
            let Ok(SecretJob::ResetFleet(reply)) = worker.recv() else { panic!("expected reset") };
            reports.send(Input::KeyringStored).unwrap();
            reply.send(Err("keyring is locked".into())).unwrap();
        });
        let reply = session.command(Command::FleetReset, Clock::new(100, 100)).unwrap();
        assert_eq!(reply, "error: fleet reset failed: keyring is locked\n");
        assert_eq!(session.daemon.saved_fleet(), Some(fleet()));
        assert!(matches!(session.reports.try_recv(), Ok(Input::KeyringStored)));
        thread.join().unwrap();
    }

    fn removable_session(reports: Receiver<Input>, jobs: Sender<SecretJob>) -> Session {
        let mut session = session(reports, jobs);
        let local = Address::parse("02:00:00:00:00:02").unwrap();
        session.daemon.set_local_address(Some(local));
        let mut saved = fleet();
        saved.members.push(Member { address: local, label: "test-host".into() });
        saved.members.push(Member {
            address: Address::parse("02:00:00:00:00:03").unwrap(),
            label: "other-peer".into(),
        });
        session.daemon.restore_fleet(saved);
        session
    }

    fn remove_peer() -> Command {
        Command::Fleet(Ok(crate::panel::ipc::FleetCommand::Remove {
            address: fleet().members[0].address,
        }))
    }

    #[test]
    fn remove_saves_only_the_reduced_membership_and_ignores_stale_keyring_reports() {
        let (reports, inbox) = mpsc::channel();
        let (jobs, worker) = mpsc::channel();
        let mut session = removable_session(inbox, jobs.clone());
        let keys = AccessoryKeys { irk: [3; 16], encryption: [4; 16] };
        session
            .daemon
            .set_accessory_keys(Address::parse("02:00:00:00:00:09").unwrap(), keys.clone());
        let previous = session.daemon.saved_fleet().unwrap();
        let mut expected = previous.clone();
        expected.members.remove(0);
        let saved = expected.clone();
        jobs.send(SecretJob::Fleet(previous.clone())).unwrap();
        let thread = thread::spawn(move || {
            assert!(matches!(worker.recv(), Ok(SecretJob::Fleet(_))));
            reports.send(Input::KeyringUnlocked { fleet: Some(previous), keys: None }).unwrap();
            let Ok(SecretJob::ReplaceFleet { fleet, reply }) = worker.recv() else {
                panic!("expected reduced fleet after pending write")
            };
            assert_eq!(fleet, saved);
            reply.send(Ok(keyring::KeyringStoredFleet::for_test())).unwrap();
        });
        let now = Clock::new(100, 100);
        assert!(session.command(remove_peer(), now).unwrap().starts_with("Removed "));
        assert_eq!(session.daemon.saved_fleet(), Some(expected));
        assert_eq!(
            session
                .daemon
                .membership()
                .accessory_keys(Address::parse("02:00:00:00:00:09").unwrap()),
            Some(&keys)
        );
        assert!(session.command(remove_peer(), now).unwrap().starts_with("Device is not a member"));
        thread.join().unwrap();
    }

    #[test]
    fn failed_member_removal_preserves_the_saved_membership_in_memory() {
        let (_reports, inbox) = mpsc::channel();
        let (jobs, worker) = mpsc::channel();
        let mut session = removable_session(inbox, jobs);
        let previous = session.daemon.saved_fleet();
        let thread = thread::spawn(move || {
            let Ok(SecretJob::ReplaceFleet { reply, .. }) = worker.recv() else {
                panic!("expected reduced fleet")
            };
            reply.send(Err("keyring is locked".into())).unwrap();
        });
        assert_eq!(
            session.command(remove_peer(), Clock::new(100, 100)).unwrap(),
            "error: fleet member removal failed: keyring is locked\n"
        );
        assert_eq!(session.daemon.saved_fleet(), previous);
        thread.join().unwrap();
    }

    #[test]
    fn removing_self_or_removing_during_enrollment_does_not_write_the_keyring() {
        let (_reports, inbox) = mpsc::channel();
        let (jobs, worker) = mpsc::channel();
        let mut session = removable_session(inbox, jobs);
        let now = Clock::new(100, 100);
        let local = session.daemon.local_address.unwrap();
        let self_remove =
            Command::Fleet(Ok(crate::panel::ipc::FleetCommand::Remove { address: local }));
        assert!(session.command(self_remove, now).unwrap().contains("use fleet reset"));
        assert!(session.daemon.invite(
            fleet().members[0].address,
            "test-peer",
            crate::types::Code::parse("123456").unwrap(),
            crate::types::InvitationId::new([1; 16]),
            now
        ));
        assert!(session.command(remove_peer(), now).unwrap().contains("finish or cancel"));
        assert!(worker.try_recv().is_err());
    }
}
