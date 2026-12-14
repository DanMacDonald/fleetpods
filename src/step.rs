use std::collections::{BTreeMap, HashMap};

use crate::audio::play::{AudibleStream, PlayerSeen, Profile, StreamSnap};
use crate::audio::route::{Graph, Move, Output, StreamTarget};
use crate::daemon::Daemon;
use crate::fleet::cppmsg::Letter;
use crate::fleet::crypto::SecretBytes;
use crate::fleet::envelope::AdminSession;
use crate::fleet::members::{AccessoryKeys, Fleet};
use crate::fleet::radio::{Duty, Item, RepeatKind};
use crate::linux::keyring::Load as KeyringLoad;
use crate::panel::ipc::Command;
use crate::pods::lifecycle::{Profiles, RequestId};
use crate::pods::link::{InterruptReason, Stage};
use crate::pods::reports::Pod;
use crate::pods::setup::{self, Bud, Observation, Place};
use crate::types::{Address, Battery, Clock, Evidence, Generation};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WriteId(pub u64);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BluetoothConfig {
    pub privacy_mode: Option<String>,
    pub apple_vendor_id: Option<bool>,
}

pub enum Input {
    Outputs(Vec<Output>),
    OutputRestarted {
        id: u64,
        ok: bool,
    },
    OutputStarted {
        id: u64,
        ok: bool,
    },
    Transport {
        accessory: Address,
        active: bool,
    },
    Volume {
        accessory: Address,
        level: u8,
    },
    Command(Command),
    Tick,
    Lid {
        open: bool,
    },
    LinkFailed {
        generation: Generation,
        busy: bool,
    },
    LinkReleased {
        accessory: Address,
        generation: Generation,
        ok: bool,
    },
    Accessory {
        generation: Generation,
        packet: Vec<u8>,
    },
    KeyringWriteResult {
        id: WriteId,
        ok: bool,
        admin_persisted: bool,
        legacy_v1_clear_needed: bool,
    },
    RevocationPersisted {
        id: WriteId,
        ok: bool,
    },
    AdminKeyCleared {
        id: WriteId,
        ok: bool,
    },
    LegacyV1Cleared {
        id: WriteId,
        ok: bool,
    },
    KeyringLoaded {
        load: KeyringLoad,
        keys: Option<BTreeMap<Address, AccessoryKeys>>,
        revocations: Vec<crate::linux::keyring::StoredRevocation>,
    },
    Controller(Address),
    BluetoothConfig(BluetoothConfig),
    KnownAccessory {
        address: Address,
        name: String,
        connected: bool,
    },
    Paired {
        address: Address,
        name: String,
    },
    Bonded {
        address: Address,
        saved: bool,
    },
    Unpaired {
        address: Address,
    },
    Bluez(bool),
    AttachAvailable {
        generation: Generation,
    },
    ControlSocket {
        up: bool,
        generation: Generation,
    },
    Observation(Observation),
    Profiles(Vec<Profile>),
    ActivateAudio,
    Advertisement(Vec<u8>),
    Proximity {
        address: Address,
        payload: Vec<u8>,
    },
    NearbyMetadata {
        address: Address,
        name: String,
        rssi: Option<i16>,
    },
    KeyringLocked(bool),
    Microphone {
        streaming: bool,
        muted: bool,
    },
    Suspend,
    Resume,
    BluezLost,
    BluezBack,
    AdapterPower(bool),
    AudioLost,
    ProfileResult {
        id: RequestId,
        ok: bool,
    },
    TransportReply {
        id: RequestId,
        reply: TransportReply,
    },
    BluetoothProfiles(Profiles),
    HandsfreeReply {
        id: RequestId,
        ok: bool,
    },
    Streams(Vec<StreamSnap>),
    Players(Vec<PlayerSeen>),
    Player {
        service: String,
        playing: Option<bool>,
    },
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
    ReleaseAir,
    Listen,
    StopListen,
    PauseForPairing,
    StoreWatermark(Vec<u8>),
    StoreActivity(Vec<u8>),
    StoreDevices(HashMap<Address, String>),
    Restore(Vec<StreamSnap>),
    WriteKeyring { id: WriteId, fleet: Box<Fleet>, admin: Option<Box<AdminSession>> },
    ClearAdminKey { id: WriteId },
    ClearLegacyV1 { id: WriteId },
    PersistRevocation { id: WriteId, entry: Box<crate::linux::keyring::StoredRevocation> },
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
            Input::Command(command) => self.handle(command, now),
            other => {
                self.apply(other, now);
                None
            }
        };
        StepOutcome { reply, effects: self.advance_session(now, tick) }
    }
    fn apply(&mut self, input: Input, now: Clock) {
        match input {
            Input::Outputs(outputs) => self.output_health.observe(outputs),
            Input::Transport { accessory, active } if self.config.accessory == Some(accessory) => {
                self.selected.transport_active = active;
            }
            Input::Volume { accessory, level } if self.config.accessory == Some(accessory) => {
                let raw = level.min(127);
                let on_accessory = self
                    .output_health
                    .outputs
                    .iter()
                    .find(|o| o.address == Some(accessory))
                    .is_some_and(|o| (o.volume_percent * 1.27).round() != f64::from(raw));
                let adjusted = on_accessory
                    .then_some(now.unix)
                    .or_else(|| self.selected.pods_volume.and_then(|(_, at)| at));
                self.selected.pods_volume = Some((raw, adjusted));
            }
            Input::Transport { .. } | Input::Volume { .. } | Input::Command(_) | Input::Tick => {}
            Input::OutputRestarted { id, ok } if self.output.finish_recovery(id, ok) => {
                if ok {
                    self.session.output_recovery.note_restarted(now.mono.saturating_add(500));
                } else {
                    self.output_recovery_failed("audio sink restart failed", now);
                }
            }
            Input::OutputStarted { id, ok } if self.output.finish_start(id, ok) => {
                if self.session.output_recovery.finish_start(id, ok, now.mono) {
                    self.output_recovery_failed("audio output start failed", now);
                }
            }
            Input::OutputRestarted { .. } | Input::OutputStarted { .. } => {}
            Input::Lid { open } => self.note_lid(open, now.mono),
            Input::LinkFailed { generation, busy } => self.link_failed(generation, busy, now),
            Input::Controller(address) => self.set_local_address(Some(address)),
            Input::BluetoothConfig(config) => self.bluetooth_config = config,
            Input::KnownAccessory { address, name, connected }
                if self.config.accessory != Some(address) =>
            {
                let was = self.tracked.get(&address).is_some_and(|r| r.bluez_connected);
                let report = self.tracked.entry(address).or_default();
                if !name.is_empty() && report.name != name {
                    report.name = name;
                }
                report.bluez_connected = connected;
                if connected && !was {
                    let playing = self.last_graph.as_ref().is_some_and(|g| {
                        g.sinks
                            .iter()
                            .any(|s| s.name == g.default_sink && s.address == Some(address))
                            && g.streams.iter().any(|st| {
                                st.sink == g.default_sink && crate::audio::route::managed(st)
                            })
                    });
                    let reason = self.passive_promotion(address, playing);
                    if self.try_promote(address, reason, now) && playing {
                        self.claim_promoted(now);
                    }
                }
            }
            Input::KnownAccessory { .. } => {}
            Input::Paired { address, .. }
                if self.config.accessory.is_some_and(|selected| selected != address) => {}
            Input::Paired { address, name } => {
                let known = self.config.accessory == Some(address);
                if !known {
                    self.activate_accessory(address, now);
                }
                self.select_accessory(Some(address));
                if !name.is_empty() {
                    let sku = self.accessory.sku.clone();
                    if sku.is_empty() {
                        self.accessory.name = name;
                    } else {
                        self.set_identity(name, &sku);
                    }
                }
                if !known && self.audio.local_playing && !self.audio.yielded {
                    self.claim_playback(now);
                }
            }
            Input::Unpaired { address } => self.unpaired(address, now),
            Input::Bonded { address, saved } if self.config.accessory == Some(address) => {
                self.bluetooth_bonded = Some(saved);
            }
            Input::Bonded { .. } => {}
            Input::LinkReleased { accessory, generation, ok } => {
                if self.route_air.pending_admission.as_ref().is_some_and(|p| {
                    p.prereq == crate::daemon::AdmissionPrereq::DropLink(generation)
                        && p.request.accessory == accessory
                }) {
                    use crate::fleet::route::Answer;
                    self.finish_admission(
                        if ok { Answer::Ok } else { Answer::ConnectionFailed },
                        now,
                    );
                }
            }
            Input::Bluez(up) => {
                if !up {
                    self.selected.pod_order.clear();
                    (
                        self.selected.transport_active,
                        self.selected.pods_volume,
                        self.selected.pod_order_seen,
                        self.selected.pod_pair_seen,
                        self.selected.acl_up_at,
                    ) = Default::default();
                } else if self.connection.bluez == Some(false) {
                    self.selected.acl_up_at = Some(now.unix);
                }
                self.connection.bluez = Some(up);
            }
            Input::AttachAvailable { generation } => self.attach_available(generation, now.mono),
            Input::ControlSocket { up, generation } => {
                self.control_socket_changed(up, generation, now)
            }
            Input::Accessory { generation, packet } if generation == self.connection.generation => {
                if self.hear_microphone(&packet, now.mono) {
                    self.roster_probe.clear_for(generation);
                    return;
                }
                let (follow, observations) =
                    self.connection.observe(&packet, generation, self.local_address, now.mono);
                if let Some(follow) = follow {
                    self.effects.control_out.push((generation, follow.bytes().to_vec()));
                    if follow == setup::FollowUp::Notifications {
                        self.effects.control_out.push((generation, setup::request_keys().to_vec()));
                    }
                }
                for obs in observations {
                    self.apply_observation(obs, generation, now);
                }
            }
            Input::Accessory { .. } => {}
            Input::KeyringWriteResult { id, ok, admin_persisted, legacy_v1_clear_needed } => {
                self.finish_keyring_write(
                    id,
                    ok,
                    admin_persisted,
                    legacy_v1_clear_needed,
                    now.mono,
                );
            }
            Input::RevocationPersisted { id, ok } => {
                self.finish_revocation(id, ok, now.mono);
            }
            Input::AdminKeyCleared { id, ok } => {
                self.finish_admin_clear(id, ok, now.mono);
            }
            Input::LegacyV1Cleared { id, ok } => {
                self.finish_legacy_v1_clear(id, ok, now.mono);
            }
            Input::KeyringLoaded { load, keys, revocations } => {
                self.keyring_loaded(load, keys, revocations);
            }
            Input::Observation(obs) => self.apply_observation(obs, self.connection.generation, now),
            Input::Profiles(profiles) => self.audio.offers = profiles,
            Input::ActivateAudio => {
                self.audio.selected =
                    crate::audio::play::best_playback(&self.audio.offers).map(|p| p.name.clone());
            }
            Input::Proximity { address, payload } => self.hear_proximity(address, &payload, now),
            Input::NearbyMetadata { address, name, rssi } => {
                self.nearby_pods.metadata(address, &name, rssi, now.mono);
                self.refresh_nearby_accessory(now.mono);
            }
            Input::Advertisement(bytes) => self.apply_advertisement(&bytes, now),
            Input::KeyringLocked(locked) => {
                if locked {
                    self.pause_fleet();
                }
                self.membership.set_locked(locked);
            }
            Input::Microphone { streaming, muted } => {
                if self.ready() {
                    self.microphone.set_control_ready(true);
                }
                let available = self.microphone_available(now.mono);
                match self.microphone.note_live(available && streaming && !muted) {
                    crate::audio::mic::Motion::Start => self.begin_capture(now.mono),
                    crate::audio::mic::Motion::Stop => self.end_capture(),
                    crate::audio::mic::Motion::None => {}
                }
            }
            Input::Suspend => {
                self.suspending = true;
                self.membership.reset_confirmations();
                self.membership.lock_session_admin();
                self.pause_fleet();
                self.interrupt(InterruptReason::Suspend, now);
            }
            Input::Resume => {
                self.suspending = false;
                self.note_link_returned(now.mono);
            }
            Input::BluezLost => {
                (self.selected.transport_active, self.selected.pods_volume) = (false, None);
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
                self.audio.routed = false;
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
            Input::BluetoothProfiles(profiles) => self.lifecycle.note_profiles(profiles),
            Input::HandsfreeReply { id, ok } => self.lifecycle.note_handsfree(id, ok),
            Input::Streams(streams) => self.output.state.adopt_quieted(streams),
            Input::Players(players) => self.audio.startup_players(&players),
            Input::Player { service, playing } => self.player_changed(service, playing, now),
            Input::Audio(graph) => self.observe_audio_graph(&graph, now),
            Input::AudibleStreams(streams) => {
                let allow_claim = self.may_claim_from_stream(now);
                if self.audio.update_audible_streams(&streams, allow_claim) {
                    self.log_stream_claim(&streams);
                    self.claim_playback(now);
                }
            }
        }
    }
    fn apply_advertisement(&mut self, bytes: &[u8], now: Clock) {
        if let Some(frame) = self.radio_inbox.accept(bytes, self.local_address, now.mono) {
            if let Some((letter, name)) =
                crate::fleet::cppmsg::decode(&frame.payload, self.enrollment.pake())
            {
                if self.deliver_wire(frame.source, letter, name, now) {
                    self.radio_inbox.confirm_done(frame.source, frame.msg_id);
                }
            }
        } else if let Some(sight) = crate::fleet::presence::observe(
            bytes,
            self.local_address,
            now.unix,
            self.revalidation_keys().as_ref(),
        ) {
            if sight.authenticated && self.membership.contains(sight.address) {
                let new_session = sight
                    .session
                    .is_some_and(|s| !self.discovery.has_authenticated_session(sight.address, s));
                self.challenge_roster_peer(sight.address, now.mono);
                if new_session {
                    self.presence_air.aired = None;
                }
            }
            if sight.authenticated || !self.membership.contains(sight.address) {
                self.discovery.observe_presence(sight);
            }
        } else if self.check_stale_epoch_presence(bytes, now) {
        } else if let Some(keys) = self.fleet_keys() {
            let local = self.local_address;
            if bytes.first() == Some(&crate::fleet::pod_state::VERSION)
                && !self.membership.is_unavailable()
            {
                if let (Some(f), Some(a)) = (self.membership.fleet(), self.config.accessory) {
                    let discovery = &self.discovery;
                    self.pod_state.hear(
                        bytes,
                        &keys,
                        a,
                        now,
                        |r| Some(r) != local && f.members.iter().any(|m| m.address == r),
                        |r, s| discovery.has_authenticated_session(r, s),
                    );
                }
            } else if bytes.first() == Some(&crate::fleet::activity::VERSION)
                && !self.membership.is_unavailable()
            {
                if let Some(f) = self.membership.fleet() {
                    let selected = self.config.accessory;
                    let tracked = &self.tracked;
                    let acc_keys = &self.membership.accessory_keys;
                    let discovery = &self.discovery;
                    self.activity_preference.hear(
                        bytes,
                        &keys,
                        |pods| {
                            selected == Some(pods)
                                || tracked.contains_key(&pods)
                                || acc_keys.contains_key(&pods)
                        },
                        local,
                        now.unix,
                        |addr| Some(addr) == local || f.members.iter().any(|m| m.address == addr),
                        |r, s| discovery.has_authenticated_session(r, s),
                    );
                }
            } else if let Some(s) = crate::fleet::roster::read(bytes, &keys) {
                self.hear_roster(s, now);
            } else if let Some(m) = crate::fleet::route::read(bytes, &keys) {
                self.hear_route(m, now);
            }
        }
    }
    fn apply_observation(&mut self, obs: Observation, generation: Generation, now: Clock) {
        self.roster_probe.clear_for(generation);
        match obs {
            Observation::Bud { bud, level, charging, place } => {
                let Some(battery) = Battery::new(level, charging) else { return };
                let (in_ear, in_case) = match place {
                    Some(Place::InEar) => (Some(true), Some(false)),
                    Some(Place::Out) => (Some(false), Some(false)),
                    Some(Place::InCase) => (Some(false), Some(true)),
                    None => (None, None),
                };
                match bud {
                    Bud::Headset => self.accessory.headset = Evidence::fresh(battery, now.mono),
                    Bud::Left | Bud::Right => {
                        self.accessory.note_pod(
                            bud == Bud::Right,
                            Pod { battery, in_ear, in_case },
                            now.mono,
                        );
                        self.note_ears(now.mono);
                        self.enforce_connection_admission(now.mono);
                    }
                }
            }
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
                self.observe_source(local, kind, remote, now);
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
            Observation::PeerName { address, label } => self.learn_apple_name(address, &label),
            Observation::PeerPlaying { address, playing } => {
                self.note_peer_playback(address, playing, now)
            }
            Observation::PriorityAcknowledged => {
                self.selected.priority_until = None;
                if self
                    .route_air
                    .pending_admission
                    .as_ref()
                    .is_some_and(|p| p.prereq == crate::daemon::AdmissionPrereq::PriorityAck)
                {
                    self.finish_admission(crate::fleet::route::Answer::Ok, now);
                }
            }
            Observation::PeerReconnect(peer) => self.free_slot(peer, now),
            Observation::Ready => self.control_ready(generation, now),
        }
    }
    pub(crate) fn collect_background_effects(&mut self, now: Clock) -> Vec<Effect> {
        // Release the previous roster's air slot before scheduling its replacement.
        let mut effects = std::mem::take(&mut self.effects.queued);
        self.retry_pending_revocation(now.mono);
        self.retry_pending_admin_clear(now.mono);
        self.retry_pending_legacy_v1_clear(now.mono);
        if std::mem::take(&mut self.apple_labels_dirty) {
            effects.push(Effect::StoreDevices(self.apple_labels.clone()));
        }
        if self.revocation_pending() {
            self.outbox.clear();
            if self.outbound.retire_all() {
                effects.push(Effect::ReleaseAir);
            }
            effects.append(&mut self.effects.queued);
            return effects;
        }
        self.renew_due_peers(now.mono);
        let active = self.enrollment.phase().active();
        if let Some(from) = self.local_address {
            for (to, body) in std::mem::take(&mut self.outbox) {
                if let Some(bytes) = crate::fleet::cppmsg::encode(
                    from,
                    to,
                    &self.local_name,
                    &body,
                    self.enrollment.pake(),
                ) {
                    let repeat = match body {
                        // A later presence triggers a new challenge if the exchange is lost.
                        Letter::RosterCheck {
                            kind: crate::fleet::revalidation::Check::Challenge,
                            ..
                        } => RepeatKind::Check,
                        Letter::RosterCheck {
                            kind: crate::fleet::revalidation::Check::Confirmation,
                            ..
                        } => RepeatKind::CheckReply,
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
        if let Some(source) = self.local_address {
            self.outbound.note_source(source, crate::linux::os::random_array);
        }
        if self.radio_quiet() {
            if !std::mem::replace(&mut self.radio_silenced, true) {
                effects.push(Effect::ReleaseAir);
            }
        } else {
            self.radio_silenced = false;
            let connecting = self.connection.stage() == Stage::Connecting
                && self.connection.may_open(now.mono)
                && self.connection.bluez != Some(true)
                && self.connection.socket != Some(true);
            self.outbound.defer_routine = connecting || (active && self.outbound.has_repeat());
            self.offer_presence(now);
            self.offer_roster(now);
            self.offer_activity(now);
            self.offer_pod_state(now);
            self.queue_outgoing_route(now);
            match self.outbound.due(now.mono) {
                Duty::Publish(Item::Presence(b)) => {
                    if let Some(address) = self.local_address {
                        let mark = self.presence_plan(address, now.mono);
                        self.presence_public_next =
                            mark.public_setup && !crate::fleet::presence::is_public(&b);
                        (self.presence_air.aired, self.presence_air.mark) =
                            (Some(now.mono), Some(mark));
                    }
                    effects.push(Effect::Advertise(b));
                }
                Duty::Publish(Item::Roster(b)) => {
                    self.roster_air.stamp.aired = Some(now.mono);
                    effects.push(Effect::Advertise(b));
                }
                Duty::Publish(
                    Item::Activity(b) | Item::PodState(b) | Item::Letter(b) | Item::Route(b),
                ) => effects.push(Effect::Advertise(b)),
                Duty::Release => effects.push(Effect::ReleaseAir),
                Duty::Hold => {}
            }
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
