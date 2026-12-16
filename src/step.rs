use crate::audio::mic::Motion;
use crate::audio::play::{AudibleStream, PlayerSeen};
use crate::audio::route::{Graph, Move, StreamTarget};
use crate::daemon::{AdmissionPrereq, Daemon};
use crate::fleet::{cppmsg::Letter, crypto::SecretBytes, envelope::AdminSession};
use crate::fleet::{
    members::{AccessoryKeys, Fleet},
    radio::RepeatKind,
    route::Answer,
};
use crate::linux::keyring::{Load as KeyringLoad, StoredRevocation};
use crate::panel::ipc::Command;
use crate::pods::lifecycle::{Profiles, RequestId};
use crate::pods::{
    link::InterruptReason,
    setup::{self, Bud, Observation, Place},
};
use crate::types::{Address, Battery, Clock, Evidence, Generation};
use std::collections::{BTreeMap, HashMap};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyringCleanup {
    AdminKey,
    LegacyV1,
}
impl KeyringCleanup {
    pub fn label(self) -> &'static str {
        ["stale fleet admin key", "legacy fleet-v1 item"][self as usize]
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WriteId(pub u64);
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BluetoothConfig {
    pub privacy_mode: Option<String>,
    pub apple_vendor_id: Option<bool>,
}
pub type LoadedKeys = Option<BTreeMap<Address, AccessoryKeys>>;
pub enum Input {
    OutputRestarted { id: u64, ok: bool },
    OutputStarted { id: u64, ok: bool },
    Transport { accessory: Address, active: bool },
    Volume { accessory: Address, level: u8 },
    Command(Command),
    Tick,
    Lid { open: bool },
    LinkFailed { generation: Generation, busy: bool },
    LinkReleased { accessory: Address, generation: Generation, ok: bool },
    Accessory { generation: Generation, packet: Vec<u8> },
    KeyringWriteResult { id: WriteId, ok: bool, admin_persisted: bool, clear_legacy_v1: bool },
    RevocationPersisted { id: WriteId, ok: bool },
    KeyringItemDeleted { id: WriteId, item: KeyringCleanup, ok: bool },
    KeyringLoaded { load: KeyringLoad, keys: LoadedKeys, revocations: Vec<StoredRevocation> },
    Controller(Address),
    AirChannels(u8),
    BluetoothConfig(BluetoothConfig),
    KnownAccessory { address: Address, name: String, connected: bool },
    Paired { address: Address, name: String },
    Bonded { address: Address, saved: bool },
    Unpaired { address: Address },
    Bluez(bool),
    AttachAvailable { generation: Generation },
    ControlSocket { up: bool, generation: Generation },
    Observation(Observation),
    Advertisement(Vec<u8>),
    Proximity { address: Address, payload: Vec<u8> },
    NearbyMetadata { address: Address, name: String, rssi: Option<i16> },
    KeyringLocked(bool),
    Microphone { streaming: bool, muted: bool },
    Suspend,
    Resume,
    BluezLost,
    BluezBack,
    AdapterPower(bool),
    AudioLost,
    ProfileResult { id: RequestId, ok: bool },
    TransportReply { id: RequestId, reply: TransportReply },
    BluetoothProfiles(Profiles),
    HandsfreeReply { id: RequestId, ok: bool },
    Players(Vec<PlayerSeen>),
    Player { service: String, playing: Option<bool> },
    Audio(Graph),
    AudibleStreams(Vec<AudibleStream>),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TransportReply {
    Connected,
    Busy,
    Failed,
    TimedOut,
}
#[derive(Clone, Debug)]
pub enum Effect {
    OpenLink { generation: Generation },
    SelectAccessory { accessory: Option<Address> },
    Send { to: Address, bytes: Vec<u8> },
    Advertise(Vec<u8>),
    AdvertiseControl(Vec<u8>),
    ReleaseControl,
    AdvertiseSetup(Vec<u8>),
    ReleaseSetup,
    ReleaseAir,
    Listen,
    StopListen,
    PauseForPairing,
    StoreWatermark(Vec<u8>),
    StoreActivity(Vec<u8>),
    StoreDevices(HashMap<Address, String>),
    Restore(Vec<StreamTarget>),
    WriteKeyring { id: WriteId, fleet: Box<Fleet>, admin: Option<Box<AdminSession>> },
    DeleteKeyringItem { id: WriteId, item: KeyringCleanup },
    PersistRevocation { id: WriteId, entry: Box<StoredRevocation> },
    WriteControl { accessory: Address, generation: Generation, bytes: Vec<u8> },
    SelectProfile { id: RequestId, card: String, profile: String },
    ConnectTransport { accessory: Address, id: RequestId },
    ConnectHandsfree { accessory: Address, id: RequestId },
    RestartOutput { id: u64, name: String, accessory: Address, card: Option<(String, String)> },
    StartOutput { id: u64, name: String },
    PausePlayers(Vec<String>),
    ResumePlayers(Vec<String>),
    SuspendOutput { name: String },
    FollowLink,
    ShowMicrophone { address: Address, rate: u32, description: String },
    HideMicrophone,
    RemoveDevice { accessory: Address },
    Disconnect { accessory: Address },
    WriteSecret { name: String, bytes: SecretBytes },
    MuteStreams(Vec<StreamTarget>),
    SetDefaultSink { name: String },
    MoveStreams(Move),
    RecheckAudio,
}
pub struct StepOutcome {
    pub reply: Option<String>,
    pub effects: Vec<Effect>,
}
impl Daemon {
    pub fn step(&mut self, input: Input, now: Clock) -> StepOutcome {
        self.expire_fleet(now.mono);
        let tick = matches!(input, Input::Tick);
        let reply = match input {
            Input::Command(cmd) => self.handle(cmd, now),
            other => {
                self.apply(other, now);
                None
            }
        };
        StepOutcome { reply, effects: self.advance_session(now, tick) }
    }
    fn finish_admit(&mut self, p: AdmissionPrereq, acc: Option<Address>, ok: bool, now: Clock) {
        if self
            .route_air
            .pending_admission
            .as_ref()
            .is_some_and(|a| a.prereq == p && acc.is_none_or(|x| a.request.accessory == x))
        {
            self.finish_admission(if ok { Answer::Ok } else { Answer::ConnectionFailed }, now);
        }
    }
    fn apply(&mut self, input: Input, now: Clock) {
        match input {
            Input::Transport { accessory: a, active } => {
                if active {
                    self.active_transports.insert(a);
                } else {
                    self.active_transports.remove(&a);
                }
            }
            Input::Volume { accessory: a, level } if self.config.accessory == Some(a) => {
                let raw = level.min(127);
                let chg = self
                    .last_graph
                    .as_ref()
                    .and_then(|g| g.sinks.iter().find(|o| o.address == Some(a)))
                    .is_some_and(|o| (o.volume_percent * 1.27).round() != f64::from(raw));
                let adj =
                    chg.then_some(now.unix).or_else(|| self.selected.pods_volume.and_then(|v| v.1));
                self.selected.pods_volume = Some((raw, adj));
            }
            Input::OutputRestarted { id, ok } if self.output.finish_recovery(id, ok) => {
                if ok {
                    self.session.output_recovery.rebuild_pause_until = Some(now.mono + 500);
                } else {
                    self.output_recovery_failed("audio sink restart failed", now);
                }
            }
            Input::OutputStarted { id, ok } if self.output.finish_start(id, ok) => {
                if self.session.output_recovery.finish_start(id, ok, now.mono) {
                    self.output_recovery_failed("audio output start failed", now);
                }
            }
            Input::Lid { open } => self.note_lid(open, now.mono),
            Input::LinkFailed { generation: g, busy } if g == self.connection.generation => {
                if self.connection.apple_reconnect() {
                    self.connection.note_socket(false, g);
                    return;
                }
                if !busy && !self.output.holding_takeover() {
                    self.output.fail_acquisition();
                }
                let r = if busy {
                    crate::pods::link::FailReason::Busy
                } else {
                    crate::pods::link::FailReason::Transport
                };
                self.connection.setup_failed(g, r, now.mono, self.connection_intended());
            }
            Input::Controller(addr) => self.set_local_address(Some(addr)),
            Input::AirChannels(n) => self.air_channels = n.max(1),
            Input::BluetoothConfig(cfg) => self.bluetooth_config = cfg,
            Input::KnownAccessory { address: a, name, connected }
                if self.config.accessory != Some(a) =>
            {
                let was = self.tracked.get(&a).is_some_and(|r| r.bluez_connected);
                let r = self.tracked.entry(a).or_default();
                if !name.is_empty() && r.name != name {
                    r.name = name;
                }
                r.bluez_connected = connected;
                if !connected {
                    self.active_transports.remove(&a);
                } else if !was {
                    let play = self.last_graph.as_ref().is_some_and(|g| g.playing_on_accessory(a));
                    let reason = self.passive_promotion(a, play);
                    if self.try_promote(a, reason, now) && play {
                        self.claim_promoted(now);
                    }
                }
            }
            Input::Paired { address: a, name } if self.config.accessory.is_none_or(|s| s == a) => {
                let known = self.config.accessory == Some(a);
                if !known {
                    self.activate_accessory(a, now);
                }
                self.select_accessory(Some(a));
                if !name.is_empty() {
                    let sku = self.accessory.sku.clone();
                    if sku.is_empty() {
                        self.accessory.name = name;
                    } else {
                        self.set_identity(name, &sku);
                    }
                }
                if !known && self.audio.local_playing && !self.seat.stepped_aside() {
                    self.claim_playback(now);
                }
            }
            Input::Unpaired { address } => self.unpaired(address, now),
            Input::Bonded { address, saved } if self.config.accessory == Some(address) => {
                self.bluetooth_bonded = Some(saved)
            }
            Input::LinkReleased { accessory, generation, ok } => {
                self.finish_admit(AdmissionPrereq::DropLink(generation), Some(accessory), ok, now);
            }
            Input::Bluez(up) => {
                if !up {
                    if let Some(a) = self.config.accessory {
                        self.active_transports.remove(&a);
                    }
                    self.selected.pod_peers.clear_acl();
                    (self.selected.pods_volume, self.selected.acl_up_at) = Default::default();
                } else if self.connection.bluez == Some(false) {
                    self.selected.acl_up_at = Some(now.unix);
                }
                self.connection.bluez = Some(up);
            }
            Input::AttachAvailable { generation } => self.attach_available(generation, now.mono),
            Input::ControlSocket { up, generation } => {
                self.control_socket_changed(up, generation, now)
            }
            Input::Accessory { generation: g, packet } if g == self.connection.generation => {
                if self.hear_microphone(&packet, now.mono) {
                    self.roster_probe.clear_for(g);
                    return;
                }
                let (follow, obs) =
                    self.connection.observe(&packet, g, self.local_address, now.mono);
                if let Some(f) = follow {
                    self.effects.control_out.push((g, f.bytes().to_vec()));
                    if f == setup::FollowUp::Notifications {
                        self.effects.control_out.push((g, setup::request_keys().to_vec()));
                    }
                }
                obs.into_iter().for_each(|o| self.apply_observation(o, g, now));
            }
            Input::KeyringWriteResult { id, ok, admin_persisted, clear_legacy_v1 } => {
                self.finish_keyring_write(id, ok, admin_persisted, clear_legacy_v1, now.mono);
            }
            Input::RevocationPersisted { id, ok } => self.finish_revocation(id, ok, now.mono),
            Input::KeyringItemDeleted { id, item, ok } => {
                self.finish_cleanup(item, id, ok, now.mono)
            }
            Input::KeyringLoaded { load, keys, revocations } => {
                self.keyring_loaded(load, keys, revocations)
            }
            Input::Observation(obs) => self.apply_observation(obs, self.connection.generation, now),
            Input::Proximity { address, payload } => self.hear_proximity(address, &payload, now),
            Input::NearbyMetadata { address, name, rssi } => {
                self.nearby_pods.metadata(address, &name, rssi, now.mono);
                self.refresh_nearby_accessory(now.mono);
            }
            Input::Advertisement(bytes) => {
                if let Some(f) = self.radio_inbox.accept(&bytes, self.local_address, now.mono) {
                    if let Some((l, n)) =
                        crate::fleet::cppmsg::decode(&f.payload, self.enrollment.pake())
                    {
                        if self.deliver_wire(f.source, l, n, now) {
                            self.radio_inbox.confirm_done(f.source, f.msg_id);
                        }
                    }
                } else if bytes.first() == Some(&crate::fleet::beacon::VERSION) {
                    if !self.hear_beacon(&bytes, now) {
                        self.check_stale_epoch_presence(&bytes, now);
                    }
                } else if let Some(s) =
                    crate::fleet::presence::observe(&bytes, self.local_address, now.unix)
                {
                    if !self.membership.contains(s.address) {
                        self.discovery.record(s.address, s.name, s.sent, false, None, s.enrolled);
                    }
                } else if let Some(m) =
                    self.fleet_keys().and_then(|k| crate::fleet::route::read(&bytes, &k))
                {
                    self.hear_route(m, now);
                }
            }
            Input::KeyringLocked(locked) => {
                if locked {
                    self.pause_fleet_with(false);
                }
                self.membership.set_locked(locked);
            }
            Input::Microphone { streaming, muted } => {
                if self.ready() {
                    self.microphone.set_control_ready(true);
                }
                match self
                    .microphone
                    .note_live(self.microphone_available(now.mono) && streaming && !muted)
                {
                    Motion::Start => self.begin_capture(now.mono),
                    Motion::Stop => self.end_capture(),
                    Motion::None => {}
                }
            }
            Input::Suspend => {
                self.suspending = true;
                self.membership.reset_confirmations();
                self.membership.lock_session_admin();
                self.pause_fleet_with(false);
                self.interrupt(InterruptReason::Suspend, now);
            }
            Input::Resume => {
                self.suspending = false;
                self.note_link_returned(now.mono);
            }
            Input::BluezLost => {
                self.active_transports.clear();
                self.selected.pods_volume = None;
                self.interrupt(InterruptReason::Bluez, now);
            }
            Input::BluezBack => self.note_link_returned(now.mono),
            Input::AdapterPower(up) => {
                self.adapter_down = !up;
                if up {
                    self.note_link_returned(now.mono);
                } else {
                    self.interrupt(InterruptReason::Adapter, now);
                }
            }
            Input::AudioLost => {
                self.lifecycle.audio_lost();
                self.last_graph = None;
                self.output.forget_server();
                self.session.retire_player_work();
                self.session.resumed_players.clear();
                self.output_health.forget_server();
                self.audio.clear_audible_streams(true);
            }
            Input::ProfileResult { id, ok } => {
                if self.lifecycle.note_codec(id, ok, now.mono)
                    && !ok
                    && self.seat.failure.is_empty()
                {
                    self.seat.note_failure("profile was not selected", now);
                }
            }
            Input::TransportReply { id, reply } => {
                if self.lifecycle.note_audio(id, reply, now.mono)
                    && reply == TransportReply::Connected
                {
                    self.output.extend_takeover(now.mono);
                }
            }
            Input::BluetoothProfiles(p) => self.lifecycle.note_profiles(p),
            Input::HandsfreeReply { id, ok } => self.lifecycle.note_handsfree(id, ok),
            Input::Players(p) => self.audio.startup_players(&p),
            Input::Player { service, playing } => self.player_changed(service, playing, now),
            Input::Audio(graph) => self.observe_audio_graph(&graph, now),
            Input::AudibleStreams(streams) => {
                let allow = !matches!(
                    self.session.idle_play,
                    Some((_, _, crate::daemon::session::IdlePlayReason::RemoteOwned))
                ) && !(self.session.desk_idle_for(now.mono, 3_000)
                    && (self.remote_is_playing(now)
                        || (self.ready() && self.accessory.ownership.as_fresh() == Some(&false))));
                let (claim, fresh) =
                    self.audio.update_audible_streams(&streams, allow, self.seat.stepped_aside());
                if fresh {
                    self.seat.clear_step_aside();
                }
                if claim {
                    self.log_stream_claim(&streams);
                    self.claim_playback(now);
                }
            }
            _ => {}
        }
    }
    fn apply_observation(&mut self, obs: Observation, generation: Generation, now: Clock) {
        self.roster_probe.clear_for(generation);
        match obs {
            Observation::BudBattery { bud, level, charging } => {
                if let Some(b) = Battery::new(level, charging) {
                    if bud == Bud::Headset {
                        self.accessory.headset = Evidence::fresh(b, now.mono);
                    } else {
                        self.accessory.note_battery(bud == Bud::Right, b, now.mono);
                    }
                }
            }
            Observation::BudPlace { bud, place } if matches!(bud, Bud::Left | Bud::Right) => {
                let (in_ear, in_case) = match place {
                    Some(Place::InEar) => (Some(true), Some(false)),
                    Some(Place::Out) => (Some(false), Some(false)),
                    Some(Place::InCase) => (Some(false), Some(true)),
                    None => (None, None),
                };
                self.accessory.note_placement(bud == Bud::Right, in_ear, in_case, now.mono);
                self.note_ears(now.mono);
                self.enforce_connection_admission(now.mono);
            }
            Observation::BudPlace { .. } => {}
            Observation::HeadWear { primary, secondary } => {
                self.accessory.note_control_head_wear(primary, secondary, now.mono);
                self.note_ears(now.mono);
            }
            Observation::CaseBattery { level, charging } => {
                if let Some(b) = Battery::new(level, charging) {
                    self.accessory.case_battery = Evidence::fresh(b, now.mono);
                }
            }
            Observation::Ownership(local) => self.observe_ownership(local, now),
            Observation::Source { local, kind, remote } => {
                self.observe_source(local, kind, remote, now)
            }
            Observation::Noise(mode) => self.accessory.noise = Evidence::fresh(mode, now.mono),
            Observation::Identity { name, model } => {
                let sku = if model.is_empty() { self.accessory.sku.clone() } else { model };
                if !name.is_empty() || !sku.is_empty() {
                    self.set_identity(name, &sku);
                }
            }
            Observation::Keys { irk, encryption } => {
                let keys = AccessoryKeys { irk, encryption };
                if let Some(a) = self
                    .config
                    .accessory
                    .filter(|a| self.membership.accessory_keys.get(a) != Some(&keys))
                {
                    self.membership.accessory_keys.insert(a, keys);
                    self.queue_accessory_keys();
                }
            }
            Observation::PodPeers { peers, owner } => {
                self.note_pod_peers(peers, now.unix);
                if let (Some(owner), Some(local)) = (owner, self.local_address) {
                    let stale_owner = owner != local
                        && self.owns_airpods()
                        && self.session.claim_settle_active(now.mono);
                    if !stale_owner {
                        if owner != local {
                            if self.accessory.remote_address.known().is_some_and(|p| *p != owner)
                                && self.accessory.source.known().is_some_and(|s| !s.local)
                            {
                                self.accessory.source = Evidence::Unknown;
                            }
                            self.accessory.remote_address = Evidence::fresh(owner, now.mono);
                        }
                        self.observe_ownership(owner == local, now);
                    }
                }
            }
            Observation::PeerName { address, label } => self.learn_apple_name(address, &label),
            Observation::PeerPlaying { address, playing } => {
                self.note_peer_playback(address, playing, now)
            }
            Observation::PriorityAcknowledged => {
                self.selected.priority_until = None;
                self.finish_admit(AdmissionPrereq::PriorityAck, None, true, now);
            }
            Observation::PeerReconnect(peer) => {
                if !self.connection.apple_reconnect() && self.is_fleet_peer(peer) {
                    self.step_back(now);
                    self.effects.drop_link = true;
                    self.hold.hold_slot(now.mono + crate::daemon::SLOT_HOLD_MS);
                    self.hold.mark_displaced(crate::daemon::Displacement::BlockInputForever);
                }
            }
            Observation::Ready => self.control_ready(generation, now),
        }
    }
    pub(crate) fn collect_background_effects(&mut self, now: Clock) -> Vec<Effect> {
        let mut effects = std::mem::take(&mut self.effects.queued);
        self.retry_pending_revocation(now.mono);
        self.retry_pending_cleanups(now.mono);
        if std::mem::take(&mut self.apple_labels_dirty) {
            effects.push(Effect::StoreDevices(self.apple_labels.clone()));
        }
        if self.revocation_pending() {
            self.outbox.clear();
            self.retire_air_slots(&mut effects);
            effects.append(&mut self.effects.queued);
            return effects;
        }
        let active = self.enrollment.phase().active();
        if let Some(from) = self.local_address {
            self.outbound.note_source(from, crate::linux::os::random_array);
            for (to, body) in std::mem::take(&mut self.outbox) {
                if let Some(bytes) =
                    crate::fleet::cppmsg::encode(&self.local_name, &body, self.enrollment.pake())
                {
                    let repeat = match body {
                        Letter::RosterSync { .. } | Letter::Revoked(_) => RepeatKind::RosterSync,
                        _ if active => RepeatKind::Enrollment,
                        _ => RepeatKind::Terminal,
                    };
                    self.outbound.push(to, bytes.clone(), repeat);
                    effects.push(Effect::Send { to, bytes });
                }
            }
        }
        if !active {
            self.enrollment.clear_pake();
            self.outbound.stop_enrollment_repeat();
        } else {
            self.outbox.clear();
        }
        let want_listen = self.local_address.is_some() && !self.radio_quiet();
        if want_listen != self.listening {
            self.listening = want_listen;
            effects.push(if want_listen { Effect::Listen } else { Effect::StopListen });
        }
        if self.radio_quiet() {
            if !std::mem::replace(&mut self.radio_silenced, true) {
                self.release_all_air(&mut effects);
            }
        } else {
            self.radio_silenced = false;
            self.collect_air(now, &mut effects);
        }
        if let Some(bytes) = self.activity_preference.take_save() {
            effects.push(Effect::StoreActivity(bytes));
        }
        if std::mem::take(&mut self.roster_dirty) {
            effects.push(Effect::StoreWatermark(self.peers.export_air()));
        }
        effects.append(&mut self.effects.queued);
        effects
    }
}
