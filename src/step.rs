use crate::audio::play::{AudibleStream, PlayerSeen, Profile, StreamSnap};
use crate::audio::route::{Graph, Move, StreamTarget};
use crate::fleet::members::Fleet;
use crate::panel::ipc::Command;
use crate::pods::link::{InterruptReason, Stage};
use crate::pods::reports::Pod;
use crate::pods::setup::{self, Place};
use crate::types::{Address, Battery, Clock, Generation, MonoMs};

use crate::daemon::{AvrcpVolume, Daemon, PodsVolume};

pub enum Input {
    Outputs(Vec<crate::audio::health::Output>),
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
    KeyringStored,
    KeyringFailed,
    KeyringUnlocked {
        fleet: Option<Fleet>,
        keys: Option<std::collections::BTreeMap<Address, crate::fleet::members::AccessoryKeys>>,
    },
    Controller(Address),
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
    ProfilePending(bool),
    Observation(crate::pods::observe::Observation),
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
        id: crate::pods::lifecycle::RequestId,
        ok: bool,
    },
    TransportReply {
        id: crate::pods::lifecycle::RequestId,
        reply: TransportReply,
    },
    BluetoothProfiles(crate::pods::lifecycle::Profiles),
    HandsfreeReply {
        id: crate::pods::lifecycle::RequestId,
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
    StoreWatermark(Vec<u8>),
    StoreActivity(Vec<u8>),
    StoreDevices(std::collections::HashMap<Address, String>),
    Restore(Vec<StreamSnap>),
    WriteKeyring(Fleet),
    WriteControl { accessory: Address, generation: Generation, bytes: Vec<u8> },
    SelectProfile { id: crate::pods::lifecycle::RequestId, card: String, profile: String },
    ConnectTransport { accessory: Address, id: crate::pods::lifecycle::RequestId },
    ConnectHandsfree { accessory: Address, id: crate::pods::lifecycle::RequestId },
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
    WriteSecret { name: String, bytes: Vec<u8> },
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
        let tick = matches!(input, Input::Tick);
        let reply = match input {
            Input::Command(command) => self.handle(command, now).body,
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
                if self.selected.transport_active != active {
                    eprintln!("fleetpodsd: AirPods audio transport active={active}");
                }
                self.selected.transport_active = active;
            }
            Input::Volume { accessory, level } if self.config.accessory == Some(accessory) => {
                let level = AvrcpVolume::new(level);
                let on_accessory = self
                    .output_health
                    .outputs
                    .iter()
                    .find(|output| output.address == Some(accessory))
                    .is_some_and(|output| {
                        (output.volume_percent * 1.27).round() != f64::from(level.raw())
                    });
                let adjusted = if on_accessory {
                    Some(now.unix)
                } else {
                    self.selected.pods_volume.and_then(|v| v.adjusted)
                };
                self.selected.pods_volume = Some(PodsVolume { level, adjusted });
            }
            Input::Transport { .. } | Input::Volume { .. } | Input::Command(_) | Input::Tick => {}
            Input::OutputRestarted { id, ok } => self.output_restarted(id, ok, now),
            Input::OutputStarted { id, ok } => self.output_started(id, ok, now),
            Input::Lid { open } => self.note_lid(open, now.mono),
            Input::LinkFailed { generation, busy } => self.link_failed(generation, busy, now),
            Input::Controller(address) => self.set_local_address(Some(address)),
            Input::KnownAccessory { address, name, connected } => {
                self.note_known_accessory(address, &name, connected, now);
            }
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
                if !known && self.audio.local_playing() && !self.audio.yielded() {
                    self.claim_playback(now);
                }
            }
            Input::Unpaired { address } => self.unpaired(address, now),
            Input::Bonded { address, saved } if self.config.accessory == Some(address) => {
                self.bluetooth_bonded = Some(saved);
            }
            Input::Bonded { .. } => {}
            Input::LinkReleased { accessory, generation, ok } => {
                self.note_link_released(accessory, generation, ok, now);
            }
            Input::Bluez(up) => {
                if !up {
                    self.selected.transport_active = false;
                    self.selected.pods_volume = None;
                }
                self.note_acl(up, now.unix);
                self.note_bluez(up);
            }
            Input::AttachAvailable { generation } => self.attach_available(generation, now.mono),
            Input::ControlSocket { up, generation } => {
                self.control_socket_changed(up, generation, now);
            }
            Input::Accessory { generation, packet }
                if generation == self.connection.generation() =>
            {
                self.feed_accessory(&packet, generation, now);
            }
            Input::Accessory { .. } => {}
            Input::KeyringStored => self.commit_keyring(),
            Input::KeyringUnlocked { fleet, keys } => self.keyring_unlocked(fleet, keys),
            Input::KeyringFailed => {
                if let Some(pending) = self.commit.take() {
                    self.enrollment.note_store_failed(pending.id());
                }
            }
            Input::ProfilePending(pending) => self.note_profile_pending(pending),
            Input::Observation(observation) => {
                self.apply_observation(observation, self.connection.generation(), now);
            }
            Input::Profiles(profiles) => self.set_profiles(profiles),
            Input::ActivateAudio => {
                self.activate_profile();
            }
            Input::Proximity { address, payload } => self.hear_proximity(address, &payload, now),
            Input::NearbyMetadata { address, name, rssi } => {
                self.nearby_pods.metadata(address, &name, rssi, now.mono);
                if self.config.accessory.is_none() {
                    if let Some(report) = self.nearby_pods.selected_report(now.mono) {
                        self.accessory = report;
                    }
                }
            }
            Input::Advertisement(bytes) => self.apply_advertisement(&bytes, now),
            Input::KeyringLocked(locked) => self.set_keyring_locked(locked),
            Input::Microphone { streaming, muted } => self.set_microphone(streaming, muted, now),
            Input::Suspend => {
                self.suspending = true;
                self.interrupt(InterruptReason::Suspend, now);
            }
            Input::Resume => {
                self.suspending = false;
                self.note_link_returned(now.mono);
            }
            Input::BluezLost => {
                self.selected.transport_active = false;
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
            Input::AudioLost => self.audio_server_lost(),
            Input::ProfileResult { id, ok } => self.note_profile(id, ok, now),
            Input::TransportReply { id, reply } => self.note_transport_reply(id, reply, now.mono),
            Input::BluetoothProfiles(profiles) => self.lifecycle.note_profiles(profiles),
            Input::HandsfreeReply { id, ok } => self.lifecycle.note_handsfree(id, ok),
            Input::Streams(streams) => self.output.hold_streams(&streams),
            Input::Players(players) => self.audio.startup_players(&players),
            Input::Player { service, playing } => self.player_changed(service, playing, now),
            Input::Audio(graph) => self.observe_audio_graph(&graph, now),
            Input::AudibleStreams(streams) => self.audible_streams_changed(streams, now),
        }
    }

    fn apply_advertisement(&mut self, bytes: &[u8], now: Clock) {
        if bytes.first() == Some(&1) && bytes.len() >= 13 {
            if let Some(source) = bytes[1..7].try_into().ok().and_then(Address::new) {
                self.refresh_letter_peer(source, now);
            }
        }
        if let Some((source, frame)) = self.radio_inbox.accept(bytes, self.local_address, now.mono)
        {
            if let Some(letter) = crate::fleet::cppmsg::decode(&frame, self.pake.as_ref()) {
                eprintln!("fleetpodsd: fleet letter from {source}");
                self.note_letter_peer(source, crate::fleet::cppmsg::sender_name(&frame), now);
                self.deliver(source, letter, now);
            }
        } else if bytes.first() == Some(&crate::fleet::pod_state::VERSION) {
            self.hear_pod_state(bytes, now);
        } else if bytes.first() == Some(&crate::fleet::activity::VERSION) {
            self.hear_activity(bytes, now);
        } else if let Some(sight) = self.read_presence(bytes, now.unix) {
            self.hear_presence(sight);
        } else if let Some(snapshot) = self.read_roster(bytes) {
            self.hear_roster(snapshot, now);
        } else if let Some(message) = self.read_route(bytes) {
            self.hear_route(message, now);
        }
    }

    fn note_bud(
        &mut self,
        bud: crate::pods::setup::Bud,
        level: u8,
        charging: bool,
        in_ear: Option<bool>,
        in_case: Option<bool>,
        now: MonoMs,
    ) {
        let Some(battery) = Battery::new(level, charging) else {
            return;
        };
        match bud {
            crate::pods::setup::Bud::Headset => {
                self.accessory.note_headset(battery, now);
            }
            crate::pods::setup::Bud::Left => {
                self.note_pod(false, Pod { battery, in_ear, in_case }, now);
            }
            crate::pods::setup::Bud::Right => {
                self.note_pod(true, Pod { battery, in_ear, in_case }, now);
            }
        }
    }

    pub(crate) fn begin_setup(&mut self, generation: Generation, now: Clock) {
        if let Some(hello) = self.connection.begin_setup(generation, now.mono) {
            self.effects.control_out.push((generation, hello.to_vec()));
        }
    }

    fn feed_accessory(&mut self, packet: &[u8], generation: Generation, now: Clock) {
        if self.hear_microphone(packet, now.mono) {
            self.note_control_response(generation);
            return;
        }
        let (follow, observations) =
            self.connection.observe(packet, generation, self.local_address, now.mono);
        if let Some(follow) = follow {
            self.effects.control_out.push((generation, follow.bytes().to_vec()));
            if follow == setup::FollowUp::Notifications {
                self.effects.control_out.push((generation, setup::request_keys().to_vec()));
            }
        }
        for observation in observations {
            self.apply_observation(observation, generation, now);
        }
    }

    fn apply_observation(
        &mut self,
        observation: crate::pods::observe::Observation,
        generation: Generation,
        now: Clock,
    ) {
        use crate::pods::observe::Observation;
        self.note_control_response(generation);
        match observation {
            Observation::Bud { bud, level, charging, place } => {
                let (in_ear, in_case) = place_of(place);
                self.note_bud(bud, level, charging, in_ear, in_case, now.mono);
            }
            Observation::HeadWear { primary, secondary } => {
                let previous = self.accessory.wear_state();
                self.accessory.note_control_head_wear(primary, secondary, now.mono);
                self.note_ears(now.mono);
                if previous != self.accessory.wear_state() {
                    eprintln!("fleetpodsd: {} control head wear primary={primary:?} secondary={secondary:?}",
                        self.accessory.model.display_name());
                }
            }
            Observation::CaseBattery { level, charging } => {
                self.note_case_battery(level, charging, now.mono);
            }
            Observation::Ownership(local) => self.observe_ownership(local, now),
            Observation::Source { local, kind, remote } => {
                self.observe_source(local, kind, remote, now);
            }
            Observation::Noise(mode) => self.note_noise_report(mode, now.mono),
            Observation::Identity { name, model } => {
                let sku = if model.is_empty() { self.accessory.sku.clone() } else { model };
                if !name.is_empty() || !sku.is_empty() {
                    self.set_identity(name, &sku);
                }
            }
            Observation::Keys { irk, encryption } => {
                let keys = crate::fleet::members::AccessoryKeys { irk, encryption };
                if let Some(address) = self.config.accessory {
                    if self.membership.accessory_keys(address) != Some(&keys) {
                        self.set_accessory_keys(address, keys);
                        self.queue_accessory_keys();
                    }
                }
            }
            Observation::PodPeers { peers, owner } => {
                self.note_pod_peers(peers, now.unix);
                if let (Some(owner), Some(local)) = (owner, self.local_address) {
                    if owner != local {
                        if self.accessory.remote_address.known().is_some_and(|prev| *prev != owner)
                            && self.accessory.source.known().is_some_and(|source| !source.local)
                        {
                            self.accessory.source = crate::types::Evidence::Unknown;
                        }
                        self.note_remote(owner, now.mono);
                    }
                    eprintln!("fleetpodsd: media event source=airpods-roster owner={owner}");
                    self.observe_ownership(owner == local, now);
                }
            }
            Observation::PeerName { address, label } => self.learn_apple_name(address, &label),
            Observation::PeerPlaying { address, playing } => {
                self.note_peer_playback(address, playing, now);
            }
            Observation::PriorityAcknowledged => {
                self.note_priority_ack();
                self.note_pair_reserved(now);
            }
            Observation::PeerReconnect(peer) => self.free_slot(peer, now),
            Observation::Ready => self.control_ready(generation, now),
        }
    }

    pub(crate) fn collect_background_effects(&mut self, now: Clock) -> Vec<Effect> {
        let mut effects = Vec::new();
        if let Some(labels) = self.take_apple_names() {
            effects.push(Effect::StoreDevices(labels));
        }
        if let Some(from) = self.local_address {
            for outbound in self.take_letters() {
                let Some(bytes) = crate::fleet::cppmsg::encode(
                    from,
                    outbound.to,
                    &self.local_name,
                    &outbound.body,
                    self.pake.as_ref(),
                ) else {
                    eprintln!("fleetpodsd: fleet letter to {} was not sealed", outbound.to);
                    continue;
                };
                eprintln!("fleetpodsd: fleet letter to {}", outbound.to);
                self.outbound.push(outbound.to, bytes.clone());
                effects.push(Effect::Send { to: outbound.to, bytes });
            }
        }
        if !self.enrollment.phase().active() {
            self.pake = None;
            self.offer = None;
        } else {
            self.outbox.clear();
        }
        if let Some(effect) = self.pace_listen() {
            effects.push(effect);
        }
        self.note_radio_source();
        if self.radio_quiet() {
            if !self.radio_silenced {
                self.radio_silenced = true;
                effects.push(Effect::ReleaseAir);
            }
        } else {
            self.radio_silenced = false;
            let connecting = self.connection.stage() == Stage::Connecting
                && self.connection.may_open(now.mono)
                && self.connection.bluez() != Some(true)
                && self.connection.socket_up() != Some(true);
            if self.outbound.defer_routine(connecting) {
                eprintln!(
                    "fleetpodsd: routine fleet advertisements {}",
                    if connecting { "deferred while Bluetooth connects" } else { "resumed" }
                );
            }
            self.offer_presence(now);
            self.offer_roster(now);
            self.offer_activity(now);
            self.offer_pod_state(now);
            self.queue_outgoing_route(now);
            use crate::fleet::radio::{Duty, Item};
            match self.outbound.due(now.mono) {
                Duty::Publish(Item::Presence(bytes)) => {
                    self.note_presence_aired(now.mono);
                    effects.push(Effect::Advertise(bytes));
                }
                Duty::Publish(Item::Roster(bytes)) => {
                    self.note_roster_aired(now.mono);
                    effects.push(Effect::Advertise(bytes));
                }
                Duty::Publish(Item::Activity(bytes)) => {
                    if connecting {
                        eprintln!("fleetpodsd: airing changed connector preference while Bluetooth connects");
                    }
                    effects.push(Effect::Advertise(bytes));
                }
                Duty::Publish(Item::PodState(bytes) | Item::Letter(bytes) | Item::Route(bytes)) => {
                    effects.push(Effect::Advertise(bytes));
                }
                Duty::Release => {
                    if connecting {
                        eprintln!(
                            "fleetpodsd: released fleet advertisement while Bluetooth connects"
                        );
                    }
                    effects.push(Effect::ReleaseAir);
                }
                Duty::Hold => {}
            }
        }
        if let Some(bytes) = self.activity_preference.take_save() {
            effects.push(Effect::StoreActivity(bytes));
        }
        if let Some(bytes) = self.take_roster_watermark() {
            effects.push(Effect::StoreWatermark(bytes));
        }
        if self.effects.follow_link {
            self.effects.follow_link = false;
            effects.push(Effect::FollowLink);
        }
        if self.effects.keyring_dirty {
            self.effects.keyring_dirty = false;
            if let Some(fleet) = self.commit.fleet() {
                effects.push(Effect::WriteKeyring(fleet));
            }
        }
        if let Some(accessory) = self.effects.disconnect_accessory.take() {
            effects.push(Effect::Disconnect { accessory });
        }
        if let Some(accessory) = self.effects.select_accessory.take() {
            effects.push(Effect::SelectAccessory { accessory });
        }
        let accessory = self.config.accessory;
        for (generation, bytes) in std::mem::take(&mut self.effects.control_out) {
            if let Some(accessory) = accessory {
                effects.push(Effect::WriteControl { accessory, generation, bytes });
            }
        }
        for (name, bytes) in std::mem::take(&mut self.effects.secret_out) {
            effects.push(Effect::WriteSecret { name, bytes });
        }
        effects
    }

    fn pace_listen(&mut self) -> Option<Effect> {
        let want = self.local_address.is_some() && !self.radio_quiet();
        if want == self.listening {
            return None;
        }
        self.listening = want;
        Some(if want { Effect::Listen } else { Effect::StopListen })
    }

    fn commit_keyring(&mut self) {
        let Some(pending) = self.commit.take() else {
            return;
        };
        let id = pending.id();
        if let Err(reject) = self.persist_enrollment(id) {
            self.reject_enrollment(id, reject);
            return;
        }
        match pending {
            crate::fleet::commit::Pending::Grant { to, id, confirm, proposal } => {
                self.send(to, crate::fleet::letter::Letter::Grant { id, confirm, proposal });
            }
            crate::fleet::commit::Pending::Saved { to, id, proposal } => {
                self.send(
                    to,
                    crate::fleet::letter::Letter::Saved { id, members: proposal.members.clone() },
                );
            }
        }
    }
}

fn place_of(place: Option<Place>) -> (Option<bool>, Option<bool>) {
    match place {
        Some(Place::InEar) => (Some(true), Some(false)),
        Some(Place::Out) => (Some(false), Some(false)),
        Some(Place::InCase) => (Some(false), Some(true)),
        None => (None, None),
    }
}
