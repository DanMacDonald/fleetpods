use super::bluez::{self, Bus, CallResult, Device, Notice, Props};
use super::control::{Attach, ControlLink, LinkState, CONNECT_DEADLINE};
use super::keyring::{self, KeyringCleared, Load, ADMIN_KEY_ITEM, FLEET_V1_ITEM};
use super::os::{self, MonoOrigin, Wake, WakingSender, Worker};
use super::{
    pipewire::{self, Op},
    players,
};
use crate::audio::mic::{MicConsumer, MicPath};
use crate::fleet::crypto::{SecretBytes, SecretText};
use crate::fleet::envelope::{AdminKeybox, AdminKeypair, AdminSession, KDF_PROFILE_ARGON2ID_V1};
use crate::fleet::members::{AccessoryKeys, Fleet, GroupKey, RotationPlan};
use crate::panel::ipc::{Command, FleetCommand};
use crate::pods::lifecycle::{Profiles, RequestId};
use crate::retry::{Delay, Limit, Policy, Requests, State as TaskState, Task};
use crate::step::{BluetoothConfig, Effect, Input, KeyringCleanup, TransportReply, WriteId};
use crate::types::{Address, Clock, FleetId, Generation, MonoMs};
use crate::Daemon;
use dbus::arg::{RefArg, Variant};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::Ordering,
    mpsc::{self, Receiver, Sender},
    Arc,
};
use std::{
    fs,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
const SCAN_CHECK: Duration = Duration::from_secs(30);
const EXTERNAL_PAUSE: Duration = Duration::from_secs(120);
const DEFAULT_SCAN_ON: Duration = Duration::from_secs(10);
const DEFAULT_SCAN_OFF: Duration = Duration::from_secs(30);
const fn retry_policy(delay: Delay, limit: Limit) -> Policy {
    Policy { delay, limit, request_timeout_ms: None, confirmation_timeout_ms: None }
}
const KEYRING_RETRY_POLICY: Policy =
    retry_policy(Delay::Staged(&[5_000, 15_000, 60_000]), Limit::UntilCancelled);
const ADVERTISEMENT_POLICY: Policy =
    retry_policy(Delay::Staged(&[1_000, 2_000, 5_000, 10_000]), Limit::Attempts(5));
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
    const SPECS: [(&'static str, u32, u32); 3] = [
        ("/org/fleetpods/advertisement", 100, 150),
        ("/org/fleetpods/advertisement/control", 60, 100),
        ("/org/fleetpods/advertisement/setup", 250, 400),
    ];
    fn spec(self) -> (&'static str, u32, u32) {
        Self::SPECS[self as usize]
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
enum SecretJob {
    ResetFleet {
        revocation: Option<Box<keyring::StoredRevocation>>,
        reply: Sender<Result<KeyringCleared, String>>,
    },
    UnlockAdmin {
        fleet_id: FleetId,
        admin_pk: [u8; 32],
        keybox: AdminKeybox,
        passphrase: SecretText,
        stay_signed_in: bool,
        reply: Sender<Result<AdminSession, String>>,
    },
    Run(Box<dyn FnOnce() + Send>),
    DeleteKeyringItem {
        id: WriteId,
        item: KeyringCleanup,
    },
    PersistRevocation {
        id: WriteId,
        entry: Box<keyring::StoredRevocation>,
    },
    WriteKeyring {
        id: WriteId,
        fleet: Box<Fleet>,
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
    reports_tx: Option<WakingSender<Input>>,
    reports_wake: Option<Wake>,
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
        let (mic_path, mic) =
            (Arc::clone(&daemon.mic_path), daemon.mic_ring.consumer.take().map(MicSlot::Parked));
        Self {
            daemon,
            radio: None,
            reports,
            reports_tx: None,
            reports_wake: None,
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
        let (tx, rx, wake) = os::waking_channel();
        let (cfg, r_tx) = (configured_accessory(), tx.clone());
        let radio = Worker::spawn("fleetpods-bluez", move |j, w| worker(j, r_tx, cfg, w));
        let (audio, players, (secrets, secret_thread)) =
            (pipewire::spawn(tx.clone()), players::spawn(tx.clone()), spawn_secrets(tx.clone()));
        let mut daemon = Daemon::new(name);
        daemon.apple_labels = crate::devices::load();
        daemon.membership.mark_unavailable(false);
        match keyring::load() {
            Ok((load, revs)) => {
                daemon.keyring_loaded(load, load_accessory_keys(), revs);
                daemon.effects.queued.clear();
            }
            Err(err) => {
                eprintln!("fleetpodsd: keyring unavailable; retrying: {err}");
                daemon
                    .membership
                    .accessory_keys
                    .extend(load_accessory_keys().into_iter().flatten());
            }
        }
        let mut s = Self::shell(daemon, rx);
        (s.radio, s.reports_tx, s.reports_wake, s.audio, s.players, s.secrets, s.secret_thread) =
            (radio, Some(tx), wake, audio, players, secrets, secret_thread);
        s
    }
    pub fn use_roster_file(&mut self, path: &Path) {
        self.watermark = Some(path.to_path_buf());
        let load = |p: &Path, label: &str, apply: &mut dyn FnMut(&[u8]) -> bool| match fs::read(p) {
            Ok(b) if !apply(&b) => {
                eprintln!("fleetpodsd: ignoring malformed {label} file {}", p.display())
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => eprintln!("fleetpodsd: could not read {}: {e}", p.display()),
        };
        load(path, "watermark", &mut |b| self.daemon.import_roster_watermark(b));
        load(&path.with_file_name("activity.preference"), "activity", &mut |b| {
            self.daemon.restore_activity_preference(b)
        });
    }
    fn step_and_perform(&mut self, input: Input, now: Clock) -> Option<String> {
        let out = self.daemon.step(input, now);
        self.perform(&out.effects, now.mono);
        out.reply
    }
    pub fn command(&mut self, command: Command, now: Clock) -> Option<String> {
        self.daemon.expire_fleet(now.mono);
        let done = |r: Result<String, String>| Some(r.unwrap_or_else(|e| e));
        let passthrough = match command {
            Command::ScanPause | Command::ScanResume => {
                self.radio(Job::ScanPause(matches!(command, Command::ScanPause)));
                return Some("ok\n".into());
            }
            Command::FleetReset => return done(self.reset_fleet(now)),
            Command::Fleet(Ok(fc)) => match fc {
                FleetCommand::Create { address, name, passphrase, stay_signed_in } => {
                    return done(self.create_fleet(
                        address,
                        &name,
                        passphrase,
                        stay_signed_in,
                        now,
                    ));
                }
                FleetCommand::AdminUnlock { passphrase, stay_signed_in } => {
                    return done(self.unlock_admin(passphrase, stay_signed_in, now));
                }
                FleetCommand::AdminLock => {
                    return done(
                        self.run_secret_rpc(
                            now,
                            false,
                            || keyring::delete_item(ADMIN_KEY_ITEM),
                            "could not clear saved admin sign-in",
                            "admin sign-out failed",
                        )
                        .map(|(_, after)| {
                            self.daemon.on_admin_locked();
                            self.step_and_perform(Input::Tick, after);
                            "ok\n".into()
                        }),
                    );
                }
                FleetCommand::Remove { address, passphrase, new_passphrase } => {
                    return done(self.rotate_fleet(Some(address), passphrase, new_passphrase, now));
                }
                FleetCommand::ChangePassphrase { passphrase, new_passphrase } => {
                    return done(self.rotate_fleet(
                        None,
                        Some(passphrase),
                        Some(new_passphrase),
                        now,
                    ));
                }
                FleetCommand::LeaveInvitation { id } => {
                    return done(self.daemon.take_invitation(id).map_err(Into::into).and_then(
                        |save| {
                            let res = self.reset_fleet(now);
                            self.daemon.enrollment = save;
                            res.map(|_| "ok\n".into())
                        },
                    ));
                }
                FleetCommand::Join { address, name, leave: true } => {
                    if let Err(e) = self
                        .daemon
                        .check_rejoin(address)
                        .map_err(String::from)
                        .and_then(|()| self.reset_fleet(now).map(|_| ()))
                    {
                        return Some(e);
                    }
                    Command::Fleet(Ok(FleetCommand::Join { address, name, leave: false }))
                }
                other => Command::Fleet(Ok(other)),
            },
            other => other,
        };
        let reply = self.step_and_perform(Input::Command(passthrough), now);
        self.observe_microphone(now);
        reply
    }
    fn timed_secret_rpc<T>(
        &mut self,
        now: Clock,
        note_fail: bool,
        make: impl FnOnce(Sender<Result<T, String>>) -> SecretJob,
        action: &str,
        fail: &str,
    ) -> Result<(T, Clock), String> {
        let (started, (reply, done)) = (os::boot_us(), mpsc::channel());
        let unavail = || format!("error: keyring worker unavailable; {action}\n");
        let res = self
            .secrets
            .as_ref()
            .ok_or_else(unavail)
            .and_then(|tx| tx.send(make(reply)).map_err(|_| unavail()))
            .and_then(|()| match done.recv() {
                Ok(Ok(v)) => Ok(v),
                Ok(Err(e)) => Err(format!("error: {fail}: {e}\n")),
                Err(_) => Err(format!("error: keyring worker stopped during {fail}\n")),
            });
        let ms = os::boot_us().saturating_sub(started).max(0) as u64 / 1_000;
        let after = Clock::new(now.mono.0.saturating_add(ms), now.unix.0.saturating_add(ms));
        match res {
            Ok(v) => {
                self.daemon.expire_fleet(after.mono);
                Ok((v, after))
            }
            Err(e) => {
                if note_fail {
                    self.daemon.note_admin_fail(after);
                }
                Err(e)
            }
        }
    }
    fn run_secret_rpc<T: Send + 'static>(
        &mut self,
        now: Clock,
        note_fail: bool,
        work: impl FnOnce() -> Result<T, String> + Send + 'static,
        action: &str,
        fail: &str,
    ) -> Result<(T, Clock), String> {
        let mk = |r: Sender<Result<T, String>>| {
            SecretJob::Run(Box::new(move || {
                let _ = r.send(work());
            }))
        };
        self.timed_secret_rpc(now, note_fail, mk, action, fail)
    }
    fn reset_fleet(&mut self, now: Clock) -> Result<String, String> {
        let rev = self.daemon.pending_revocation_entry().map(Box::new);
        let (cleared, after) = self.timed_secret_rpc(
            now,
            false,
            |reply| SecretJob::ResetFleet { revocation: rev, reply },
            "fleet was not reset",
            "fleet reset failed",
        )?;
        self.daemon.reset_fleet(cleared);
        self.keyring_retry.reset();
        self.radio(Job::ReleaseAllAir);
        self.drain_prior_keyring_reports(after);
        self.step_and_perform(Input::Tick, after);
        Ok("Fleet reset on this machine. AirPods pairing preserved.\n".into())
    }
    fn create_fleet(
        &mut self,
        addr: Address,
        name: &str,
        pw: SecretText,
        stay: bool,
        now: Clock,
    ) -> Result<String, String> {
        self.daemon.check_create_fleet(addr, name, &pw).map_err(|e| format!("error: {e}\n"))?;
        let ((id, admin, kb), after) = self.run_secret_rpc(
            now,
            false,
            move || {
                let id = FleetId::new(os::random_array().ok_or("OS randomness unavailable")?);
                let admin = AdminKeypair::generate();
                let (kb, wrap_key) =
                    AdminKeybox::wrap_session(&pw, id, &admin, KDF_PROFILE_ARGON2ID_V1)
                        .map_err(|e| e.message().to_string())?;
                Ok((id, AdminSession { keypair: admin, wrap_key }, kb))
            },
            "fleet was not started",
            "fleet setup failed",
        )?;
        ret!(
            !self.daemon.begin_create_fleet(addr, name, id, admin, kb, stay, after),
            Err("error: fleet request could not be completed\n".into())
        );
        self.step_and_perform(Input::Tick, after);
        Ok("ok\n".into())
    }
    fn unlock_admin(&mut self, pw: SecretText, stay: bool, now: Clock) -> Result<String, String> {
        let (fleet_id, admin_pk, keybox) =
            self.daemon.admin_unlock_target(now).map_err(|e| format!("error: {e}\n"))?;
        let mk = |reply| SecretJob::UnlockAdmin {
            fleet_id,
            admin_pk,
            keybox,
            passphrase: pw,
            stay_signed_in: stay,
            reply,
        };
        let (admin, after) =
            self.timed_secret_rpc(now, true, mk, "admin sign-in failed", "admin sign-in failed")?;
        let ok = self.daemon.on_admin_unlocked(admin, stay, after);
        if !ok && stay {
            self.daemon.schedule_cleanup(KeyringCleanup::AdminKey);
        }
        self.step_and_perform(Input::Tick, after);
        if ok {
            Ok("ok\n".into())
        } else {
            Err("error: admin sign-in could not be applied because fleet state changed; retry\n"
                .into())
        }
    }
    fn rotate_fleet(
        &mut self,
        rm: Option<Address>,
        pw: Option<SecretText>,
        npw: Option<SecretText>,
        now: Clock,
    ) -> Result<String, String> {
        let t = self
            .daemon
            .rotation_target(rm, pw.is_some(), npw.as_deref(), now)
            .map_err(|e| format!("error: {e}\n"))?;
        let was_unlocked = t.unlocked_admin.is_some();
        let ((next, admin, persisted, clear, rev, stored), after) = self.run_secret_rpc(
            now,
            true,
            move || {
                let fresh_key =
                    GroupKey::new(os::random_array().ok_or("OS randomness unavailable")?);
                let (next_fleet, next_s, rev) = t.fleet.rotate(RotationPlan {
                    device_key: &t.device_key,
                    unlocked_admin: t.unlocked_admin,
                    remove: rm,
                    passphrase: pw.as_deref(),
                    new_passphrase: npw.as_deref(),
                    kdf_profile: KDF_PROFILE_ARGON2ID_V1,
                    fresh_key,
                    now_unix: now.unix,
                    prune_chain: t.prune_chain,
                    prune_revocation_chain: t.prune_revocation_chain,
                    sign_revocation: true,
                })?;
                let stored = keyring::store(&next_fleet)?;
                let persisted = t.persist_admin
                    && log_ok(
                        keyring::store_secret(ADMIN_KEY_ITEM, &next_s.encode()),
                        "store rotated admin session",
                    );
                let clear = !persisted && keyring::delete_item(ADMIN_KEY_ITEM).is_err();
                Ok((next_fleet, next_s, persisted, clear, rev, stored))
            },
            "fleet was not updated",
            "fleet update failed",
        )?;
        let applied = self.daemon.apply_rotated(
            next,
            was_unlocked.then_some(admin),
            persisted,
            clear,
            stored,
            rm.map(|p| (p, rev)),
            after,
        );
        self.drain_prior_keyring_reports(after);
        self.step_and_perform(Input::Tick, after);
        if !applied {
            Err("error: fleet update could not be applied because fleet state changed\n".into())
        } else if let Some(a) = rm {
            Ok(format!(
                "Removed {} from the fleet and rotated fleet keys. AirPods pairing preserved.\n",
                a.display()
            ))
        } else {
            Ok("Updated fleet passphrase and rotated fleet keys.\n".into())
        }
    }
    fn drain_prior_keyring_reports(&mut self, now: Clock) {
        for input in self.reports.try_iter().collect::<Vec<_>>() {
            match input {
                Input::KeyringWriteResult { .. } => {}
                Input::KeyringLoaded { keys, revocations, .. } => {
                    self.daemon.restore_revocations(revocations);
                    if let Some(k) =
                        keys.filter(|_| self.daemon.membership.accessory_keys.is_empty())
                    {
                        self.daemon.membership.accessory_keys.extend(k);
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
        if let Some(w) = &self.reports_wake {
            w.drain();
        }
        while let Ok(input) = self.reports.try_recv() {
            self.step_and_perform(input, now);
        }
        if self.retry_watermark.take_if(|at| now.mono >= *at).is_some() {
            self.daemon.roster_dirty = true;
        }
        if self.retry_activity.take_if(|at| now.mono >= *at).is_some() {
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
        if let Some(t) = self.secret_thread.take() {
            let _ = t.join();
        }
        if let Some(entry) = self.daemon.pending_revocation_entry() {
            let _ = keyring::persist_revocation(entry);
            let _ = keyring::clear_fleet();
        }
    }
    fn store_roster_file(&mut self, file: Option<&str>, bytes: &[u8], now: MonoMs) {
        let Some(p) = &self.watermark else { return };
        let target = file.map(|n| p.with_file_name(n));
        let path = target.as_deref().unwrap_or(p);
        let next = os::write_private_atomic(path, bytes, "tmp", true).err().map(|e| {
            eprintln!("fleetpodsd: could not save {}: {e}", path.display());
            now.saturating_add(5_000)
        });
        *(if file.is_some() { &mut self.retry_activity } else { &mut self.retry_watermark }) = next;
    }
    fn perform(&mut self, effects: &[Effect], now: MonoMs) {
        let mut ops = Vec::new();
        for effect in effects {
            let op = match effect {
                Effect::MuteStreams(s) => {
                    ops.extend(s.iter().copied().map(Op::Mute));
                    continue;
                }
                Effect::MoveStreams(m) => {
                    ops.extend(
                        m.streams.iter().map(|&stream| Op::Move { sink: m.sink.clone(), stream }),
                    );
                    continue;
                }
                Effect::Restore(s) => {
                    ops.extend(s.iter().cloned().map(Op::Restore));
                    continue;
                }
                Effect::SetDefaultSink { name } => Some(Op::Default(name.clone())),
                Effect::StartOutput { id, name } => {
                    Some(Op::StartOutput { id: *id, name: name.clone() })
                }
                Effect::RecheckAudio => Some(Op::RecheckAudio),
                Effect::SelectProfile { id, card, profile } => {
                    Some(Op::Profile { id: *id, card: card.clone(), name: profile.clone() })
                }
                Effect::SuspendOutput { name } => Some(Op::Suspend(name.clone())),
                Effect::RestartOutput { id, card: Some((c, p)), .. } if self.audio.is_some() => {
                    Some(Op::Refresh { card: c.clone(), name: p.clone(), restart: *id })
                }
                _ => None,
            };
            if let Some(op) = op {
                ops.push(op);
                continue;
            }
            self.flush_audio(&mut ops);
            let air = |ch, b: Option<&Vec<u8>>| Job::Air { channel: ch, bytes: b.cloned() };
            let job = match effect {
                Effect::OpenLink { generation } => Some(Job::Open { generation: *generation }),
                Effect::SelectAccessory { accessory } => {
                    store_configured_accessory(*accessory);
                    Some(Job::Select { address: *accessory })
                }
                Effect::FollowLink => Some(Job::Follow),
                Effect::WriteControl { accessory, bytes, .. } => {
                    Some(Job::Write { address: *accessory, bytes: bytes.clone() })
                }
                Effect::ConnectTransport { accessory, id }
                | Effect::ConnectHandsfree { accessory, id } => Some(Job::ConnectProfile {
                    address: *accessory,
                    id: *id,
                    handsfree: matches!(effect, Effect::ConnectHandsfree { .. }),
                }),
                Effect::RestartOutput { id, accessory, .. } => {
                    Some(Job::RestartOutput { id: *id, address: *accessory })
                }
                Effect::Disconnect { accessory } => Some(Job::Disconnect { address: *accessory }),
                Effect::RemoveDevice { accessory } => Some(Job::Remove { address: *accessory }),
                Effect::Advertise(b) => Some(air(AdvChannel::Beacon, Some(b))),
                Effect::AdvertiseControl(b) => Some(air(AdvChannel::Control, Some(b))),
                Effect::ReleaseControl => Some(air(AdvChannel::Control, None)),
                Effect::AdvertiseSetup(b) => Some(air(AdvChannel::Setup, Some(b))),
                Effect::ReleaseSetup => Some(air(AdvChannel::Setup, None)),
                Effect::ReleaseAir => Some(Job::ReleaseAllAir),
                Effect::Listen => Some(Job::Scan(true)),
                Effect::StopListen => Some(Job::Scan(false)),
                Effect::PauseForPairing => Some(Job::PairingPause),
                _ => None,
            };
            if let Some(j) = job {
                self.radio(j);
                continue;
            }
            match effect {
                Effect::ShowMicrophone { address, rate, description } => {
                    self.park_microphone();
                    if let Some(MicSlot::Parked(c)) = self.mic.take() {
                        let r = super::micsource::Running::start(
                            Arc::clone(&self.mic_path),
                            c,
                            *address,
                            *rate,
                            description.clone(),
                        );
                        self.mic = Some(r.map_or_else(MicSlot::Parked, MicSlot::Running));
                    }
                    ops.push(Op::DefaultSource(crate::audio::mic::SOURCE_NAME.into()));
                }
                Effect::HideMicrophone => {
                    self.park_microphone();
                    ops.push(Op::CancelDefaultSource);
                }
                Effect::PausePlayers(n) | Effect::ResumePlayers(n) => {
                    if let (Some(p), false) = (&self.players, n.is_empty()) {
                        let m = if matches!(effect, Effect::PausePlayers(_)) {
                            "Pause"
                        } else {
                            "Play"
                        };
                        p.send((m, n.clone()));
                    }
                }
                Effect::WriteSecret { name, bytes } => {
                    self.secret(SecretJob::Item { name: name.clone(), bytes: bytes.clone() });
                }
                Effect::WriteKeyring { id, fleet, admin } => self.secret(SecretJob::WriteKeyring {
                    id: *id,
                    fleet: fleet.clone(),
                    admin: admin.as_deref().cloned(),
                }),
                Effect::DeleteKeyringItem { id, item } => {
                    self.secret(SecretJob::DeleteKeyringItem { id: *id, item: *item });
                }
                Effect::PersistRevocation { id, entry } => {
                    self.secret(SecretJob::PersistRevocation { id: *id, entry: entry.clone() });
                }
                Effect::StoreWatermark(b) => self.store_roster_file(None, b, now),
                Effect::StoreActivity(b) => {
                    self.store_roster_file(Some("activity.preference"), b, now)
                }
                Effect::StoreDevices(labels) => {
                    log_ok(crate::devices::store(labels), "save device names");
                }
                _ => {}
            }
        }
        self.flush_audio(&mut ops);
    }
    fn park_microphone(&mut self) {
        self.mic = match self.mic.take() {
            Some(MicSlot::Running(r)) => r.stop().map(MicSlot::Parked),
            other => other,
        };
        for f in [&self.mic_path.streaming, &self.mic_path.muted, &self.mic_path.format_ok] {
            f.store(false, Ordering::Relaxed);
        }
        self.mic_picture = Some((false, false));
    }
    fn flush_audio(&mut self, ops: &mut Vec<Op>) {
        ret!(ops.is_empty());
        match &self.audio {
            Some(a) => a.send(std::mem::take(ops)),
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
                Err(mpsc::SendError(j)) => j,
            },
            None => job,
        };
        self.secrets = None;
        if let Some(t) = self.secret_thread.take() {
            let _ = t.join();
        }
        if let Some(tx) = &self.reports_tx {
            (self.secrets, self.secret_thread) = spawn_secrets(tx.clone());
        }
        let report = match failed {
            SecretJob::WriteKeyring { id, .. } => Some(Input::KeyringWriteResult {
                id,
                ok: false,
                admin_persisted: false,
                clear_legacy_v1: false,
            }),
            SecretJob::PersistRevocation { id, .. } => {
                Some(Input::RevocationPersisted { id, ok: false })
            }
            SecretJob::DeleteKeyringItem { id, item } => {
                Some(Input::KeyringItemDeleted { id, item, ok: false })
            }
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
fn log_ok<T, E: std::fmt::Display>(res: Result<T, E>, action: &str) -> bool {
    res.inspect_err(|e| eprintln!("fleetpodsd: could not {action}: {e}")).is_ok()
}
fn load_accessory_keys() -> Option<BTreeMap<Address, AccessoryKeys>> {
    match keyring::load_secret(keyring::KEYS_ITEM) {
        Ok(Some(b)) => match keyring::decode_keys(&b) {
            Some(m) if !m.is_empty() => Some(m),
            Some(_) => None,
            None => {
                eprintln!("fleetpodsd: ignoring malformed accessory keys keyring item");
                None
            }
        },
        Ok(None) => {
            let (addr, irk, enc) = (
                configured_accessory()?,
                keyring::load_secret(keyring::IRK_ITEM).ok().flatten()?,
                keyring::load_secret(keyring::ENC_ITEM).ok().flatten()?,
            );
            Some(BTreeMap::from([(
                addr,
                AccessoryKeys {
                    irk: irk.as_bytes().try_into().ok()?,
                    encryption: enc.as_bytes().try_into().ok()?,
                },
            )]))
        }
        Err(_) => None,
    }
}
fn handle_secret_job(job: SecretJob, reports: &WakingSender<Input>) -> bool {
    match job {
        SecretJob::Stop => return false,
        SecretJob::Run(f) => f(),
        SecretJob::ResetFleet { revocation, reply } => {
            if let Some(e) = revocation {
                log_ok(
                    keyring::persist_revocation(*e),
                    "persist pending revocation during fleet reset",
                );
            }
            let _ = reply.send(keyring::clear_fleet());
        }
        SecretJob::UnlockAdmin {
            fleet_id,
            admin_pk,
            keybox,
            passphrase,
            stay_signed_in,
            reply,
        } => {
            let res = keybox
                .unwrap_session(&passphrase, fleet_id, admin_pk)
                .map_err(|e| e.message().to_string())
                .and_then(|(keypair, wrap_key)| {
                    let s = AdminSession { keypair, wrap_key };
                    if stay_signed_in {
                        keyring::store_secret(ADMIN_KEY_ITEM, &s.encode())?;
                    } else {
                        keyring::delete_item(ADMIN_KEY_ITEM)?;
                    }
                    Ok(s)
                });
            let _ = reply.send(res);
        }
        SecretJob::DeleteKeyringItem { id, item } => {
            let k = match item {
                KeyringCleanup::AdminKey => ADMIN_KEY_ITEM,
                KeyringCleanup::LegacyV1 => FLEET_V1_ITEM,
            };
            let ok = log_ok(keyring::delete_item(k), &format!("clear {}", item.label()));
            let _ = reports.send(Input::KeyringItemDeleted { id, item, ok });
        }
        SecretJob::PersistRevocation { id, entry } => {
            let ok = log_ok(keyring::persist_revocation(*entry), "persist fleet revocation")
                & log_ok(keyring::clear_fleet(), "clear revoked fleet keyring item yet");
            let _ = reports.send(Input::RevocationPersisted { id, ok });
        }
        SecretJob::WriteKeyring { id, fleet, admin } => {
            let (ok, admin_persisted, clear_legacy_v1) = match keyring::store(&fleet) {
                Ok(stored) => (
                    true,
                    admin.as_ref().is_some_and(|s| {
                        log_ok(
                            keyring::store_secret(ADMIN_KEY_ITEM, &s.encode()),
                            "store fleet admin key",
                        )
                    }),
                    stored,
                ),
                Err(e) => {
                    eprintln!("fleetpodsd: could not store the fleet: {e}");
                    (false, false, false)
                }
            };
            let _ = reports.send(Input::KeyringWriteResult {
                id,
                ok,
                admin_persisted,
                clear_legacy_v1,
            });
        }
        SecretJob::Item { name, bytes } => {
            if log_ok(keyring::store_secret(&name, &bytes), &format!("store {name}"))
                && name == keyring::KEYS_ITEM
            {
                let _ = keyring::delete_item(keyring::IRK_ITEM);
                let _ = keyring::delete_item(keyring::ENC_ITEM);
            }
        }
        SecretJob::Reload => {
            let Ok((load, revocations)) = keyring::load() else { return true };
            if !matches!(load, Load::Locked) {
                let keys = (!matches!(load, Load::Invalid(_))).then(load_accessory_keys).flatten();
                let _ = reports.send(Input::KeyringLoaded { load, keys, revocations });
            }
        }
    }
    true
}
fn spawn_secrets(
    reports: WakingSender<Input>,
) -> (Option<Sender<SecretJob>>, Option<JoinHandle<()>>) {
    let (tx, rx) = mpsc::channel();
    let t = thread::Builder::new()
        .name("fleetpods-keyring".into())
        .spawn(move || {
            while let Ok(job) = rx.recv() {
                if !handle_secret_job(job, &reports) {
                    break;
                }
            }
        })
        .ok();
    (t.is_some().then_some(tx), t)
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
enum CallOutcome {
    Reply(CallResult),
    TimedOut,
    Aborted,
}
fn open_system_bus(
    jobs: &Receiver<Option<Job>>,
    wake: &Wake,
    mut on_job: impl FnMut(Job),
) -> Option<Bus> {
    let mut logged = false;
    let mut delay_ms = 1_000u64;
    loop {
        match bluez::open_bus(dbus::channel::BusType::System).and_then(|connection| {
            let bus = Bus { connection };
            bus.listen()?;
            Ok(bus)
        }) {
            Ok(bus) => return Some(bus),
            Err(err) => {
                if !std::mem::replace(&mut logged, true) {
                    eprintln!("fleetpodsd: bluetooth bus unavailable; retrying: {err}");
                }
            }
        }
        let deadline = Instant::now() + Duration::from_millis(delay_ms);
        delay_ms = (delay_ms * 2).min(5_000);
        loop {
            loop {
                match jobs.try_recv() {
                    Ok(Some(job)) => on_job(job),
                    Ok(None) | Err(mpsc::TryRecvError::Disconnected) => return None,
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            wake.wait(rem.as_millis().clamp(1, i32::MAX as u128) as i32);
            wake.drain();
        }
    }
}
fn worker(
    jobs: Receiver<Option<Job>>,
    reports: WakingSender<Input>,
    configured: Option<Address>,
    wake: Wake,
) {
    let mut queued = Vec::new();
    let Some(bus) = open_system_bus(&jobs, &wake, |job| queued.push(job)) else {
        return;
    };
    let mut radio = Radio {
        bus,
        reports,
        configured,
        link: ActiveLink::default(),
        devices: Vec::new(),
        adapters: HashMap::new(),
        adapter: None,
        selected: None,
        calls: Vec::new(),
        bluez: BluezService::Ready,
        air: Air { scan_duty: scan_duty_from_env(), ..Air::default() },
        known_reported: HashMap::new(),
        pending_unpair: None,
    };
    if let Some(privacy_mode) = radio.refresh_bluetooth_privacy(false) {
        radio.emit(Input::BluetoothConfig(BluetoothConfig {
            privacy_mode: Some(privacy_mode),
            apple_vendor_id: None,
        }));
    }
    for job in queued {
        radio.handle_job(job);
    }
    radio.run(jobs, wake);
}

const UNPAIR_GRACE: Duration = Duration::from_secs(2);
struct Radio {
    bus: Bus,
    reports: WakingSender<Input>,
    configured: Option<Address>,
    link: ActiveLink,
    devices: Vec<Device>,
    adapters: HashMap<String, Address>,
    adapter: Option<(Address, String)>,
    selected: Option<SelectedMirror>,
    calls: Vec<PendingCall>,
    bluez: BluezService,
    air: Air,
    known_reported: HashMap<Address, (String, bool)>,
    pending_unpair: Option<(Address, Instant)>,
}
impl Radio {
    fn emit(&self, input: Input) {
        let _ = self.reports.send(input);
    }
    fn sel_addr(&self) -> Option<Address> {
        self.selected.as_ref().map(|s| s.address)
    }
    fn ad_path(&self) -> Option<&str> {
        self.adapter.as_ref().map(|(_, p)| p.as_str())
    }
    fn dev_path(&self, a: Address) -> Option<&str> {
        self.devices.iter().find(|d| d.address == a).map(|d| d.path.as_str())
    }
    fn is_foreign(&self, a: Address) -> bool {
        Some(a) != self.configured && self.sel_addr() != Some(a)
    }
    fn has_call(&self, f: impl Fn(&CallKind) -> bool) -> bool {
        self.calls.iter().any(|c| f(&c.kind))
    }
    fn has_adv_call(&self, ch: AdvChannel) -> bool {
        self.has_call(|k| matches!(k, CallKind::Advertise { channel, .. } | CallKind::Unadvertise { channel, .. } if *channel == ch))
    }
    fn profile_busy(&self, hf: bool) -> bool {
        self.has_call(|k| {
            matches!(
                k,
                CallKind::Profile { .. }
                    | CallKind::RestartDisconnect { .. }
                    | CallKind::RestartConnect { .. }
            ) || (hf && matches!(k, CallKind::Handsfree { .. }))
        })
    }
    fn scan_busy(&self) -> bool {
        self.has_call(|k| {
            matches!(
                k,
                CallKind::StartDiscovery | CallKind::StopDiscovery | CallKind::ScanFilter { .. }
            )
        })
    }
    fn run(&mut self, jobs: Receiver<Option<Job>>, wake: Wake) {
        let (mut bz_owner, mut l1_owner) =
            (self.bus.name_owner("org.bluez"), self.bus.name_owner("org.freedesktop.login1"));
        if let Ok(inv) = self.bus.inventory() {
            self.remember_inventory(inv);
            self.sync();
        }
        loop {
            let timeout = self.poll_timeout(Instant::now());
            let polled_sock = self.link.socket.identity();
            let (dbus_ready, sock_ready) = self.wait(&wake, timeout);
            let now = Instant::now();
            for c in std::mem::take(&mut self.calls) {
                if c.sent.elapsed() < Duration::from_secs(25) {
                    self.calls.push(c);
                } else {
                    self.finish_call(c.kind, CallOutcome::TimedOut, now);
                }
            }
            if matches!(self.link.socket.state, LinkState::Connecting { since, .. } if since.elapsed() >= CONNECT_DEADLINE)
            {
                self.drop_socket();
                self.emit(Input::LinkFailed { generation: self.link.generation, busy: false });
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
                    eprintln!("fleetpodsd: bluetooth bus closed; reconnecting");
                    self.reset_after_bus_loss(Instant::now());
                    let mut deferred = Vec::new();
                    let Some(bus) = open_system_bus(&jobs, &wake, |job| deferred.push(job)) else {
                        return;
                    };
                    eprintln!("fleetpodsd: bluetooth bus reconnected");
                    self.bus = bus;
                    bz_owner = self.bus.name_owner("org.bluez");
                    l1_owner = self.bus.name_owner("org.freedesktop.login1");
                    self.bluez = BluezService::Returning;
                    for job in deferred {
                        self.handle_job(job);
                    }
                    self.bluez_returned(self.bus.inventory().ok());
                    if self.air.want_scan {
                        self.ensure_scan();
                    }
                    self.service_advertisement();
                    continue;
                }
                while let Some(msg) = self.bus.pop() {
                    let iface = msg.interface().map(|v| v.to_string()).unwrap_or_default();
                    let member = msg.member().map(|v| v.to_string()).unwrap_or_default();
                    let Some(v) = bluez::VerifiedMessage::verify(
                        msg,
                        bz_owner.as_deref(),
                        l1_owner.as_deref(),
                        |ser| self.calls.iter().any(|c| c.serial == ser),
                    ) else {
                        eprintln!("fleetpodsd: ignored untrusted bus message ({iface}.{member})");
                        continue;
                    };
                    if iface == "org.freedesktop.DBus" && member == "NameOwnerChanged" {
                        if let Ok((name, _, new)) = v.message().read3::<String, String, String>() {
                            let owner = (!new.is_empty()).then_some(new);
                            if name == "org.bluez" {
                                bz_owner = owner;
                            } else if name == "org.freedesktop.login1" {
                                l1_owner = owner;
                            }
                        }
                    }
                    if !self.serve_advertisement(v.message()) {
                        if let Some(n) = bluez::interpret(v) {
                            self.on_notice(n);
                        }
                    }
                }
            }
            if sock_ready && polled_sock == self.link.socket.identity() {
                if self.link.socket.connecting() {
                    match self.link.socket.finish_connect() {
                        Ok(false) => {}
                        Ok(true) => {
                            self.announce_socket();
                            let _ = self.read_socket();
                        }
                        Err(_) => {
                            self.drop_socket();
                            self.emit(Input::LinkFailed {
                                generation: self.link.generation,
                                busy: false,
                            });
                        }
                    }
                } else {
                    let _ = self.read_socket();
                }
            }
            self.report_profiles();
            if self.bluez == BluezService::Returning {
                self.bluez_returned(self.bus.inventory().ok());
            }
            self.flush_pending_unpair(Instant::now());
            self.observe_foreign_pairing_devices(Instant::now());
            if self.air.pairable_enabled {
                self.observe_pairing(None);
            }
            if self.air.want_scan {
                self.verify_scan();
                self.ensure_scan();
            }
            self.service_advertisement();
        }
        self.link.socket.close();
    }
    fn report_profiles(&mut self) {
        let Some(sel) = &self.selected else { return };
        let address = sel.address;
        let dev = self.devices.iter().find(|d| d.address == address);
        let p = Profiles {
            accessory: address,
            connected: sel.connected == Some(true) && self.link.held == Some(address),
            services_resolved: dev.is_some_and(|d| d.connected && d.services_resolved),
            handsfree: dev.is_some_and(|d| d.handsfree),
            busy: self.profile_busy(true),
        };
        if let Some(sel) = &mut self.selected {
            if sel.reported_profiles != Some(p) {
                sel.reported_profiles = Some(p);
                self.emit(Input::BluetoothProfiles(p));
            }
        }
    }
    fn poll_timeout(&self, now: Instant) -> i32 {
        let mut t: Option<i32> = None;
        let mut cap = |ms: i32| t = Some(t.map_or(ms, |c| c.min(ms)));
        let cap_at = |at: Instant, cap: &mut dyn FnMut(i32)| {
            cap(at.saturating_duration_since(now).as_millis().clamp(1, i32::MAX as u128) as i32);
        };
        if !self.calls.is_empty()
            || self.bluez == BluezService::Returning
            || self.link.socket.connecting()
        {
            cap(1_000);
        }
        if self.air.want_scan {
            if let Some(at) = self.air.scan_wake(now) {
                cap_at(at, &mut cap);
            }
            if self.air.scanning() {
                cap(SCAN_CHECK.as_millis() as i32);
            } else if !self.air.duty_resting(now) {
                cap(1_000);
            }
        }
        if self.adapter.is_some() {
            for ch in AdvChannel::ALL {
                if !self.has_adv_call(ch) {
                    if let Some(at) = self.air.channel_wake(ch, now) {
                        cap_at(at, &mut cap);
                    }
                }
            }
        }
        if let Some((_, at)) = self.pending_unpair {
            cap_at(at, &mut cap);
        }
        t.unwrap_or(-1)
    }
    fn wait(&self, wake: &Wake, timeout_ms: i32) -> (bool, bool) {
        let mut fds = [
            libc::pollfd { fd: wake.raw(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: self.bus.fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: -1, events: 0, revents: 0 },
        ];
        let n = if let Some(fd) = self.link.socket.fd() {
            fds[2] = libc::pollfd {
                fd,
                events: if self.link.socket.connecting() { libc::POLLOUT } else { libc::POLLIN },
                revents: 0,
            };
            3
        } else {
            2
        };
        unsafe { libc::poll(fds.as_mut_ptr(), n, timeout_ms) };
        wake.drain();
        (
            fds[1].revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) != 0,
            n == 3 && fds[2].revents != 0,
        )
    }
    fn handle_job(&mut self, job: Job) {
        match job {
            Job::Open { generation } => {
                if self.link.generation != generation {
                    self.tear_down_socket(false);
                }
                (self.link.defer_attach, self.link.generation, self.link.socket_for) =
                    (false, generation, None);
                self.begin_open();
            }
            Job::Follow => {
                self.link.defer_attach = false;
                self.sync();
            }
            Job::Select { address } if self.configured != address => {
                self.configured = address;
                if self.sel_addr() != address {
                    self.tear_down_socket(false);
                    (self.selected, self.link.defer_attach) = (None, false);
                }
                self.sync();
            }
            Job::Select { .. } => {}
            Job::ConnectProfile { address, id, handsfree } => {
                let fail =
                    if id.generation != self.link.generation || self.link.held != Some(address) {
                        Some(TransportReply::Failed)
                    } else if self.profile_busy(handsfree) {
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
                if let Some(reply) = fail {
                    self.emit(if handsfree {
                        Input::HandsfreeReply { id, ok: false }
                    } else {
                        Input::TransportReply { id, reply }
                    });
                }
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
                let kind = CallKind::Disconnect { address, generation: self.link.generation };
                if self.device_call(address, "Disconnect", None, kind).is_err() {
                    self.emit(Input::LinkReleased {
                        accessory: address,
                        generation: self.link.generation,
                        ok: false,
                    });
                }
                if self.link.held == Some(address) {
                    self.drop_socket();
                }
            }
            Job::Remove { address } => {
                self.tear_down_socket(false);
                if let Some(dev) = self.dev_path(address).and_then(|p| dbus::Path::new(p).ok()) {
                    let _ = self.adapter_call(
                        "org.bluez.Adapter1",
                        "RemoveDevice",
                        |m| m.append1(dev),
                        CallKind::Remove,
                    );
                }
            }
            Job::Air { channel, bytes } => {
                let want = bytes.is_some();
                match bytes {
                    Some(b) => self.air.request_channel(channel, b),
                    None => self.air.release_channel(channel),
                }
                self.service_advertisement();
                if want {
                    self.ensure_scan();
                }
            }
            Job::ReleaseAllAir => {
                self.air.release_all();
                self.service_advertisement();
            }
            Job::Scan(want) => {
                self.air.set_want_scan(want);
                if want {
                    self.ensure_scan();
                } else {
                    self.stop_if_scanning();
                }
            }
            Job::ScanPause(paused) => {
                self.air.hold.set_external(paused, Instant::now());
                if paused {
                    self.stop_if_scanning();
                } else if self.air.want_scan {
                    self.ensure_scan();
                }
                self.service_advertisement();
            }
            Job::PairingPause => {
                self.air.hold.pause_pairing(Instant::now());
                self.stop_if_scanning();
                self.service_advertisement();
            }
            Job::Write { address, bytes } => {
                if self.link.held == Some(address) && self.link.socket.is_open() {
                    if self.link.socket.send(&bytes).is_err() {
                        self.drop_socket();
                    } else {
                        let _ = self.read_socket();
                    }
                }
            }
        }
    }
    fn begin_open(&mut self) {
        let Some(dev) = bluez::select(&self.devices, self.configured).cloned() else {
            self.emit(Input::LinkFailed { generation: self.link.generation, busy: false });
            return;
        };
        self.note_device(&dev);
        if self.link.socket.is_open() {
            self.announce_socket();
        } else if !self.link.socket.connecting() {
            if self.link.held != Some(dev.address) {
                self.link.socket.close();
                (self.link.held, self.link.socket_for) = (None, None);
            }
            match self.link.socket.attach(dev.address) {
                Ok(Attach::Up) => {
                    self.link.held = Some(dev.address);
                    self.announce_socket();
                }
                Ok(Attach::Connecting) => self.link.held = Some(dev.address),
                Err(_) => {
                    self.emit(Input::LinkFailed { generation: self.link.generation, busy: false })
                }
            }
        }
        if let Ok(up) = self.bus.connected(&dev.path) {
            if let Some(d) = self.devices.iter_mut().find(|d| d.address == dev.address) {
                d.connected = up;
            }
            if up {
                self.note_connected(true);
            }
        }
    }
    fn device_call(
        &mut self,
        addr: Address,
        m: &str,
        arg: Option<&str>,
        k: CallKind,
    ) -> Result<(), String> {
        let path = self.dev_path(addr).ok_or_else(|| format!("no device {addr}"))?.to_owned();
        let serial = self.bus.call(&path, m, arg)?;
        self.calls.push(PendingCall { serial, kind: k, sent: Instant::now() });
        Ok(())
    }
    fn adapter_call(
        &mut self,
        iface: &str,
        m: &str,
        f: impl FnOnce(dbus::Message) -> dbus::Message,
        k: CallKind,
    ) -> Result<(), String> {
        let path = self.ad_path().ok_or_else(|| "no adapter".to_string())?;
        let msg = dbus::Message::new_method_call("org.bluez", path, iface, m)
            .map_err(|e| e.to_string())?;
        let serial = self.bus.submit(f(msg))?;
        self.calls.push(PendingCall { serial, kind: k, sent: Instant::now() });
        Ok(())
    }
    fn finish_call(&mut self, kind: CallKind, outcome: CallOutcome, now: Instant) {
        let ok_or = |r: &CallResult, suf: &str| {
            matches!(r, CallResult::Done)
                || matches!(r, CallResult::Failed { name, .. } if name.ends_with(suf))
        };
        let timed_out = matches!(outcome, CallOutcome::TimedOut);
        let reply = match &outcome {
            CallOutcome::Reply(r) => Some(r),
            _ => None,
        };
        let done_or_to = reply.is_some() || timed_out;
        match kind {
            CallKind::ScanFilter { transport } if done_or_to => {
                self.air.scan_filter_result(transport, matches!(reply, Some(CallResult::Done)), now);
                if reply.is_some() && self.air.should_stop_scan(now) {
                    self.stop_if_scanning();
                }
            }
            CallKind::StartDiscovery if done_or_to => {
                let acc = reply.is_some_and(|r| ok_or(r, "InProgress"));
                self.air.scan_result(acc, now);
                if acc && self.air.should_stop_scan(now) {
                    self.stop_discovery();
                }
            }
            CallKind::StopDiscovery => {
                if reply.is_some_and(|r| {
                    ok_or(r, "NotReady")
                        || matches!(r, CallResult::Failed { name, message } if name.ends_with("Failed") && message == "No discovery started")
                }) {
                    self.air.scan_stopped(now);
                    self.set_scan_filter(None);
                }
            }
            CallKind::Advertise { channel, id } if done_or_to => {
                self.air.channel_reply(channel, id, reply.is_some_and(|r| ok_or(r, "AlreadyExists")), now);
                if timed_out {
                    self.air.retire_channel(channel);
                }
            }
            CallKind::Unadvertise { channel, id } if done_or_to => {
                self.air.channel_removal_reply(channel, id, reply.is_some_and(|r| ok_or(r, "DoesNotExist")), now);
            }
            CallKind::RestartDisconnect { id, address } => {
                let sent = reply.is_some()
                    && self
                        .device_call(address, "ConnectProfile", Some(bluez::A2DP_SINK), CallKind::RestartConnect { id })
                        .is_ok();
                if !sent {
                    self.emit(Input::OutputRestarted { id, ok: false });
                }
            }
            CallKind::RestartConnect { id } => {
                let ok = reply.is_some_and(|r| ok_or(r, "InProgress") || ok_or(r, "AlreadyConnected"));
                self.emit(Input::OutputRestarted { id, ok });
            }
            CallKind::Disconnect { address, generation } => {
                let ok = reply.is_some_and(|r| ok_or(r, "NotConnected"));
                self.emit(Input::LinkReleased { accessory: address, generation, ok });
            }
            CallKind::Profile { id } => {
                let r = match reply {
                    None if timed_out => TransportReply::TimedOut,
                    None => TransportReply::Failed,
                    Some(CallResult::Failed { name, message })
                        if name.ends_with("InProgress") || message.contains("br-connection-busy") =>
                    {
                        TransportReply::Busy
                    }
                    Some(r) if ok_or(r, "AlreadyConnected") => TransportReply::Connected,
                    Some(_) => TransportReply::Failed,
                };
                self.emit(Input::TransportReply { id, reply: r });
            }
            CallKind::Handsfree { id } => {
                self.emit(Input::HandsfreeReply { id, ok: matches!(reply, Some(CallResult::Done)) });
            }
            _ => {}
        }
    }
    fn on_notice(&mut self, notice: Notice) {
        match notice {
            Notice::Reply { serial, result } => {
                if let Some(i) = self.calls.iter().position(|c| c.serial == serial) {
                    let c = self.calls.remove(i);
                    self.finish_call(c.kind, CallOutcome::Reply(result), Instant::now());
                }
            }
            Notice::Removed(path) => {
                self.devices.retain(|d| d.path != path);
                self.sync();
            }
            Notice::AdapterRemoved(path) => {
                self.adapters.remove(&path);
                if self.adapter.as_ref().is_some_and(|(_, p)| p == &path) {
                    self.adapter = self.adapters.iter().next().map(|(p, a)| (*a, p.clone()));
                }
                self.devices.retain(|d| d.adapter_path != path);
                self.pending_unpair = None;
                if self
                    .selected
                    .as_ref()
                    .is_some_and(|s| !self.devices.iter().any(|d| d.address == s.address))
                {
                    self.selected = None;
                    self.tear_down_socket(false);
                    self.link.defer_attach = false;
                    self.note_connected(false);
                }
                self.report_known_accessories(self.sel_addr());
            }
            Notice::Upsert { mut device, fleet, apple } => {
                self.observe_pairing(apple.as_deref());
                self.report_adv(Some(device.address), fleet, apple);
                self.emit(Input::NearbyMetadata {
                    address: device.address,
                    name: device.name.clone(),
                    rssi: device.rssi,
                });
                device.adapter =
                    device.adapter.or_else(|| self.adapters.get(&device.adapter_path).copied());
                if let Some(s) = self.devices.iter_mut().find(|k| k.path == device.path) {
                    *s = device;
                } else {
                    self.devices.push(device);
                }
                self.sync();
            }
            Notice::Adapter { path, address } => {
                self.adapters.insert(path.clone(), address);
                if self.adapter.is_none() {
                    self.adapter = Some((address, path.clone()));
                    self.emit(Input::Controller(address));
                }
                for d in &mut self.devices {
                    if d.adapter_path == path {
                        d.adapter = Some(address);
                    }
                }
                self.sync();
            }
            Notice::Name { present } => {
                self.bluez = if present { BluezService::Returning } else { BluezService::Lost };
                self.pending_unpair = None;
                let now = Instant::now();
                for c in std::mem::take(&mut self.calls) {
                    self.finish_call(c.kind, CallOutcome::Aborted, now);
                }
                self.air.reset_all_channels();
                self.air.scan_result(false, now);
                self.air.scan_transport = None;
                if let Some(s) = &mut self.selected {
                    s.reported_profiles = None;
                }
                self.air.hold.clear_foreign();
                self.devices.clear();
                self.adapters.clear();
                self.report_known_accessories(self.sel_addr());
                if present {
                    self.bluez_returned(self.bus.inventory().ok());
                } else {
                    self.link.defer_attach = true;
                    self.emit(Input::BluezLost);
                    self.note_connected(false);
                }
            }
            Notice::Sleep(sleeping) => {
                self.emit(if sleeping { Input::Suspend } else { Input::Resume });
                if sleeping {
                    self.pending_unpair = None;
                    self.link.defer_attach = true;
                    self.tear_down_socket(false);
                }
            }
            Notice::AdapterPower { path, up } if self.ad_path() == Some(path.as_str()) => {
                if !up {
                    self.air.scan_result(false, Instant::now());
                    self.link.defer_attach = true;
                    self.tear_down_socket(false);
                }
                self.emit(Input::AdapterPower(up));
            }
            Notice::DiscoveryStopped(path) if self.ad_path() == Some(path.as_str()) => {
                self.air.scan_result(false, Instant::now());
            }
            Notice::Transport { device: Some(accessory), active } => {
                self.emit(Input::Transport { accessory, active })
            }
            Notice::Volume { device: Some(accessory), level }
                if Some(accessory) == self.sel_addr() || Some(accessory) == self.configured =>
            {
                self.emit(Input::Volume { accessory, level });
            }
            Notice::Patch(p) => {
                self.observe_pairing(p.apple.as_deref());
                self.report_adv(bluez::address_of_path(&p.path), p.fleet, p.apple);
                let Some(d) = self.devices.iter_mut().find(|d| d.path == p.path) else { return };
                if let Some(c) = p.connected {
                    (d.connected, d.services_resolved) = (c, c && d.services_resolved);
                }
                d.services_resolved = p.services_resolved.unwrap_or(d.services_resolved);
                d.paired = p.paired.unwrap_or(d.paired);
                d.bonded = p.bonded.unwrap_or(d.bonded);
                d.rssi = p.rssi.or(d.rssi);
                if let Some(n) = p.name {
                    d.name = n;
                }
                if let Some((hf, ctrl)) = p.services {
                    (d.handsfree, d.control) = (hf, ctrl);
                }
                let (address, name) = (d.address, d.name.clone());
                self.emit(Input::NearbyMetadata { address, name, rssi: p.rssi });
                self.sync();
            }
            _ => {}
        }
    }
    fn report_adv(&self, address: Option<Address>, fleet: Option<Vec<u8>>, apple: Option<Vec<u8>>) {
        if let Some(b) = fleet.filter(|b| !b.is_empty()) {
            self.emit(Input::Advertisement(b));
        }
        if let (Some(address), Some(payload)) = (address, apple.filter(|b| !b.is_empty())) {
            self.emit(Input::Proximity { address, payload });
        }
    }
    fn reset_after_bus_loss(&mut self, now: Instant) {
        for c in std::mem::take(&mut self.calls) {
            self.finish_call(c.kind, CallOutcome::Aborted, now);
        }
        self.air.reset_all_channels();
        self.air.scan_result(false, now);
        self.air.scan_transport = None;
        self.air.hold.clear_foreign();
        self.devices.clear();
        self.adapters.clear();
        self.adapter = None;
        self.known_reported.clear();
        self.pending_unpair = None;
        self.tear_down_socket(false);
        self.link.defer_attach = true;
        if let Some(s) = &mut self.selected {
            s.reported_profiles = None;
        }
        self.bluez = BluezService::Lost;
        self.emit(Input::BluezLost);
        self.note_connected(false);
    }
    fn bluez_returned(&mut self, inv: Option<bluez::Inventory>) {
        if let Some(inv) = inv {
            self.remember_inventory(inv);
            self.sync();
        } else if self.bluez == BluezService::Returning {
            return;
        }
        self.bluez = BluezService::Ready;
        self.emit(Input::BluezBack);
    }
    fn refresh_bluetooth_privacy(&mut self, log: bool) -> Option<String> {
        let privacy = bluez::bluetooth_privacy_active();
        self.air.adv_blocked = privacy.is_some();
        if let Some(m) = privacy.as_deref().filter(|_| log) {
            eprintln!("fleetpodsd: BLE advertising disabled because /etc/bluetooth/main.conf sets Privacy = {m}; comment out Privacy or set Privacy = off and restart bluetooth.service");
        }
        privacy
    }
    fn remember_inventory(&mut self, inv: bluez::Inventory) {
        let privacy_mode = self.refresh_bluetooth_privacy(true);
        (self.adapters, self.devices) = (inv.adapters, inv.devices);
        for d in &self.devices {
            if self.is_foreign(d.address) && d.connected && !d.has_pairing() {
                self.air.hold.seed_foreign(d.address);
            }
        }
        let sel_dev = bluez::select(&self.devices, self.configured).cloned();
        let ad_sel = sel_dev
            .as_ref()
            .and_then(|d| d.adapter.map(|a| (d.adapter_path.clone(), a)))
            .or_else(|| self.adapters.iter().min_by_key(|(p, _)| *p).map(|(p, a)| (p.clone(), *a)));
        let mut apple_vendor_id = None;
        if let Some((path, address)) = ad_sel {
            if let Some(mod_s) = inv.adapter_modalias.get(&path) {
                let ok = bluez::adapter_has_apple_vendor(mod_s);
                apple_vendor_id = Some(ok);
                if !ok {
                    eprintln!("fleetpodsd: Bluetooth adapter Modalias is {mod_s}; set DeviceID = bluetooth:004C:0000:0000 under [General] in /etc/bluetooth/main.conf and restart bluetooth.service so AirPods allow multi-host sharing");
                }
            }
            let inst = inv.adapter_adv_instances.get(&path).copied().unwrap_or(1);
            let changed = self.adapter.as_ref().map(|(a, _)| *a) != Some(address);
            self.adapter = Some((address, path));
            self.emit(Input::AirChannels(inst));
            if changed {
                self.emit(Input::Controller(address));
            }
        }
        self.emit(Input::BluetoothConfig(BluetoothConfig { privacy_mode, apple_vendor_id }));
        for (&accessory, &active) in &inv.transports {
            self.emit(Input::Transport { accessory, active });
        }
        if let Some(d) = sel_dev.filter(|d| !inv.transports.contains_key(&d.address)) {
            self.emit(Input::Transport { accessory: d.address, active: false });
        }
    }
    fn report_known_accessories(&mut self, selected: Option<Address>) {
        let mut stale = Vec::new();
        self.known_reported.retain(|addr, (name, conn)| {
            ret!(selected == Some(*addr), false);
            ret!(
                self.devices
                    .iter()
                    .any(|d| d.address == *addr && d.has_pairing() && bluez::looks_like_pods(d)),
                true
            );
            if *conn {
                stale.push((*addr, name.clone()));
            }
            false
        });
        for (address, name) in stale {
            self.emit(Input::KnownAccessory { address, name, connected: false });
        }
        for d in &self.devices {
            if !d.has_pairing() || !bluez::looks_like_pods(d) || selected == Some(d.address) {
                continue;
            }
            let st = (d.name.clone(), d.connected);
            if self.known_reported.get(&d.address) != Some(&st) {
                self.known_reported.insert(d.address, st);
                self.emit(Input::KnownAccessory {
                    address: d.address,
                    name: d.name.clone(),
                    connected: d.connected,
                });
            }
        }
    }
    fn flush_pending_unpair(&mut self, now: Instant) {
        let still_paired = self
            .pending_unpair
            .is_some_and(|(a, _)| self.devices.iter().any(|d| d.address == a && d.has_pairing()));
        if let Some(address) = due_unpair(
            &mut self.pending_unpair,
            self.bluez,
            !self.adapters.is_empty(),
            still_paired,
            now,
        ) {
            self.emit(Input::Unpaired { address });
        }
    }
    fn sync(&mut self) {
        self.observe_foreign_pairing_devices(Instant::now());
        if self
            .pending_unpair
            .is_some_and(|(a, _)| self.devices.iter().any(|d| d.address == a && d.has_pairing()))
        {
            self.pending_unpair = None;
        }
        if self.sel_addr().is_some_and(|a| self.devices.iter().any(|d| d.address == a))
            && self.bluez == BluezService::Lost
        {
            self.bluez = BluezService::Ready;
        }
        let Some(dev) = bluez::select(&self.devices, self.configured).cloned() else {
            if self.bluez == BluezService::Ready && !self.adapters.is_empty() {
                if let Some(prev) = self.selected.take() {
                    self.tear_down_socket(false);
                    self.link.defer_attach = false;
                    self.pending_unpair = Some((prev.address, Instant::now() + UNPAIR_GRACE));
                }
            }
            self.report_known_accessories(self.sel_addr());
            self.note_connected(false);
            return;
        };
        if self.bluez == BluezService::Lost {
            self.bluez = BluezService::Ready;
        }
        self.note_device(&dev);
        self.report_known_accessories(Some(dev.address));
        if !dev.connected {
            self.note_connected(false);
            return;
        }
        self.note_connected(true);
        ret!(self.link.defer_attach);
        if !self.link.socket.is_open() && !self.link.socket.connecting() {
            self.link.defer_attach = true;
            self.emit(Input::AttachAvailable { generation: self.link.generation });
        } else if self.link.socket.is_open() {
            self.announce_socket();
        }
    }
    fn note_device(&mut self, dev: &Device) {
        let Some(adapter) = dev.adapter else { return };
        if self.adapter.as_ref().map(|(a, _)| *a) != Some(adapter) {
            self.adapter = Some((adapter, dev.adapter_path.clone()));
            self.emit(Input::Controller(adapter));
        }
        let (emit_p, emit_b) = match &mut self.selected {
            Some(sel) if sel.address == dev.address => {
                let p = sel.name != dev.name;
                if p {
                    sel.name.clone_from(&dev.name);
                }
                let b = sel.bonded != dev.bonded;
                sel.bonded = dev.bonded;
                (p, b)
            }
            slot => {
                *slot = Some(SelectedMirror {
                    address: dev.address,
                    name: dev.name.clone(),
                    bonded: dev.bonded,
                    connected: None,
                    reported_profiles: None,
                });
                (true, true)
            }
        };
        if emit_p {
            self.emit(Input::Paired { address: dev.address, name: dev.name.clone() });
        }
        if emit_b {
            if dev.bonded {
                self.air.hold.shorten_pairing(Instant::now());
            }
            self.emit(Input::Bonded { address: dev.address, saved: dev.bonded });
        }
    }
    fn observe_pairing(&mut self, payload: Option<&[u8]>) {
        let now = Instant::now();
        let bonded = self.selected.as_ref().is_some_and(|s| s.bonded);
        if !bonded && payload.and_then(crate::pods::air::pairing_model).is_some() {
            if !self.air.hold.pairing_active(now) {
                self.air.pairing_prepare_at = None;
            }
            self.air.hold.pause_pairing(now);
        }
        if self.air.hold.active(now) {
            self.stop_if_scanning();
            self.service_advertisement();
        }
        if bonded || !self.air.hold.pairing_active(now) {
            self.restore_pairable();
            return;
        }
        ret!(self.air.pairing_prepare_at.is_some_and(|at| now < at));
        let Some(ad) = self.ad_path() else { return };
        self.air.pairing_prepare_at = match self.bus.enable_pairing(ad) {
            Ok(ch) => {
                self.air.pairable_enabled |= ch;
                self.air.hold.pairing_until
            }
            Err(_) => Some(now + Duration::from_secs(5)),
        };
    }
    fn restore_pairable(&mut self) {
        if std::mem::take(&mut self.air.pairable_enabled) {
            if let Some(ad) = self.ad_path() {
                let _ = self.bus.disable_pairing(ad);
            }
        }
    }
    fn observe_foreign_pairing_devices(&mut self, now: Instant) {
        for d in &self.devices {
            if self.is_foreign(d.address) {
                self.air.hold.observe_foreign(d.address, d.connected, d.has_pairing(), now);
            }
        }
        let gone: Vec<_> = self
            .air
            .hold
            .foreign_devices
            .iter()
            .filter(|&&a| !self.devices.iter().any(|d| d.address == a && self.is_foreign(a)))
            .copied()
            .collect();
        for addr in gone {
            self.air.hold.observe_foreign(addr, false, false, now);
        }
    }
    fn service_advertisement(&mut self) {
        ret!(self.adapter.is_none());
        let now = Instant::now();
        for ch in AdvChannel::ALL {
            let Some(action) = self.air.advance_channel(ch, now, self.has_adv_call(ch)) else {
                continue;
            };
            match action {
                AdvertisementAction::Update => {
                    let changed: Props = HashMap::from([(
                        "ServiceData".into(),
                        adv_service_data(self.air.channel_payload(ch)),
                    )]);
                    if let Ok(msg) = dbus::Message::new_signal(
                        ch.spec().0,
                        "org.freedesktop.DBus.Properties",
                        "PropertiesChanged",
                    ) {
                        let _ = self.bus.submit(msg.append3(
                            "org.bluez.LEAdvertisement1",
                            changed,
                            Vec::<String>::new(),
                        ));
                    }
                }
                AdvertisementAction::Register(id) | AdvertisementAction::Unregister(id) => {
                    let Ok(obj) = dbus::Path::new(ch.spec().0) else { continue };
                    let reg = matches!(action, AdvertisementAction::Register(_));
                    let (method, kind) = if reg {
                        ("RegisterAdvertisement", CallKind::Advertise { channel: ch, id })
                    } else {
                        ("UnregisterAdvertisement", CallKind::Unadvertise { channel: ch, id })
                    };
                    if self
                        .adapter_call(
                            "org.bluez.LEAdvertisingManager1",
                            method,
                            |m| if reg { m.append2(obj, Props::new()) } else { m.append1(obj) },
                            kind,
                        )
                        .is_err()
                    {
                        if reg {
                            self.air.channel_reply(ch, id, false, Instant::now());
                        } else {
                            self.air.channel_removal_reply(ch, id, false, Instant::now());
                        }
                    }
                }
            }
        }
    }
    fn tear_down_socket(&mut self, defer: bool) {
        if let Some(generation) = self.link.close(defer) {
            self.emit(Input::ControlSocket { up: false, generation });
        }
    }
    fn drop_socket(&mut self) {
        self.tear_down_socket(true);
        self.note_connected(false);
    }
    fn note_connected(&mut self, up: bool) {
        let Some(sel) = &mut self.selected else {
            if !up {
                self.tear_down_socket(true);
            }
            return;
        };
        ret!(sel.connected == Some(up));
        sel.connected = Some(up);
        self.emit(Input::Bluez(up));
        if !up && self.link.socket.fd().is_some() {
            self.tear_down_socket(true);
        }
    }
    fn announce_socket(&mut self) {
        if self.link.socket_for != Some(self.link.generation) {
            self.emit(Input::ControlSocket { up: true, generation: self.link.generation });
            self.link.socket_for = Some(self.link.generation);
        }
    }
    fn read_socket(&mut self) -> Result<(), String> {
        let generation = self.link.generation;
        let packets = self.link.socket.read_packets().map_err(|e| {
            (self.link.defer_attach, self.link.held, self.link.socket_for) = (true, None, None);
            self.emit(Input::ControlSocket { up: false, generation });
            e.to_string()
        })?;
        for packet in packets {
            self.emit(Input::Accessory { generation, packet });
        }
        Ok(())
    }
    fn release_air(&mut self) {
        self.restore_pairable();
        self.air.release_all();
        self.service_advertisement();
        self.air.set_want_scan(false);
        if self.air.scanning() {
            self.air.scan = ScanPhase::Idle;
            self.stop_discovery();
        }
    }
    fn stop_if_scanning(&mut self) {
        if self.air.scanning() {
            self.stop_discovery();
        }
    }
    fn stop_discovery(&mut self) {
        if !self.has_call(|k| matches!(k, CallKind::StopDiscovery | CallKind::ScanFilter { .. })) {
            let _ = self.adapter_call(
                "org.bluez.Adapter1",
                "StopDiscovery",
                |m| m,
                CallKind::StopDiscovery,
            );
        }
    }
    fn set_scan_filter(&mut self, transport: Option<&'static str>) {
        ret!(self.adapter.is_none());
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
            self.air.scan_filter_result(transport, false, Instant::now());
        }
    }
    fn verify_scan(&mut self) {
        let now = Instant::now();
        let due = self.air.want_scan
            && matches!(self.air.scan, ScanPhase::Active { checked_at, .. } if now.duration_since(checked_at) >= SCAN_CHECK);
        ret!(!due || self.air.pairing_paused(now) || self.scan_busy() || self.adapter.is_none());
        if let ScanPhase::Active { checked_at, .. } = &mut self.air.scan {
            *checked_at = now;
        }
        if let Some(p) = self.ad_path() {
            if matches!(self.bus.get_bool(p, "org.bluez.Adapter1", "Discovering"), Ok(false)) {
                self.stop_discovery();
            }
        }
    }
    fn ensure_scan(&mut self) {
        let now = Instant::now();
        if self.air.should_stop_scan(now) || self.air.duty_stop_due(now) {
            self.stop_if_scanning();
            return;
        }
        ret!(self.air.duty_resting(now) || self.scan_busy() || self.adapter.is_none());
        let tr = if self.selected.is_some() { "le" } else { "auto" };
        ret!(
            (self.air.scanning() && self.air.scan_transport == Some(tr))
                || self.air.scan_backoff_active(now)
        );
        if self.air.scan_transport != Some(tr) {
            self.set_scan_filter(Some(tr));
        } else if self
            .adapter_call("org.bluez.Adapter1", "StartDiscovery", |m| m, CallKind::StartDiscovery)
            .is_err()
        {
            self.air.scan_result(false, Instant::now());
        }
    }
    fn serve_advertisement(&mut self, msg: &dbus::Message) -> bool {
        let Some(ch) = msg
            .path()
            .as_deref()
            .and_then(|p| AdvChannel::ALL.into_iter().find(|c| c.spec().0 == p))
        else {
            return false;
        };
        ret!(msg.msg_type() != dbus::message::MessageType::MethodCall, false);
        let (iface, member) = (msg.interface(), msg.member());
        if member.as_deref() == Some("Release") {
            self.air.channel_removed(ch);
        }
        let err = |code: &str, text: &str| {
            let n = dbus::strings::ErrorName::new(format!("org.freedesktop.DBus.Error.{code}"));
            msg.error(&n.unwrap(), &std::ffi::CString::new(text).unwrap())
        };
        let (path, min_ms, max_ms) = ch.spec();
        let adv_if = "org.bluez.LEAdvertisement1";
        let props = || {
            let v = |x: Box<dyn RefArg>| Variant(x);
            HashMap::from([
                ("Type".into(), v(Box::new("broadcast".to_string()))),
                ("SecondaryChannel".into(), v(Box::new("1M".to_string()))),
                ("MinInterval".into(), v(Box::new(min_ms))),
                ("MaxInterval".into(), v(Box::new(max_ms))),
                ("ServiceData".into(), adv_service_data(self.air.channel_payload(ch))),
            ])
        };
        let reply = match (iface.as_deref().unwrap_or(""), member.as_deref().unwrap_or("")) {
            ("org.freedesktop.DBus.ObjectManager", "GetManagedObjects") => {
                let objs = HashMap::from([(
                    dbus::Path::new(path).unwrap(),
                    HashMap::from([(adv_if.to_string(), props())]),
                )]);
                msg.method_return().append1(objs)
            }
            ("org.freedesktop.DBus.Properties", "GetAll") => match msg.read1::<String>() {
                Ok(n) => {
                    msg.method_return().append1(if n == adv_if { props() } else { Props::new() })
                }
                Err(_) => err("InvalidArgs", "Expected interface name"),
            },
            ("org.freedesktop.DBus.Properties", "Get") => match msg.read2::<String, String>() {
                Ok((n, p)) if n == adv_if => props().remove(&p).map_or_else(
                    || err("UnknownProperty", "Unknown property"),
                    |v| msg.method_return().append1(v),
                ),
                Ok(_) => err("UnknownProperty", "Unknown property"),
                Err(_) => err("InvalidArgs", "Expected interface/property"),
            },
            ("org.freedesktop.DBus.Properties", "Set") => {
                if let Ok((n, p, _)) = msg.read3::<String, String, Variant<Box<dyn RefArg>>>() {
                    if n == adv_if && p == "TxPower" {
                        self.air.note_channel_settled(ch);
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
fn due_unpair(
    pending: &mut Option<(Address, Instant)>,
    bluez: BluezService,
    has_adapter: bool,
    still_paired: bool,
    now: Instant,
) -> Option<Address> {
    let (_, at) = (*pending)?;
    if bluez != BluezService::Ready || !has_adapter || still_paired {
        *pending = None;
        return None;
    }
    (now >= at).then(|| pending.take().unwrap().0)
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum BluezService {
    #[default]
    Ready,
    Lost,
    Returning,
}
#[derive(Default)]
struct ActiveLink {
    socket: ControlLink,
    held: Option<Address>,
    generation: Generation,
    socket_for: Option<Generation>,
    defer_attach: bool,
}
impl ActiveLink {
    fn close(&mut self, defer: bool) -> Option<Generation> {
        self.defer_attach |= defer;
        let open = self.socket.fd().is_some();
        self.socket.close();
        self.held = None;
        open.then(|| {
            self.socket_for = None;
            self.generation
        })
    }
}
struct SelectedMirror {
    address: Address,
    name: String,
    bonded: bool,
    connected: Option<bool>,
    reported_profiles: Option<Profiles>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AdvertisementAction {
    Register(RequestId),
    Update,
    Unregister(RequestId),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ScanDuty {
    pub on: Duration,
    pub off: Duration,
}
fn parse_secs(raw: &str) -> Option<Duration> {
    let s: f64 = raw.trim().parse().ok()?;
    (s.is_finite() && s > 0.0 && s <= 3_600.0)
        .then(|| Duration::try_from_secs_f64(s).ok().filter(|d| !d.is_zero()))
        .flatten()
}
fn parse_scan_duty(on: Option<&str>, off: Option<&str>) -> Option<ScanDuty> {
    (on.is_some() || off.is_some()).then_some(())?;
    Some(ScanDuty {
        on: on.map_or(Some(DEFAULT_SCAN_ON), parse_secs)?,
        off: off.map_or(Some(DEFAULT_SCAN_OFF), parse_secs)?,
    })
}
fn scan_duty_from_env() -> Option<ScanDuty> {
    let (on, off) = (
        std::env::var("FLEETPODS_SCAN_ON_SECS").ok(),
        std::env::var("FLEETPODS_SCAN_OFF_SECS").ok(),
    );
    let duty = parse_scan_duty(on.as_deref(), off.as_deref());
    if (on.is_some() || off.is_some()) && duty.is_none() {
        eprintln!("fleetpodsd: ignoring invalid FLEETPODS_SCAN_ON_SECS / FLEETPODS_SCAN_OFF_SECS; using continuous scan");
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
        let g = now + Duration::from_secs(5);
        if self.pairing_until.is_some_and(|u| u > g) {
            self.pairing_until = Some(g);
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
    pub fn seed_foreign(&mut self, address: Address) {
        self.preexisting_foreign.insert(address);
    }
    pub fn observe_foreign(&mut self, addr: Address, conn: bool, bonded: bool, now: Instant) {
        if bonded {
            self.preexisting_foreign.remove(&addr);
            if self.foreign_devices.remove(&addr) {
                self.foreign_until = Some(now + Duration::from_secs(5));
                self.shorten_pairing(now);
            }
        } else if self.preexisting_foreign.contains(&addr) {
        } else if conn {
            if self.foreign_devices.insert(addr) {
                let u = now + Duration::from_secs(30);
                self.foreign_until = Some(self.foreign_until.map_or(u, |c| c.max(u)));
            }
        } else if self.foreign_devices.remove(&addr) && self.foreign_devices.is_empty() {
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
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
enum AdvSlot {
    #[default]
    Idle,
    Registered,
    Unregistering {
        task: Task,
        registered: bool,
    },
}
impl AdvSlot {
    fn is_registered(&self) -> bool {
        matches!(self, Self::Registered | Self::Unregistering { registered: true, .. })
    }
    fn unreg(registered: bool) -> Self {
        Self::Unregistering { task: Task::new(ADVERTISEMENT_POLICY), registered }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SlotChannel {
    current: Vec<u8>,
    slot: AdvSlot,
    reg: Task,
    dirty: bool,
    settle_since: Option<Instant>,
    tx_power_reported: bool,
    wanted: bool,
}
impl Default for SlotChannel {
    fn default() -> Self {
        Self {
            current: Vec::new(),
            slot: AdvSlot::Idle,
            reg: Task::new(ADVERTISEMENT_POLICY),
            dirty: false,
            settle_since: None,
            tx_power_reported: false,
            wanted: false,
        }
    }
}
impl SlotChannel {
    fn settle_at(&self, now: Instant) -> Option<Instant> {
        let s = Duration::from_secs(if self.tx_power_reported { 5 } else { 1 });
        self.settle_since.map(|at| at + s).filter(|u| now < *u)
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
        self.channels[ch as usize].slot.is_registered()
    }
    pub fn channel_payload(&self, ch: AdvChannel) -> &[u8] {
        &self.channels[ch as usize].current
    }
    #[cfg(feature = "formal")]
    pub fn channel_wanted(&self, ch: AdvChannel) -> bool {
        self.channels[ch as usize].wanted
    }
    #[cfg(feature = "formal")]
    pub fn channel_tx_power_reported(&self, ch: AdvChannel) -> bool {
        self.channels[ch as usize].tx_power_reported
    }
    #[cfg(feature = "formal")]
    pub fn force_update_at(&mut self, at: Instant) {
        let ch = &mut self.channels[AdvChannel::Beacon as usize];
        if ch.slot.is_registered() {
            (ch.dirty, ch.settle_since) = (false, Some(at));
        }
    }
    pub fn instant(&self, now: MonoMs) -> Instant {
        self.clock_origin.instant(now)
    }
    pub fn budget(&self) -> u32 {
        let ch = &self.channels[AdvChannel::Beacon as usize];
        if ch.slot.is_registered() {
            0
        } else {
            ch.reg.budget().0
        }
    }
    pub fn reset_advertisement(&mut self) {
        let ch = &mut self.channels[AdvChannel::Beacon as usize];
        if !ch.slot.is_registered() {
            ch.reg.reset();
        }
        ch.tx_power_reported = false;
    }
    pub fn request_channel(&mut self, ch: AdvChannel, bytes: Vec<u8>) {
        let c = &mut self.channels[ch as usize];
        if !c.wanted && !c.slot.is_registered() {
            c.reg.reset();
        }
        if matches!(&c.slot, AdvSlot::Unregistering { task, registered: true } if matches!(task.state(), TaskState::Idle))
        {
            c.slot = AdvSlot::Registered;
        }
        if c.current != bytes && !matches!(c.slot, AdvSlot::Unregistering { registered: false, .. })
        {
            c.dirty = true;
        }
        (c.current, c.wanted) = (bytes, true);
    }
    pub fn release_channel(&mut self, ch: AdvChannel) {
        let c = &mut self.channels[ch as usize];
        (c.wanted, c.dirty) = (false, false);
        if !c.slot.is_registered() {
            c.reg.reset();
        }
    }
    pub fn release_all(&mut self) {
        AdvChannel::ALL.into_iter().for_each(|c| self.release_channel(c));
    }
    pub fn reset_all_channels(&mut self) {
        for ch in AdvChannel::ALL {
            self.channel_removed(ch);
            let c = &mut self.channels[ch as usize];
            if !c.slot.is_registered() {
                c.reg.reset();
            }
            c.tx_power_reported = false;
        }
    }
    pub fn note_channel_settled(&mut self, ch: AdvChannel) {
        let c = &mut self.channels[ch as usize];
        (c.tx_power_reported, c.settle_since) = (true, None);
    }
    pub fn retire_channel(&mut self, ch: AdvChannel) {
        let c = &mut self.channels[ch as usize];
        match c.slot {
            AdvSlot::Registered => c.slot = AdvSlot::unreg(true),
            AdvSlot::Idle => (c.dirty, c.slot) = (false, AdvSlot::unreg(false)),
            AdvSlot::Unregistering { .. } => {}
        }
    }
    pub fn channel_removed(&mut self, ch: AdvChannel) {
        let c = &mut self.channels[ch as usize];
        if c.slot.is_registered() {
            c.reg = Task::new(ADVERTISEMENT_POLICY);
        } else if matches!(c.reg.state(), TaskState::Succeeded { .. } | TaskState::Running { .. }) {
            c.reg.reset();
        }
        (c.slot, c.dirty, c.settle_since) = (AdvSlot::Idle, false, None);
    }
    pub fn advance_channel(
        &mut self,
        ch: AdvChannel,
        now: Instant,
        busy: bool,
    ) -> Option<AdvertisementAction> {
        ret!(busy, None);
        let (blocked_g, at) =
            (self.adv_blocked || self.pairing_paused(now), self.clock_origin.monotonic(now));
        let c = &mut self.channels[ch as usize];
        let blocked = !c.wanted || blocked_g;
        if blocked && c.slot == AdvSlot::Registered {
            c.slot = AdvSlot::unreg(true);
        }
        let settling = c.settle_at(now).is_some();
        match &mut c.slot {
            AdvSlot::Unregistering { task, registered } => {
                ret!(*registered && settling, None);
                task.launch(&mut self.requests, Generation(0), at)
                    .map(AdvertisementAction::Unregister)
            }
            AdvSlot::Registered | AdvSlot::Idle if blocked => None,
            AdvSlot::Registered => (c.dirty && !settling).then(|| {
                (c.dirty, c.settle_since) = (false, Some(now));
                AdvertisementAction::Update
            }),
            AdvSlot::Idle => c.reg.launch(&mut self.requests, Generation(0), at).map(|id| {
                c.dirty = false;
                AdvertisementAction::Register(id)
            }),
        }
    }
    pub fn channel_reply(&mut self, ch: AdvChannel, id: RequestId, accepted: bool, now: Instant) {
        let (at, c) = (self.clock_origin.monotonic(now), &mut self.channels[ch as usize]);
        ret!(c.slot != AdvSlot::Idle);
        let current = c.reg.reply(id, accepted, at);
        if accepted {
            (c.reg, c.settle_since) = (Task::new(ADVERTISEMENT_POLICY), None);
            c.slot = if current { AdvSlot::Registered } else { AdvSlot::unreg(true) };
        }
    }
    pub fn channel_removal_reply(&mut self, ch: AdvChannel, id: RequestId, ok: bool, now: Instant) {
        let at = self.clock_origin.monotonic(now);
        if let AdvSlot::Unregistering { task, .. } = &mut self.channels[ch as usize].slot {
            if task.reply(id, ok, at) && ok {
                self.channel_removed(ch);
            }
        }
    }
    pub fn channel_wake(&self, ch: AdvChannel, now: Instant) -> Option<Instant> {
        let c = &self.channels[ch as usize];
        let retry_due = |t: &Task| match t.state() {
            TaskState::Backoff { until } | TaskState::Deferred { until } => {
                Some(self.clock_origin.instant(until))
            }
            _ => None,
        };
        if let AdvSlot::Unregistering { task, registered } = &c.slot {
            let due = match task.state() {
                TaskState::Idle => now,
                _ => retry_due(task)?,
            };
            return Some(if *registered {
                c.settle_at(now).map_or(due, |s| due.max(s))
            } else {
                due
            });
        }
        ret!(!c.wanted || self.adv_blocked, None);
        if let Some(u) = self.hold.ends_at(now) {
            return Some(u);
        }
        match c.slot {
            AdvSlot::Registered => c.dirty.then(|| c.settle_at(now)).flatten(),
            AdvSlot::Idle => retry_due(&c.reg),
            AdvSlot::Unregistering { .. } => unreachable!(),
        }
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
        let dl = match self.scan {
            ScanPhase::Idle => None,
            ScanPhase::Active { duty_until, .. } => duty_until,
            ScanPhase::Resting { until } | ScanPhase::Backoff { until } => Some(until),
        };
        [dl, self.hold.ends_at(now)].into_iter().flatten().filter(|at| *at > now).min()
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
        self.scan = if let Some(d) = self.scan_duty.filter(|_| rest) {
            ScanPhase::Resting { until: now + d.off }
        } else {
            ScanPhase::Backoff { until: now + Duration::from_secs(1) }
        };
    }
    pub fn scan_filter_result(&mut self, tr: Option<&'static str>, ok: bool, now: Instant) {
        self.scan_transport = ok.then_some(tr).flatten();
        if !ok {
            self.scan = ScanPhase::Backoff { until: now + Duration::from_secs(1) };
        } else if matches!(self.scan, ScanPhase::Backoff { .. }) {
            self.scan = ScanPhase::Idle;
        }
    }
}
fn adv_service_data(payload: &[u8]) -> Variant<Box<dyn RefArg>> {
    Variant(Box::new(HashMap::from([(
        crate::fleet::crypto::FLEET_SERVICE_UUID.to_string(),
        Variant(payload.to_vec()),
    )])))
}
fn accessory_file() -> Option<PathBuf> {
    Some(os::xdg_dir("XDG_CONFIG_HOME", ".config")?.join("fleetpods/accessory"))
}
fn configured_accessory() -> Option<Address> {
    Address::parse(fs::read_to_string(accessory_file()?).ok()?.lines().next()?.trim())
}
fn store_configured_accessory(address: Option<Address>) {
    let Some(path) = accessory_file() else { return };
    if let Some(a) = address {
        log_ok(
            os::write_private_atomic(&path, format!("{}\n", a.display()).as_bytes(), "tmp", true),
            "save configured accessory",
        );
    } else {
        let _ = fs::remove_file(&path);
    }
}
#[cfg(test)]
mod fleet_reset_tests {
    use super::*;
    use crate::fleet::envelope::{
        AdminWrapKey, DeviceKeypair, RevocationNotice, RosterBody, RosterMember,
        KDF_PROFILE_TEST_FAST,
    };
    use crate::fleet::members::GroupKey;
    use crate::types::{FleetId, UnixMs};
    use std::collections::VecDeque;
    fn test_device_key() -> DeviceKeypair {
        DeviceKeypair::from_secret([5; 32])
    }
    fn fleet() -> Fleet {
        let (dev, admin, id) =
            (test_device_key(), AdminKeypair::from_secret([7; 32]), FleetId::new([1; 16]));
        let body = RosterBody {
            id,
            epoch: 1,
            prev_hash: [0; 32],
            issued_at: UnixMs(100),
            admin_pk: admin.public(),
            admin_keybox: AdminKeybox::wrap("secret", id, &admin, KDF_PROFILE_TEST_FAST).unwrap(),
            admin_key_chain: vec![],
            members: vec![RosterMember {
                x25519_pk: dev.public(),
                address: Address::parse("02:00:00:00:00:01").unwrap(),
                label: "test-peer".into(),
            }],
        };
        Fleet::seal(&body, &GroupKey::new([2; 32]), &admin, &dev, VecDeque::new()).unwrap()
    }
    fn session_with_worker(daemon: Daemon) -> (Session, Receiver<SecretJob>) {
        let (_reports, inbox) = mpsc::channel();
        let (jobs, worker) = mpsc::channel();
        let mut s = Session::shell(daemon, inbox);
        s.secrets = Some(jobs);
        (s, worker)
    }
    fn attach_dead_secret(s: &mut Session) {
        s.secrets = None;
        let (tx, rx) = mpsc::channel();
        drop(rx);
        s.secrets = Some(tx);
    }
    fn sec(n: u64) -> Duration {
        Duration::from_secs(n)
    }
    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }
    fn register_adv(air: &mut Air, ch: AdvChannel, payload: Vec<u8>, t0: Instant, settle: bool) {
        air.request_channel(ch, payload);
        let Some(AdvertisementAction::Register(id)) = air.advance_channel(ch, t0, false) else {
            panic!("expected Register");
        };
        if settle {
            air.note_channel_settled(ch);
        }
        air.channel_reply(ch, id, true, t0);
    }
    #[test]
    fn fleet_reset_requires_keyring_confirmation_and_preserves_accessory_keys() {
        let mut daemon = Daemon::new("test-host");
        daemon.set_device_key(test_device_key());
        let saved = fleet();
        daemon.membership.apply(saved.clone(), None).unwrap();
        let (mut s, worker) = session_with_worker(daemon);
        let acc = Address::parse("02:00:00:00:00:09").unwrap();
        let keys = AccessoryKeys { irk: [3; 16], encryption: [4; 16] };
        s.daemon.membership.accessory_keys.insert(acc, keys.clone());
        let t = thread::spawn(move || {
            let Ok(SecretJob::ResetFleet { reply: r, .. }) = worker.recv() else { panic!() };
            r.send(Err("locked".into())).unwrap();
            let Ok(SecretJob::ResetFleet { reply: r, .. }) = worker.recv() else { panic!() };
            r.send(Ok(KeyringCleared::for_test())).unwrap();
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
        let mut daemon = Daemon::new("test-host");
        daemon.membership.mark_unavailable(false);
        let (mut s, worker) = session_with_worker(daemon);
        // Initial poll triggers Reload immediately, then backs off 5s -> 15s -> 60s.
        for (t, expect) in [
            (1_000, true),
            (5_999, false),
            (6_000, true),
            (20_999, false),
            (21_000, true),
            (80_999, false),
            (81_000, true),
        ] {
            s.poll(Clock::new(t, t));
            assert_eq!(matches!(worker.try_recv(), Ok(SecretJob::Reload)), expect);
        }
        s.daemon.membership.mark_unavailable(true);
        s.poll(Clock::new(200_000, 200_000));
        assert!(worker.try_recv().is_err());
    }
    #[test]
    fn advertisement_paces_updates_cancels_unstarted_removal_and_settles_on_tx_power() {
        let mut air = Air::default();
        let t0 = air.instant(MonoMs(0));
        register_adv(&mut air, AdvChannel::Beacon, vec![1], t0, true);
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
        assert!(!air.duty_stop_due(t0 + ms(1_499)) && air.duty_stop_due(t0 + ms(1_500)));
        assert_eq!(air.scan_wake(t0), Some(t0 + ms(1_500)));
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
        register_adv(&mut air, AdvChannel::Beacon, vec![1], t0, false);
        air.hold.set_external(true, t0);
        assert!(air.pairing_paused(t0) && !air.hold.pairing_active(t0));
        assert!(matches!(
            air.advance_channel(AdvChannel::Beacon, t0, false),
            Some(AdvertisementAction::Unregister(_))
        ));
        assert!(
            air.pairing_paused(t0 + EXTERNAL_PAUSE - sec(1))
                && !air.pairing_paused(t0 + EXTERNAL_PAUSE)
        );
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
        air.hold.seed_foreign(mesh);
        air.hold.observe_foreign(mesh, true, false, t0);
        assert!(!air.pairing_paused(t0) && !air.pairing_paused(t0 + sec(1)));
        air.hold.observe_foreign(mesh, false, false, t0 + sec(5));
        assert!(!air.pairing_paused(t0 + sec(5)));
        air.hold.observe_foreign(mesh, true, false, t0 + sec(10));
        assert!(!air.pairing_paused(t0 + sec(10)));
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
        register_adv(&mut air, AdvChannel::Beacon, vec![1], t0, false);
        air.adv_blocked = true;
        assert!(matches!(
            air.advance_channel(AdvChannel::Beacon, t0, false),
            Some(AdvertisementAction::Unregister(_))
        ));
    }
    #[test]
    fn dead_secret_worker_reports_failure_instead_of_stalling_pending_writes() {
        let (reports_tx, inbox) = mpsc::channel();
        let mut s = Session::shell(Daemon::new("test-host"), inbox);
        s.reports_tx = Some(reports_tx.into());
        let (admin, dev) =
            (AdminKeypair::from_secret([7; 32]), DeviceKeypair::from_secret([3; 32]));
        let (id, addr) = (FleetId::new([1; 16]), Address::parse("10:00:00:00:00:01").unwrap());
        let entry = keyring::StoredRevocation {
            fleet_id: id,
            device_pk: dev.public(),
            address: addr,
            notice: RevocationNotice::sign(id, 3, addr, dev.public(), &admin, vec![]),
        };
        attach_dead_secret(&mut s);
        s.secret(SecretJob::PersistRevocation { id: WriteId(11), entry: Box::new(entry) });
        assert!(matches!(
            s.reports.try_recv(),
            Ok(Input::RevocationPersisted { id: WriteId(11), ok: false })
        ));
        for (wid, item) in
            [(WriteId(12), KeyringCleanup::AdminKey), (WriteId(13), KeyringCleanup::LegacyV1)]
        {
            attach_dead_secret(&mut s);
            s.secret(SecretJob::DeleteKeyringItem { id: wid, item });
            assert!(matches!(
                s.reports.try_recv(),
                Ok(Input::KeyringItemDeleted { id, item: got, ok: false }) if id == wid && got == item
            ));
        }
    }
    #[test]
    fn unlock_admin_rejection_after_fleet_change_clears_persisted_admin_and_returns_error() {
        let mut daemon = Daemon::new("test-host");
        let addr = Address::parse("02:00:00:00:00:01").unwrap();
        daemon.set_device_key(test_device_key());
        daemon.set_local_address(Some(addr));
        daemon.restore_saved_fleet(fleet(), None);
        daemon.confirm_roster(MonoMs(100));
        let (mut s, worker) = session_with_worker(daemon);
        let wrong_admin = AdminSession {
            keypair: AdminKeypair::from_secret([99; 32]),
            wrap_key: AdminWrapKey::from_parts([9; 32], [8; 16], KDF_PROFILE_TEST_FAST),
        };
        let t = thread::spawn(move || {
            let Ok(SecretJob::UnlockAdmin { reply, .. }) = worker.recv() else { panic!() };
            reply.send(Ok(wrong_admin)).unwrap();
            assert!(matches!(
                worker.recv(),
                Ok(SecretJob::DeleteKeyringItem { item: KeyringCleanup::AdminKey, .. })
            ));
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
        let (mut s, worker) = session_with_worker(Daemon::new("test-host"));
        let joined = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = joined.clone();
        s.secret_thread = Some(thread::spawn(move || {
            assert!(matches!(worker.recv(), Ok(SecretJob::Stop)));
            flag.store(true, Ordering::SeqCst);
        }));
        s.shutdown();
        assert!(joined.load(Ordering::SeqCst));
    }
    #[test]
    fn multi_channel_air_keeps_beacon_control_and_setup_independent() {
        let mut air = Air::default();
        let t0 = Instant::now();
        register_adv(&mut air, AdvChannel::Beacon, vec![11, 1, 2, 3], t0, false);
        assert_eq!(air.channel_payload(AdvChannel::Beacon), &[11, 1, 2, 3]);
        air.request_channel(AdvChannel::Beacon, vec![11, 4, 5, 6]);
        assert_eq!(
            air.advance_channel(AdvChannel::Beacon, t0, false),
            Some(AdvertisementAction::Update)
        );
        register_adv(&mut air, AdvChannel::Control, vec![8, 9, 9], t0, false);
        assert_eq!(air.channel_payload(AdvChannel::Control), &[8, 9, 9]);
        assert_eq!(air.channel_payload(AdvChannel::Beacon), &[11, 4, 5, 6]);
        register_adv(&mut air, AdvChannel::Setup, vec![5, 2, 1], t0, false);
        air.release_channel(AdvChannel::Control);
        let Some(AdvertisementAction::Unregister(uid_c)) =
            air.advance_channel(AdvChannel::Control, t0, false)
        else {
            panic!("expected control unregister")
        };
        air.channel_removal_reply(AdvChannel::Control, uid_c, true, t0);
        assert!(!air.channel_registered(AdvChannel::Control));
        assert!(
            air.channel_registered(AdvChannel::Beacon) && air.channel_registered(AdvChannel::Setup)
        );
    }
    #[test]
    fn pending_unpair_waits_for_grace_and_cancels_on_bluez_or_adapter_loss() {
        let a = Address::parse("CC:22:FE:54:DF:C7").unwrap();
        let t0 = Instant::now();
        let mut p = Some((a, t0 + UNPAIR_GRACE));
        assert_eq!(due_unpair(&mut p, BluezService::Ready, true, false, t0 + sec(1)), None);
        assert!(p.is_some());
        assert_eq!(due_unpair(&mut p, BluezService::Lost, true, false, t0 + UNPAIR_GRACE), None);
        assert!(p.is_none());
        let mut p = Some((a, t0 + UNPAIR_GRACE));
        assert_eq!(due_unpair(&mut p, BluezService::Ready, false, false, t0 + UNPAIR_GRACE), None);
        assert!(p.is_none());
        let mut p = Some((a, t0 + UNPAIR_GRACE));
        assert_eq!(due_unpair(&mut p, BluezService::Ready, true, true, t0 + UNPAIR_GRACE), None);
        assert!(p.is_none());
        let mut p = Some((a, t0 + UNPAIR_GRACE));
        assert_eq!(
            due_unpair(&mut p, BluezService::Ready, true, false, t0 + UNPAIR_GRACE),
            Some(a)
        );
        assert!(p.is_none());
    }
}
