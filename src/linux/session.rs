use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use dbus::arg::{RefArg, Variant};

use crate::audio::mic::{MicConsumer, MicPath};
use crate::fleet::crypto::{SecretBytes, SecretText};
use crate::fleet::envelope::{
    open_envelope, push_rotation_link, seal_envelope, AdminKeybox, AdminKeypair, AdminRotationLink,
    AdminSession, DeviceKeypair, RevocationNotice, RosterBody, RosterMember, SealedRevocation,
    KDF_PROFILE_ARGON2ID_V1,
};
use crate::fleet::members::{AccessoryKeys, Fleet, GroupKey};
use crate::panel::ipc::{Command, FleetCommand};
use crate::pods::lifecycle::{Profiles, RequestId};
use crate::retry::{Delay, Limit, Policy, Requests, State as TaskState, Task};
use crate::step::{BluetoothConfig, Effect, Input, TransportReply, WriteId};
use crate::types::{Address, Clock, FleetId, Generation, MonoMs, UnixMs};
use crate::Daemon;

use super::bluez::{self, Bus, CallResult, Device, Notice, Props};
use super::control::{Attach, ControlLink};
use super::keyring::{self, KeyringCleared, KeyringStoredFleet, Load};
use super::os::{self, MonoOrigin, Wake, Worker};
use super::pipewire::{self, Op};
use super::players;

const ADVERTISEMENT: &str = "/org/fleetpods/advertisement";
const ADVERTISEMENT_CONTROL: &str = "/org/fleetpods/advertisement/control";
const ADVERTISEMENT_SETUP: &str = "/org/fleetpods/advertisement/setup";
// Fast enough for A2DP-busy receivers (Broadcom/Apple) to catch extended
// ADV_EXT_IND + AUX_ADV_IND reliably while costing zero extra D-Bus/HCI updates.
const BEACON_ADV_MIN_MS: u32 = 100;
const BEACON_ADV_MAX_MS: u32 = 150;
const CONTROL_ADV_MIN_MS: u32 = 60;
const CONTROL_ADV_MAX_MS: u32 = 100;
const SETUP_ADV_MIN_MS: u32 = 250;
const SETUP_ADV_MAX_MS: u32 = 400;
const SCAN_CHECK: Duration = Duration::from_secs(30);
const EXTERNAL_PAUSE: Duration = Duration::from_secs(120);
const DEFAULT_SCAN_ON: Duration = Duration::from_secs(10);
const DEFAULT_SCAN_OFF: Duration = Duration::from_secs(30);
const MAX_SCAN_SECS: f64 = 3_600.0;
const UPDATE_SETTLE: Duration = Duration::from_secs(1);
const TX_POWER_SETTLE: Duration = Duration::from_secs(5);
const KEYRING_RETRY_POLICY: Policy = Policy {
    delay: Delay::Staged(&[5_000, 15_000, 60_000]),
    limit: Limit::UntilCancelled,
    request_timeout_ms: None,
    confirmation_timeout_ms: None,
};
const ADVERTISEMENT_POLICY: Policy = Policy {
    delay: Delay::Staged(&[1_000, 2_000, 5_000, 10_000]),
    limit: Limit::Attempts(5),
    request_timeout_ms: None,
    confirmation_timeout_ms: None,
};
const ADVERTISEMENT_XML: &str = "<node>\
<interface name=\"org.freedesktop.DBus.ObjectManager\"><method name=\"GetManagedObjects\"><arg type=\"a{oa{sa{sv}}}\" direction=\"out\"/></method></interface>\
<interface name=\"org.bluez.LEAdvertisement1\"><method name=\"Release\"/>\
<property name=\"Type\" type=\"s\" access=\"read\"/><property name=\"SecondaryChannel\" type=\"s\" access=\"read\"/>\
<property name=\"MinInterval\" type=\"u\" access=\"read\"/><property name=\"MaxInterval\" type=\"u\" access=\"read\"/>\
<property name=\"ServiceData\" type=\"a{sv}\" access=\"read\"/></interface>\
<interface name=\"org.freedesktop.DBus.Properties\">\
<method name=\"Get\"><arg name=\"interface\" type=\"s\" direction=\"in\"/><arg name=\"name\" type=\"s\" direction=\"in\"/><arg name=\"value\" type=\"v\" direction=\"out\"/></method>\
<method name=\"Set\"><arg name=\"interface\" type=\"s\" direction=\"in\"/><arg name=\"name\" type=\"s\" direction=\"in\"/><arg name=\"value\" type=\"v\" direction=\"in\"/></method>\
<method name=\"GetAll\"><arg name=\"interface\" type=\"s\" direction=\"in\"/><arg name=\"properties\" type=\"a{sv}\" direction=\"out\"/></method></interface></node>";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AdvChannel {
    Beacon,
    Control,
    Setup,
}

impl AdvChannel {
    const ALL: [Self; 3] = [Self::Beacon, Self::Control, Self::Setup];
    fn path(self) -> &'static str {
        match self {
            Self::Beacon => ADVERTISEMENT,
            Self::Control => ADVERTISEMENT_CONTROL,
            Self::Setup => ADVERTISEMENT_SETUP,
        }
    }
    fn from_path(path: Option<&str>) -> Option<Self> {
        match path? {
            ADVERTISEMENT => Some(Self::Beacon),
            ADVERTISEMENT_CONTROL => Some(Self::Control),
            ADVERTISEMENT_SETUP => Some(Self::Setup),
            _ => None,
        }
    }
    fn intervals(self) -> (u32, u32) {
        match self {
            Self::Beacon => (BEACON_ADV_MIN_MS, BEACON_ADV_MAX_MS),
            Self::Control => (CONTROL_ADV_MIN_MS, CONTROL_ADV_MAX_MS),
            Self::Setup => (SETUP_ADV_MIN_MS, SETUP_ADV_MAX_MS),
        }
    }
}

enum Job {
    Open { generation: Generation },
    Write { address: Address, bytes: Vec<u8> },
    ConnectProfile { address: Address, id: RequestId, handsfree: bool },
    RestartOutput { id: u64, address: Address },
    Disconnect { address: Address },
    Remove { address: Address },
    Air { channel: AdvChannel, bytes: Option<Vec<u8>> },
    ReleaseAllAir,
    Scan(bool),
    ScanPause(bool),
    PairingPause,
    Follow,
    Select { address: Option<Address> },
}

type RotateResult =
    Result<(Fleet, AdminSession, bool, bool, Option<SealedRevocation>, KeyringStoredFleet), String>;

enum SecretJob {
    ResetFleet {
        revocation: Option<Box<keyring::StoredRevocation>>,
        reply: Sender<Result<KeyringCleared, String>>,
    },
    WrapNewAdmin {
        passphrase: SecretText,
        reply: Sender<Result<(FleetId, AdminSession, AdminKeybox), String>>,
    },
    UnlockAdmin {
        fleet_id: FleetId,
        admin_pk: [u8; 32],
        keybox: AdminKeybox,
        passphrase: SecretText,
        stay_signed_in: bool,
        reply: Sender<Result<AdminSession, String>>,
    },
    RotateFleet {
        current: Box<Fleet>,
        device_key: DeviceKeypair,
        unlocked_admin: Option<AdminSession>,
        remove: Option<Address>,
        passphrase: Option<SecretText>,
        new_passphrase: Option<SecretText>,
        now_unix: UnixMs,
        persist_admin: bool,
        prune_chain: bool,
        prune_revocation_chain: bool,
        reply: Sender<RotateResult>,
    },
    ClearAdminKeySync(Sender<Result<(), String>>),
    ClearAdminKeyAsync(WriteId),
    ClearLegacyV1Async(WriteId),
    PersistRevocation {
        id: WriteId,
        entry: Box<keyring::StoredRevocation>,
    },
    WriteKeyring {
        id: WriteId,
        fleet: Fleet,
        admin: Option<AdminSession>,
    },
    Item {
        name: String,
        bytes: SecretBytes,
    },
    Reload,
    Stop,
}

enum MicSlot {
    Parked(MicConsumer),
    Running(super::micsource::Running),
}

pub struct Session {
    daemon: Daemon,
    radio: Option<Worker<Job>>,
    reports: Receiver<Input>,
    reports_tx: Option<Sender<Input>>,
    reports_wake: Option<Wake>,
    reports_thread: Option<JoinHandle<()>>,
    audio: Option<pipewire::Handle>,
    players: Option<players::Handle>,
    secrets: Option<Sender<SecretJob>>,
    secret_thread: Option<JoinHandle<()>>,
    warned: bool,
    watermark: Option<PathBuf>,
    retry_watermark: Option<MonoMs>,
    retry_activity: Option<MonoMs>,
    mic_path: Arc<MicPath>,
    mic: Option<MicSlot>,
    mic_picture: Option<(bool, bool)>,
    keyring_retry: Task,
    keyring_requests: Requests,
}

impl Session {
    fn shell(mut daemon: Daemon, reports: Receiver<Input>) -> Self {
        let mic_path = Arc::clone(&daemon.mic_path);
        let mic = daemon.mic_ring.consumer.take().map(MicSlot::Parked);
        Self {
            daemon,
            radio: None,
            reports,
            reports_tx: None,
            reports_wake: None,
            reports_thread: None,
            audio: None,
            players: None,
            secrets: None,
            secret_thread: None,
            warned: false,
            watermark: None,
            retry_watermark: None,
            retry_activity: None,
            mic_path,
            mic,
            mic_picture: None,
            keyring_retry: Task::new(KEYRING_RETRY_POLICY),
            keyring_requests: Requests::default(),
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
        let (secrets, secret_thread) = spawn_secrets(reports_tx.clone());
        let mut daemon = Daemon::new(name);
        daemon.apple_labels = crate::devices::load();
        match keyring::load() {
            Ok((load, revocations)) => {
                daemon.restore_revocations(revocations);
                match load {
                    Load::Open { device_key, fleet, admin_session } => {
                        daemon.set_device_key(device_key);
                        daemon.restore_saved_fleet(*fleet, admin_session);
                    }
                    Load::LegacyV1 { device_key, legacy } => {
                        daemon.set_device_key(device_key);
                        daemon.membership.set_legacy_v1(legacy);
                    }
                    Load::Missing { device_key } => {
                        daemon.set_device_key(device_key);
                    }
                    Load::Invalid(err) => {
                        eprintln!("fleetpodsd: {err}; run 'fleetpods fleet-reset' to clear it");
                        daemon.membership.mark_unavailable(true);
                    }
                    Load::Locked => {
                        daemon.membership.mark_unavailable(false);
                    }
                }
            }
            Err(err) => {
                eprintln!("fleetpodsd: keyring unavailable; retrying: {err}");
                daemon.membership.mark_unavailable(false);
            }
        }
        if let Some(keys) = load_accessory_keys() {
            daemon.membership.accessory_keys.extend(keys);
        }
        let mut s = Self::shell(daemon, reports_rx);
        (
            s.radio,
            s.reports_tx,
            s.reports_wake,
            s.reports_thread,
            s.audio,
            s.players,
            s.secrets,
            s.secret_thread,
        ) = (
            radio,
            Some(reports_tx),
            reports_wake,
            reports_thread,
            audio,
            players,
            secrets,
            secret_thread,
        );
        s
    }
    pub fn use_roster_file(&mut self, path: &Path) {
        self.watermark = Some(path.to_path_buf());
        match fs::read(path) {
            Ok(b) => {
                if !self.daemon.import_roster_watermark(&b) {
                    eprintln!("fleetpodsd: ignoring malformed watermark file {}", path.display());
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => eprintln!("fleetpodsd: could not read {}: {err}", path.display()),
        }
        let pref = path.with_file_name("activity.preference");
        match fs::read(&pref) {
            Ok(b) => {
                if !self.daemon.restore_activity_preference(&b) {
                    eprintln!("fleetpodsd: ignoring malformed activity file {}", pref.display());
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => eprintln!("fleetpodsd: could not read {}: {err}", pref.display()),
        }
    }
    fn step_and_perform(&mut self, input: Input, now: Clock) -> Option<String> {
        let out = self.daemon.step(input, now);
        self.perform(&out.effects, now.mono);
        out.reply
    }
    pub fn command(&mut self, command: Command, now: Clock) -> Option<String> {
        self.daemon.expire_fleet(now.mono);
        match command {
            Command::ScanPause | Command::ScanResume => {
                self.radio(Job::ScanPause(matches!(command, Command::ScanPause)));
                Some("ok\n".into())
            }
            Command::FleetReset => Some(self.reset_fleet(now).unwrap_or_else(|e| e)),
            Command::Fleet(Ok(FleetCommand::Create {
                address,
                name,
                passphrase,
                stay_signed_in,
            })) => Some(self.create_fleet(address, &name, passphrase, stay_signed_in, now)),
            Command::Fleet(Ok(FleetCommand::AdminUnlock { passphrase, stay_signed_in })) => {
                Some(self.unlock_admin(passphrase, stay_signed_in, now))
            }
            Command::Fleet(Ok(FleetCommand::AdminLock)) => Some(self.lock_admin(now)),
            Command::Fleet(Ok(FleetCommand::Remove { address, passphrase, new_passphrase })) => {
                Some(self.rotate_fleet(Some(address), passphrase, new_passphrase, now))
            }
            Command::Fleet(Ok(FleetCommand::ChangePassphrase { passphrase, new_passphrase })) => {
                Some(self.rotate_fleet(None, Some(passphrase), Some(new_passphrase), now))
            }
            Command::Fleet(Ok(FleetCommand::LeaveInvitation { id })) => {
                let save = match self.daemon.take_invitation(id) {
                    Ok(save) => save,
                    Err(e) => return Some(e.into()),
                };
                let res = self.reset_fleet(now);
                self.daemon.enrollment = save;
                Some(res.map(|_| "ok\n".into()).unwrap_or_else(|e| e))
            }
            Command::Fleet(Ok(FleetCommand::Join { address, name, leave: true })) => {
                if let Err(e) = self.daemon.check_rejoin(address) {
                    return Some(e.into());
                }
                if let Err(e) = self.reset_fleet(now) {
                    return Some(e);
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
    fn advance_clock(now: Clock, started_boot_us: i64) -> Clock {
        let elapsed_ms = os::boot_us().saturating_sub(started_boot_us).max(0) as u64 / 1_000;
        Clock::new(now.mono.0.saturating_add(elapsed_ms), now.unix.0.saturating_add(elapsed_ms))
    }
    fn reset_fleet(&mut self, now: Clock) -> Result<String, String> {
        let started = os::boot_us();
        let revocation = self.daemon.pending_revocation_entry().map(Box::new);
        let cleared = self.secret_rpc(
            |reply| SecretJob::ResetFleet { revocation, reply },
            "fleet was not reset",
            "fleet reset failed",
        )?;
        let after = Self::advance_clock(now, started);
        self.daemon.reset_fleet(cleared);
        self.keyring_retry.reset();
        self.radio(Job::ReleaseAllAir);
        self.drain_prior_keyring_reports(after);
        self.step_and_perform(Input::Tick, after);
        Ok("Fleet reset on this machine. AirPods pairing preserved.\n".into())
    }
    fn create_fleet(
        &mut self,
        address: Address,
        name: &str,
        passphrase: SecretText,
        stay_signed_in: bool,
        now: Clock,
    ) -> String {
        if let Err(e) = self.daemon.check_create_fleet(address, name, &passphrase) {
            return format!("error: {e}\n");
        }
        let started = os::boot_us();
        let (fleet_id, admin, keybox) = match self.secret_rpc(
            |reply| SecretJob::WrapNewAdmin { passphrase, reply },
            "fleet was not started",
            "fleet setup failed",
        ) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let after = Self::advance_clock(now, started);
        self.daemon.expire_fleet(after.mono);
        if !self.daemon.begin_create_fleet(
            address,
            name,
            fleet_id,
            admin,
            keybox,
            stay_signed_in,
            after,
        ) {
            return "error: fleet request could not be completed\n".into();
        }
        self.step_and_perform(Input::Tick, after);
        "ok\n".into()
    }
    fn unlock_admin(&mut self, passphrase: SecretText, stay_signed_in: bool, now: Clock) -> String {
        let (fleet_id, admin_pk, keybox) = match self.daemon.admin_unlock_target(now) {
            Ok(v) => v,
            Err(e) => return format!("error: {e}\n"),
        };
        let started = os::boot_us();
        let admin = match self.secret_rpc(
            |reply| SecretJob::UnlockAdmin {
                fleet_id,
                admin_pk,
                keybox,
                passphrase,
                stay_signed_in,
                reply,
            },
            "admin sign-in failed",
            "admin sign-in failed",
        ) {
            Ok(a) => a,
            Err(e) => {
                let after = Self::advance_clock(now, started);
                self.daemon.note_admin_fail(after);
                return e;
            }
        };
        let after = Self::advance_clock(now, started);
        self.daemon.expire_fleet(after.mono);
        if !self.daemon.on_admin_unlocked(admin, stay_signed_in, after) {
            if stay_signed_in {
                self.daemon.schedule_admin_clear();
            }
            self.step_and_perform(Input::Tick, after);
            return "error: admin sign-in could not be applied because fleet state changed; retry\n"
                .into();
        }
        self.step_and_perform(Input::Tick, after);
        "ok\n".into()
    }
    fn lock_admin(&mut self, now: Clock) -> String {
        let started = os::boot_us();
        if let Err(e) = self.secret_rpc(
            SecretJob::ClearAdminKeySync,
            "could not clear saved admin sign-in",
            "admin sign-out failed",
        ) {
            return e;
        }
        let after = Self::advance_clock(now, started);
        self.daemon.on_admin_locked();
        self.step_and_perform(Input::Tick, after);
        "ok\n".into()
    }
    fn rotate_fleet(
        &mut self,
        remove: Option<Address>,
        passphrase: Option<SecretText>,
        new_passphrase: Option<SecretText>,
        now: Clock,
    ) -> String {
        let target = match self.daemon.rotation_target(
            remove,
            passphrase.is_some(),
            new_passphrase.as_deref(),
            now,
        ) {
            Ok(v) => v,
            Err(e) => return format!("error: {e}\n"),
        };
        let was_unlocked = target.unlocked_admin.is_some();
        let started = os::boot_us();
        let (next_fleet, new_admin, admin_persisted, admin_clear_needed, revocation, stored) =
            match self.secret_rpc(
                |reply| SecretJob::RotateFleet {
                    current: Box::new(target.fleet),
                    device_key: target.device_key,
                    unlocked_admin: target.unlocked_admin,
                    remove,
                    passphrase,
                    new_passphrase,
                    now_unix: now.unix,
                    persist_admin: target.persist_admin,
                    prune_chain: target.prune_chain,
                    prune_revocation_chain: target.prune_revocation_chain,
                    reply,
                },
                "fleet was not updated",
                "fleet update failed",
            ) {
                Ok(v) => v,
                Err(e) => {
                    let after = Self::advance_clock(now, started);
                    self.daemon.note_admin_fail(after);
                    return e;
                }
            };
        let after = Self::advance_clock(now, started);
        self.daemon.expire_fleet(after.mono);
        let removed = remove.zip(revocation);
        if !self.daemon.apply_rotated_fleet(
            next_fleet,
            was_unlocked.then_some(new_admin),
            admin_persisted,
            admin_clear_needed,
            removed,
            stored,
            after,
        ) {
            self.drain_prior_keyring_reports(after);
            self.step_and_perform(Input::Tick, after);
            return "error: fleet update could not be applied because fleet state changed\n".into();
        }
        self.drain_prior_keyring_reports(after);
        self.step_and_perform(Input::Tick, after);
        match remove {
            Some(address) => format!(
                "Removed {} from the fleet and rotated fleet keys. AirPods pairing preserved.\n",
                address.display()
            ),
            None => "Updated fleet passphrase and rotated fleet keys.\n".into(),
        }
    }
    fn drain_prior_keyring_reports(&mut self, now: Clock) {
        for input in self.reports.try_iter().collect::<Vec<_>>() {
            match input {
                Input::KeyringWriteResult { .. } => {}
                Input::KeyringLoaded { keys, revocations, .. } => {
                    self.daemon.restore_revocations(revocations);
                    if let Some(keys) = keys {
                        if self.daemon.membership.accessory_keys.is_empty() {
                            self.daemon.membership.accessory_keys.extend(keys);
                        }
                    }
                }
                other => {
                    self.step_and_perform(other, now);
                }
            }
        }
    }
    pub fn wake_fd(&self) -> Option<std::os::fd::RawFd> {
        self.reports_wake.as_ref().map(Wake::raw)
    }
    /// Compute the poll timeout for the daemon main loop so active control/connection work wakes
    /// promptly without 200ms quantization drift while idle sessions sleep longer.
    pub fn next_wake_ms(&self, _now: Clock) -> i32 {
        if self.daemon.outbound.has_control_work()
            || self.daemon.routing.phase.busy()
            || self.daemon.enrollment.phase().active()
            || self.daemon.connection.stage() == crate::pods::link::Stage::Connecting
        {
            50
        } else if self.daemon.membership.needs_revalidation() {
            150
        } else {
            500
        }
    }
    pub fn poll(&mut self, now: Clock) {
        if let Some(wake) = &self.reports_wake {
            wake.drain();
        }
        while let Ok(input) = self.reports.try_recv() {
            self.step_and_perform(input, now);
        }
        if self.retry_watermark.is_some_and(|at| now.mono >= at) {
            self.retry_watermark = None;
            self.daemon.roster_dirty = true;
        }
        if self.retry_activity.is_some_and(|at| now.mono >= at) {
            self.retry_activity = None;
            self.daemon.activity_preference.mark_dirty();
        }
        self.step_and_perform(Input::Tick, now);
        self.observe_microphone(now);
        if !self.daemon.membership.is_unavailable() || self.daemon.membership.is_invalid() {
            self.keyring_retry.reset();
        } else if let Some(req) =
            self.keyring_retry.launch(&mut self.keyring_requests, Generation(0), now.mono)
        {
            self.keyring_retry.fail(req, crate::retry::Failure::Retry, now.mono);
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
    pub fn status(&mut self, now: Clock) -> String {
        self.daemon.expire_fleet(now.mono);
        let effects = std::mem::take(&mut self.daemon.effects.queued);
        if !effects.is_empty() {
            self.perform(&effects, now.mono);
        }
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
            let waiting = self.daemon.session.take_connect_pause();
            if !waiting.is_empty() {
                p.send(("Play", waiting));
            }
            p.stop();
        }
        if let Some(s) = self.secrets.take() {
            let _ = s.send(SecretJob::Stop);
        }
        if let Some(r) = &mut self.radio {
            r.stop();
        }
        self.reports_tx = None;
        for t in [self.secret_thread.take(), self.reports_thread.take()].into_iter().flatten() {
            let _ = t.join();
        }
        if let Some(entry) = self.daemon.pending_revocation_entry() {
            let _ = keyring::persist_revocation(entry);
            let _ = keyring::clear_fleet();
        }
    }
    fn store_roster_file(&mut self, file: Option<&str>, bytes: &[u8], now: MonoMs) {
        let Some(p) = &self.watermark else { return };
        let target = file.map(|name| p.with_file_name(name));
        let path = target.as_deref().unwrap_or(p);
        if let Err(err) = store_state(path, bytes) {
            eprintln!("fleetpodsd: could not save {}: {err}", path.display());
            let next = Some(now.saturating_add(5_000));
            if file.is_some() {
                self.retry_activity = next;
            } else {
                self.retry_watermark = next;
            }
        } else if file.is_some() {
            self.retry_activity = None;
        } else {
            self.retry_watermark = None;
        }
    }
    fn perform(&mut self, effects: &[Effect], now: MonoMs) {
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
                            if let Some(MicSlot::Parked(consumer)) = self.mic.take() {
                                self.mic = Some(
                                    match super::micsource::Running::start(
                                        Arc::clone(&self.mic_path),
                                        consumer,
                                        *address,
                                        *rate,
                                        description.clone(),
                                    ) {
                                        Ok(r) => MicSlot::Running(r),
                                        Err(c) => MicSlot::Parked(c),
                                    },
                                );
                            }
                            ops.push(Op::DefaultSource(crate::audio::mic::SOURCE_NAME.into()));
                        }
                        Effect::HideMicrophone => {
                            self.park_microphone();
                            ops.push(Op::CancelDefaultSource);
                        }
                        Effect::WriteControl { accessory, bytes, .. } => {
                            self.radio(Job::Write { address: *accessory, bytes: bytes.clone() })
                        }
                        Effect::ConnectTransport { accessory, id }
                        | Effect::ConnectHandsfree { accessory, id } => {
                            let handsfree = matches!(other, Effect::ConnectHandsfree { .. });
                            self.radio(Job::ConnectProfile {
                                address: *accessory,
                                id: *id,
                                handsfree,
                            });
                        }
                        Effect::RestartOutput { id, accessory, .. } => {
                            self.radio(Job::RestartOutput { id: *id, address: *accessory })
                        }
                        Effect::PausePlayers(n) | Effect::ResumePlayers(n) => {
                            if let (Some(p), false) = (&self.players, n.is_empty()) {
                                let verb = if matches!(other, Effect::PausePlayers(_)) {
                                    "Pause"
                                } else {
                                    "Play"
                                };
                                p.send((verb, n.clone()));
                            }
                        }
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
                        Effect::WriteKeyring { id, fleet, admin } => {
                            self.secret(SecretJob::WriteKeyring {
                                id: *id,
                                fleet: (**fleet).clone(),
                                admin: admin.as_deref().cloned(),
                            });
                        }
                        Effect::ClearAdminKey { id } => {
                            self.secret(SecretJob::ClearAdminKeyAsync(*id));
                        }
                        Effect::ClearLegacyV1 { id } => {
                            self.secret(SecretJob::ClearLegacyV1Async(*id));
                        }
                        Effect::PersistRevocation { id, entry } => {
                            self.secret(SecretJob::PersistRevocation {
                                id: *id,
                                entry: entry.clone(),
                            });
                        }
                        Effect::Advertise(bytes) => self.radio(Job::Air {
                            channel: AdvChannel::Beacon,
                            bytes: Some(bytes.clone()),
                        }),
                        Effect::AdvertiseControl(bytes) => self.radio(Job::Air {
                            channel: AdvChannel::Control,
                            bytes: Some(bytes.clone()),
                        }),
                        Effect::ReleaseControl => {
                            self.radio(Job::Air { channel: AdvChannel::Control, bytes: None })
                        }
                        Effect::AdvertiseSetup(bytes) => self.radio(Job::Air {
                            channel: AdvChannel::Setup,
                            bytes: Some(bytes.clone()),
                        }),
                        Effect::ReleaseSetup => {
                            self.radio(Job::Air { channel: AdvChannel::Setup, bytes: None })
                        }
                        Effect::ReleaseAir => self.radio(Job::ReleaseAllAir),
                        Effect::Listen => self.radio(Job::Scan(true)),
                        Effect::StopListen => self.radio(Job::Scan(false)),
                        Effect::PauseForPairing => self.radio(Job::PairingPause),
                        Effect::StoreWatermark(b) => self.store_roster_file(None, b, now),
                        Effect::StoreActivity(b) => {
                            self.store_roster_file(Some("activity.preference"), b, now)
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
        self.mic = match self.mic.take() {
            Some(MicSlot::Running(running)) => running.stop().map(MicSlot::Parked),
            other => other,
        };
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
        let failed = match &self.secrets {
            Some(tx) => match tx.send(job) {
                Ok(()) => return,
                Err(mpsc::SendError(job)) => {
                    self.secrets = None;
                    if let Some(t) = self.secret_thread.take() {
                        let _ = t.join();
                    }
                    if let Some(reports_tx) = &self.reports_tx {
                        let (secrets, thread) = spawn_secrets(reports_tx.clone());
                        self.secrets = secrets;
                        self.secret_thread = thread;
                    }
                    job
                }
            },
            None => {
                if let Some(reports_tx) = &self.reports_tx {
                    let (secrets, thread) = spawn_secrets(reports_tx.clone());
                    self.secrets = secrets;
                    self.secret_thread = thread;
                }
                job
            }
        };
        let report = match failed {
            SecretJob::WriteKeyring { id, .. } => Some(Input::KeyringWriteResult {
                id,
                ok: false,
                admin_persisted: false,
                legacy_v1_clear_needed: false,
            }),
            SecretJob::PersistRevocation { id, .. } => {
                Some(Input::RevocationPersisted { id, ok: false })
            }
            SecretJob::ClearAdminKeyAsync(id) => Some(Input::AdminKeyCleared { id, ok: false }),
            SecretJob::ClearLegacyV1Async(id) => Some(Input::LegacyV1Cleared { id, ok: false }),
            _ => None,
        };
        if let (Some(tx), Some(input)) = (&self.reports_tx, report) {
            let _ = tx.send(input);
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn store_state(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    os::write_private_atomic(path, bytes, "tmp", true)
}

fn load_accessory_keys() -> Option<BTreeMap<Address, AccessoryKeys>> {
    match keyring::load_secret(keyring::KEYS_ITEM) {
        Ok(Some(bytes)) => match keyring::decode_keys(&bytes) {
            Some(map) if !map.is_empty() => Some(map),
            Some(_) => None,
            None => {
                eprintln!("fleetpodsd: ignoring malformed accessory keys keyring item");
                None
            }
        },
        Ok(None) => {
            let address = configured_accessory()?;
            let irk = keyring::load_secret(keyring::IRK_ITEM).ok().flatten()?;
            let enc = keyring::load_secret(keyring::ENC_ITEM).ok().flatten()?;
            Some(BTreeMap::from([(
                address,
                AccessoryKeys {
                    irk: irk.as_bytes().try_into().ok()?,
                    encryption: enc.as_bytes().try_into().ok()?,
                },
            )]))
        }
        Err(_) => None,
    }
}

enum CallKind {
    ScanFilter { transport: Option<&'static str> },
    StartDiscovery,
    StopDiscovery,
    Disconnect { address: Address, generation: Generation },
    Profile { id: RequestId },
    Handsfree { id: RequestId },
    Advertise { channel: AdvChannel, id: RequestId },
    Unadvertise { channel: AdvChannel, id: RequestId },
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
                    SecretJob::ResetFleet { revocation, reply } => {
                        if let Some(entry) = revocation {
                            if let Err(err) = keyring::persist_revocation(*entry) {
                                eprintln!(
                                    "fleetpodsd: could not persist pending revocation during fleet reset: {err}"
                                );
                            }
                        }
                        let _ = reply.send(keyring::clear_fleet());
                    }
                    SecretJob::WrapNewAdmin { passphrase, reply } => {
                        let res = (|| {
                            let fleet_id = FleetId::new(
                                os::random_array()
                                    .ok_or_else(|| "OS randomness unavailable".to_string())?,
                            );
                            let admin = AdminKeypair::generate();
                            let (keybox, wrap_key) = AdminKeybox::wrap_session(
                                &passphrase,
                                fleet_id,
                                &admin,
                                KDF_PROFILE_ARGON2ID_V1,
                            )
                            .map_err(|e| e.message().to_string())?;
                            Ok((fleet_id, AdminSession { keypair: admin, wrap_key }, keybox))
                        })();
                        let _ = reply.send(res);
                    }
                    SecretJob::UnlockAdmin {
                        fleet_id,
                        admin_pk,
                        keybox,
                        passphrase,
                        stay_signed_in,
                        reply,
                    } => {
                        let res = (|| {
                            let (keypair, wrap_key) = keybox
                                .unwrap_session(&passphrase, fleet_id, admin_pk)
                                .map_err(|e| e.message().to_string())?;
                            let session = AdminSession { keypair, wrap_key };
                            if stay_signed_in {
                                keyring::store_admin_session(&session)?;
                            } else {
                                keyring::clear_admin_key()?;
                            }
                            Ok(session)
                        })();
                        let _ = reply.send(res);
                    }
                    SecretJob::RotateFleet {
                        current,
                        device_key,
                        unlocked_admin,
                        remove,
                        passphrase,
                        new_passphrase,
                        now_unix,
                        persist_admin,
                        prune_chain,
                        prune_revocation_chain,
                        reply,
                    } => {
                        let res = (|| {
                            let old_session = match passphrase.as_deref() {
                                Some(pw) => {
                                    let (keypair, wrap_key) = current
                                        .admin_keybox
                                        .unwrap_session(pw, current.id, current.admin_pk)
                                        .map_err(|e| e.message().to_string())?;
                                    AdminSession { keypair, wrap_key }
                                }
                                None => unlocked_admin
                                    .ok_or_else(|| "sign in as fleet admin first".to_string())?,
                            };
                            let next_epoch = current
                                .epoch
                                .checked_add(1)
                                .ok_or_else(|| "fleet epoch overflow".to_string())?;
                            let revocation = match remove
                                .and_then(|peer| current.members.iter().find(|m| m.address == peer))
                            {
                                Some(m) => {
                                    let rev_chain = if prune_revocation_chain {
                                        Vec::new()
                                    } else {
                                        current.admin_key_chain.clone()
                                    };
                                    let notice = RevocationNotice::sign(
                                        current.id,
                                        next_epoch,
                                        m.address,
                                        m.x25519_pk,
                                        &old_session.keypair,
                                        rev_chain,
                                    );
                                    Some(
                                        notice
                                            .seal_for(m.x25519_pk)
                                            .map_err(|e| e.message().to_string())?,
                                    )
                                }
                                None => None,
                            };
                            // Always rotate admin_sk on removal or password change. When keeping
                            // the same password, re-wrap with the cached Argon2id AdminWrapKey
                            // and a fresh random nonce (instant, zero password re-prompt).
                            let new_admin = AdminKeypair::generate();
                            let link = AdminRotationLink::sign(
                                current.id,
                                &old_session.keypair,
                                new_admin.public(),
                            );
                            let base_chain =
                                if prune_chain { &[][..] } else { &current.admin_key_chain[..] };
                            let chain = push_rotation_link(base_chain, link);
                            let (keybox, next_wrap_key) =
                                if let Some(next_pw) = new_passphrase.as_deref() {
                                    AdminKeybox::wrap_session(
                                        next_pw,
                                        current.id,
                                        &new_admin,
                                        KDF_PROFILE_ARGON2ID_V1,
                                    )
                                    .map_err(|e| e.message().to_string())?
                                } else {
                                    let kb = AdminKeybox::wrap_with_key(
                                        &old_session.wrap_key,
                                        current.id,
                                        &new_admin,
                                    )
                                    .map_err(|e| e.message().to_string())?;
                                    (kb, old_session.wrap_key.clone())
                                };
                            let next_session =
                                AdminSession { keypair: new_admin, wrap_key: next_wrap_key };
                            let fresh_key = GroupKey::new(
                                os::random_array()
                                    .ok_or_else(|| "OS randomness unavailable".to_string())?,
                            );
                            let members: Vec<RosterMember> = current
                                .members
                                .iter()
                                .filter(|m| Some(m.address) != remove)
                                .map(|m| RosterMember {
                                    x25519_pk: m.x25519_pk,
                                    address: m.address,
                                    label: m.label.clone(),
                                })
                                .collect();
                            let body = RosterBody {
                                fleet_id: current.id,
                                epoch: next_epoch,
                                prev_hash: current.envelope_hash(),
                                issued_at: now_unix,
                                admin_pk: next_session.keypair.public(),
                                admin_keybox: keybox,
                                admin_key_chain: chain,
                                members,
                            };
                            let raw = seal_envelope(&body, &fresh_key, &next_session.keypair)
                                .map_err(|e| e.message().to_string())?;
                            let opened = open_envelope(raw.as_bytes(), &device_key)
                                .map_err(|e| e.message().to_string())?;
                            let mut ring = current.old_keys.clone();
                            ring.push_front(current.key.clone());
                            ring.truncate(crate::fleet::envelope::OLD_KEY_RING_LIMIT);
                            let mut next_fleet = Fleet::from_opened(opened, ring);
                            next_fleet.revoked_proofs = current.revoked_proofs.clone();
                            if let (Some(peer), Some(notice)) = (remove, revocation.as_ref()) {
                                next_fleet.record_revoked_proof(peer, notice.clone());
                            }
                            next_fleet.prune_revoked_proofs();
                            let stored = keyring::store(&next_fleet)?;
                            let (admin_persisted, admin_clear_needed) = if persist_admin {
                                match keyring::store_admin_session(&next_session) {
                                    Ok(()) => (true, false),
                                    Err(err) => {
                                        eprintln!(
                                            "fleetpodsd: could not store rotated admin session: {err}"
                                        );
                                        let clear_needed = keyring::clear_admin_key().is_err();
                                        (false, clear_needed)
                                    }
                                }
                            } else {
                                let clear_needed = keyring::clear_admin_key().is_err();
                                (false, clear_needed)
                            };
                            Ok((
                                next_fleet,
                                next_session,
                                admin_persisted,
                                admin_clear_needed,
                                revocation,
                                stored,
                            ))
                        })();
                        let _ = reply.send(res);
                    }
                    SecretJob::ClearAdminKeySync(reply) => {
                        let _ = reply.send(keyring::clear_admin_key());
                    }
                    SecretJob::ClearAdminKeyAsync(id) => {
                        let ok = match keyring::clear_admin_key() {
                            Ok(()) => true,
                            Err(err) => {
                                eprintln!("fleetpodsd: could not clear fleet admin key: {err}");
                                false
                            }
                        };
                        let _ = reports.send(Input::AdminKeyCleared { id, ok });
                    }
                    SecretJob::ClearLegacyV1Async(id) => {
                        let ok = match keyring::clear_legacy_v1() {
                            Ok(()) => true,
                            Err(err) => {
                                eprintln!("fleetpodsd: could not clear legacy fleet-v1: {err}");
                                false
                            }
                        };
                        let _ = reports.send(Input::LegacyV1Cleared { id, ok });
                    }
                    SecretJob::PersistRevocation { id, entry } => {
                        let persist_ok = match keyring::persist_revocation(*entry) {
                            Ok(()) => true,
                            Err(err) => {
                                eprintln!("fleetpodsd: could not persist fleet revocation: {err}");
                                false
                            }
                        };
                        let clear_ok = match keyring::clear_fleet() {
                            Ok(_) => true,
                            Err(err) => {
                                eprintln!(
                                    "fleetpodsd: could not clear revoked fleet keyring item yet: {err}"
                                );
                                false
                            }
                        };
                        let _ = reports.send(Input::RevocationPersisted {
                            id,
                            ok: persist_ok && clear_ok,
                        });
                    }
                    SecretJob::WriteKeyring { id, fleet, admin } => {
                        let (ok, admin_persisted, legacy_v1_clear_needed) =
                            match keyring::store(&fleet) {
                                Ok(stored) => {
                                    let persisted = match admin.as_ref() {
                                        Some(session) => {
                                            match keyring::store_admin_session(session) {
                                                Ok(()) => true,
                                                Err(err) => {
                                                    eprintln!(
                                                        "fleetpodsd: could not store fleet admin key: {err}"
                                                    );
                                                    false
                                                }
                                            }
                                        }
                                        None => false,
                                    };
                                    (true, persisted, stored.legacy_v1_clear_needed)
                                }
                                Err(err) => {
                                    eprintln!("fleetpodsd: could not store the fleet: {err}");
                                    (false, false, false)
                                }
                            };
                        let _ = reports.send(Input::KeyringWriteResult {
                            id,
                            ok,
                            admin_persisted,
                            legacy_v1_clear_needed,
                        });
                    }
                    SecretJob::Item { name, bytes } => {
                        if let Err(err) = keyring::store_secret(&name, &bytes) {
                            eprintln!("fleetpodsd: could not store {name}: {err}");
                        } else if name == keyring::KEYS_ITEM {
                            let _ = keyring::delete_item(keyring::IRK_ITEM);
                            let _ = keyring::delete_item(keyring::ENC_ITEM);
                        }
                    }
                    SecretJob::Reload => {
                        let Ok((load, revocations)) = keyring::load() else { continue };
                        if matches!(load, Load::Locked) {
                            continue;
                        }
                        let keys = (!matches!(load, Load::Invalid(_)))
                            .then(load_accessory_keys)
                            .flatten();
                        let _ = reports.send(Input::KeyringLoaded { load, keys, revocations });
                    }
                }
            }
        })
        .ok();
    (thread.is_some().then_some(tx), thread)
}

enum CallOutcome {
    Reply(CallResult),
    TimedOut,
    Aborted,
}

fn worker(
    jobs: Receiver<Option<Job>>,
    reports: Sender<Input>,
    configured: Option<Address>,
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
    let mut radio = Radio { bus, reports, configured, live: Live::default() };
    radio.live.air.scan_duty = scan_duty_from_env();
    let privacy = radio.refresh_bluetooth_privacy(false);
    if privacy.is_some() {
        radio.emit(Input::BluetoothConfig(BluetoothConfig {
            privacy_mode: privacy,
            apple_vendor_id: None,
        }));
    }
    radio.run(jobs, wake);
}

struct Radio {
    bus: Bus,
    reports: Sender<Input>,
    configured: Option<Address>,
    live: Live,
}

impl Radio {
    fn emit(&self, input: Input) {
        let _ = self.reports.send(input);
    }
    fn run(&mut self, jobs: Receiver<Option<Job>>, wake: Wake) {
        let (mut bluez_owner, mut login1_owner) =
            (self.bus.name_owner("org.bluez"), self.bus.name_owner("org.freedesktop.login1"));
        if let Ok(inv) = self.bus.inventory() {
            self.remember_inventory(inv);
            self.sync();
        }
        loop {
            let timeout = self.poll_timeout(Instant::now());
            let polled_socket = self.live.link.identity();
            let (dbus_ready, socket_ready) = self.wait(&wake, timeout);
            let now = Instant::now();
            for call in std::mem::take(&mut self.live.calls) {
                if call.sent.elapsed() < Duration::from_secs(25) {
                    self.live.calls.push(call);
                } else {
                    self.finish_call(call.kind, CallOutcome::TimedOut, now);
                }
            }
            if matches!(
                self.live.link.state,
                crate::linux::control::LinkState::Connecting { since, .. }
                    if since.elapsed() >= crate::linux::control::CONNECT_DEADLINE
            ) {
                self.drop_socket();
                self.emit(Input::LinkFailed { generation: self.live.generation, busy: false });
            }
            let mut stop = false;
            while let Ok(item) = jobs.try_recv() {
                match item {
                    Some(job) => self.handle_job(job),
                    None => {
                        self.release_air();
                        stop = true;
                        break;
                    }
                }
            }
            if stop {
                break;
            }
            if dbus_ready {
                if self.bus.connection.channel().read_write(Some(Duration::ZERO)).is_err() {
                    eprintln!("fleetpodsd: bluetooth bus closed");
                    self.release_air();
                    break;
                }
                while let Some(msg) = self.bus.pop() {
                    let iface = msg.interface().map(|v| v.to_string()).unwrap_or_default();
                    let member = msg.member().map(|v| v.to_string()).unwrap_or_default();
                    let Some(verified) = bluez::VerifiedMessage::verify(
                        msg,
                        bluez_owner.as_deref(),
                        login1_owner.as_deref(),
                        |serial| self.live.calls.iter().any(|c| c.serial == serial),
                    ) else {
                        eprintln!("fleetpodsd: ignored untrusted bus message ({iface}.{member})");
                        continue;
                    };
                    if iface == "org.freedesktop.DBus" && member == "NameOwnerChanged" {
                        bluez_owner = self.bus.name_owner("org.bluez");
                        login1_owner = self.bus.name_owner("org.freedesktop.login1");
                    }
                    if self.serve_advertisement(verified.message()) {
                        continue;
                    }
                    if let Some(notice) = bluez::interpret(verified) {
                        self.on_notice(notice);
                    }
                }
            }
            if socket_ready && polled_socket == self.live.link.identity() {
                if self.live.link.connecting() {
                    match self.live.link.finish_connect() {
                        Ok(false) => {}
                        Ok(true) => {
                            self.announce_socket();
                            let _ = self.read_socket();
                        }
                        Err(_) => {
                            self.drop_socket();
                            self.emit(Input::LinkFailed {
                                generation: self.live.generation,
                                busy: false,
                            });
                        }
                    }
                } else {
                    let _ = self.read_socket();
                }
            }
            self.report_profiles();
            if self.live.bluez == BluezService::Returning {
                self.bluez_returned(self.bus.inventory().ok());
            }
            self.observe_foreign_pairing_devices(Instant::now());
            if self.live.air.pairable_enabled {
                self.observe_pairing(None);
            }
            if self.live.air.want_scan {
                self.verify_scan();
                self.ensure_scan();
            }
            self.service_advertisement();
        }
        self.live.link.close();
    }
    fn report_profiles(&mut self) {
        let Some(address) = self.live.accessory else {
            self.live.reported_profiles = None;
            return;
        };
        let dev = self.live.devices.iter().find(|d| d.address == address);
        let profiles = Profiles {
            accessory: address,
            connected: self.live.connected == Some(true) && self.live.held == Some(address),
            services_resolved: dev.is_some_and(|d| d.connected && d.services_resolved),
            handsfree: dev.is_some_and(|d| d.handsfree),
            busy: self.live.profile_busy(true),
        };
        if self.live.reported_profiles != Some(profiles) {
            self.live.reported_profiles = Some(profiles);
            self.emit(Input::BluetoothProfiles(profiles));
        }
    }
    fn connect_profile(&mut self, address: Address, id: RequestId, handsfree: bool) {
        let failure = if id.generation != self.live.generation || self.live.held != Some(address) {
            Some(TransportReply::Failed)
        } else if self.live.profile_busy(handsfree) {
            Some(TransportReply::Busy)
        } else {
            let (uuid, kind) = if handsfree {
                (bluez::HANDSFREE, CallKind::Handsfree { id })
            } else {
                (bluez::A2DP_SINK, CallKind::Profile { id })
            };
            self.device_call(address, "ConnectProfile", Some(uuid), kind)
                .is_err()
                .then_some(TransportReply::Failed)
        };
        if let Some(reply) = failure {
            self.emit(if handsfree {
                Input::HandsfreeReply { id, ok: false }
            } else {
                Input::TransportReply { id, reply }
            });
        }
    }
    fn poll_timeout(&self, now: Instant) -> i32 {
        let mut timeout: Option<i32> = None;
        let mut cap = |ms: i32| timeout = Some(timeout.map_or(ms, |cur| cur.min(ms)));
        if !self.live.calls.is_empty()
            || self.live.bluez == BluezService::Returning
            || self.live.link.connecting()
        {
            cap(1_000);
        }
        if self.live.air.want_scan {
            if let Some(at) = self.live.air.scan_wake(now) {
                cap(at.saturating_duration_since(now).as_millis().clamp(1, i32::MAX as u128) as i32);
            }
            if self.live.air.scanning() {
                cap(SCAN_CHECK.as_millis() as i32);
            } else if !self.live.air.duty_resting(now) {
                cap(1_000);
            }
        }
        if self.live.adapter.is_some() {
            for ch in AdvChannel::ALL {
                if !self.live.has_adv_call(ch) {
                    if let Some(at) = self.live.air.channel_wake(ch, now) {
                        cap(
                            at.saturating_duration_since(now).as_millis().clamp(1, i32::MAX as u128)
                                as i32,
                        );
                    }
                }
            }
        }
        timeout.unwrap_or(-1)
    }
    fn wait(&self, wake: &Wake, timeout_ms: i32) -> (bool, bool) {
        let mut fds = [
            libc::pollfd { fd: wake.raw(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: self.bus.fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: -1, events: 0, revents: 0 },
        ];
        let count = if let Some(fd) = self.live.link.fd() {
            let events = if self.live.link.connecting() { libc::POLLOUT } else { libc::POLLIN };
            fds[2] = libc::pollfd { fd, events, revents: 0 };
            3
        } else {
            2
        };
        unsafe { libc::poll(fds.as_mut_ptr(), count, timeout_ms) };
        wake.drain();
        (
            fds[1].revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) != 0,
            count == 3 && fds[2].revents != 0,
        )
    }
    fn handle_job(&mut self, job: Job) {
        match job {
            Job::Open { generation } => {
                if self.live.generation != generation {
                    self.tear_down_socket(false);
                }
                (self.live.defer_attach, self.live.generation, self.live.socket_for) =
                    (false, generation, None);
                self.begin_open();
            }
            Job::Follow => {
                self.live.defer_attach = false;
                self.sync();
            }
            Job::Select { address } if self.configured != address => {
                self.configured = address;
                if self.live.accessory != address {
                    self.tear_down_socket(false);
                    self.live.name.clear();
                    (
                        self.live.accessory,
                        self.live.bonded,
                        self.live.connected,
                        self.live.reported_profiles,
                        self.live.defer_attach,
                    ) = (None, None, None, None, false);
                }
                self.sync();
            }
            Job::Select { .. } => {}
            Job::ConnectProfile { address, id, handsfree } => {
                self.connect_profile(address, id, handsfree);
            }
            Job::RestartOutput { id, address } => {
                let kind = CallKind::RestartDisconnect { id, address };
                if self
                    .device_call(address, "DisconnectProfile", Some(bluez::A2DP_SINK), kind)
                    .is_err()
                {
                    self.emit(Input::OutputRestarted { id, ok: false });
                }
            }
            Job::Disconnect { address } => {
                let kind = CallKind::Disconnect { address, generation: self.live.generation };
                if self.device_call(address, "Disconnect", None, kind).is_err() {
                    self.emit(Input::LinkReleased {
                        accessory: address,
                        generation: self.live.generation,
                        ok: false,
                    });
                }
                if self.live.held == Some(address) {
                    self.drop_socket();
                }
            }
            Job::Remove { address } => {
                self.tear_down_socket(false);
                if let Some(dev) =
                    self.live.paths.get(&address).and_then(|p| dbus::Path::new(p).ok())
                {
                    let _ = self.adapter_call(
                        "org.bluez.Adapter1",
                        "RemoveDevice",
                        |m| m.append1(dev),
                        CallKind::Remove,
                    );
                }
            }
            Job::Air { channel, bytes: Some(bytes) } => {
                self.live.air.request_channel(channel, bytes);
                self.service_advertisement();
                self.ensure_scan();
            }
            Job::Air { channel, bytes: None } => {
                self.live.air.release_channel(channel);
                self.service_advertisement();
            }
            Job::ReleaseAllAir => {
                self.live.air.release_all();
                self.service_advertisement();
            }
            Job::Scan(true) => {
                self.live.air.set_want_scan(true);
                self.ensure_scan();
            }
            Job::Scan(false) => {
                self.live.air.set_want_scan(false);
                if self.live.air.scanning() {
                    self.stop_discovery();
                }
            }
            Job::ScanPause(paused) => {
                let now = Instant::now();
                self.live.air.hold.set_external(paused, now);
                if paused {
                    if self.live.air.scanning() {
                        self.stop_discovery();
                    }
                } else if self.live.air.want_scan {
                    self.ensure_scan();
                }
                self.service_advertisement();
            }
            Job::PairingPause => {
                let now = Instant::now();
                self.live.air.hold.pause_pairing(now);
                if self.live.air.scanning() {
                    self.stop_discovery();
                }
                self.service_advertisement();
            }
            Job::Write { address, bytes } => {
                if self.live.held == Some(address) && self.live.link.is_open() {
                    if self.live.link.send(&bytes).is_err() {
                        self.drop_socket();
                    } else {
                        let _ = self.read_socket();
                    }
                }
            }
        }
    }
    fn begin_open(&mut self) {
        let Some(device) = bluez::select(&self.live.devices, self.configured).cloned() else {
            self.emit(Input::LinkFailed { generation: self.live.generation, busy: false });
            return;
        };
        self.note_device(&device);
        if self.live.link.is_open() {
            self.announce_socket();
        } else if !self.live.link.connecting() {
            if self.live.held != Some(device.address) {
                self.live.link.close();
                (self.live.held, self.live.socket_for) = (None, None);
            }
            match self.live.link.attach(device.address) {
                Ok(Attach::Up) => {
                    self.live.held = Some(device.address);
                    self.announce_socket();
                }
                Ok(Attach::Connecting) => self.live.held = Some(device.address),
                Err(_) => {
                    self.emit(Input::LinkFailed { generation: self.live.generation, busy: false });
                }
            }
        }
        if let Ok(up) = self.bus.connected(&device.path) {
            if let Some(d) = self.live.devices.iter_mut().find(|d| d.address == device.address) {
                d.connected = up;
            }
            if up {
                self.note_connected(true);
            }
        }
    }
    fn device_call(
        &mut self,
        address: Address,
        method: &str,
        arg: Option<&str>,
        kind: CallKind,
    ) -> Result<(), String> {
        let path = self.live.paths.get(&address).ok_or_else(|| format!("no device {address}"))?;
        let serial = self.bus.call(path, method, arg)?;
        self.live.push_call(serial, kind);
        Ok(())
    }
    fn adapter_call(
        &mut self,
        iface: &str,
        method: &str,
        build: impl FnOnce(dbus::Message) -> dbus::Message,
        kind: CallKind,
    ) -> Result<(), String> {
        let path = self.live.adapter_path().ok_or_else(|| "no adapter".to_string())?;
        let msg = dbus::Message::new_method_call("org.bluez", path, iface, method)
            .map_err(|e| e.to_string())?;
        self.live.push_call(self.bus.submit(build(msg))?, kind);
        Ok(())
    }
    fn finish_call(&mut self, kind: CallKind, outcome: CallOutcome, now: Instant) {
        let ok_or = |r: &CallResult, suffix: &str| {
            matches!(r, CallResult::Done)
                || matches!(r, CallResult::Failed { name, .. } if name.ends_with(suffix))
        };
        match (kind, outcome) {
            (CallKind::ScanFilter { transport }, CallOutcome::Reply(r)) => {
                self.live.air.scan_filter_result(transport, matches!(r, CallResult::Done), now);
                if self.live.air.should_stop_scan(now) {
                    self.stop_scan_if_active();
                }
            }
            (CallKind::ScanFilter { transport }, CallOutcome::TimedOut) => {
                self.live.air.scan_filter_result(transport, false, now);
            }
            (CallKind::StartDiscovery, CallOutcome::Reply(r)) => {
                let accepted = ok_or(&r, "InProgress");
                self.live.air.scan_result(accepted, now);
                if accepted && self.live.air.should_stop_scan(now) {
                    self.stop_discovery();
                }
            }
            (CallKind::StartDiscovery, CallOutcome::TimedOut) => {
                self.live.air.scan_result(false, now);
            }
            (CallKind::StopDiscovery, CallOutcome::Reply(r)) => {
                let stopped = ok_or(&r, "NotReady")
                    || matches!(&r, CallResult::Failed { name, message }
                        if name.ends_with("Failed") && message == "No discovery started");
                if stopped {
                    self.live.air.scan_stopped(now);
                    self.set_scan_filter(None);
                }
            }
            (
                CallKind::Advertise { channel, id },
                out @ (CallOutcome::Reply(_) | CallOutcome::TimedOut),
            ) => {
                let timed_out = matches!(out, CallOutcome::TimedOut);
                let ok = matches!(&out, CallOutcome::Reply(r) if ok_or(r, "AlreadyExists"));
                self.live.air.channel_reply(channel, id, ok, now);
                if timed_out {
                    self.live.air.retire_channel(channel);
                }
            }
            (
                CallKind::Unadvertise { channel, id },
                out @ (CallOutcome::Reply(_) | CallOutcome::TimedOut),
            ) => {
                let ok = matches!(&out, CallOutcome::Reply(r) if ok_or(r, "DoesNotExist"));
                self.live.air.channel_removal_reply(channel, id, ok, now);
            }
            (CallKind::RestartDisconnect { id, address }, CallOutcome::Reply(_)) => {
                let kind = CallKind::RestartConnect { id };
                if self
                    .device_call(address, "ConnectProfile", Some(bluez::A2DP_SINK), kind)
                    .is_err()
                {
                    self.emit(Input::OutputRestarted { id, ok: false });
                }
            }
            (CallKind::RestartDisconnect { id, .. }, _) => {
                self.emit(Input::OutputRestarted { id, ok: false });
            }
            (CallKind::RestartConnect { id }, outcome) => {
                let ok = matches!(&outcome, CallOutcome::Reply(r)
                    if ok_or(r, "InProgress") || ok_or(r, "AlreadyConnected"));
                self.emit(Input::OutputRestarted { id, ok });
            }
            (CallKind::Disconnect { address, generation }, outcome) => {
                let ok = matches!(&outcome, CallOutcome::Reply(r) if ok_or(r, "NotConnected"));
                self.emit(Input::LinkReleased { accessory: address, generation, ok });
            }
            (CallKind::Profile { id }, outcome) => {
                let reply = match &outcome {
                    CallOutcome::TimedOut => TransportReply::TimedOut,
                    CallOutcome::Aborted => TransportReply::Failed,
                    CallOutcome::Reply(CallResult::Failed { name, message })
                        if name.ends_with("InProgress")
                            || message.contains("br-connection-busy") =>
                    {
                        TransportReply::Busy
                    }
                    CallOutcome::Reply(r) if ok_or(r, "AlreadyConnected") => {
                        TransportReply::Connected
                    }
                    CallOutcome::Reply(_) => TransportReply::Failed,
                };
                self.emit(Input::TransportReply { id, reply });
            }
            (CallKind::Handsfree { id }, outcome) => {
                let ok = matches!(outcome, CallOutcome::Reply(CallResult::Done));
                self.emit(Input::HandsfreeReply { id, ok });
            }
            _ => {}
        }
    }
    fn on_notice(&mut self, notice: Notice) {
        match notice {
            Notice::Reply { serial, result } => {
                if let Some(idx) = self.live.calls.iter().position(|c| c.serial == serial) {
                    let call = self.live.calls.remove(idx);
                    self.finish_call(call.kind, CallOutcome::Reply(result), Instant::now());
                }
            }
            Notice::Removed(path) => {
                if self.live.accessory.and_then(|a| self.live.paths.get(&a)).map(String::as_str)
                    == Some(&path)
                {
                    self.live.clear_bluez_lost();
                }
                self.live.paths.retain(|_, known| known != &path);
                self.live.devices.retain(|d| d.path != path);
                self.sync();
            }
            Notice::Upsert { mut device, fleet, apple } => {
                self.observe_pairing(apple.as_deref());
                self.report_advertisement(Some(device.address), fleet, apple);
                self.emit(Input::NearbyMetadata {
                    address: device.address,
                    name: device.name.clone(),
                    rssi: device.rssi,
                });
                if device.adapter.is_none() {
                    device.adapter = self.live.adapters.get(&device.adapter_path).copied();
                }
                if let Some(slot) = self.live.devices.iter_mut().find(|k| k.path == device.path) {
                    *slot = device;
                } else {
                    self.live.devices.push(device);
                }
                self.sync();
            }
            Notice::Adapter { path, address } => {
                self.live.adapters.insert(path.clone(), address);
                if self.live.adapter.is_none() {
                    self.live.adapter = Some((address, path.clone()));
                    self.emit(Input::Controller(address));
                }
                for dev in &mut self.live.devices {
                    if dev.adapter_path == path {
                        dev.adapter = Some(address);
                    }
                }
                self.sync();
            }
            Notice::Name { present } => {
                self.live.bluez =
                    if present { BluezService::Returning } else { BluezService::Lost };
                self.reset_bluez_state();
                if present {
                    self.bluez_returned(self.bus.inventory().ok());
                } else {
                    self.live.defer_attach = true;
                    self.emit(Input::BluezLost);
                    self.note_connected(false);
                }
            }
            Notice::Sleep(sleeping) => {
                self.emit(if sleeping { Input::Suspend } else { Input::Resume });
                if sleeping {
                    self.live.defer_attach = true;
                    self.tear_down_socket(false);
                }
            }
            Notice::AdapterPower { path, up }
                if self.live.adapter_path() == Some(path.as_str()) =>
            {
                if !up {
                    self.live.air.scan_result(false, Instant::now());
                    self.live.defer_attach = true;
                    self.tear_down_socket(false);
                }
                self.emit(Input::AdapterPower(up));
            }
            Notice::DiscoveryStopped(path) if self.live.adapter_path() == Some(path.as_str()) => {
                self.live.air.scan_result(false, Instant::now());
            }
            Notice::AdapterPower { .. } | Notice::DiscoveryStopped(_) => {}
            Notice::Transport { device: Some(accessory), active } => {
                self.emit(Input::Transport { accessory, active });
            }
            Notice::Volume { device: Some(accessory), level }
                if Some(accessory) == self.live.accessory || Some(accessory) == self.configured =>
            {
                self.emit(Input::Volume { accessory, level });
            }
            Notice::Transport { .. } | Notice::Volume { .. } => {}
            Notice::Patch(patch) => {
                self.observe_pairing(patch.apple.as_deref());
                self.report_advertisement(
                    bluez::address_of_path(&patch.path),
                    patch.fleet,
                    patch.apple,
                );
                let Some(dev) = self.live.devices.iter_mut().find(|d| d.path == patch.path) else {
                    return;
                };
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
                if let Some((handsfree, control)) = patch.services {
                    (dev.handsfree, dev.control) = (handsfree, control);
                }
                let (address, name) = (dev.address, dev.name.clone());
                self.emit(Input::NearbyMetadata { address, name, rssi: patch.rssi });
                self.sync();
            }
        }
    }
    fn report_advertisement(
        &self,
        address: Option<Address>,
        fleet: Option<Vec<u8>>,
        apple: Option<Vec<u8>>,
    ) {
        if let Some(bytes) = fleet.filter(|b| !b.is_empty()) {
            self.emit(Input::Advertisement(bytes));
        }
        if let (Some(address), Some(payload)) = (address, apple.filter(|b| !b.is_empty())) {
            self.emit(Input::Proximity { address, payload });
        }
    }
    fn reset_bluez_state(&mut self) {
        let now = Instant::now();
        for call in std::mem::take(&mut self.live.calls) {
            self.finish_call(call.kind, CallOutcome::Aborted, now);
        }
        self.live.air.reset_all_channels();
        self.live.air.scan_result(false, now);
        (self.live.air.scan_transport, self.live.reported_profiles) = (None, None);
        self.live.air.hold.clear_foreign();
        self.live.devices.clear();
        self.live.paths.clear();
        self.live.adapters.clear();
        self.report_known_accessories(self.live.accessory);
    }
    fn bluez_returned(&mut self, inventory: Option<bluez::Inventory>) {
        if let Some(inv) = inventory {
            self.remember_inventory(inv);
            self.sync();
        } else if self.live.bluez == BluezService::Returning {
            return;
        }
        self.live.bluez = BluezService::Ready;
        self.emit(Input::BluezBack);
    }
    fn refresh_bluetooth_privacy(&mut self, log: bool) -> Option<String> {
        let privacy = bluez::bluetooth_privacy_active();
        self.live.air.adv_blocked = privacy.is_some();
        if let Some(mode) = privacy.as_deref().filter(|_| log) {
            eprintln!(
                "fleetpodsd: BLE advertising disabled because /etc/bluetooth/main.conf sets Privacy = {mode}; comment out Privacy or set Privacy = off and restart bluetooth.service"
            );
        }
        privacy
    }
    fn remember_inventory(&mut self, inventory: bluez::Inventory) {
        let privacy_mode = self.refresh_bluetooth_privacy(true);
        (self.live.adapters, self.live.devices) = (inventory.adapters, inventory.devices);
        for dev in &self.live.devices {
            if Some(dev.address) != self.configured
                && self.live.accessory != Some(dev.address)
                && dev.connected
                && !dev.has_pairing()
            {
                self.live.air.hold.seed_foreign(dev.address);
            }
        }
        let selected = bluez::select(&self.live.devices, self.configured)
            .and_then(|d| d.adapter.map(|a| (d.adapter_path.clone(), a)))
            .or_else(|| {
                self.live.adapters.iter().min_by_key(|(p, _)| *p).map(|(p, a)| (p.clone(), *a))
            });
        let mut apple_vendor_id = None;
        if let Some((path, address)) = selected {
            if let Some(modalias) = inventory.adapter_modalias.get(&path) {
                let ok = bluez::adapter_has_apple_vendor(modalias);
                apple_vendor_id = Some(ok);
                if !ok {
                    eprintln!(
                        "fleetpodsd: Bluetooth adapter Modalias is {modalias}; set DeviceID = bluetooth:004C:0000:0000 under [General] in /etc/bluetooth/main.conf and restart bluetooth.service so AirPods allow multi-host sharing"
                    );
                }
            }
            let instances = inventory.adapter_adv_instances.get(&path).copied().unwrap_or(1);
            let changed = self.live.adapter_address() != Some(address);
            self.live.adapter = Some((address, path));
            self.emit(Input::AirChannels(instances));
            if changed {
                self.emit(Input::Controller(address));
            }
        }
        self.emit(Input::BluetoothConfig(BluetoothConfig { privacy_mode, apple_vendor_id }));
        for (&accessory, &active) in &inventory.transports {
            self.emit(Input::Transport { accessory, active });
        }
        if let Some(dev) = bluez::select(&self.live.devices, self.configured) {
            if !inventory.transports.contains_key(&dev.address) {
                self.emit(Input::Transport { accessory: dev.address, active: false });
            }
        }
    }
    fn report_known_accessories(&mut self, selected: Option<Address>) {
        let mut stale = Vec::new();
        self.live.known_reported.retain(|addr, (name, connected)| {
            if selected == Some(*addr) {
                return false;
            }
            if self
                .live
                .devices
                .iter()
                .any(|d| d.address == *addr && d.has_pairing() && bluez::looks_like_pods(d))
            {
                return true;
            }
            if *connected {
                stale.push((*addr, name.clone()));
            }
            false
        });
        for (address, name) in stale {
            self.emit(Input::KnownAccessory { address, name, connected: false });
        }
        for dev in &self.live.devices {
            if !dev.has_pairing() || !bluez::looks_like_pods(dev) || selected == Some(dev.address) {
                continue;
            }
            let state = (dev.name.clone(), dev.connected);
            if self.live.known_reported.get(&dev.address) != Some(&state) {
                self.live.known_reported.insert(dev.address, state);
                self.emit(Input::KnownAccessory {
                    address: dev.address,
                    name: dev.name.clone(),
                    connected: dev.connected,
                });
            }
        }
    }
    fn sync(&mut self) {
        self.observe_foreign_pairing_devices(Instant::now());
        if self.live.accessory.is_some_and(|a| self.live.devices.iter().any(|d| d.address == a)) {
            self.live.clear_bluez_lost();
        }
        let Some(device) = bluez::select(&self.live.devices, self.configured).cloned() else {
            if self.live.bluez != BluezService::Lost {
                if let Some(address) = self.live.accessory.take() {
                    self.tear_down_socket(false);
                    self.live.name.clear();
                    (self.live.bonded, self.live.defer_attach) = (None, false);
                    self.live.paths.remove(&address);
                    self.emit(Input::Unpaired { address });
                }
            }
            self.report_known_accessories(self.live.accessory);
            self.note_connected(false);
            return;
        };
        self.live.clear_bluez_lost();
        self.note_device(&device);
        self.report_known_accessories(Some(device.address));
        if !device.connected {
            self.note_connected(false);
            return;
        }
        self.note_connected(true);
        if self.live.defer_attach {
            return;
        }
        if !self.live.link.is_open() && !self.live.link.connecting() {
            self.live.defer_attach = true;
            self.emit(Input::AttachAvailable { generation: self.live.generation });
        } else if self.live.link.is_open() {
            self.announce_socket();
        }
    }
    fn note_device(&mut self, device: &Device) {
        self.live.paths.insert(device.address, device.path.clone());
        let Some(adapter) = device.adapter else { return };
        if self.live.adapter_address() != Some(adapter) {
            self.live.adapter = Some((adapter, device.adapter_path.clone()));
            self.emit(Input::Controller(adapter));
        }
        if self.live.accessory != Some(device.address) || self.live.name != device.name {
            (self.live.accessory, self.live.name) = (Some(device.address), device.name.clone());
            self.emit(Input::Paired { address: device.address, name: device.name.clone() });
        }
        if self.live.bonded != Some((device.address, device.bonded)) {
            self.live.bonded = Some((device.address, device.bonded));
            if device.bonded {
                self.live.air.hold.shorten_pairing(Instant::now());
            }
            self.emit(Input::Bonded { address: device.address, saved: device.bonded });
        }
    }
    fn observe_pairing(&mut self, payload: Option<&[u8]>) {
        let now = Instant::now();
        let bonded = self.live.bonded.is_some_and(|(_, saved)| saved);
        if !bonded && payload.and_then(crate::pods::air::pairing_model).is_some() {
            if !self.live.air.hold.pairing_active(now) {
                self.live.air.pairing_prepare_at = None;
            }
            self.live.air.hold.pause_pairing(now);
        }
        if self.live.air.hold.active(now) {
            if self.live.air.scanning() {
                self.stop_discovery();
            }
            self.service_advertisement();
        }
        if bonded || !self.live.air.hold.pairing_active(now) {
            self.restore_pairable();
            return;
        }
        if self.live.air.pairing_prepare_at.is_some_and(|at| now < at) {
            return;
        }
        let Some(adapter) = self.live.adapter_path() else { return };
        self.live.air.pairing_prepare_at = match self.bus.enable_pairing(adapter) {
            Ok(changed) => {
                self.live.air.pairable_enabled |= changed;
                self.live.air.hold.pairing_until
            }
            Err(_) => Some(now + Duration::from_secs(5)),
        };
    }
    fn restore_pairable(&mut self) {
        if !std::mem::take(&mut self.live.air.pairable_enabled) {
            return;
        }
        if let Some(adapter) = self.live.adapter_path() {
            let _ = self.bus.disable_pairing(adapter);
        }
    }
    fn observe_foreign_pairing_devices(&mut self, now: Instant) {
        let mut present = HashSet::new();
        for dev in &self.live.devices {
            if Some(dev.address) != self.configured && self.live.accessory != Some(dev.address) {
                present.insert(dev.address);
                self.live.air.hold.observe_foreign(
                    dev.address,
                    dev.connected,
                    dev.has_pairing(),
                    now,
                );
            }
        }
        let gone: Vec<_> = self
            .live
            .air
            .hold
            .foreign_devices
            .iter()
            .filter(|a| !present.contains(a))
            .copied()
            .collect();
        for addr in gone {
            self.live.air.hold.observe_foreign(addr, false, false, now);
        }
    }
    fn service_advertisement(&mut self) {
        if self.live.adapter.is_none() {
            return;
        }
        let now = Instant::now();
        for ch in AdvChannel::ALL {
            let Some(action) = self.live.air.advance_channel(ch, now, self.live.has_adv_call(ch))
            else {
                continue;
            };
            match action {
                AdvertisementAction::Update => {
                    emit_advertisement_update(
                        &self.bus,
                        ch.path(),
                        self.live.air.channel_payload(ch),
                    );
                }
                AdvertisementAction::Register(id) => {
                    let Ok(obj) = dbus::Path::new(ch.path()) else { continue };
                    if self
                        .adapter_call(
                            "org.bluez.LEAdvertisingManager1",
                            "RegisterAdvertisement",
                            |m| m.append2(obj, Props::new()),
                            CallKind::Advertise { channel: ch, id },
                        )
                        .is_err()
                    {
                        self.live.air.channel_reply(ch, id, false, Instant::now());
                    }
                }
                AdvertisementAction::Unregister(id) => {
                    let Ok(obj) = dbus::Path::new(ch.path()) else { continue };
                    if self
                        .adapter_call(
                            "org.bluez.LEAdvertisingManager1",
                            "UnregisterAdvertisement",
                            |m| m.append1(obj),
                            CallKind::Unadvertise { channel: ch, id },
                        )
                        .is_err()
                    {
                        self.live.air.channel_removal_reply(ch, id, false, Instant::now());
                    }
                }
            }
        }
    }
    fn tear_down_socket(&mut self, defer_attach: bool) {
        self.live.defer_attach |= defer_attach;
        let open = self.live.link.fd().is_some();
        self.live.link.close();
        self.live.held = None;
        if open {
            self.live.socket_for = None;
            self.emit(Input::ControlSocket { up: false, generation: self.live.generation });
        }
    }
    fn drop_socket(&mut self) {
        self.tear_down_socket(true);
        self.note_connected(false);
    }
    fn note_connected(&mut self, up: bool) {
        if self.live.connected == Some(up) {
            return;
        }
        self.live.connected = Some(up);
        self.emit(Input::Bluez(up));
        if !up && self.live.link.fd().is_some() {
            self.tear_down_socket(true);
        }
    }
    fn announce_socket(&mut self) {
        if self.live.socket_for != Some(self.live.generation) {
            self.emit(Input::ControlSocket { up: true, generation: self.live.generation });
            self.live.socket_for = Some(self.live.generation);
        }
    }
    fn read_socket(&mut self) -> Result<(), String> {
        let packets = self.live.link.read_packets().map_err(|err| {
            (self.live.defer_attach, self.live.held, self.live.socket_for) = (true, None, None);
            self.emit(Input::ControlSocket { up: false, generation: self.live.generation });
            err.to_string()
        })?;
        for packet in packets {
            self.emit(Input::Accessory { generation: self.live.generation, packet });
        }
        Ok(())
    }
    fn release_air(&mut self) {
        self.restore_pairable();
        self.live.air.release_all();
        self.service_advertisement();
        self.live.air.set_want_scan(false);
        if self.live.air.scanning() {
            self.live.air.scan = ScanPhase::Idle;
            self.stop_discovery();
        }
    }
    fn stop_scan_if_active(&mut self) {
        if self.live.air.scanning() {
            self.stop_discovery();
        }
    }
    fn stop_discovery(&mut self) {
        if !self
            .live
            .has_call(|k| matches!(k, CallKind::StopDiscovery | CallKind::ScanFilter { .. }))
        {
            let _ = self.adapter_call(
                "org.bluez.Adapter1",
                "StopDiscovery",
                |m| m,
                CallKind::StopDiscovery,
            );
        }
    }
    fn set_scan_filter(&mut self, transport: Option<&'static str>) {
        if self.live.adapter.is_none() {
            return;
        }
        let mut filter = Props::new();
        if let Some(t) = transport {
            filter.insert("Transport".into(), Variant(Box::new(t.to_string())));
            filter.insert("DuplicateData".into(), Variant(Box::new(true)));
        }
        if self
            .adapter_call(
                "org.bluez.Adapter1",
                "SetDiscoveryFilter",
                |m| m.append1(filter),
                CallKind::ScanFilter { transport },
            )
            .is_err()
        {
            self.live.air.scan_filter_result(transport, false, Instant::now());
        }
    }
    fn verify_scan(&mut self) {
        let now = Instant::now();
        let due = self.live.air.want_scan
            && matches!(
                self.live.air.scan,
                ScanPhase::Active { checked_at, .. } if now.duration_since(checked_at) >= SCAN_CHECK
            );
        if !due || self.live.air.pairing_paused(now) || self.live.has_scan_call() {
            return;
        }
        if self.live.adapter.is_none() {
            return;
        }
        if let ScanPhase::Active { checked_at, .. } = &mut self.live.air.scan {
            *checked_at = now;
        }
        let Some(path) = self.live.adapter_path() else { return };
        if matches!(self.bus.get_bool(path, "org.bluez.Adapter1", "Discovering"), Ok(false)) {
            self.stop_discovery();
        }
    }
    fn ensure_scan(&mut self) {
        let now = Instant::now();
        if self.live.air.should_stop_scan(now) || self.live.air.duty_stop_due(now) {
            if self.live.air.scanning() {
                self.stop_discovery();
            }
            return;
        }
        if self.live.air.duty_resting(now)
            || self.live.has_scan_call()
            || self.live.adapter.is_none()
        {
            return;
        }
        let transport = if self.live.accessory.is_some() { "le" } else { "auto" };
        if (self.live.air.scanning() && self.live.air.scan_transport == Some(transport))
            || self.live.air.scan_backoff_active(now)
        {
            return;
        }
        if self.live.air.scan_transport != Some(transport) {
            self.set_scan_filter(Some(transport));
        } else if self
            .adapter_call("org.bluez.Adapter1", "StartDiscovery", |m| m, CallKind::StartDiscovery)
            .is_err()
        {
            self.live.air.scan_result(false, Instant::now());
        }
    }
    fn serve_advertisement(&mut self, msg: &dbus::Message) -> bool {
        let Some(ch) = AdvChannel::from_path(msg.path().as_deref()) else {
            return false;
        };
        if msg.msg_type() != dbus::message::MessageType::MethodCall {
            return false;
        }
        let iface = msg.interface();
        let member = msg.member();
        if member.as_deref() == Some("Release") {
            self.live.air.channel_removed(ch);
        }
        let err = |code: &str, text: &str| {
            msg.error(
                &dbus::strings::ErrorName::new(format!("org.freedesktop.DBus.Error.{code}"))
                    .unwrap(),
                &std::ffi::CString::new(text).unwrap(),
            )
        };
        let adv_iface = "org.bluez.LEAdvertisement1";
        let (min_ms, max_ms) = ch.intervals();
        let payload = self.live.air.channel_payload(ch);
        let props = || adv_props(payload, min_ms, max_ms);
        let reply = match (iface.as_deref().unwrap_or(""), member.as_deref().unwrap_or("")) {
            ("org.freedesktop.DBus.ObjectManager", "GetManagedObjects") => {
                let objs = HashMap::from([(
                    dbus::Path::new(ch.path()).unwrap(),
                    HashMap::from([(adv_iface.to_string(), props())]),
                )]);
                msg.method_return().append1(objs)
            }
            ("org.freedesktop.DBus.Properties", "GetAll") => match msg.read1::<String>() {
                Ok(n) => {
                    msg.method_return().append1(if n == adv_iface { props() } else { Props::new() })
                }
                Err(_) => err("InvalidArgs", "Expected interface name"),
            },
            ("org.freedesktop.DBus.Properties", "Get") => match msg.read2::<String, String>() {
                Ok((n, p)) if n == adv_iface => adv_prop(&p, payload, min_ms, max_ms).map_or_else(
                    || err("UnknownProperty", "Unknown property"),
                    |v| msg.method_return().append1(v),
                ),
                Ok(_) => err("UnknownProperty", "Unknown property"),
                Err(_) => err("InvalidArgs", "Expected interface/property"),
            },
            ("org.freedesktop.DBus.Properties", "Set") => {
                if let Ok((n, p, _)) = msg.read3::<String, String, Variant<Box<dyn RefArg>>>() {
                    if n == adv_iface && p == "TxPower" {
                        self.live.air.note_channel_settled(ch);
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
        let _ = self.bus.submit(reply);
        true
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum BluezService {
    #[default]
    Ready,
    Lost,
    Returning,
}

#[derive(Default)]
struct Live {
    link: ControlLink,
    devices: Vec<Device>,
    adapters: HashMap<String, Address>,
    paths: HashMap<Address, String>,
    adapter: Option<(Address, String)>,
    accessory: Option<Address>,
    bonded: Option<(Address, bool)>,
    name: String,
    connected: Option<bool>,
    held: Option<Address>,
    generation: Generation,
    socket_for: Option<Generation>,
    calls: Vec<PendingCall>,
    defer_attach: bool,
    bluez: BluezService,
    reported_profiles: Option<Profiles>,
    air: Air,
    known_reported: HashMap<Address, (String, bool)>,
}

impl Live {
    fn adapter_address(&self) -> Option<Address> {
        self.adapter.as_ref().map(|(a, _)| *a)
    }
    fn adapter_path(&self) -> Option<&str> {
        self.adapter.as_ref().map(|(_, p)| p.as_str())
    }
    fn clear_bluez_lost(&mut self) {
        if self.bluez == BluezService::Lost {
            self.bluez = BluezService::Ready;
        }
    }
    fn has_call(&self, f: impl Fn(&CallKind) -> bool) -> bool {
        self.calls.iter().any(|c| f(&c.kind))
    }
    fn push_call(&mut self, serial: u32, kind: CallKind) {
        self.calls.push(PendingCall { serial, kind, sent: Instant::now() });
    }
    fn has_adv_call(&self, channel: AdvChannel) -> bool {
        self.has_call(|k| {
            matches!(
                k,
                CallKind::Advertise { channel: c, .. } | CallKind::Unadvertise { channel: c, .. }
                    if *c == channel
            )
        })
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AdvertisementAction {
    Register(RequestId),
    Update,
    Unregister(RequestId),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct AdvTask(Task);
impl Default for AdvTask {
    fn default() -> Self {
        Self(Task::new(ADVERTISEMENT_POLICY))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ScanDuty {
    pub on: Duration,
    pub off: Duration,
}

fn parse_secs(raw: &str) -> Option<Duration> {
    let secs: f64 = raw.trim().parse().ok()?;
    if !secs.is_finite() || secs <= 0.0 || secs > MAX_SCAN_SECS {
        return None;
    }
    Duration::try_from_secs_f64(secs).ok().filter(|d| !d.is_zero())
}

fn parse_scan_duty(on: Option<&str>, off: Option<&str>) -> Option<ScanDuty> {
    if on.is_none() && off.is_none() {
        return None;
    }
    Some(ScanDuty {
        on: on.map_or(Some(DEFAULT_SCAN_ON), parse_secs)?,
        off: off.map_or(Some(DEFAULT_SCAN_OFF), parse_secs)?,
    })
}

fn scan_duty_from_env() -> Option<ScanDuty> {
    let on = std::env::var("FLEETPODS_SCAN_ON_SECS").ok();
    let off = std::env::var("FLEETPODS_SCAN_OFF_SECS").ok();
    let duty = parse_scan_duty(on.as_deref(), off.as_deref());
    if (on.is_some() || off.is_some()) && duty.is_none() {
        eprintln!(
            "fleetpodsd: ignoring invalid FLEETPODS_SCAN_ON_SECS / FLEETPODS_SCAN_OFF_SECS; using continuous scan"
        );
    }
    duty
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct RadioHold {
    pairing_until: Option<Instant>,
    foreign_devices: BTreeSet<Address>,
    preexisting_foreign: BTreeSet<Address>,
    foreign_until: Option<Instant>,
    external_until: Option<Instant>,
}

impl RadioHold {
    pub fn ends_at(&self, now: Instant) -> Option<Instant> {
        [self.pairing_until, self.foreign_until, self.external_until]
            .into_iter()
            .flatten()
            .filter(|u| now < *u)
            .max()
    }
    pub fn active(&self, now: Instant) -> bool {
        self.ends_at(now).is_some()
    }
    pub fn pairing_active(&self, now: Instant) -> bool {
        self.pairing_until.is_some_and(|u| now < u)
    }
    pub fn pause_pairing(&mut self, now: Instant) {
        self.pairing_until = Some(now + Duration::from_secs(120));
    }
    pub fn shorten_pairing(&mut self, now: Instant) {
        let grace = now + Duration::from_secs(5);
        if self.pairing_until.is_some_and(|u| u > grace) {
            self.pairing_until = Some(grace);
        }
    }
    pub fn set_external(&mut self, paused: bool, now: Instant) {
        self.external_until = paused.then_some(now + EXTERNAL_PAUSE);
    }
    pub fn clear_foreign(&mut self) {
        self.foreign_devices.clear();
        self.preexisting_foreign.clear();
        self.foreign_until = None;
    }
    /// Record an unbonded foreign device that was already connected before fleetpodsd started
    /// (e.g. a passive BLE Mesh peripheral) so it does not black out the fleet radio for 30s
    /// on startup or 10s on disconnect.
    pub fn seed_foreign(&mut self, address: Address) {
        self.preexisting_foreign.insert(address);
    }
    pub fn observe_foreign(
        &mut self,
        address: Address,
        connected: bool,
        bonded: bool,
        now: Instant,
    ) {
        if bonded {
            self.preexisting_foreign.remove(&address);
            if self.foreign_devices.remove(&address) {
                self.foreign_until = Some(now + Duration::from_secs(5));
                self.shorten_pairing(now);
            }
        } else if self.preexisting_foreign.contains(&address) {
            // Pre-existing unbonded peripheral (e.g. passive BLE Mesh); ignore until bonded.
        } else if connected {
            if self.foreign_devices.insert(address) {
                let until = now + Duration::from_secs(30);
                self.foreign_until = Some(self.foreign_until.map_or(until, |cur| cur.max(until)));
            }
        } else if self.foreign_devices.remove(&address) && self.foreign_devices.is_empty() {
            self.foreign_until = Some(now + Duration::from_secs(10));
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ScanPhase {
    #[default]
    Idle,
    Active {
        checked_at: Instant,
        duty_until: Option<Instant>,
    },
    Resting {
        until: Instant,
    },
    Backoff {
        until: Instant,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum AdvSlot {
    Idle { reg: AdvTask, dirty: bool },
    Registered { pending_update: bool, settle_since: Option<Instant> },
    Retiring { task: Task, pending_update: bool, settle_since: Option<Instant> },
    Cleaning { task: Task, reg: AdvTask },
}

impl Default for AdvSlot {
    fn default() -> Self {
        Self::Idle { reg: AdvTask::default(), dirty: false }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct SlotChannel {
    current: Vec<u8>,
    slot: AdvSlot,
    tx_power_reported: bool,
    wanted: bool,
}

impl SlotChannel {
    fn settle_at(&self, settle_since: Option<Instant>, now: Instant) -> Option<Instant> {
        let settle = if self.tx_power_reported { TX_POWER_SETTLE } else { UPDATE_SETTLE };
        settle_since.map(|at| at + settle).filter(|u| now < *u)
    }
    fn request(&mut self, bytes: Vec<u8>) {
        if !self.wanted {
            if let AdvSlot::Idle { reg, .. } | AdvSlot::Cleaning { reg, .. } = &mut self.slot {
                reg.0.reset();
            }
        }
        if let AdvSlot::Retiring { task, pending_update, settle_since } = &self.slot {
            if matches!(task.state(), TaskState::Idle) {
                self.slot = AdvSlot::Registered {
                    pending_update: *pending_update,
                    settle_since: *settle_since,
                };
            }
        }
        if self.current != bytes {
            match &mut self.slot {
                AdvSlot::Idle { dirty, .. } => *dirty = true,
                AdvSlot::Registered { pending_update, .. }
                | AdvSlot::Retiring { pending_update, .. } => *pending_update = true,
                AdvSlot::Cleaning { .. } => {}
            }
        }
        (self.current, self.wanted) = (bytes, true);
    }
    fn release(&mut self) {
        self.wanted = false;
        match &mut self.slot {
            AdvSlot::Idle { reg, dirty } => {
                reg.0.reset();
                *dirty = false;
            }
            AdvSlot::Registered { pending_update, .. }
            | AdvSlot::Retiring { pending_update, .. } => *pending_update = false,
            AdvSlot::Cleaning { reg, .. } => reg.0.reset(),
        }
    }
    fn retire(&mut self) {
        self.slot = match std::mem::take(&mut self.slot) {
            AdvSlot::Registered { pending_update, settle_since } => AdvSlot::Retiring {
                task: Task::new(ADVERTISEMENT_POLICY),
                pending_update,
                settle_since,
            },
            AdvSlot::Idle { reg, .. } => {
                AdvSlot::Cleaning { task: Task::new(ADVERTISEMENT_POLICY), reg }
            }
            already @ (AdvSlot::Retiring { .. } | AdvSlot::Cleaning { .. }) => already,
        };
    }
    fn removed(&mut self) {
        self.slot = match std::mem::take(&mut self.slot) {
            AdvSlot::Cleaning { mut reg, .. } | AdvSlot::Idle { mut reg, .. } => {
                if matches!(reg.0.state(), TaskState::Succeeded { .. } | TaskState::Running { .. })
                {
                    reg.0.reset();
                }
                AdvSlot::Idle { reg, dirty: false }
            }
            AdvSlot::Registered { .. } | AdvSlot::Retiring { .. } => AdvSlot::default(),
        };
    }
    fn reset(&mut self) {
        if let AdvSlot::Idle { reg, .. } | AdvSlot::Cleaning { reg, .. } = &mut self.slot {
            reg.0.reset();
        }
        self.tx_power_reported = false;
    }
    fn settled(&mut self) {
        self.tx_power_reported = true;
        if let AdvSlot::Registered { settle_since, .. } | AdvSlot::Retiring { settle_since, .. } =
            &mut self.slot
        {
            *settle_since = None;
        }
    }
    fn advance(
        &mut self,
        blocked_global: bool,
        now: Instant,
        at: MonoMs,
        in_flight: bool,
        requests: &mut Requests,
    ) -> Option<AdvertisementAction> {
        if in_flight {
            return None;
        }
        let blocked = !self.wanted || blocked_global;
        if blocked && matches!(self.slot, AdvSlot::Registered { .. }) {
            self.retire();
        }
        let settle = if self.tx_power_reported { TX_POWER_SETTLE } else { UPDATE_SETTLE };
        match &mut self.slot {
            AdvSlot::Retiring { task, settle_since, .. } => {
                if settle_since.is_some_and(|s| now < s + settle) {
                    return None;
                }
                task.launch(requests, Generation(0), at).map(AdvertisementAction::Unregister)
            }
            AdvSlot::Cleaning { task, .. } => {
                task.launch(requests, Generation(0), at).map(AdvertisementAction::Unregister)
            }
            AdvSlot::Registered { .. } | AdvSlot::Idle { .. } if blocked => None,
            AdvSlot::Registered { pending_update, settle_since } => {
                if *pending_update && !settle_since.is_some_and(|s| now < s + settle) {
                    *pending_update = false;
                    *settle_since = Some(now);
                    return Some(AdvertisementAction::Update);
                }
                None
            }
            AdvSlot::Idle { reg, dirty } => reg.0.launch(requests, Generation(0), at).map(|id| {
                *dirty = false;
                AdvertisementAction::Register(id)
            }),
        }
    }
    fn reply(&mut self, id: RequestId, accepted: bool, at: MonoMs) {
        let AdvSlot::Idle { reg, dirty } = &mut self.slot else { return };
        let current = reg.0.reply(id, accepted, at);
        if accepted {
            let pending_update = *dirty;
            self.slot = if current {
                AdvSlot::Registered { pending_update, settle_since: None }
            } else {
                AdvSlot::Retiring {
                    task: Task::new(ADVERTISEMENT_POLICY),
                    pending_update,
                    settle_since: None,
                }
            };
        }
    }
    fn removal_reply(&mut self, id: RequestId, removed: bool, at: MonoMs) {
        let matched = match &mut self.slot {
            AdvSlot::Retiring { task, .. } | AdvSlot::Cleaning { task, .. } => {
                task.reply(id, removed, at)
            }
            AdvSlot::Idle { .. } | AdvSlot::Registered { .. } => false,
        };
        if matched && removed {
            self.removed();
        }
    }
    fn wake(
        &self,
        adv_blocked: bool,
        hold: &RadioHold,
        clock_origin: &MonoOrigin,
        now: Instant,
    ) -> Option<Instant> {
        let retry_due = |t: &Task| match t.state() {
            TaskState::Backoff { until } | TaskState::Deferred { until } => {
                Some(clock_origin.instant(until))
            }
            _ => None,
        };
        match &self.slot {
            AdvSlot::Retiring { task, settle_since, .. } => {
                let due = match task.state() {
                    TaskState::Idle => now,
                    _ => retry_due(task)?,
                };
                return Some(self.settle_at(*settle_since, now).map_or(due, |s| due.max(s)));
            }
            AdvSlot::Cleaning { task, .. } => {
                return match task.state() {
                    TaskState::Idle => Some(now),
                    _ => retry_due(task),
                };
            }
            AdvSlot::Idle { .. } | AdvSlot::Registered { .. } => {}
        }
        if !self.wanted || adv_blocked {
            return None;
        }
        if let Some(until) = hold.ends_at(now) {
            return Some(until);
        }
        match &self.slot {
            AdvSlot::Registered { pending_update, settle_since } => {
                pending_update.then(|| self.settle_at(*settle_since, now)).flatten()
            }
            AdvSlot::Idle { reg, .. } => retry_due(&reg.0),
            AdvSlot::Retiring { .. } | AdvSlot::Cleaning { .. } => unreachable!(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Air {
    channels: [SlotChannel; 3],
    pub adv_blocked: bool,
    want_scan: bool,
    scan: ScanPhase,
    scan_duty: Option<ScanDuty>,
    pairing_prepare_at: Option<Instant>,
    pairable_enabled: bool,
    hold: RadioHold,
    requests: Requests,
    clock_origin: MonoOrigin,
    scan_transport: Option<&'static str>,
}

#[cfg(feature = "formal")]
pub mod formal_air {
    pub use super::{
        AdvChannel as Channel, AdvertisementAction as Action, Air, RadioHold, ScanDuty, ScanPhase,
    };
}

impl Air {
    fn channel(&self, ch: AdvChannel) -> &SlotChannel {
        &self.channels[ch as usize]
    }
    fn channel_mut(&mut self, ch: AdvChannel) -> &mut SlotChannel {
        &mut self.channels[ch as usize]
    }
    pub fn pairing_paused(&self, now: Instant) -> bool {
        self.hold.active(now)
    }
    pub fn should_stop_scan(&self, now: Instant) -> bool {
        !self.want_scan || self.pairing_paused(now)
    }
    pub fn want_scan(&self) -> bool {
        self.want_scan
    }
    pub fn set_want_scan(&mut self, want: bool) {
        self.want_scan = want;
        if !want && matches!(self.scan, ScanPhase::Resting { .. }) {
            self.scan = ScanPhase::Idle;
        }
    }
    pub fn scanning(&self) -> bool {
        matches!(self.scan, ScanPhase::Active { .. })
    }
    pub fn scan_phase(&self) -> ScanPhase {
        self.scan
    }
    #[cfg(feature = "formal")]
    pub fn set_scan_duty(&mut self, duty: Option<ScanDuty>) {
        self.scan_duty = duty;
    }
    #[cfg(feature = "formal")]
    pub fn hold_mut(&mut self) -> &mut RadioHold {
        &mut self.hold
    }
    #[cfg(feature = "formal")]
    pub fn hold(&self) -> &RadioHold {
        &self.hold
    }
    pub fn channel_registered(&self, ch: AdvChannel) -> bool {
        matches!(self.channel(ch).slot, AdvSlot::Registered { .. } | AdvSlot::Retiring { .. })
    }
    pub fn channel_payload(&self, ch: AdvChannel) -> &[u8] {
        &self.channel(ch).current
    }
    #[cfg(feature = "formal")]
    pub fn channel_wanted(&self, ch: AdvChannel) -> bool {
        self.channel(ch).wanted
    }
    #[cfg(feature = "formal")]
    pub fn channel_tx_power_reported(&self, ch: AdvChannel) -> bool {
        self.channel(ch).tx_power_reported
    }
    #[cfg(feature = "formal")]
    pub fn force_update_at(&mut self, at: Instant) {
        if let AdvSlot::Registered { pending_update, settle_since }
        | AdvSlot::Retiring { pending_update, settle_since, .. } =
            &mut self.channel_mut(AdvChannel::Beacon).slot
        {
            *pending_update = false;
            *settle_since = Some(at);
        }
    }
    pub fn instant(&self, now: MonoMs) -> Instant {
        self.clock_origin.instant(now)
    }
    pub fn budget(&self) -> u32 {
        match &self.channel(AdvChannel::Beacon).slot {
            AdvSlot::Idle { reg, .. } | AdvSlot::Cleaning { reg, .. } => reg.0.budget().0,
            AdvSlot::Registered { .. } | AdvSlot::Retiring { .. } => 0,
        }
    }
    pub fn reset_advertisement(&mut self) {
        self.channel_mut(AdvChannel::Beacon).reset();
    }
    fn monotonic(&self, now: Instant) -> MonoMs {
        self.clock_origin.monotonic(now)
    }
    pub fn request_channel(&mut self, ch: AdvChannel, bytes: Vec<u8>) {
        self.channel_mut(ch).request(bytes);
    }
    pub fn release_channel(&mut self, ch: AdvChannel) {
        self.channel_mut(ch).release();
    }
    pub fn release_all(&mut self) {
        for slot in &mut self.channels {
            slot.release();
        }
    }
    pub fn reset_all_channels(&mut self) {
        for slot in &mut self.channels {
            slot.removed();
            slot.reset();
        }
    }
    pub fn note_channel_settled(&mut self, ch: AdvChannel) {
        self.channel_mut(ch).settled();
    }
    pub fn advance_channel(
        &mut self,
        ch: AdvChannel,
        now: Instant,
        in_flight: bool,
    ) -> Option<AdvertisementAction> {
        let blocked_global = self.adv_blocked || self.pairing_paused(now);
        let at = self.monotonic(now);
        self.channels[ch as usize].advance(blocked_global, now, at, in_flight, &mut self.requests)
    }
    pub fn channel_reply(&mut self, ch: AdvChannel, id: RequestId, accepted: bool, now: Instant) {
        let at = self.monotonic(now);
        self.channel_mut(ch).reply(id, accepted, at);
    }
    pub fn retire_channel(&mut self, ch: AdvChannel) {
        self.channel_mut(ch).retire();
    }
    pub fn channel_removal_reply(
        &mut self,
        ch: AdvChannel,
        id: RequestId,
        removed: bool,
        now: Instant,
    ) {
        let at = self.monotonic(now);
        self.channel_mut(ch).removal_reply(id, removed, at);
    }
    pub fn channel_removed(&mut self, ch: AdvChannel) {
        self.channel_mut(ch).removed();
    }
    pub fn channel_wake(&self, ch: AdvChannel, now: Instant) -> Option<Instant> {
        self.channel(ch).wake(self.adv_blocked, &self.hold, &self.clock_origin, now)
    }
    pub fn duty_stop_due(&self, now: Instant) -> bool {
        matches!(self.scan, ScanPhase::Active { duty_until: Some(u), .. } if now >= u)
    }
    pub fn duty_resting(&self, now: Instant) -> bool {
        matches!(self.scan, ScanPhase::Resting { until } if now < until)
    }
    pub fn scan_backoff_active(&self, now: Instant) -> bool {
        matches!(self.scan, ScanPhase::Backoff { until } if now < until)
    }
    pub fn scan_wake(&self, now: Instant) -> Option<Instant> {
        let scan_deadline = match self.scan {
            ScanPhase::Idle => None,
            ScanPhase::Active { duty_until, .. } => duty_until,
            ScanPhase::Resting { until } | ScanPhase::Backoff { until } => Some(until),
        };
        [scan_deadline, self.hold.ends_at(now)].into_iter().flatten().filter(|at| *at > now).min()
    }
    pub fn scan_result(&mut self, accepted: bool, now: Instant) {
        self.scan = if accepted {
            ScanPhase::Active { checked_at: now, duty_until: self.scan_duty.map(|d| now + d.on) }
        } else {
            ScanPhase::Backoff { until: now + Duration::from_secs(1) }
        };
    }
    pub fn scan_stopped(&mut self, now: Instant) {
        let rest = self.want_scan && !self.pairing_paused(now);
        self.scan_transport = None;
        self.scan = if let Some(duty) = self.scan_duty.filter(|_| rest) {
            ScanPhase::Resting { until: now + duty.off }
        } else {
            ScanPhase::Backoff { until: now + Duration::from_secs(1) }
        };
    }
    pub fn scan_filter_result(
        &mut self,
        transport: Option<&'static str>,
        accepted: bool,
        now: Instant,
    ) {
        self.scan_transport = accepted.then_some(transport).flatten();
        if !accepted {
            self.scan = ScanPhase::Backoff { until: now + Duration::from_secs(1) };
        } else if matches!(self.scan, ScanPhase::Backoff { .. }) {
            self.scan = ScanPhase::Idle;
        }
    }
}

fn emit_advertisement_update(bus: &Bus, path: &str, payload: &[u8]) {
    let changed: Props = HashMap::from([("ServiceData".into(), adv_service_data(payload))]);
    if let Ok(msg) =
        dbus::Message::new_signal(path, "org.freedesktop.DBus.Properties", "PropertiesChanged")
    {
        let _ =
            bus.submit(msg.append3("org.bluez.LEAdvertisement1", changed, Vec::<String>::new()));
    }
}

fn adv_service_data(payload: &[u8]) -> Variant<Box<dyn RefArg>> {
    let uuid = crate::fleet::crypto::FLEET_SERVICE_UUID.to_string();
    Variant(Box::new(HashMap::from([(uuid, Variant(payload.to_vec()))])))
}

fn adv_props(payload: &[u8], min_ms: u32, max_ms: u32) -> Props {
    ["Type", "SecondaryChannel", "MinInterval", "MaxInterval", "ServiceData"]
        .into_iter()
        .filter_map(|n| Some((n.into(), adv_prop(n, payload, min_ms, max_ms)?)))
        .collect()
}

fn adv_prop(
    name: &str,
    payload: &[u8],
    min_ms: u32,
    max_ms: u32,
) -> Option<Variant<Box<dyn RefArg>>> {
    match name {
        "Type" => Some(Variant(Box::new("broadcast".to_string()))),
        "SecondaryChannel" => Some(Variant(Box::new("1M".to_string()))),
        "MinInterval" => Some(Variant(Box::new(min_ms))),
        "MaxInterval" => Some(Variant(Box::new(max_ms))),
        "ServiceData" => Some(adv_service_data(payload)),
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
            if let Err(err) = store_state(&path, format!("{}\n", addr.display()).as_bytes()) {
                eprintln!("fleetpodsd: could not save configured accessory: {err}");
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
    use crate::fleet::members::GroupKey;
    use crate::types::FleetId;
    use std::collections::VecDeque;

    fn test_device_key() -> DeviceKeypair {
        DeviceKeypair::from_secret([5; 32])
    }

    fn fleet() -> Fleet {
        let dev = test_device_key();
        let admin = AdminKeypair::from_secret([7; 32]);
        let id = FleetId::new([1; 16]);
        let keybox =
            AdminKeybox::wrap("secret", id, &admin, crate::fleet::envelope::KDF_PROFILE_TEST_FAST)
                .unwrap();
        let body = RosterBody {
            fleet_id: id,
            epoch: 1,
            prev_hash: [0; 32],
            issued_at: UnixMs(100),
            admin_pk: admin.public(),
            admin_keybox: keybox,
            admin_key_chain: vec![],
            members: vec![RosterMember {
                x25519_pk: dev.public(),
                address: Address::parse("02:00:00:00:00:01").unwrap(),
                label: "test-peer".into(),
            }],
        };
        let raw = seal_envelope(&body, &GroupKey::new([2; 32]), &admin).unwrap();
        Fleet::from_opened(open_envelope(raw.as_bytes(), &dev).unwrap(), VecDeque::new())
    }

    #[test]
    fn fleet_reset_requires_keyring_confirmation_and_preserves_accessory_keys() {
        let (_reports, inbox) = mpsc::channel();
        let (jobs, worker) = mpsc::channel();
        let mut daemon = Daemon::new("test-host");
        daemon.set_device_key(test_device_key());
        let saved = fleet();
        daemon.membership.apply(saved.clone(), None).unwrap();
        let mut s = Session::shell(daemon, inbox);
        s.secrets = Some(jobs);
        let acc = Address::parse("02:00:00:00:00:09").unwrap();
        let keys = AccessoryKeys { irk: [3; 16], encryption: [4; 16] };
        s.daemon.membership.accessory_keys.insert(acc, keys.clone());
        let t = thread::spawn(move || {
            let Ok(SecretJob::ResetFleet { reply: r, .. }) = worker.recv() else { panic!() };
            r.send(Err("locked".into())).unwrap();
            let Ok(SecretJob::ResetFleet { reply: r, .. }) = worker.recv() else { panic!() };
            r.send(Ok(keyring::KeyringCleared::for_test())).unwrap();
        });
        assert!(s
            .command(Command::FleetReset, Clock::new(100, 100))
            .unwrap()
            .starts_with("error:"));
        assert_eq!(s.daemon.saved_fleet(), Some(saved));
        assert!(s
            .command(Command::FleetReset, Clock::new(200, 200))
            .unwrap()
            .starts_with("Fleet reset"));
        assert!(s.daemon.saved_fleet().is_none());
        assert_eq!(s.daemon.membership.accessory_keys.get(&acc), Some(&keys));
        t.join().unwrap();
    }

    #[test]
    fn keyring_reload_backs_off_when_locked_and_stops_when_invalid() {
        let (_reports, inbox) = mpsc::channel();
        let (jobs, worker) = mpsc::channel();
        let mut daemon = Daemon::new("test-host");
        daemon.membership.mark_unavailable(false);
        let mut s = Session::shell(daemon, inbox);
        s.secrets = Some(jobs);

        // Initial poll triggers Reload immediately, then backs off 5s -> 15s -> 60s.
        s.poll(Clock::new(1_000, 1_000));
        assert!(matches!(worker.try_recv(), Ok(SecretJob::Reload)));
        s.poll(Clock::new(5_999, 5_999));
        assert!(worker.try_recv().is_err());
        s.poll(Clock::new(6_000, 6_000));
        assert!(matches!(worker.try_recv(), Ok(SecretJob::Reload)));
        s.poll(Clock::new(20_999, 20_999));
        assert!(worker.try_recv().is_err());
        s.poll(Clock::new(21_000, 21_000));
        assert!(matches!(worker.try_recv(), Ok(SecretJob::Reload)));
        s.poll(Clock::new(80_999, 80_999));
        assert!(worker.try_recv().is_err());
        s.poll(Clock::new(81_000, 81_000));
        assert!(matches!(worker.try_recv(), Ok(SecretJob::Reload)));

        // When marked invalid, poll never spams Reload at all.
        s.daemon.membership.mark_unavailable(true);
        s.poll(Clock::new(200_000, 200_000));
        assert!(worker.try_recv().is_err());
    }

    fn sec(n: u64) -> Duration {
        Duration::from_secs(n)
    }
    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }
    fn register_adv(air: &mut Air, t0: Instant, settle: bool) {
        air.request_channel(AdvChannel::Beacon, vec![1]);
        let Some(AdvertisementAction::Register(id)) =
            air.advance_channel(AdvChannel::Beacon, t0, false)
        else {
            panic!("expected Register");
        };
        if settle {
            air.note_channel_settled(AdvChannel::Beacon);
        }
        air.channel_reply(AdvChannel::Beacon, id, true, t0);
    }

    #[test]
    fn advertisement_paces_updates_cancels_unstarted_removal_and_settles_on_tx_power() {
        let mut air = Air::default();
        let t0 = air.instant(MonoMs(0));
        register_adv(&mut air, t0, true);
        assert_eq!(air.advance_channel(AdvChannel::Beacon, t0, false), None);

        air.request_channel(AdvChannel::Beacon, vec![2]);
        assert_eq!(
            air.advance_channel(AdvChannel::Beacon, t0, false),
            Some(AdvertisementAction::Update)
        );
        air.request_channel(AdvChannel::Beacon, vec![3]);
        assert_eq!(air.advance_channel(AdvChannel::Beacon, t0 + ms(500), false), None);

        air.release_channel(AdvChannel::Beacon);
        assert_eq!(air.advance_channel(AdvChannel::Beacon, t0 + ms(600), false), None);
        air.request_channel(AdvChannel::Beacon, vec![4]);
        assert_eq!(air.advance_channel(AdvChannel::Beacon, t0 + sec(2), false), None);

        air.note_channel_settled(AdvChannel::Beacon);
        assert_eq!(
            air.advance_channel(AdvChannel::Beacon, t0 + sec(2), false),
            Some(AdvertisementAction::Update)
        );
        air.release_channel(AdvChannel::Beacon);
        assert_eq!(air.advance_channel(AdvChannel::Beacon, t0 + sec(5), false), None);
        assert!(matches!(
            air.advance_channel(AdvChannel::Beacon, t0 + sec(7), false),
            Some(AdvertisementAction::Unregister(_))
        ));
    }

    #[test]
    fn scan_timing_parses_fractions_and_rejects_invalid_values() {
        for (raw, want) in
            [("3", sec(3)), ("1.5", ms(1_500)), (" 0.25 ", ms(250)), ("3600", sec(3_600))]
        {
            assert_eq!(parse_secs(raw), Some(want));
        }
        for bad in ["", "0", "-1", "-0.5", "NaN", "inf", "-inf", "3600.1", "1e300", "abc"] {
            assert_eq!(parse_secs(bad), None, "expected {bad:?} to be rejected");
        }
        for (on, off, want) in [
            (None, None, None),
            (Some("2"), Some("1"), Some(ScanDuty { on: sec(2), off: sec(1) })),
            (Some("1.5"), Some("0.5"), Some(ScanDuty { on: ms(1_500), off: ms(500) })),
            (Some("2.5"), None, Some(ScanDuty { on: ms(2_500), off: DEFAULT_SCAN_OFF })),
            (None, Some("1.5"), Some(ScanDuty { on: DEFAULT_SCAN_ON, off: ms(1_500) })),
            (Some("2"), Some("0"), None),
            (Some("-1"), Some("1"), None),
            (Some("NaN"), None, None),
        ] {
            assert_eq!(parse_scan_duty(on, off), want);
        }
    }

    #[test]
    fn scan_duty_cycles_on_and_off_windows_and_schedules_exact_wakes() {
        let mut air = Air::default();
        let t0 = air.instant(MonoMs(0));
        air.want_scan = true;
        air.scan_duty = Some(ScanDuty { on: ms(1_500), off: ms(500) });

        air.scan_result(true, t0);
        assert!(!air.duty_stop_due(t0 + ms(1_499)));
        assert_eq!(air.scan_wake(t0), Some(t0 + ms(1_500)));
        assert!(air.duty_stop_due(t0 + ms(1_500)));

        let t_stop = t0 + ms(1_500);
        air.scan_stopped(t_stop);
        assert!(air.duty_resting(t_stop) && air.duty_resting(t_stop + ms(499)));
        assert_eq!(air.scan_wake(t_stop), Some(t_stop + ms(500)));
        assert!(!air.duty_resting(t_stop + ms(500)));

        air.set_want_scan(false);
        air.scan_stopped(t_stop);
        assert!(
            !air.duty_resting(t_stop) && !matches!(air.scan_phase(), ScanPhase::Resting { .. })
        );
    }

    #[test]
    fn external_scan_pause_yields_radio_with_ttl_and_preserves_active_pairing() {
        let mut air = Air::default();
        let t0 = air.instant(MonoMs(0));
        register_adv(&mut air, t0, false);

        air.hold.set_external(true, t0);
        assert!(air.pairing_paused(t0) && !air.hold.pairing_active(t0));
        assert!(matches!(
            air.advance_channel(AdvChannel::Beacon, t0, false),
            Some(AdvertisementAction::Unregister(_))
        ));
        assert!(air.pairing_paused(t0 + EXTERNAL_PAUSE - sec(1)));
        assert!(!air.pairing_paused(t0 + EXTERNAL_PAUSE));

        let dev = Address::parse("02:00:00:00:00:aa").unwrap();
        air.hold.set_external(true, t0);
        air.hold.observe_foreign(dev, true, false, t0 + sec(1));
        assert!(!air.hold.pairing_active(t0 + sec(1)));
        air.hold.set_external(false, t0 + sec(2));
        assert!(air.pairing_paused(t0 + sec(2)) && air.pairing_paused(t0 + sec(30)));
        assert!(!air.pairing_paused(t0 + sec(31)));

        air.hold.pause_pairing(t0 + sec(32));
        assert!(air.hold.pairing_active(t0 + sec(32)));
    }

    #[test]
    fn foreign_pairing_is_edge_triggered_and_shortens_pause_on_bond() {
        let mut air = Air::default();
        let t0 = air.instant(MonoMs(0));
        let dev = Address::parse("02:00:00:00:00:bb").unwrap();

        air.hold.observe_foreign(dev, true, false, t0);
        assert!(air.pairing_paused(t0 + sec(29)));
        air.hold.observe_foreign(dev, true, false, t0 + sec(20));
        assert!(!air.pairing_paused(t0 + sec(30)));

        air.hold.observe_foreign(dev, false, false, t0 + sec(31));
        assert!(air.pairing_paused(t0 + sec(40)) && !air.pairing_paused(t0 + sec(41)));

        air.hold.pause_pairing(t0 + sec(40));
        air.hold.observe_foreign(dev, true, false, t0 + sec(42));
        air.hold.observe_foreign(dev, true, true, t0 + sec(45));
        assert!(air.pairing_paused(t0 + sec(49)) && !air.pairing_paused(t0 + sec(50)));
    }

    #[test]
    fn preexisting_unbonded_foreign_device_does_not_black_out_radio_on_startup_or_disconnect() {
        let mut air = Air::default();
        let t0 = air.instant(MonoMs(0));
        let mesh = Address::parse("70:3E:97:8E:42:AF").unwrap();

        // Already connected & unbonded in initial BlueZ inventory: must never pause fleet radio.
        air.hold.seed_foreign(mesh);
        air.hold.observe_foreign(mesh, true, false, t0);
        assert!(!air.pairing_paused(t0));
        assert!(!air.pairing_paused(t0 + sec(1)));

        // Disconnecting and reconnecting as an unbonded background peripheral must not pause.
        air.hold.observe_foreign(mesh, false, false, t0 + sec(5));
        assert!(!air.pairing_paused(t0 + sec(5)));
        air.hold.observe_foreign(mesh, true, false, t0 + sec(10));
        assert!(!air.pairing_paused(t0 + sec(10)));

        // A genuinely new unbonded device connecting at runtime still gets the pairing hold.
        let new_dev = Address::parse("02:00:00:00:00:cc").unwrap();
        air.hold.observe_foreign(new_dev, true, false, t0 + sec(15));
        assert!(air.pairing_paused(t0 + sec(15)));
    }

    #[test]
    fn privacy_adv_block_prevents_registration_and_retires_active_advertisement() {
        let mut air = Air::default();
        let t0 = air.instant(MonoMs(0));
        air.adv_blocked = true;
        air.request_channel(AdvChannel::Beacon, vec![1]);
        assert!(air.advance_channel(AdvChannel::Beacon, t0, false).is_none());
        assert!(air.channel_wake(AdvChannel::Beacon, t0).is_none());

        air.adv_blocked = false;
        register_adv(&mut air, t0, false);
        air.adv_blocked = true;
        assert!(matches!(
            air.advance_channel(AdvChannel::Beacon, t0, false),
            Some(AdvertisementAction::Unregister(_))
        ));
    }

    #[test]
    fn dead_secret_worker_reports_failure_instead_of_stalling_pending_writes() {
        let (reports_tx, inbox) = mpsc::channel();
        let (jobs_tx, jobs_rx) = mpsc::channel();
        drop(jobs_rx); // simulate terminated keyring worker thread
        let mut s = Session::shell(Daemon::new("test-host"), inbox);
        s.secrets = Some(jobs_tx);
        s.reports_tx = Some(reports_tx);

        let rev_id = WriteId(11);
        let admin = AdminKeypair::from_secret([7; 32]);
        let dev = DeviceKeypair::from_secret([3; 32]);
        let addr = Address::parse("10:00:00:00:00:01").unwrap();
        let entry = keyring::StoredRevocation {
            fleet_id: FleetId::new([1; 16]),
            device_pk: dev.public(),
            address: addr,
            notice: RevocationNotice::sign(
                FleetId::new([1; 16]),
                3,
                addr,
                dev.public(),
                &admin,
                vec![],
            ),
        };
        s.secret(SecretJob::PersistRevocation { id: rev_id, entry: Box::new(entry) });
        assert!(matches!(
            s.reports.try_recv(),
            Ok(Input::RevocationPersisted { id, ok: false }) if id == rev_id
        ));

        // Shut down any respawned worker before checking the next dead-channel submission.
        s.secrets = None;
        let (jobs_tx2, jobs_rx2) = mpsc::channel();
        drop(jobs_rx2);
        s.secrets = Some(jobs_tx2);
        let clear_id = WriteId(12);
        s.secret(SecretJob::ClearAdminKeyAsync(clear_id));
        assert!(matches!(
            s.reports.try_recv(),
            Ok(Input::AdminKeyCleared { id, ok: false }) if id == clear_id
        ));

        s.secrets = None;
        let (jobs_tx3, jobs_rx3) = mpsc::channel();
        drop(jobs_rx3);
        s.secrets = Some(jobs_tx3);
        let v1_id = WriteId(13);
        s.secret(SecretJob::ClearLegacyV1Async(v1_id));
        assert!(matches!(
            s.reports.try_recv(),
            Ok(Input::LegacyV1Cleared { id, ok: false }) if id == v1_id
        ));
    }

    #[test]
    fn unlock_admin_rejection_after_fleet_change_clears_persisted_admin_and_returns_error() {
        let (_reports, inbox) = mpsc::channel();
        let (jobs, worker) = mpsc::channel();
        let mut daemon = Daemon::new("test-host");
        let dev = test_device_key();
        let addr = Address::parse("02:00:00:00:00:01").unwrap();
        daemon.set_device_key(dev);
        daemon.set_local_address(Some(addr));
        let saved = fleet();
        daemon.restore_saved_fleet(saved, None);
        daemon.confirm_roster(MonoMs(100));
        let mut s = Session::shell(daemon, inbox);
        s.secrets = Some(jobs);

        let wrong_admin = AdminSession {
            keypair: AdminKeypair::from_secret([99; 32]),
            wrap_key: crate::fleet::envelope::AdminWrapKey::from_parts(
                [9; 32],
                [8; 16],
                crate::fleet::envelope::KDF_PROFILE_TEST_FAST,
            ),
        };
        let t = thread::spawn(move || {
            let Ok(SecretJob::UnlockAdmin { reply, .. }) = worker.recv() else { panic!() };
            reply.send(Ok(wrong_admin)).unwrap();
            // After daemon rejects the mismatched unlock with stay_signed_in=true, Session must
            // immediately schedule ClearAdminKeyAsync so ADMIN_KEY_ITEM is not left behind.
            assert!(matches!(worker.recv(), Ok(SecretJob::ClearAdminKeyAsync(_))));
        });
        let reply = s
            .command(
                Command::Fleet(Ok(FleetCommand::AdminUnlock {
                    passphrase: SecretText::new("secret".into()),
                    stay_signed_in: true,
                })),
                Clock::new(100, 100),
            )
            .unwrap();
        assert!(reply.starts_with("error:"), "unexpected reply: {reply}");
        assert!(!s.daemon.admin_unlocked());
        t.join().unwrap();
    }

    #[test]
    fn shutdown_joins_secret_thread_before_returning() {
        let (_reports, inbox) = mpsc::channel();
        let (jobs, worker) = mpsc::channel();
        let joined = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = joined.clone();
        let handle = thread::spawn(move || {
            assert!(matches!(worker.recv(), Ok(SecretJob::Stop)));
            flag.store(true, Ordering::SeqCst);
        });
        let mut s = Session::shell(Daemon::new("test-host"), inbox);
        s.secrets = Some(jobs);
        s.secret_thread = Some(handle);
        s.shutdown();
        assert!(joined.load(Ordering::SeqCst));
    }

    #[test]
    fn multi_channel_air_keeps_beacon_control_and_setup_independent() {
        let mut air = Air::default();
        let t0 = Instant::now();

        // Register Beacon on primary path.
        air.request_channel(AdvChannel::Beacon, vec![11, 1, 2, 3]);
        let reg_b = air.advance_channel(AdvChannel::Beacon, t0, false);
        let Some(AdvertisementAction::Register(id_b)) = reg_b else {
            panic!("expected beacon register")
        };
        air.channel_reply(AdvChannel::Beacon, id_b, true, t0);
        assert_eq!(air.channel_payload(AdvChannel::Beacon), &[11, 1, 2, 3]);

        // Even while Beacon is in its update settle window, Control registers and updates
        // independently on its own D-Bus path without touching Beacon!
        air.request_channel(AdvChannel::Beacon, vec![11, 4, 5, 6]);
        assert_eq!(
            air.advance_channel(AdvChannel::Beacon, t0, false),
            Some(AdvertisementAction::Update)
        );

        air.request_channel(AdvChannel::Control, vec![8, 9, 9]);
        let reg_c = air.advance_channel(AdvChannel::Control, t0, false);
        let Some(AdvertisementAction::Register(id_c)) = reg_c else {
            panic!("expected control register")
        };
        air.channel_reply(AdvChannel::Control, id_c, true, t0);
        assert_eq!(air.channel_payload(AdvChannel::Control), &[8, 9, 9]);
        assert_eq!(air.channel_payload(AdvChannel::Beacon), &[11, 4, 5, 6]);

        // Setup channel also registers independently.
        air.request_channel(AdvChannel::Setup, vec![5, 2, 1]);
        let reg_s = air.advance_channel(AdvChannel::Setup, t0, false);
        let Some(AdvertisementAction::Register(id_s)) = reg_s else {
            panic!("expected setup register")
        };
        air.channel_reply(AdvChannel::Setup, id_s, true, t0);

        // Releasing Control unregisters ONLY Control, leaving Beacon & Setup registered.
        air.release_channel(AdvChannel::Control);
        let unreg_c = air.advance_channel(AdvChannel::Control, t0, false);
        let Some(AdvertisementAction::Unregister(uid_c)) = unreg_c else {
            panic!("expected control unregister")
        };
        air.channel_removal_reply(AdvChannel::Control, uid_c, true, t0);
        assert!(!air.channel_registered(AdvChannel::Control));
        assert!(air.channel_registered(AdvChannel::Beacon));
        assert!(air.channel_registered(AdvChannel::Setup));
    }
}
