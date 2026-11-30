use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use serde_json::Value;

use crate::audio::health::Health;
use crate::audio::mic::{self, Microphone};
use crate::audio::play::{Audio, PlayReply};
use crate::audio::queue::{MicConsumer, MicPath, MicProducer};
use crate::audio::route::{Graph, Router};
use crate::audio::seat::{Holder, Inputs as SeatInputs, Resolved, Seat};
use crate::fleet::activity::{Preference as ActivityPref, Record as ActivityRecord};
use crate::fleet::airtime::{PresenceAir, PresenceDue, PresenceMark, RosterAir, RosterMark};
use crate::fleet::commit::Commit;
use crate::fleet::crypto::Pake;
use crate::fleet::enroll::{Enrollment, Phase as EnrollPhase};
use crate::fleet::letter::{Letter, Outbound};
use crate::fleet::members::{AccessoryKeys, Fleet, Membership, Proposal, Reject};
use crate::fleet::nearby::Discovery;
use crate::fleet::pod_state::{Identity as PodStateId, Packet as PodStatePacket, Sharing};
use crate::fleet::presence::{self, FleetKeys, Sight};
use crate::fleet::radio::{Inbox, Schedule};
use crate::fleet::roster::{Ingest, Peers, RosterReport};
use crate::fleet::roster_air::{self, RosterFlag, Snapshot as RosterSnapshot};
use crate::fleet::route::{Admit, Phase, Routing};
use crate::fleet::route_air::{self, Answer, Kind as RouteKind, Message as RouteMessage};
use crate::linux::keyring::{KeyringCleared, KeyringStoredFleet};
use crate::linux::os;
use crate::panel::ipc::{Command, FleetCommand, Response};
use crate::panel::status;
use crate::pods::air;
use crate::pods::lifecycle::Lifecycle;
use crate::pods::link::{Connection, InterruptReason, Stage};
use crate::pods::nearby::Nearby;
use crate::pods::prefs::{Config, PairPrefs};
use crate::pods::reports::{Accessory, Placement, Pod, SourceKind};
use crate::pods::setup;
use crate::types::{
    code, Address, Battery, Clock, Code, Evidence, FleetId, Generation, HostId, InvitationId,
    LidState, Model, MonoMs, NoiseMode, SessionId, UnixMs,
};

mod reopen;
mod session;

#[cfg(feature = "formal")]
pub mod formal_reopen {
    pub use super::reopen::{ReopenHold, OUTSIDE_PLAYING_HOLD_MS};
    pub const REOPEN_HOLD_MS: u64 = super::REOPEN_HOLD_MS;
}

const ADVERTISED_SELF_MS: u64 = 1_500;
const SLOT_HOLD_MS: u64 = 30_000;
const DISPLACEMENT_HOLD_MS: u64 = 5_000;
const ROSTER_PROBE_MS: u64 = 5_000;
const ROSTER_PROBE_INTERVAL_MS: u64 = 15_000;
const REOPEN_HOLD_MS: u64 = 15_000;
const REJOIN_DELAY_MS: u64 = 2_000;
const REJOIN_WINDOW_MS: u64 = 20_000;
const JOIN_WITNESS_MS: u64 = 30_000;

#[derive(Default)]
pub(crate) struct PendingEffects {
    pub control_out: Vec<(Generation, Vec<u8>)>,
    pub secret_out: Vec<(String, Vec<u8>)>,
    pub drop_link: bool,
    pub remove_device: Option<Address>,
    pub select_accessory: Option<Option<Address>>,
    pub disconnect_accessory: Option<Address>,
    pub pause_players: Vec<String>,
    pub resume_players: Vec<String>,
    pub recheck_audio: bool,
    pub keyring_dirty: bool,
    pub follow_link: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AvrcpVolume(u8);

impl AvrcpVolume {
    pub(crate) const MAX: u8 = 127;
    pub(crate) const fn new(raw: u8) -> Self {
        Self(if raw > Self::MAX { Self::MAX } else { raw })
    }
    pub(crate) const fn raw(self) -> u8 {
        self.0
    }
    pub(crate) const fn percent(self) -> u32 {
        (self.0 as u32 * 100 + 63) / Self::MAX as u32
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PodsVolume {
    pub(crate) level: AvrcpVolume,
    pub(crate) adjusted: Option<UnixMs>,
}

struct MicRing {
    producer: MicProducer,
    consumer: Option<MicConsumer>,
}

impl Default for MicRing {
    fn default() -> Self {
        let (producer, consumer) = crate::audio::queue::spsc();
        Self { producer, consumer: Some(consumer) }
    }
}

#[derive(Default)]
pub(crate) struct SelectedAccessory {
    pub(crate) staged_controls: Vec<Vec<u8>>,
    pub(crate) priority_until: Option<MonoMs>,
    pub(crate) transport_active: bool,
    pub(crate) pods_volume: Option<PodsVolume>,
    pub(crate) advertised_self_at: [Option<MonoMs>; 2],
    pub(crate) pair_audio_owner: Option<Address>,
    pub(crate) peers_seated: Vec<Address>,
    pub(crate) held_peers: Vec<Address>,
    pub(crate) held_reporter: Option<Address>,
    pub(crate) pod_list_seen: bool,
    pub(crate) pod_order: Vec<Address>,
    pub(crate) pod_order_seen: bool,
    pub(crate) acl_up_at: Option<UnixMs>,
    pub(crate) case_opened_at: Option<MonoMs>,
    pub(crate) introduced_peers: (Generation, Vec<Address>),
    pub(crate) peer_media_sent: HashMap<Address, bool>,
    pub(crate) worn: Option<(bool, MonoMs)>,
    pub(crate) inserted_at: Option<MonoMs>,
}

#[derive(Default)]
pub(crate) struct RouteAirState {
    seq: u64,
    tx: Option<u64>,
    air_at: Option<MonoMs>,
    wait_from: Option<MonoMs>,
    water: Vec<(Address, [u8; 16], u64)>,
    seen: Vec<(Address, [u8; 16], u64, RouteKind, u64)>,
    reply: Option<(Address, [u8; 16], u64, Vec<u8>)>,
    pub(crate) pending_admission: Option<PendingAdmission>,
    packet: Option<Vec<u8>>,
    block: Option<&'static str>,
    connection: Option<Vec<u8>>,
}

impl RouteAirState {
    fn clear_tx(&mut self) {
        self.tx = None;
        self.air_at = None;
        self.wait_from = None;
        self.packet = None;
        self.block = None;
        self.connection = None;
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

pub(crate) struct PendingAdmission {
    pub(crate) request: RouteMessage,
    pub(crate) until: MonoMs,
    pub(crate) release: Option<Generation>,
}

#[derive(Clone, Copy)]
enum ActivityTarget {
    None,
    One(Address),
    Several,
}

pub(crate) struct InvitationSave {
    enrollment: Enrollment,
    offer: Option<Vec<u8>>,
    pake: Option<Pake>,
}

#[derive(Default)]
pub struct Daemon {
    session: session::Session,
    pub(crate) local_name: String,
    pub(crate) local_address: Option<Address>,
    pub(crate) config: Config,
    pub(crate) bluetooth_bonded: Option<bool>,
    pub(crate) connection: Connection,
    pub(crate) accessory: Accessory,
    pub(crate) tracked: BTreeMap<Address, Accessory>,
    pub(crate) nearby_pods: Nearby,
    pub(crate) audio: Audio,
    pub(crate) discovery: Discovery,
    pub(crate) peers: Peers,
    pub(crate) membership: Membership,
    pub(crate) enrollment: Enrollment,
    pub(crate) routing: Routing,
    pub(crate) microphone: Microphone,
    pub(crate) mic_path: Arc<MicPath>,
    mic_ring: MicRing,
    mic_decoder: Option<crate::audio::eld::Decoder>,
    mic_started: bool,
    mic_source: Option<(Address, u32, String)>,
    pub(crate) outbox: Vec<Outbound>,
    pub(crate) pake: Option<Pake>,
    pub(crate) offer: Option<Vec<u8>>,
    pub(crate) keyring_locked: bool,
    pub(crate) effects: PendingEffects,
    pub(crate) commit: Commit,
    priority_generation: u64,
    pub(crate) seat: Seat,
    pub(crate) hold: reopen::ReopenHold,
    pub(crate) lifecycle: Lifecycle,
    pub(crate) selected: SelectedAccessory,
    pub(crate) output: Router,
    pub(crate) last_graph: Option<Graph>,
    pub(crate) output_health: Health,
    pub(crate) radio_inbox: Inbox,
    pub(crate) outbound: Schedule,
    pub(crate) presence_air: PresenceAir,
    pub(crate) listening: bool,
    pub(crate) suspending: bool,
    pub(crate) adapter_down: bool,
    pub(crate) radio_silenced: bool,
    air_session: [u8; 16],
    session_fleet: Option<FleetId>,
    roster_air: RosterAir,
    roster_change_queued: Option<MonoMs>,
    pub(crate) roster_dirty: bool,
    local_use: Option<UnixMs>,
    pub(crate) pod_peers: Vec<Address>,
    pub(crate) pod_peers_known: bool,
    pub(crate) pod_peers_at: Option<UnixMs>,
    roster_probe: Option<(Generation, MonoMs)>,
    roster_probe_after: Option<MonoMs>,
    pub(crate) apple_labels: HashMap<Address, String>,
    pub(crate) apple_labels_dirty: bool,
    peer_playback: HashMap<Address, (bool, MonoMs)>,
    idle_claimed: Option<(Address, MonoMs)>,
    activity_at: Option<MonoMs>,
    pub(crate) activity_preference: ActivityPref,
    pub(crate) pod_state: Sharing,
    pub(crate) route_air: RouteAirState,
}

impl Daemon {
    pub fn new(local_name: impl Into<String>) -> Self {
        let mut air_session = [0u8; 16];
        let _ = os::random_bytes(&mut air_session);
        Self { local_name: local_name.into(), air_session, ..Self::default() }
    }

    pub fn take_mic_consumer(&mut self) -> Option<MicConsumer> {
        self.mic_ring.consumer.take()
    }

    pub fn load_apple_names(&mut self) {
        self.apple_labels = crate::devices::load();
    }

    fn fleet_keys(&self) -> Option<FleetKeys> {
        self.membership.fleet().map(|f| FleetKeys { id: f.id.bytes(), key: *f.key.as_bytes() })
    }

    pub fn select_accessory(&mut self, address: Option<Address>) {
        if self.config.accessory != address {
            self.bluetooth_bonded = None;
            self.activity_preference.select_accessory(address);
            self.pod_state.scope(None);
            self.outbound.clear_pod_state();
            self.effects.select_accessory = Some(address);
        }
        self.config.accessory = address;
    }

    pub(crate) fn activate_accessory(&mut self, address: Address, now: Clock) {
        if self.config.accessory == Some(address) {
            return;
        }
        let switched = self.config.accessory.is_some();
        if let Some(old) = self.config.accessory {
            self.config.saved_prefs.insert(old, self.config.live_prefs());
            let mut report = std::mem::take(&mut self.accessory);
            report.drop_control_reports();
            report.bluez_connected = false;
            self.tracked.insert(old, report);
            if !matches!(self.connection.stage(), Stage::Idle | Stage::Waiting) {
                self.effects.disconnect_accessory = Some(old);
            }
            self.reset_selected_accessory();
        }
        if let Some(mut report) = self.tracked.remove(&address) {
            report.bluez_connected = false;
            self.accessory = report;
        } else if let Some(report) = self.nearby_pods.report_for_pairing(address, now.mono) {
            self.accessory = report;
        }
        match self.config.saved_prefs.remove(&address) {
            Some(prefs) => self.config.apply_prefs(prefs),
            None if switched => self.config.apply_prefs(PairPrefs::new()),
            None => {}
        }
        self.accessory.pairing_at = None;
        self.hold.clear();
        self.select_accessory(Some(address));
    }

    fn reset_selected_accessory(&mut self) {
        self.drop_reports();
        self.connection.interrupt(InterruptReason::Switch);
        self.connection.wait_for_request();
        self.connection.note_bluez(false);
        self.session.reset_accessory();
        self.seat = Seat::new();
        self.lifecycle = Lifecycle::default();
        self.output.release();
        self.output.fail_acquisition();
        self.routing.restart();
        self.route_air.pending_admission = None;
        self.route_air.clear_tx();
        self.effects.control_out.clear();
        self.selected = SelectedAccessory::default();
        self.hold.clear();
        self.audio.reset_accessory();
        self.output_health.forget_server();
    }

    pub fn set_local_address(&mut self, address: Option<Address>) {
        self.local_address = address;
        self.note_radio_source();
    }

    pub(crate) fn note_radio_source(&mut self) {
        let Some(source) = self.local_address else { return };
        self.outbound.note_source(source, || {
            let mut id = [0u8; 8];
            os::random_bytes(&mut id).ok().map(|_| id)
        });
    }

    pub fn set_identity(&mut self, name: impl Into<String>, sku: &str) {
        self.accessory.set_identity(name, sku);
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
    }
    pub fn membership(&self) -> &Membership {
        &self.membership
    }
    pub fn routing(&self) -> &Routing {
        &self.routing
    }
    pub fn audio(&self) -> &Audio {
        &self.audio
    }
    pub fn microphone(&self) -> &Microphone {
        &self.microphone
    }

    pub fn status_value(&self, now: Clock) -> Value {
        status::project(self, now)
    }

    pub fn status_line(&self, now: Clock) -> String {
        let mut text = self.status_value(now).to_string();
        text.push('\n');
        text
    }

    pub fn handle(&mut self, command: Command, now: Clock) -> Response {
        match command {
            Command::Status => Response::line(self.status_line(now)),
            Command::FleetReset => Response::line("error: fleet reset requires the keyring worker"),
            Command::Activity => self.activity(None, now),
            Command::ActivityAt(at) => self.activity(Some(at), now),
            Command::DeskIdle { idle, at } => self.desk_idle(idle, at, now),
            Command::Connect => self.connect(now),
            Command::AudioReset => self.reset_audio_output(),
            Command::ReconnectPeer => self.reconnect_peer(now),
            Command::HandoffRelease => self.release(now),
            Command::HandoffClaim => self.claim_handoff(now),
            Command::Noise(mode) => {
                self.request_noise(mode);
                Response::none()
            }
            Command::Adaptive(level) => {
                if self.accessory.model == Model::Unknown
                    || self.accessory.model.supports_adaptive()
                {
                    self.config.adaptive = Some(level);
                    self.queue_setting(setup::adaptive_level(level));
                }
                Response::none()
            }
            Command::Conversation(enabled) => {
                if self.accessory.model == Model::Unknown
                    || self.accessory.model.supports_conversation_awareness()
                {
                    self.config.conversation = Some(enabled);
                    self.queue_setting(setup::conversation(enabled));
                }
                Response::none()
            }
            Command::OneBud(enabled) => {
                if self.accessory.model == Model::Unknown
                    || self.accessory.model.supports_one_bud_anc()
                {
                    self.config.one_bud = Some(enabled);
                    self.queue_setting(setup::one_bud(enabled));
                }
                Response::none()
            }
            Command::Ear(behavior) => {
                self.config.ear = behavior;
                Response::none()
            }
            Command::Fleet(Ok(cmd)) => self.fleet(cmd, now),
            Command::Fleet(Err(())) => Response::line("error: invalid fleet JSON"),
            Command::Playback(Ok(event)) => self.playback(&event, now),
            Command::Playback(Err(())) => Response::line("invalid_json"),
            Command::Reopen => Response::line("error: this daemon runs headless and has no window"),
            Command::ScanPause | Command::ScanResume => {
                Response::line("error: discovery control is not available")
            }
            Command::Disconnect => {
                self.disconnect_session(now);
                Response::line("ok")
            }
            Command::Forget => self.forget(now),
            Command::Select(address) => {
                if self.config.accessory == Some(address) {
                    Response::line("ok")
                } else if self.tracked.contains_key(&address)
                    || self.membership.accessory_keys_ready(address)
                {
                    self.activate_accessory(address, now);
                    Response::line("ok")
                } else {
                    Response::line("error: unknown accessory")
                }
            }
            Command::NoiseCycle => {
                self.cycle_noise();
                Response::none()
            }
            Command::Solo => self.send_priority(None, now),
            Command::Priority(peer) => match Address::parse(peer.trim()) {
                Some(addr) => self.send_priority(Some(addr), now),
                None => Response::line("invalid_address"),
            },
            Command::Incoming(Ok(request)) => self.incoming_route(&request, now),
            Command::Incoming(Err(())) => incoming_reply(false, "invalid_json", 0),
            Command::Unknown => Response::none(),
        }
    }

    pub fn note_bluez(&mut self, up: bool) {
        self.connection.note_bluez(up);
    }

    pub(crate) fn note_acl(&mut self, up: bool, now: UnixMs) {
        if !up {
            self.selected.pod_order.clear();
            self.selected.pod_order_seen = false;
            self.selected.acl_up_at = None;
        } else if self.connection.bluez() == Some(false) {
            self.selected.acl_up_at = Some(now);
        }
    }

    fn join_order(&mut self, peers: &[Address], now: UnixMs) -> Vec<Address> {
        self.selected.pod_order.retain(|p| peers.contains(p));
        if self.selected.pod_order.is_empty() {
            let joined = self
                .selected
                .acl_up_at
                .is_some_and(|at| now.0.saturating_sub(at.0) <= JOIN_WITNESS_MS);
            let local = self.local_address.filter(|l| joined && peers.contains(l));
            self.selected.pod_order = peers.iter().copied().filter(|p| Some(*p) != local).collect();
            if let Some(local) = local {
                self.selected.pod_order.push(local);
            } else {
                self.selected.pod_order.sort_by_key(|p| p.bytes());
            }
            self.selected.pod_order_seen = local.is_some() || peers.len() < 2;
        } else {
            if self.selected.pod_order.len() < 2 {
                self.selected.pod_order_seen = true;
            }
            for &peer in peers {
                if !self.selected.pod_order.contains(&peer) {
                    self.selected.pod_order.push(peer);
                }
            }
        }
        self.selected.pod_order.clone()
    }

    fn follow_roster_order(&mut self, reported: &[Address]) {
        let same = reported.len() == self.selected.pod_order.len()
            && reported.iter().all(|p| self.selected.pod_order.contains(p));
        if self.selected.pod_order_seen || !same || reported == self.selected.pod_order.as_slice() {
            return;
        }
        self.selected.pod_order = reported.to_vec();
        if self.pod_peers.len() == reported.len()
            && reported.iter().all(|p| self.pod_peers.contains(p))
        {
            self.pod_peers = reported.to_vec();
            self.roster_dirty = true;
        }
    }

    fn pod_pair_other(&self) -> Option<Address> {
        let local = self.local_address?;
        (self.pod_peers_known && self.pod_peers.len() == 2 && self.pod_peers.contains(&local))
            .then(|| self.pod_peers.iter().copied().find(|p| *p != local))
            .flatten()
    }

    fn consider_apple_displacement(&mut self, now: MonoMs) {
        if self.hold.is_displaced() || self.seat.held() || self.routing.phase().busy() {
            return;
        }
        if let Some(other) = self.pod_pair_other().filter(|o| !self.membership.contains(*o)) {
            let playing = self.peer_playback.get(&other).is_some_and(|(p, _)| *p);
            self.hold.mark_displaced(
                playing.then(|| now.saturating_add(reopen::OUTSIDE_PLAYING_HOLD_MS)),
            );
        }
    }

    fn consider_reopen_order(&mut self) {
        if let Some(other) = self.pod_pair_other() {
            if self.membership.contains(other) && self.selected.pair_audio_owner == Some(other) {
                self.hold.wait_for_owner();
            }
        }
    }

    pub(crate) fn note_link_returned(&mut self, at: MonoMs) {
        if self.radio_quiet()
            || self.connection.interrupt_reason() == Some(InterruptReason::LinkLost)
            || self.connection.arm_resume(at.saturating_add(crate::pods::link::RESUME_GRACE_MS))
        {
            return;
        }
        self.effects.follow_link = true;
    }

    pub(crate) fn radio_quiet(&self) -> bool {
        self.suspending || self.adapter_down
    }

    pub fn note_ownership(&mut self, local: bool, at: MonoMs) {
        self.accessory.note_ownership(local, at);
        if let (Some(local_addr), Some(other)) = (self.local_address, self.pod_pair_other()) {
            if self.membership.contains(other) {
                self.selected.pair_audio_owner = Some(if local { local_addr } else { other });
            }
        }
        if local && self.idle_claimed.is_some_and(|(_, req)| at >= req) {
            self.idle_claimed = None;
            self.audio.clear_yield();
            self.seat.mark_local_owned();
        }
    }

    pub fn note_source(&mut self, local: bool, kind: u8, at: MonoMs) {
        self.idle_claimed = None;
        self.accessory.note_source(local, kind, at);
        if local {
            self.selected.peer_media_sent.clear();
        }
    }

    pub fn note_pod(&mut self, right: bool, pod: Pod, at: MonoMs) {
        self.accessory.note_pod(right, pod, at);
        self.note_ears(at);
        self.enforce_connection_admission(at);
    }

    fn note_wearing(&mut self, at: MonoMs) {
        const OUT_SETTLE_MS: u64 = 1_000;
        let Some(worn) = self.accessory.wearing() else { return };
        if !worn {
            self.selected.inserted_at = None;
        }
        match self.selected.worn {
            Some((prev, _)) if prev == worn => {}
            Some((false, since)) if at.saturating_since(since) >= OUT_SETTLE_MS => {
                self.selected.inserted_at = Some(at);
                self.selected.worn = Some((true, at));
            }
            _ => self.selected.worn = Some((worn, at)),
        }
    }

    pub(crate) fn pairing_elsewhere(&self, now: MonoMs) -> bool {
        self.config.accessory.is_some_and(|a| self.membership.accessory_keys_ready(a))
            && self.accessory.pairing_at.is_some_and(|at| now.saturating_since(at) < 3_000)
    }

    pub(crate) fn read_presence(&self, bytes: &[u8], now: UnixMs) -> Option<Sight> {
        presence::observe(bytes, self.local_address, now, self.fleet_keys().as_ref())
    }

    pub(crate) fn note_letter_peer(
        &mut self,
        from: Address,
        name: Option<String>,
        refresh_only: bool,
        now: Clock,
    ) {
        if self.local_address == Some(from) || self.membership.contains(from) {
            return;
        }
        let known =
            self.discovery.hosts().iter().find(|h| h.address == from).map(|h| h.name.clone());
        let name = if refresh_only {
            known
        } else {
            name.filter(|n| crate::types::valid_name(n)).or(known).or_else(|| {
                let (peer, peer_name) = self.enrollment.peer()?;
                (peer == from).then(|| peer_name.to_string())
            })
        };
        if let Some(name) = name.filter(|n| !n.is_empty()) {
            self.discovery.observe(host_id(Some(from)), from, name, now.unix, false, None);
        }
    }

    pub(crate) fn hear_presence(&mut self, sight: Sight) {
        if !sight.authenticated
            && sight.enrolled != Some(false)
            && self.membership.contains(sight.address)
        {
            return;
        }
        let host = host_id(Some(sight.address));
        self.discovery.observe_presence(sight, host);
    }

    pub(crate) fn offer_presence(&mut self, now: Clock) {
        let Some(address) = self.local_address else {
            self.outbound.clear_presence();
            return;
        };
        let mark = self.presence_plan(address, now.mono);
        let Some(due) = self.presence_air.due(&mark, now.mono, presence::REFRESH_MS) else {
            return;
        };
        let frame = match (self.fleet_keys(), due) {
            (Some(keys), PresenceDue::Sealed) => {
                presence::advertise_sealed(address, &self.local_name, now.unix, &keys, mark.session)
            }
            _ => presence::advertise_setup(
                address,
                &self.local_name,
                now.unix,
                (!self.keyring_locked).then_some(self.membership.fleet().is_some()),
            ),
        };
        match frame {
            Some(frame) if mark.handoff => self.outbound.offer_handoff_presence(frame),
            Some(frame) => self.outbound.offer(frame),
            None => self.outbound.clear_presence(),
        }
    }

    fn presence_plan(&mut self, address: Address, now: MonoMs) -> PresenceMark {
        let fleet = self.membership.fleet().map(|f| f.id);
        let session = fleet.map(|id| self.routing_session(Some(id)));
        let handoff = self.routing.phase().busy() || self.outbound.has_live_route(now);
        PresenceMark { address, name: self.local_name.clone(), fleet, session, handoff }
    }

    fn routing_session(&mut self, fleet: Option<FleetId>) -> [u8; 16] {
        if self.session_fleet != fleet {
            self.session_fleet = fleet;
            let mut bytes = [0u8; 16];
            if os::random_bytes(&mut bytes).is_err() {
                bytes = [0; 16];
            }
            self.air_session = bytes;
        }
        self.air_session
    }

    pub(crate) fn offer_roster(&mut self, now: Clock) {
        let Some((fleet, mut air)) = self.roster_snapshot(now) else {
            self.outbound.clear_roster();
            return;
        };
        let mark = RosterMark {
            fleet,
            session: air.session,
            accessory: air.accessory,
            peers: air.peers.clone(),
            audio_source: air.audio_source,
            flag: air.flag,
        };
        let assessment = self.roster_air.assess(&mark, now.mono, presence::REFRESH_MS);
        if !assessment.changed && (!assessment.aged || self.outbound.has_roster()) {
            return;
        }
        air.sequence = self.roster_air.next_seq();
        let Some(keys) = self.fleet_keys() else {
            self.outbound.clear_roster();
            return;
        };
        match roster_air::advertise(&air, &keys) {
            Some(frame) => {
                if assessment.peers_changed {
                    let names = air
                        .peers
                        .iter()
                        .copied()
                        .map(Address::display)
                        .collect::<Vec<_>>()
                        .join(" ");
                    eprintln!("fleetpodsd: telling the fleet the roster is {names}");
                }
                if assessment.changed && self.roster_air.has_mark() {
                    self.roster_change_queued = Some(now.mono);
                    if air.flag.is_intent() {
                        self.outbound.offer_roster_intent(frame);
                    } else {
                        self.outbound.offer_roster_change(frame);
                    }
                } else {
                    self.outbound.offer_roster(frame);
                }
                self.roster_air.note_queued(mark);
            }
            None => self.outbound.clear_roster(),
        }
    }

    fn roster_snapshot(&mut self, now: Clock) -> Option<(FleetId, RosterSnapshot)> {
        let reporter = self.local_address?;
        let fleet = self.membership.fleet()?.id;
        let accessory = self.config.accessory?;
        let session = self.routing_session(Some(fleet));
        if session == [0; 16] || now.unix.0 == 0 {
            return None;
        }
        let peers = if self.selected.pod_list_seen || self.pod_peers_known {
            self.pod_broadcast(now)
        } else {
            self.seated_members()
        };
        let (audio_source, audio_idle) = self.roster_audio(now);
        let audio_source = audio_source.filter(|owner| peers.contains(owner));
        if let (Some(report), Some(at)) =
            (self.accessory.source.known(), self.accessory.source.at())
        {
            if report.local {
                let observed = now.unix_at(at);
                if self.local_use.is_none_or(|prev| observed > prev) {
                    self.local_use = Some(observed);
                }
            }
        }
        let last_use = UnixMs(self.local_use.unwrap_or(UnixMs(0)).0.min(now.unix.0));
        let flag = if self.roster_intent(now) && audio_source != Some(reporter) {
            RosterFlag::Intent
        } else if audio_idle && audio_source.is_some() {
            RosterFlag::AudioIdle
        } else {
            RosterFlag::Plain
        };
        Some((
            fleet,
            RosterSnapshot {
                reporter,
                session,
                sequence: 0,
                sent: now.unix,
                accessory,
                peers,
                audio_source,
                last_use,
                flag,
            },
        ))
    }

    pub(crate) fn note_roster_aired(&mut self, now: MonoMs) {
        self.roster_air.note_aired(now);
        if let Some(queued) = self.roster_change_queued.take() {
            eprintln!(
                "fleetpodsd: changed roster published sequence={} queue_ms={}",
                self.roster_air.seq(),
                now.saturating_since(queued)
            );
        }
    }

    pub(crate) fn read_roster(&self, bytes: &[u8]) -> Option<RosterSnapshot> {
        roster_air::read(bytes, &self.fleet_keys()?)
    }

    pub(crate) fn hear_roster(&mut self, snapshot: RosterSnapshot, now: Clock) {
        if Some(snapshot.reporter) == self.local_address
            || !roster_air::fresh(snapshot.sent, now.unix)
            || !self.membership.contains(snapshot.reporter)
            || !self.discovery.refresh_session(snapshot.reporter, snapshot.session, snapshot.sent)
        {
            return;
        }
        let remembered = snapshot.peers.clone();
        let outcome = self.peers.ingest_air(
            RosterReport {
                reporter: host_id(Some(snapshot.reporter)),
                reporter_address: snapshot.reporter,
                accessory: snapshot.accessory,
                session: SessionId(0),
                seq: snapshot.sequence,
                at: now.mono,
                sent: snapshot.sent,
                peers: snapshot.peers,
                audio_source: snapshot.audio_source,
                flag: snapshot.flag,
                air_session: snapshot.session,
                last_use: snapshot.last_use,
            },
            self.config.accessory,
        );
        if outcome == Ingest::Stored {
            eprintln!(
                "fleetpodsd: accepted fleet roster reporter={} age_ms={} pending={} peers={remembered:?}",
                snapshot.reporter,
                now.unix.0.saturating_sub(snapshot.sent.0),
                snapshot.flag.is_pending()
            );
            if !remembered.is_empty() {
                self.follow_roster_order(&remembered);
                self.selected.held_peers = remembered.clone();
                self.selected.held_reporter = Some(snapshot.reporter);
            } else if self.selected.held_reporter == Some(snapshot.reporter) {
                self.selected.held_peers.clear();
                self.selected.held_reporter = None;
            }
            if !remembered.contains(&snapshot.reporter) {
                self.selected.peers_seated.retain(|p| *p != snapshot.reporter);
            }
            self.probe_roster_conflict(
                snapshot.reporter,
                &remembered,
                snapshot.flag.is_pending(),
                now,
            );
            if snapshot.flag.is_intent() {
                self.note_fleet_intent(snapshot.reporter, now);
            }
        }
        if outcome != Ingest::Replay {
            self.roster_dirty = true;
        }
    }

    fn probe_roster_conflict(
        &mut self,
        reporter: Address,
        peers: &[Address],
        pending: bool,
        now: Clock,
    ) {
        let Some(local) = self.local_address else { return };
        if pending
            || self.connection.stage() != Stage::Ready
            || self.connection.apple_reconnect()
            || !self.pod_peers_known
            || self.pod_peers.len() != 2
            || !self.pod_peers.contains(&local)
            || peers.len() != 2
            || !peers.contains(&reporter)
            || peers.contains(&local)
            || self.roster_probe.is_some()
            || self.roster_probe_after.is_some_and(|at| now.mono < at)
        {
            return;
        }
        let gen = self.connection.generation();
        self.roster_probe = Some((gen, now.mono.saturating_add(ROSTER_PROBE_MS)));
        self.roster_probe_after = Some(now.mono.saturating_add(ROSTER_PROBE_INTERVAL_MS));
        self.effects.control_out.push((gen, setup::request_keys().to_vec()));
        eprintln!(
            "fleetpodsd: checking control liveness generation={} conflicting_reporter={reporter}",
            gen.0
        );
    }

    pub(crate) fn note_control_response(&mut self, generation: Generation) {
        if self.roster_probe.is_some_and(|(expected, _)| generation == expected) {
            self.roster_probe = None;
            eprintln!("fleetpodsd: control liveness confirmed generation={}", generation.0);
        }
    }

    fn expire_roster_probe(&mut self, now: Clock) {
        let Some((gen, deadline)) = self.roster_probe else { return };
        if gen != self.connection.generation() || self.connection.stage() != Stage::Ready {
            self.roster_probe = None;
            return;
        }
        if now.mono < deadline {
            return;
        }
        eprintln!(
            "fleetpodsd: silent control connection after roster conflict generation={}",
            gen.0
        );
        let was_busy = self.routing.phase().busy();
        self.note_socket(false, gen, now.mono);
        if !was_busy {
            self.step_back(now);
        }
        self.effects.drop_link = true;
    }

    pub fn import_roster_watermark(&mut self, bytes: &[u8]) {
        self.peers.import_air(bytes);
    }

    pub fn restore_activity_preference(&mut self, bytes: &[u8]) {
        self.activity_preference.restore(bytes);
    }

    pub(crate) fn queue_outgoing_route(&mut self, now: Clock) {
        self.expire_route(now);
        match self.routing.phase() {
            Phase::WaitingAdmission => self.queue_request(now),
            Phase::Connecting => self.queue_connection(now),
            Phase::WaitingCompletion => {
                let due = self
                    .route_air
                    .air_at
                    .is_none_or(|at| now.mono.saturating_since(at) >= route_air::RETRY_MS);
                if let Some(frame) = self.route_air.connection.clone().filter(|_| due) {
                    self.route_air.air_at = Some(now.mono);
                    self.offer_route_frame(frame, now);
                }
            }
            _ => {}
        }
    }

    fn offer_route_frame(&mut self, frame: Vec<u8>, now: Clock) {
        let Some(msg) = self.read_route(&frame).filter(|m| route_air::fresh(m.sent, now.unix))
        else {
            return;
        };
        let remaining =
            msg.sent.0.saturating_add(route_air::LIFETIME_MS).saturating_sub(now.unix.0);
        self.outbound.offer_route(frame, now.mono.saturating_add(remaining));
    }

    fn expire_route(&mut self, now: Clock) {
        if !self.routing.phase().busy() {
            self.route_air.clear_tx();
            return;
        }
        let tx = self.routing.tx();
        if self.route_air.tx != Some(tx) {
            self.route_air.clear_tx();
            self.route_air.tx = Some(tx);
            self.route_air.wait_from = Some(now.mono);
        }
        if self
            .route_air
            .wait_from
            .is_some_and(|at| now.mono.saturating_since(at) >= route_air::LIFETIME_MS)
        {
            let _ = self.routing.fail(tx, "timed_out", now.unix);
            self.outbound.clear_route();
        }
    }

    fn queue_request(&mut self, now: Clock) {
        if !self
            .route_air
            .air_at
            .is_none_or(|at| now.mono.saturating_since(at) >= route_air::RETRY_MS)
        {
            return;
        }
        if self.route_air.packet.is_none() {
            match self.seal_route(RouteKind::Request, Answer::Ok, self.routing.tx(), None, now) {
                Ok(frame) => {
                    let peer = self.routing.peer().map(Address::display).unwrap_or_default();
                    eprintln!("fleetpodsd: asking {peer} for the AirPods");
                    self.route_air.block = None;
                    self.route_air.packet = Some(frame);
                }
                Err(reason) => {
                    if self.route_air.block != Some(reason) {
                        eprintln!("fleetpodsd: AirPods request not sent: {reason}");
                        self.route_air.block = Some(reason);
                    }
                    return;
                }
            }
        }
        if let Some(frame) = self.route_air.packet.clone() {
            self.route_air.air_at = Some(now.mono);
            self.offer_route_frame(frame, now);
        }
    }

    fn queue_connection(&mut self, now: Clock) {
        if self.connection.stage() != Stage::Ready {
            return;
        }
        if self.route_air.connection.is_none() {
            if let Some(retain) = self.routing.retain() {
                self.route_air.connection = self
                    .seal_route(
                        RouteKind::Connection,
                        Answer::Ok,
                        self.routing.tx(),
                        Some(retain),
                        now,
                    )
                    .ok();
            }
        }
        let Some(frame) = self.route_air.connection.clone() else { return };
        if self.routing.note_connecting(self.routing.tx()) {
            self.route_air.air_at = Some(now.mono);
            self.offer_route_frame(frame, now);
        }
    }

    fn seated_members(&self) -> Vec<Address> {
        let (Some(reporter), Some(accessory)) = (self.local_address, self.config.accessory) else {
            return Vec::new();
        };
        let mut peers = Vec::new();
        let mut add = |peer: Address| {
            if peer != accessory
                && self.membership.contains(peer)
                && !peers.contains(&peer)
                && peers.len() < 2
            {
                peers.push(peer);
            }
        };
        if self.connection.stage() == Stage::Ready {
            add(reporter);
        }
        for &peer in self.selected.peers_seated.iter().chain(&self.selected.held_peers) {
            add(peer);
        }
        if let Some(&remote) = self.accessory.remote_address.as_fresh() {
            add(remote);
        }
        peers
    }

    pub(crate) fn pod_broadcast(&self, now: Clock) -> Vec<Address> {
        let Some(local) = self.local_address else { return Vec::new() };
        if self.connection.stage() != Stage::Ready
            || !self.pod_peers.contains(&local)
            || self.pod_peers.len() > 2
        {
            return Vec::new();
        }
        let report =
            self.config.accessory.zip(self.selected.held_reporter).and_then(|(a, r)| {
                self.peers.fresh_from(now, a, r).map(|rep| rep.peers.as_slice())
            });
        crate::fleet::roster::complete_solo_list(
            &self.pod_peers,
            local,
            self.selected.held_reporter,
            report.unwrap_or(&[]),
        )
    }

    pub(crate) fn note_pod_peers(&mut self, peers: Vec<Address>, now: UnixMs) {
        let same =
            self.pod_peers.len() == peers.len() && peers.iter().all(|p| self.pod_peers.contains(p));
        if self.pod_peers_known && same {
            return;
        }
        let peers = self.join_order(&peers, now);
        self.pod_peers_known = true;
        self.selected.pod_list_seen = true;
        self.peer_playback.retain(|p, _| peers.contains(p));
        self.pod_peers = peers;
        self.pod_peers_at = Some(now);
    }

    pub(crate) fn note_peer_playback(&mut self, peer: Address, playing: bool, now: Clock) {
        if self.local_address == Some(peer) || !self.pod_peers.contains(&peer) {
            return;
        }
        if self.peer_playback.get(&peer).is_none_or(|old| old.0 != playing) {
            eprintln!("fleetpodsd: peer {} media playing={playing}", peer.display());
            self.idle_claimed = None;
        }
        self.peer_playback.insert(peer, (playing, now.mono));
        self.contest_started_outside_playback(peer, playing, now);
        self.note_peer_stem_relay(peer, playing, now);
    }

    fn remote_playback(&self, peer: Address, now: Clock) -> Option<(bool, MonoMs)> {
        let linked = self.connection.stage() == Stage::Ready;
        let relay = self.peer_playback.get(&peer).copied().filter(|(_, at)| {
            linked || now.mono.saturating_since(*at) <= crate::pods::reports::REPORT_TTL_MS
        });
        let roster = self
            .config
            .accessory
            .and_then(|a| self.peers.fresh(now, a))
            .filter(|r| {
                !r.flag.is_pending() && r.reporter_address == peer && r.audio_source == Some(peer)
            })
            .map(|r| (!r.flag.is_audio_idle(), r.at));
        [relay, roster]
            .into_iter()
            .flatten()
            .max_by_key(|(_, at)| at.0)
            .filter(|(_, at)| self.accessory.source.at().is_none_or(|src| *at >= src))
    }

    fn roster_audio(&self, now: Clock) -> (Option<Address>, bool) {
        let resolved = self.resolved(now);
        if resolved.source != crate::audio::seat::Source::Direct {
            return (None, false);
        }
        match resolved.holder {
            Holder::Local { playing } => (self.local_address, !playing),
            Holder::Remote { address, playing } => (address, !playing),
            Holder::Unknown => (None, false),
        }
    }

    pub(crate) fn learn_apple_name(&mut self, address: Address, label: &str) {
        if self.local_address == Some(address)
            || self.config.accessory == Some(address)
            || self.membership.contains(address)
        {
            return;
        }
        if crate::devices::omarchy_label(label) {
            if self.apple_labels.remove(&address).is_some() {
                self.apple_labels_dirty = true;
            }
            return;
        }
        let Some(label) = crate::devices::valid_label(label) else { return };
        if self.apple_labels.get(&address).is_some_and(|old| {
            old == label
                || (crate::devices::generic_label(label) && !crate::devices::generic_label(old))
        }) {
            return;
        }
        self.apple_labels.insert(address, label.to_owned());
        self.apple_labels_dirty = true;
    }

    pub(crate) fn introduce_peers(&mut self) {
        if self.connection.stage() != Stage::Ready || !self.pod_peers_known {
            return;
        }
        let Some(local) = self.local_address.filter(|l| self.pod_peers.contains(l)) else {
            return;
        };
        let gen = self.connection.generation();
        if self.selected.introduced_peers.0 != gen {
            self.selected.introduced_peers = (gen, Vec::new());
            self.selected.peer_media_sent.clear();
        }
        self.selected.peer_media_sent.retain(|p, _| self.pod_peers.contains(p));
        self.selected.introduced_peers.1.retain(|p| self.pod_peers.contains(p));
        let playing = self.audio.local_playing() && !self.accessory.playback_blocked();
        for &peer in &self.pod_peers {
            if peer == local {
                continue;
            }
            if !self.selected.introduced_peers.1.contains(&peer) {
                for pkt in crate::pods::peer::introduction(local, peer, &self.local_name, playing) {
                    self.effects.control_out.push((gen, pkt));
                }
                self.selected.introduced_peers.1.push(peer);
            } else if self.selected.peer_media_sent.get(&peer) != Some(&playing) {
                let pkt =
                    crate::pods::peer::media_information(local, peer, &self.local_name, playing);
                self.effects.control_out.push((gen, pkt));
            }
            self.selected.peer_media_sent.insert(peer, playing);
        }
    }

    fn make_route_frame(
        &mut self,
        mut msg: RouteMessage,
        fleet: FleetId,
    ) -> Result<Vec<u8>, &'static str> {
        let keys = self.fleet_keys().ok_or("no fleet")?;
        msg.source_session = self.routing_session(Some(fleet));
        if msg.source_session == [0; 16] {
            return Err("local routing session is empty");
        }
        if msg.sent.0 == 0 {
            return Err("clock is unset");
        }
        self.route_air.seq = self.route_air.seq.saturating_add(1);
        if self.route_air.seq == 0 {
            return Err("route sequence wrapped");
        }
        msg.sequence = self.route_air.seq;
        route_air::advertise(&msg, &keys).ok_or("route packet did not seal")
    }

    fn seal_route(
        &mut self,
        kind: RouteKind,
        result: Answer,
        tx: u64,
        retain: Option<Address>,
        now: Clock,
    ) -> Result<Vec<u8>, &'static str> {
        let source = self.local_address.ok_or("no local address")?;
        let target = self.routing.peer().ok_or("no peer")?;
        let fleet = self.membership.fleet().ok_or("no fleet")?.id;
        let accessory = self.config.accessory.ok_or("no accessory")?;
        if kind == RouteKind::Request && !self.membership.contains(target) {
            return Err("peer is not a fleet member");
        }
        let target_session = self
            .discovery
            .hosts()
            .iter()
            .find_map(|h| (h.address == target && h.authenticated).then_some(h.session).flatten())
            .ok_or("peer has no routing session")?;
        self.make_route_frame(
            RouteMessage {
                kind,
                result,
                source,
                target,
                source_session: [0; 16],
                target_session,
                sequence: 0,
                transaction: tx.to_be_bytes(),
                sent: now.unix,
                accessory,
                retain,
            },
            fleet,
        )
    }

    pub(crate) fn read_route(&self, bytes: &[u8]) -> Option<RouteMessage> {
        route_air::read(bytes, &self.fleet_keys()?)
    }

    pub(crate) fn hear_route(&mut self, msg: RouteMessage, now: Clock) {
        let Some(local) = self.local_address else { return };
        if msg.target != local || !route_air::fresh(msg.sent, now.unix) {
            return;
        }
        let Some(fleet) = self.membership.fleet().map(|f| f.id) else { return };
        let reject = if msg.target_session != self.routing_session(Some(fleet)) {
            Some("session does not match")
        } else if !self.membership.contains(msg.source) {
            Some("not a fleet member")
        } else if !self.discovery.refresh_session(msg.source, msg.source_session, msg.sent) {
            Some("sender session is not the one heard")
        } else {
            None
        };
        if let Some(reason) = reject {
            eprintln!("fleetpodsd: route from {} ignored: {reason}", msg.source.display());
            return;
        }
        if msg.kind == RouteKind::Request {
            self.hear_request(msg, now);
            return;
        }
        let tx = u64::from_be_bytes(msg.transaction);
        if self.routing.tx() != tx || self.routing.peer() != Some(msg.source) {
            return;
        }
        let seen = (msg.source, msg.source_session, tx, msg.kind, msg.sequence);
        if self.route_air.seen.contains(&seen) {
            return;
        }
        self.route_air.seen.push(seen);
        if self.route_air.seen.len() > 128 {
            self.route_air.seen.remove(0);
        }
        match (msg.kind, msg.result) {
            (RouteKind::Admission, Answer::Ok | Answer::VerifyConnection) => {
                eprintln!(
                    "fleetpodsd: {} admitted the AirPods request ({})",
                    msg.source.display(),
                    msg.result.text()
                );
                if self.routing.admit(tx, true, msg.retain) == Admit::Stale {
                    return;
                }
                if self.seat.user_intent_fresh(now.mono) {
                    self.claim_seat_user(now);
                    eprintln!("fleetpodsd: finishing an explicit user switch after admission");
                }
                self.open_connection(now.mono);
            }
            (RouteKind::Admission, Answer::Busy) => {
                let _ = self.routing.peer_busy(tx, now.mono);
            }
            (RouteKind::Admission, other) => {
                let _ = self.routing.fail(tx, other.text(), now.unix);
                self.background_admission_failed(other == Answer::Unavailable, now);
            }
            (RouteKind::Connection, _) => self.hear_connection(&msg, now),
            (RouteKind::Complete, _) => {
                let alongside = self.routing.retain() == Some(msg.source);
                let _ = self.routing.complete(tx, alongside, now.unix);
            }
            (RouteKind::Request, _) => {}
        }
    }

    fn replay_saved_route(&mut self, msg: &RouteMessage, now: Clock) {
        if let Some(pkt) = self.route_air.reply.as_ref().and_then(|(src, ses, seq, pkt)| {
            (*src == msg.source && *ses == msg.source_session && *seq == msg.sequence)
                .then(|| pkt.clone())
        }) {
            self.offer_route_frame(pkt, now);
        }
    }

    fn hear_request(&mut self, msg: RouteMessage, now: Clock) {
        if self.route_air.water.iter().any(|&(s, ses, seq)| {
            s == msg.source && ses == msg.source_session && msg.sequence <= seq
        }) {
            self.replay_saved_route(&msg, now);
            return;
        }
        let mut seated = self.seated_members();
        seated.retain(|p| *p != msg.source);
        eprintln!(
            "fleetpodsd: fleet seat request from {} control={}",
            msg.source,
            self.connection.stage().wire()
        );
        let holder = self.resolved(now).holder;
        let full_retain = self.local_address.filter(|local| {
            seated.len() == 2
                && seated.contains(local)
                && !seated.contains(&msg.source)
                && !matches!(holder, Holder::Remote { playing: true, .. })
        });
        let (answer, retain, take) = if self.routing.phase().busy()
            || self.selected.priority_until.is_some()
            || self.connection.apple_reconnect()
        {
            (Answer::Busy, None, false)
        } else if self.connection.stage() != Stage::Ready {
            (Answer::Unavailable, None, false)
        } else if let Holder::Remote { address: Some(peer), playing: true } = holder {
            if self.pod_peers_known
                && self.pod_peers.contains(&peer)
                && Some(peer) != self.local_address
                && peer != msg.source
            {
                (Answer::Ok, Some(peer), true)
            } else {
                (Answer::RosterChanged, None, false)
            }
        } else if seated.len() == 1 {
            (Answer::Ok, Some(seated[0]), true)
        } else if let Some(local) = full_retain {
            (Answer::Ok, Some(local), true)
        } else {
            (Answer::RosterChanged, None, false)
        };
        if !take {
            eprintln!(
                "fleetpodsd: fleet seat request from {} refused answer={answer:?} holder={holder:?} seated={seated:?} pod_peers={:?} known={}",
                msg.source, self.pod_peers, self.pod_peers_known
            );
        } else {
            let tx = u64::from_be_bytes(msg.transaction);
            if !self.routing.accept_request(msg.source, tx) || !self.routing.grant(tx, retain) {
                if self.reply_route(&msg, RouteKind::Admission, Answer::Busy, None, now) {
                    self.remember_route(&msg);
                }
                return;
            }
            if let Some(stay) = retain {
                if Some(stay) != self.local_address {
                    self.step_back(now);
                    self.effects.drop_link = true;
                    self.route_air.pending_admission = Some(PendingAdmission {
                        request: msg.clone(),
                        until: now.mono.saturating_add(8_000),
                        release: Some(self.connection.generation()),
                    });
                    self.remember_route(&msg);
                    eprintln!(
                        "fleetpodsd: waiting for Bluetooth release before admitting {}",
                        msg.source
                    );
                    return;
                } else if self.pod_peers_known
                    && self.pod_peers.len() == 2
                    && !self.pod_peers.contains(&msg.source)
                {
                    let pkt = setup::priority(stay, Some(msg.source)).unwrap();
                    self.queue_priority(pkt, now);
                    self.route_air.pending_admission = Some(PendingAdmission {
                        request: msg.clone(),
                        until: now.mono.saturating_add(5_000),
                        release: None,
                    });
                    self.remember_route(&msg);
                    eprintln!(
                        "fleetpodsd: reserving pair {stay} {} before fleet admission",
                        msg.source
                    );
                    return;
                }
            }
        }
        if self.reply_route(&msg, RouteKind::Admission, answer, retain, now) {
            self.remember_route(&msg);
        }
    }

    fn remember_route(&mut self, msg: &RouteMessage) {
        self.route_air.water.push((msg.source, msg.source_session, msg.sequence));
        if self.route_air.water.len() > 128 {
            self.route_air.water.remove(0);
        }
    }

    pub(crate) fn finish_admission(&mut self, result: Answer, now: Clock) {
        let Some(pending) = self.route_air.pending_admission.take() else { return };
        let req = pending.request;
        self.selected.priority_until = None;
        let tx = u64::from_be_bytes(req.transaction);
        if self.routing.tx() != tx || self.routing.phase() != Phase::WaitingConnection {
            return;
        }
        let retain = self.routing.retain();
        if result != Answer::Ok {
            self.routing.fail(tx, result.text(), now.unix);
        }
        eprintln!("fleetpodsd: fleet admission prerequisite {} for {}", result.text(), req.source);
        self.reply_route(&req, RouteKind::Admission, result, retain, now);
    }

    pub(crate) fn note_link_released(
        &mut self,
        accessory: Address,
        generation: Generation,
        ok: bool,
        now: Clock,
    ) {
        if self
            .route_air
            .pending_admission
            .as_ref()
            .is_some_and(|p| p.release == Some(generation) && p.request.accessory == accessory)
        {
            self.finish_admission(if ok { Answer::Ok } else { Answer::ConnectionFailed }, now);
        }
    }

    pub(crate) fn note_pair_reserved(&mut self, now: Clock) {
        if self.route_air.pending_admission.as_ref().is_some_and(|p| p.release.is_none()) {
            self.finish_admission(Answer::Ok, now);
        }
    }

    fn hear_connection(&mut self, msg: &RouteMessage, now: Clock) {
        if self.route_air.pending_admission.is_some() {
            return;
        }
        if self.routing.phase() != Phase::WaitingConnection {
            self.replay_saved_route(msg, now);
            return;
        }
        let tx = u64::from_be_bytes(msg.transaction);
        if self.routing.tx() != tx || self.routing.peer() != Some(msg.source) {
            return;
        }
        self.reply_route(msg, RouteKind::Complete, Answer::Ok, msg.retain, now);
        let alongside = self.routing.retain() == Some(msg.target);
        let _ = self.routing.complete(tx, alongside, now.unix);
    }

    fn reply_route(
        &mut self,
        incoming: &RouteMessage,
        kind: RouteKind,
        result: Answer,
        retain: Option<Address>,
        now: Clock,
    ) -> bool {
        let Some(fleet) = self.membership.fleet().map(|f| f.id) else { return false };
        let Ok(pkt) = self.make_route_frame(
            RouteMessage {
                kind,
                result,
                source: incoming.target,
                target: incoming.source,
                source_session: [0; 16],
                target_session: incoming.source_session,
                sequence: 0,
                transaction: incoming.transaction,
                sent: now.unix,
                accessory: incoming.accessory,
                retain,
            },
            fleet,
        ) else {
            return false;
        };
        self.route_air.reply =
            Some((incoming.source, incoming.source_session, incoming.sequence, pkt.clone()));
        self.offer_route_frame(pkt, now);
        true
    }

    pub(crate) fn note_presence_aired(&mut self, now: MonoMs) {
        if let Some(address) = self.local_address {
            let mark = self.presence_plan(address, now);
            self.presence_air.note_aired(mark, now);
        }
    }

    pub fn invite(
        &mut self,
        peer: Address,
        name: &str,
        code: Code,
        id: InvitationId,
        now: Clock,
    ) -> bool {
        let Some(local) = self.local_address else { return false };
        self.enrollment.begin_invite(local, peer, name, code, id, now.mono)
    }

    pub fn deliver_invite(&mut self, id: InvitationId) -> bool {
        self.enrollment.mark_delivered(id)
    }

    pub fn receive_invite(
        &mut self,
        peer: Address,
        name: &str,
        id: InvitationId,
        now: Clock,
    ) -> bool {
        let Some(local) = self.local_address else { return false };
        self.enrollment.receive_invite(local, peer, name, id, now.mono)
    }

    pub fn auth_rejected(&mut self, id: InvitationId, attempt: u8) -> bool {
        self.enrollment.auth_rejected(id, attempt)
    }

    pub fn auth_accepted(&mut self, id: InvitationId, proposal: Proposal) -> bool {
        self.enrollment.auth_accepted(id, proposal)
    }

    pub fn persist_enrollment(&mut self, id: InvitationId) -> Result<(), Reject> {
        let proposal = self.enrollment.proposal().cloned().ok_or(Reject::Empty)?;
        self.membership.apply(proposal)?;
        self.enrollment.note_persisted(id).then_some(()).ok_or(Reject::Empty)
    }

    pub fn set_accessory_keys(&mut self, address: Address, keys: AccessoryKeys) {
        self.membership.set_accessory_keys(address, keys);
    }

    pub fn set_accessory_key_map(&mut self, keys: BTreeMap<Address, AccessoryKeys>) {
        for (address, keys) in keys {
            self.membership.set_accessory_keys(address, keys);
        }
    }

    pub(crate) fn selected_keys(&self) -> Option<&AccessoryKeys> {
        self.config.accessory.and_then(|a| self.membership.accessory_keys(a))
    }

    pub fn mark_secrets_unavailable(&mut self) {
        self.membership.mark_unavailable();
    }

    pub fn take_letters(&mut self) -> Vec<Outbound> {
        std::mem::take(&mut self.outbox)
    }

    pub fn set_keyring_locked(&mut self, locked: bool) {
        self.keyring_locked = locked;
    }

    pub fn keyring_locked(&self) -> bool {
        self.keyring_locked
    }

    pub(crate) fn queue_accessory_keys(&mut self) {
        if self.membership.any_accessory_keys() {
            let bytes = crate::linux::keyring::encode_keys(self.membership.accessory_key_map());
            self.effects.secret_out.push((crate::linux::keyring::KEYS_ITEM.into(), bytes));
        }
    }

    pub(crate) fn keyring_unlocked(
        &mut self,
        fleet: Option<Fleet>,
        keys: Option<BTreeMap<Address, AccessoryKeys>>,
    ) {
        if !self.keyring_locked {
            return;
        }
        self.keyring_locked = false;
        self.membership.mark_unlocked();
        let restored = fleet.is_some();
        if let Some(fleet) = fleet {
            self.restore_fleet(fleet);
        }
        match keys {
            Some(keys) if !self.membership.any_accessory_keys() => self.set_accessory_key_map(keys),
            Some(_) => {}
            None => self.queue_accessory_keys(),
        }
        eprintln!(
            "fleetpodsd: the keyring is unlocked; {}",
            if restored { "the fleet is restored" } else { "it holds no fleet" }
        );
    }

    pub fn saved_fleet(&self) -> Option<Fleet> {
        self.membership.fleet().cloned()
    }

    pub(crate) fn fleet_without(&self, peer: Address) -> Result<Option<Fleet>, &'static str> {
        if self.local_address.is_none() {
            return Err("Bluetooth adapter is not ready");
        }
        if self.local_address == Some(peer) {
            return Err("use fleet reset to remove this machine from its fleet");
        }
        if self.keyring_locked {
            return Err("unlock the keyring before removing a fleet member");
        }
        if self.enrollment.phase().active()
            || self.commit.is_staged()
            || self.effects.keyring_dirty
            || self.routing.phase().busy()
        {
            return Err("finish or cancel the current fleet operation, then retry");
        }
        let Some(mut fleet) = self.saved_fleet().filter(|_| self.membership.contains(peer)) else {
            return Ok(None);
        };
        fleet.members.retain(|m| m.address != peer);
        if fleet.members.is_empty() {
            return Err("use fleet reset to clear the last saved fleet member");
        }
        Ok(Some(fleet))
    }

    pub(crate) fn remove_fleet_member(&mut self, peer: Address, _stored: KeyringStoredFleet) {
        if self.preferred_connector().is_some_and(|r| r.owner == peer) {
            self.activity_preference.clear();
        }
        self.membership.remove(peer);
        self.discovery.forget(peer);
        self.peers.forget(peer);
        self.selected.peers_seated.retain(|a| *a != peer);
        self.selected.held_peers.retain(|a| *a != peer);
        if self.selected.held_reporter == Some(peer) {
            self.selected.held_reporter = None;
            self.selected.held_peers.clear();
        }
        self.peer_playback.remove(&peer);
        self.selected.peer_media_sent.remove(&peer);
        self.selected.introduced_peers.1.retain(|a| *a != peer);
        self.roster_dirty = true;
    }

    pub(crate) fn take_invitation(
        &mut self,
        id: InvitationId,
    ) -> Result<InvitationSave, &'static str> {
        if self.enrollment.id() != Some(id)
            || self.enrollment.phase() != EnrollPhase::Incoming
            || self.commit.is_staged()
        {
            return Err("error: this invitation is no longer awaiting a code\n");
        }
        Ok(InvitationSave {
            enrollment: std::mem::take(&mut self.enrollment),
            offer: self.offer.take(),
            pake: self.pake.take(),
        })
    }

    pub(crate) fn restore_invitation(&mut self, save: InvitationSave) {
        self.enrollment = save.enrollment;
        self.offer = save.offer;
        self.pake = save.pake;
    }

    pub(crate) fn check_rejoin(&self, peer: Address) -> Result<(), &'static str> {
        if self.enrollment.phase().active()
            || self.local_address.is_none()
            || self.local_address == Some(peer)
        {
            return Err(
                "error: finish the current fleet operation and enable Bluetooth before leaving\n",
            );
        }
        Ok(())
    }

    pub(crate) fn reset_fleet(&mut self, _cleared: KeyringCleared) {
        self.membership.mark_unlocked();
        self.membership.mark_confirmed_empty();
        self.keyring_locked = false;
        self.effects.keyring_dirty = false;
        self.commit.clear();
        self.enrollment = Enrollment::new();
        self.pake = None;
        self.offer = None;
        self.outbox.clear();
        self.radio_inbox = Inbox::new();
        self.outbound = Schedule::new();
        self.discovery = Discovery::new();
        self.activity_preference.clear();
        self.pod_state.scope(None);
        self.peers.invalidate();
        self.roster_dirty = true;
        self.selected.held_peers.clear();
        self.selected.held_reporter = None;
        self.selected.peers_seated.clear();
        self.routing = Routing::new();
        if self.output.wants_output() {
            self.routing.claim_audio();
        }
        self.route_air.reset();
        self.session.clear_intent();
        self.routing_session(None);
        self.roster_air.reset();
        self.roster_change_queued = None;
        self.presence_air.reset();
        eprintln!("fleetpodsd: local fleet reset; AirPods pairing preserved");
    }

    pub fn restore_fleet(&mut self, fleet: Fleet) {
        let _ = self.membership.apply(Proposal {
            id: fleet.id,
            key: fleet.key,
            members: fleet.members,
        });
    }

    pub fn note_lid(&mut self, open: bool, now: MonoMs) {
        let state = if open { LidState::Open } else { LidState::Closed };
        if open && self.accessory.lid.last_known != Some(LidState::Open) {
            let out = |p: &Evidence<Pod>| {
                p.known().is_some_and(|p| p.in_ear == Some(true) || p.in_case == Some(false))
            };
            if !out(&self.accessory.left) && !out(&self.accessory.right) {
                self.selected.case_opened_at = Some(now);
            }
        } else if !open {
            self.selected.case_opened_at = None;
        }
        self.accessory.note_lid(state, now);
        self.enforce_connection_admission(now);
        if !open && self.hold.is_displaced() {
            let worn = |p: &Evidence<Pod>| p.known().is_some_and(|p| p.in_ear == Some(true));
            if !worn(&self.accessory.left) && !worn(&self.accessory.right) {
                self.hold.clear_displacement();
            }
        }
    }

    pub(crate) fn hear_proximity(&mut self, address: Address, payload: &[u8], now: Clock) {
        if self.config.accessory.is_none() {
            if self.nearby_pods.hear(address, payload, now.mono) {
                if let Some(report) = self.nearby_pods.selected_report(now.mono) {
                    self.accessory = report;
                }
            }
            return;
        }
        let selected = self.config.accessory;
        let owner = if selected == Some(address) {
            selected
        } else {
            self.membership
                .accessory_for_advertiser(address, air::resolves)
                .or_else(|| self.tracked.contains_key(&address).then_some(address))
        };
        if air::pairing_model(payload).is_some() {
            match owner {
                Some(owner) if Some(owner) == selected => {
                    if self.membership.accessory_keys_ready(owner) {
                        if !self.pairing_elsewhere(now.mono) {
                            eprintln!("fleetpodsd: known AirPods entered pairing mode; holding reconnects");
                        }
                        self.accessory.pairing_at = Some(now.mono);
                        self.enforce_connection_admission(now.mono);
                    }
                }
                Some(owner) => self.tracked.entry(owner).or_default().pairing_at = Some(now.mono),
                None => {}
            }
            return;
        }
        let (Some(sight), Some(owner)) = (air::parse(payload), owner) else { return };
        if Some(owner) != selected {
            let was_worn = self.tracked.get(&owner).is_some_and(|r| r.wearing() == Some(true));
            let keys = self.membership.accessory_keys(owner).cloned();
            let irk_match = keys.as_ref().is_some_and(|k| air::resolves(&k.irk, address));
            let report = self.tracked.entry(owner).or_default();
            if apply_proximity_frame(report, &sight, keys.as_ref(), irk_match, true, None, now.mono)
                .is_some()
            {
                if let Some(state) = sight.lid {
                    report.note_lid(state, now.mono);
                }
            }
            if !was_worn && self.tracked.get(&owner).is_some_and(|r| r.wearing() == Some(true)) {
                self.maybe_promote(owner, now);
            }
            return;
        }
        let keys = self.selected_keys().cloned();
        let irk_match = keys.as_ref().is_some_and(|k| air::resolves(&k.irk, address));
        if !irk_match && self.config.accessory != Some(address) {
            return;
        }
        let prev_worn = self.accessory.head_worn();
        let prev_places = (
            self.accessory.left_placement.known().copied(),
            self.accessory.right_placement.known().copied(),
        );
        let Some((buds, encrypted)) = apply_proximity_frame(
            &mut self.accessory,
            &sight,
            keys.as_ref(),
            irk_match,
            self.connection.stage() != Stage::Ready,
            Some(&mut self.selected.advertised_self_at),
            now.mono,
        ) else {
            return;
        };
        if sight.head_worn.is_some() {
            self.note_ears(now.mono);
            if prev_worn != self.accessory.head_worn() {
                eprintln!(
                    "fleetpodsd: advertised head wear address={owner} worn={:?}",
                    sight.head_worn
                );
            }
        }
        if buds {
            self.note_ears(now.mono);
            if encrypted {
                self.enforce_connection_admission(now.mono);
            }
            let current = (
                self.accessory.left_placement.as_fresh().copied(),
                self.accessory.right_placement.as_fresh().copied(),
            );
            if current != prev_places {
                eprintln!(
                    "fleetpodsd: advertised placement without control stage={:?} left={:?} right={:?} frame(primary_left={} this_in_case={} both_in_case={} left_in_ear={} right_in_ear={})",
                    self.connection.stage(), current.0, current.1, sight.primary_left,
                    sight.this_in_case, sight.both_in_case, sight.left_in_ear, sight.right_in_ear
                );
            }
        }
        if let Some(state) = sight.lid {
            self.note_lid(state == LidState::Open, now.mono);
        }
    }

    fn maybe_promote(&mut self, candidate: Address, now: Clock) {
        let bond_verified = self.tracked.get(&candidate).is_some_and(|r| r.bluez_connected);
        if self.config.accessory == Some(candidate)
            || (!self.membership.accessory_keys_ready(candidate) && !bond_verified)
            || self.accessory.wearing() == Some(true)
            || (self.audio.local_playing() && self.selected.transport_active)
        {
            return;
        }
        eprintln!("fleetpodsd: tracked accessory {candidate} worn; making it the selected pair");
        self.activate_accessory(candidate, now);
    }

    pub fn note_ears(&mut self, now: MonoMs) {
        let (left, right) = self.accessory.wear_state();
        let action =
            self.audio.ears(left, right, self.config.ear, self.accessory.model.is_headset(), now);
        self.apply_ear_action(action);
        self.note_wearing(now);
    }

    pub(crate) fn tick_ears(&mut self, now: MonoMs) {
        let action = self.audio.ears_tick(self.config.ear, now);
        self.apply_ear_action(action);
    }

    fn apply_ear_action(&mut self, action: crate::audio::play::EarAction) {
        use crate::audio::play::EarAction;
        match action {
            EarAction::Hold => {}
            EarAction::Pause => {
                let players = self.audio.ear_paused().to_vec();
                eprintln!(
                    "fleetpodsd: {} removed; pausing {players:?}",
                    self.accessory.model.display_name()
                );
                self.effects.pause_players.extend(players);
            }
            EarAction::Resume => {
                let players = self.audio.take_ear_paused();
                eprintln!(
                    "fleetpodsd: {} worn again; resuming {players:?}",
                    self.accessory.model.display_name()
                );
                self.queue_resume(players);
            }
        }
    }

    pub fn set_microphone(&mut self, streaming: bool, muted: bool, now: Clock) {
        if self.connection.stage() == Stage::Ready {
            self.microphone.set_control_ready(true);
        }
        let available = self.connection.stage() == Stage::Ready
            && self.connection.socket_up() == Some(true)
            && mic::format_for_sku(&self.accessory.sku).is_some();
        match self.microphone.note_live(available && streaming && !muted) {
            mic::Motion::Start => self.begin_capture(now.mono),
            mic::Motion::Stop => self.end_capture(),
            mic::Motion::None => {}
        }
    }

    fn begin_capture(&mut self, now: MonoMs) {
        let on = self.accessory.conversation.as_fresh() == Some(&true);
        self.audio.suspend_conversation(on);
        if on {
            self.queue_setting(setup::conversation(false));
        }
        self.mic_decoder = mic::format_for_sku(&self.accessory.sku)
            .and_then(|fmt| crate::audio::eld::Decoder::open(&fmt));
        if self.mic_decoder.is_none() {
            eprintln!("fleetpodsd: microphone decoder did not open");
        }
        self.mic_started = true;
        self.mic_path.delivering.store(self.mic_decoder.is_some(), Ordering::Relaxed);
        self.mic_path.discard.store(true, Ordering::Relaxed);
        self.queue_setting(mic::start_command());
        self.microphone.arm(now);
    }

    fn end_capture(&mut self) {
        let started = std::mem::take(&mut self.mic_started);
        self.mic_path.delivering.store(false, Ordering::Relaxed);
        self.mic_decoder = None;
        self.mic_path.discard.store(true, Ordering::Relaxed);
        if started
            && self.connection.socket_up() == Some(true)
            && self.connection.stage() == Stage::Ready
        {
            self.effects.control_out.push((self.connection.generation(), mic::stop_command()));
        }
        if self.audio.resume_conversation() == Some(true) {
            self.queue_setting(setup::conversation(true));
        }
    }

    fn consider_capture_stall(&mut self, now: MonoMs) {
        if !self.microphone.capturing()
            || self.microphone.quiet_for(now).is_none_or(|q| q < mic::STALL_MS)
        {
            return;
        }
        match self.microphone.stalled() {
            mic::Phase::Capturing => {
                self.end_capture();
                self.begin_capture(now);
            }
            mic::Phase::NeedsReopen => self.end_capture(),
            _ => {}
        }
    }

    pub(crate) fn hear_microphone(&mut self, packet: &[u8], now: MonoMs) -> bool {
        match mic::audio_units(packet) {
            None => false,
            Some(Err(())) => {
                if self.microphone.capturing() {
                    self.microphone.note_malformed();
                }
                true
            }
            Some(Ok(units)) => {
                if self.microphone.capturing() {
                    self.microphone.note_frames(units.len() as u32, now);
                    for unit in units {
                        match self.mic_decoder.as_mut().and_then(|d| d.decode(unit)) {
                            Some(mut pcm) if self.mic_path.format_ok.load(Ordering::Relaxed) => {
                                mic::amplify(&mut pcm);
                                if !self.mic_ring.producer.push(&pcm) {
                                    self.mic_path.dropped.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            Some(_) => {}
                            None => {
                                self.mic_path.decode_errors.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }
                true
            }
        }
    }

    pub(crate) fn pace_microphone(&mut self) -> Option<crate::step::Effect> {
        let ready =
            self.connection.stage() == Stage::Ready && self.connection.socket_up() == Some(true);
        let next = match (ready, mic::format_for_sku(&self.accessory.sku), self.config.accessory) {
            (true, Some(fmt), Some(address)) => {
                let name = self.accessory.name.trim();
                let desc = if name.is_empty() { "AirPods" } else { name }.to_string();
                Some((address, fmt.delivery_hz, desc))
            }
            _ => None,
        };
        if next == self.mic_source {
            return None;
        }
        if let Some((_, rate, _)) = &next {
            self.mic_path.rate.store(*rate, Ordering::Relaxed);
        }
        self.mic_source = next.clone();
        Some(match next {
            Some((address, rate, description)) => {
                crate::step::Effect::ShowMicrophone { address, rate, description }
            }
            None => crate::step::Effect::HideMicrophone,
        })
    }

    pub(crate) fn remember_activity(&mut self, now: Clock) {
        let (Some(fleet), Some(accessory), Some(local)) =
            (self.membership.fleet(), self.config.accessory, self.local_address)
        else {
            return;
        };
        self.activity_preference.note_local(fleet.id.bytes(), accessory, local, now.unix);
        if self.connection.interrupt_reason() == Some(InterruptReason::Disconnect) {
            self.connection.prepare();
        }
    }

    pub(crate) fn preferred_connector(&self) -> Option<ActivityRecord> {
        let fleet = self.membership.fleet()?;
        let rec = self.activity_preference.record(fleet.id.bytes(), self.config.accessory?)?;
        (Some(rec.owner) == self.local_address || self.membership.contains(rec.owner))
            .then_some(rec)
    }

    pub(crate) fn preferred_connection_allowed(&self) -> bool {
        !self.keyring_locked
            && (self.membership.fleet().is_none()
                || self.preferred_connector().is_some_and(|r| Some(r.owner) == self.local_address))
    }

    pub(crate) fn hear_activity(&mut self, bytes: &[u8], now: Clock) {
        let (Some(keys), Some(fleet), Some(accessory)) =
            (self.fleet_keys(), self.membership.fleet(), self.config.accessory)
        else {
            return;
        };
        let local = self.local_address;
        let members = &fleet.members;
        if self.activity_preference.hear(bytes, &keys, accessory, now.unix, |a| {
            Some(a) == local || members.iter().any(|m| m.address == a)
        }) {
            if let Some(record) = self.preferred_connector() {
                eprintln!("fleetpodsd: remembered active fleet device {}", record.owner);
            }
        }
    }

    pub(crate) fn offer_activity(&mut self, now: Clock) {
        let (Some(record), Some(local), Some(keys)) =
            (self.preferred_connector(), self.local_address, self.fleet_keys())
        else {
            self.outbound.clear_activity();
            return;
        };
        if let Some(offer) = self.activity_preference.offer(record, local, now, &keys) {
            self.outbound.offer_activity(offer);
        }
    }

    pub(crate) fn offer_pod_state(&mut self, now: Clock) {
        let scope =
            self.membership.fleet().zip(self.config.accessory).map(|(f, a)| (f.id.bytes(), a));
        self.pod_state.scope(scope);
        let eligible = !self.keyring_locked
            && self.connection.stage() == Stage::Ready
            && self.local_address.is_some()
            && self.roster_audio(now).0 == self.local_address;
        let (Some((_, accessory)), Some(local), Some(keys)) =
            (scope, self.local_address, self.fleet_keys())
        else {
            self.pod_state.stop_publishing();
            self.outbound.clear_pod_state();
            return;
        };
        if !eligible {
            self.pod_state.stop_publishing();
            self.outbound.clear_pod_state();
            return;
        }
        let fleet_id = self.membership.fleet().unwrap().id;
        let session = self.routing_session(Some(fleet_id));
        if session == [0; 16] {
            return;
        }
        let identity = PodStateId { reporter: local, accessory, session };
        if let Some(frame) = self.pod_state.offer(identity, &self.accessory, now, &keys) {
            self.outbound.offer_pod_state(frame);
        }
    }

    pub(crate) fn hear_pod_state(&mut self, bytes: &[u8], now: Clock) {
        if self.keyring_locked {
            return;
        }
        let (Some(keys), Some(fleet), Some(accessory)) =
            (self.fleet_keys(), self.membership.fleet(), self.config.accessory)
        else {
            return;
        };
        let local = self.local_address;
        self.pod_state.hear(bytes, &keys, accessory, now, |r| {
            Some(r) != local && fleet.members.iter().any(|m| m.address == r)
        });
    }

    pub(crate) fn fleet_pod_state(&self, now: Clock) -> Option<&PodStatePacket> {
        if self.keyring_locked {
            return None;
        }
        let fleet = self.membership.fleet()?;
        let accessory = self.config.accessory?;
        let Holder::Remote { address: Some(address), .. } = self.resolved(now).holder else {
            return None;
        };
        if !self.membership.contains(address) {
            return None;
        }
        let report = self.peers.fresh_from(now, accessory, address)?;
        if report.flag.is_pending()
            || report.audio_source != Some(address)
            || !report.peers.contains(&address)
        {
            return None;
        }
        self.pod_state.current(
            fleet.id.bytes(),
            PodStateId { reporter: address, accessory, session: report.air_session },
            now,
        )
    }

    fn outside_device_playing(&self, now: Clock) -> bool {
        let outside = |a: Address| Some(a) != self.local_address && !self.membership.contains(a);
        if matches!(self.resolved(now).holder, Holder::Remote { address: Some(a), playing: true } if outside(a))
        {
            return true;
        }
        self.config.accessory.and_then(|a| self.peers.fresh(now, a)).is_some_and(|r| {
            !r.flag.is_pending() && !r.flag.is_audio_idle() && r.audio_source.is_some_and(outside)
        })
    }

    pub(crate) fn claim_idle_on_activity(&mut self, now: Clock) -> bool {
        const ACTIVITY_GRACE_MS: u64 = 5_000;
        const OUTSIDE_JOIN_IDLE_MS: u64 = 10_000;
        if !self.automatic_playback_allowed() {
            return false;
        }
        let Some(at) = self.activity_at else { return false };
        if now.mono.saturating_since(at) > ACTIVITY_GRACE_MS {
            self.activity_at = None;
            return false;
        }
        if self.connection.stage() != Stage::Ready
            || self.routing.phase().busy()
            || self.connection.apple_reconnect()
            || self.accessory.playback_blocked()
            || self.audio.local_playing()
        {
            return false;
        }
        let holder = self.resolved(now).holder;
        if matches!(holder, Holder::Local { .. }) {
            self.activity_at = None;
            return false;
        }
        let Holder::Remote { address, playing: false } = holder else { return false };
        let peer = address.or_else(|| {
            let local = self.local_address?;
            let r = self.peers.fresh(now, self.config.accessory?)?;
            let peer = r.reporter_address;
            (peer != local
                && self.membership.contains(peer)
                && !r.flag.is_pending()
                && r.audio_source == Some(peer)
                && r.flag.is_audio_idle()
                && self.pod_peers.len() == 2
                && self.pod_peers.contains(&local)
                && self.pod_peers.contains(&peer)
                && r.peers.contains(&local)
                && r.peers.contains(&peer))
            .then_some(peer)
        });
        let Some(peer) = peer else { return false };
        let Some((false, reported_at)) = self.remote_playback(peer, now) else { return false };
        if (!self.membership.contains(peer)
            && now.mono.saturating_since(reported_at) < OUTSIDE_JOIN_IDLE_MS)
            || self
                .idle_claimed
                .is_some_and(|(prev, req)| prev == peer && now.mono.saturating_since(req) < 2_000)
        {
            return false;
        }
        self.activity_at = None;
        self.idle_claimed = Some((peer, now.mono));
        self.emit_ownership_claim(session::ClaimReason::IdleActivity);
        true
    }

    fn activity_target(&self, now: Clock) -> ActivityTarget {
        let mut found = None;
        for host in self.discovery.hosts() {
            if Some(host.address) == self.local_address
                || !host.authenticated
                || host.session.is_none()
                || !self.membership.contains(host.address)
            {
                continue;
            }
            if self.config.accessory.is_some_and(|a| {
                self.peers.fresh_from(now, a, host.address).is_some_and(|r| {
                    Some(r.air_session) == host.session
                        && !r.flag.is_pending()
                        && !r.peers.contains(&host.address)
                })
            }) {
                continue;
            }
            if found.is_some() {
                return ActivityTarget::Several;
            }
            found = Some(host.address);
        }
        found.map_or(ActivityTarget::None, ActivityTarget::One)
    }

    fn reconnect_peers(&self) -> Vec<Address> {
        let peers =
            if self.pod_peers_known { &self.pod_peers } else { &self.selected.peers_seated };
        peers
            .iter()
            .copied()
            .filter(|p| Some(*p) != self.local_address && self.membership.contains(*p))
            .collect()
    }

    fn send_reconnect_requests(&mut self) {
        let Some(local) = self.local_address else { return };
        for peer in self.reconnect_peers() {
            if let Some(pkt) = setup::reconnect_request(peer, local) {
                eprintln!(
                    "fleetpodsd: asking seated fleet peer {peer} to disconnect for Apple reconnect"
                );
                self.queue_setting(pkt);
            }
        }
    }

    pub(crate) fn playback_card(&self) -> Option<(String, String)> {
        let address = self.config.accessory?;
        let card = self.last_graph.as_ref()?.cards.iter().find(|c| c.address == Some(address))?;
        let profile = card.active.as_deref().filter(|p| p.starts_with("a2dp-sink"))?;
        Some((card.name.clone(), profile.to_string()))
    }

    fn fleet(&mut self, command: FleetCommand, now: Clock) -> Response {
        if self.routing.phase().busy() && matches!(command, FleetCommand::Invite { .. }) {
            return Response::line("error: fleet request could not be completed");
        }
        let ok = match command {
            FleetCommand::LeaveInvitation { .. } | FleetCommand::Join { leave: true, .. } => {
                return Response::line("error: leaving a fleet requires the keyring worker")
            }
            FleetCommand::Remove { .. } => {
                return Response::line("error: removing a fleet member requires the keyring worker")
            }
            FleetCommand::Invite { address, name } => self.invite_os(address, &name, now),
            FleetCommand::Join { address, name, leave: false } => self.join_os(address, &name, now),
            FleetCommand::Submit { id, code } => {
                let accepted = self.enrollment.submit_code(id, code);
                if accepted {
                    self.answer_submit();
                }
                accepted
            }
            FleetCommand::Cancel { id } => {
                let peer = self.enrollment.peer().map(|(a, _)| a);
                let accepted = self.enrollment.cancel(id);
                if accepted {
                    self.pake = None;
                    self.offer = None;
                    if let Some(peer) = peer {
                        self.send(peer, Letter::Cancel { id });
                    }
                }
                accepted
            }
            FleetCommand::Bad => false,
        };
        Response::line(if ok { "ok" } else { "error: fleet request could not be completed" })
    }

    pub(crate) fn join_os(&mut self, peer: Address, name: &str, now: Clock) -> bool {
        if self.keyring_locked
            || self.membership.fleet().is_some()
            || self.enrollment.phase().active()
        {
            return false;
        }
        let Some(local) = self.local_address else { return false };
        let mut bytes = [0u8; 16];
        if os::random_bytes(&mut bytes).is_err() {
            return false;
        }
        let id = InvitationId::new(bytes);
        if !self.enrollment.receive_invite(local, peer, name, id, now.mono) {
            return false;
        }
        self.pake = None;
        self.offer = None;
        self.send(peer, Letter::JoinRequest { id, name: self.local_name.clone() });
        true
    }

    fn invite_os(&mut self, peer: Address, name: &str, now: Clock) -> bool {
        if self.keyring_locked {
            return false;
        }
        let Ok(code) = code::from_os() else { return false };
        let mut bytes = [0u8; 16];
        if os::random_bytes(&mut bytes).is_err() {
            return false;
        }
        let id = InvitationId::new(bytes);
        let prev = self.enrollment.id().zip(self.enrollment.peer().map(|(a, _)| a));
        let prev_active = self.enrollment.phase().active();
        let started = self.invite(peer, name, code, id, now);
        if started {
            if prev_active {
                if let Some((old_id, old_peer)) = prev {
                    self.send(old_peer, Letter::Cancel { id: old_id });
                }
            }
            self.pake = None;
            self.offer = None;
            self.send(peer, Letter::Hello { id, name: self.local_name.clone() });
        }
        started
    }

    pub(crate) fn follow_insertion(&mut self, now: Clock) {
        const INSERTION_GRACE_MS: u64 = 15_000;
        let Some(at) = self.selected.inserted_at else { return };
        if now.mono.saturating_since(at) > INSERTION_GRACE_MS || self.output.wants_output() {
            self.selected.inserted_at = None;
            return;
        }
        if self.connection.stage() != Stage::Ready
            || self.routing.phase().busy()
            || self.connection.apple_reconnect()
            || self.accessory.playback_blocked()
        {
            return;
        }
        let Some(graph) = self.last_graph.as_ref() else { return };
        let manual = self.session.manual_output;
        let returning = manual || self.session.moved_off_ear;
        if !returning && !crate::audio::route::playing_on_speakers(graph, self.output.source_sink())
        {
            return;
        }
        let free = match self.resolved(now).holder {
            Holder::Local { .. } => true,
            Holder::Remote { address: Some(peer), playing: false } => {
                self.audio.local_playing()
                    && matches!(self.remote_playback(peer, now), Some((false, _)))
            }
            _ => false,
        };
        if !free || self.outside_device_playing(now) {
            return;
        }
        self.selected.inserted_at = None;
        self.session.moved_off_ear = false;
        if manual {
            eprintln!("fleetpodsd: pods put back on; they replace the manually chosen output");
            self.session.manual_output = false;
        } else if returning {
            eprintln!("fleetpodsd: pods put back on; the output returns to them");
        } else {
            eprintln!(
                "fleetpodsd: pods put in while the speakers play; moving playback to the AirPods"
            );
        }
        self.remember_activity(now);
        self.claim_playback(now);
    }

    pub(crate) fn playback(&mut self, event: &crate::types::PlaybackEvent, now: Clock) -> Response {
        let reply = self.audio.player_event(event, now.unix);
        if matches!(event.kind, crate::types::PlayKind::Play | crate::types::PlayKind::Pause) {
            eprintln!(
                "fleetpodsd: media event source=observer application={:?} kind={:?} playing={} result={reply:?} mono_ms={}",
                event.application, event.kind, event.playing, now.mono.0
            );
        }
        if let PlayReply::Accepted { claim: true } = reply {
            self.remember_activity(now);
            self.claim_playback(now);
        }
        Response::line(match reply {
            PlayReply::Ok => "ok",
            PlayReply::Accepted { .. } => "accepted",
            PlayReply::InvalidOrStale => "invalid_or_stale",
            PlayReply::InvalidEvent => "invalid_event",
            PlayReply::Duplicate => "duplicate",
        })
    }

    fn cycle_noise(&mut self) {
        let current = self
            .accessory
            .noise
            .as_fresh()
            .copied()
            .or(self.config.noise)
            .unwrap_or(NoiseMode::Off);
        let order = [NoiseMode::Off, NoiseMode::Anc, NoiseMode::Transparency, NoiseMode::Adaptive];
        let start = order.iter().position(|m| *m == current).unwrap_or(0);
        for step in 1..order.len() {
            let next = order[(start + step) % order.len()];
            if self.accessory.model == Model::Unknown || self.accessory.model.allows(next) {
                self.request_noise(next);
                return;
            }
        }
    }

    fn request_noise(&mut self, mode: NoiseMode) {
        if self.accessory.model != Model::Unknown && !self.accessory.model.allows(mode) {
            return;
        }
        self.config.noise = Some(mode);
        self.queue_setting(setup::noise_mode(mode));
    }

    fn forget(&mut self, now: Clock) -> Response {
        let Some(address) = self.config.accessory else {
            return Response::line("error: no accessory");
        };
        self.effects.remove_device = Some(address);
        self.unpaired(address, now);
        Response::line("ok")
    }

    pub(crate) fn note_known_accessory(
        &mut self,
        address: Address,
        name: &str,
        connected: bool,
        now: Clock,
    ) {
        if self.config.accessory == Some(address) {
            return;
        }
        let was = self.tracked.get(&address).is_some_and(|r| r.bluez_connected);
        let report = self.tracked.entry(address).or_default();
        if !name.is_empty() && report.name != name {
            report.name = name.to_string();
        }
        report.bluez_connected = connected;
        if connected && !was {
            self.maybe_promote(address, now);
        }
    }

    pub(crate) fn unpaired(&mut self, address: Address, now: Clock) {
        if self.config.accessory != Some(address) {
            return;
        }
        self.interrupt(InterruptReason::Disconnect, now);
        self.reset_selected_accessory();
        self.select_accessory(None);
        self.effects.follow_link = false;
        self.effects.drop_link = false;
        self.accessory = self.nearby_pods.selected_report(now.mono).unwrap_or_default();
        eprintln!("fleetpodsd: Bluetooth pairing removed; waiting for manual pairing");
    }

    fn send_priority(&mut self, peer: Option<Address>, now: Clock) -> Response {
        let Some(local) = self.local_address else {
            return Response::line("control_unavailable");
        };
        if peer == Some(local) {
            return Response::line("invalid_priority_pair");
        }
        if let Some(reason) = self.priority_blocked() {
            return Response::line(reason);
        }
        let pkt = match peer {
            Some(peer) => setup::priority(peer, Some(local)),
            None => setup::priority(local, None),
        };
        let Some(pkt) = pkt else { return Response::line("invalid_priority_pair") };
        self.queue_priority(pkt, now);
        Response::line("written_waiting_for_ack")
    }

    fn incoming_route(&mut self, req: &Value, now: Clock) -> Response {
        let Some(peer) = req.get("peer").and_then(Value::as_str).and_then(Address::parse) else {
            return incoming_reply(false, "invalid_peer", 0);
        };
        if self.local_address == Some(peer) {
            return incoming_reply(false, "invalid_peer", 0);
        }
        let yield_seat = req.get("yield").and_then(Value::as_bool).unwrap_or(true);
        if let Some(reason) = self.priority_blocked() {
            return incoming_reply(false, reason, 0);
        }
        let Some(local) = self.local_address else {
            return incoming_reply(false, "control_unavailable", 0);
        };
        let pkt = if yield_seat {
            setup::priority(peer, Some(local))
        } else {
            setup::priority(local, Some(peer))
        };
        let Some(pkt) = pkt else { return incoming_reply(false, "invalid_priority_pair", 0) };
        if yield_seat {
            self.step_back(now);
        }
        let id = self.queue_priority(pkt, now);
        incoming_reply(true, "written_waiting_for_ack", id)
    }

    fn priority_blocked(&self) -> Option<&'static str> {
        if self.routing.phase().busy() {
            Some("fleet_routing_busy")
        } else if self.connection.stage() != Stage::Ready
            || self.connection.socket_up() != Some(true)
        {
            Some("control_unavailable")
        } else if self.selected.priority_until.is_some() {
            Some("request_pending")
        } else {
            None
        }
    }

    fn queue_priority(&mut self, packet: Vec<u8>, now: Clock) -> u64 {
        self.priority_generation = self.priority_generation.saturating_add(1);
        self.selected.priority_until = Some(now.mono.saturating_add(5_000));
        self.effects.control_out.push((self.connection.generation(), packet));
        self.priority_generation
    }

    fn queue_setting(&mut self, bytes: Vec<u8>) {
        if self.connection.socket_up() == Some(true) && self.connection.stage() == Stage::Ready {
            self.effects.control_out.push((self.connection.generation(), bytes));
        } else {
            self.selected.staged_controls.push(bytes);
        }
    }

    pub(crate) fn flush_settings(&mut self) {
        let gen = self.connection.generation();
        for bytes in std::mem::take(&mut self.selected.staged_controls) {
            self.effects.control_out.push((gen, bytes));
        }
    }

    pub(crate) fn resolved(&self, now: Clock) -> Resolved {
        let fleet = self.config.accessory.and_then(|a| self.peers.fresh(now, a));
        let media_ended = !self.selected.transport_active
            && self.accessory.source.known().is_some_and(|s| s.kind == SourceKind::Media);
        self.seat.resolve(
            SeatInputs {
                ownership: &self.accessory.ownership,
                source_report: &self.accessory.source,
                remote: &self.accessory.remote_address,
                fleet,
                local_address: self.local_address,
                local_playing: self.audio.local_playing(),
                routed_here: self.audio.routed(),
                observed_local: self.audio.observed_playback().or(media_ended.then_some(false)),
                playback_blocked: self.accessory.playback_blocked(),
            },
            &|peer| self.remote_playback(peer, now).map(|(observed, _)| observed),
        )
    }
}

fn incoming_reply(ok: bool, reason: &str, id: u64) -> Response {
    Response::line(format!("{{\"ok\":{ok},\"reason\":\"{reason}\",\"request_id\":{id}}}"))
}

fn placement(
    sight: &air::Frame,
    right: bool,
    prior: Option<Placement>,
) -> (Option<bool>, Option<bool>) {
    let worn = prior.is_some_and(|p| p.in_ear == Some(true));
    let sender = right != sight.primary_left;
    if sender && sight.this_in_case {
        return (Some(false), Some(true));
    }
    if sight.both_in_case {
        return if worn { (Some(true), Some(false)) } else { (Some(false), Some(true)) };
    }
    let in_ear = if right { sight.right_in_ear } else { sight.left_in_ear };
    (Some(in_ear), (in_ear || sender).then_some(false))
}

fn apply_proximity_frame(
    report: &mut Accessory,
    sight: &air::Frame,
    keys: Option<&AccessoryKeys>,
    irk_match: bool,
    apply_levels: bool,
    mut advertised_self_at: Option<&mut [Option<MonoMs>; 2]>,
    now: MonoMs,
) -> Option<(bool, bool)> {
    let recognized = sight.model != Model::Unknown;
    let model = if recognized { sight.model } else { report.model };
    let decision = air::decide(irk_match, recognized, model.is_headset(), keys.is_some())?;
    if sight.lid == Some(LidState::Closed) {
        report.pairing_at = None;
    }
    report.note_advertisement(now, sight.connection);
    if decision.adopt_model {
        report.note_model(sight.model);
    }
    if let Some(worn) = sight.head_worn {
        report.note_head_worn(worn, now);
    }
    let (mut buds, mut encrypted) = (false, false);
    if apply_levels && !model.is_headset() {
        buds = true;
        let sender_right = !sight.primary_left;
        if let Some(self_at) = advertised_self_at.as_deref_mut() {
            self_at[usize::from(sender_right)] = Some(now);
        }
        let mut placements = [(None, None); 2];
        for right in [false, true] {
            let slot = if right { &report.right_placement } else { &report.left_placement };
            let prior =
                if advertised_self_at.is_some() { slot.as_fresh() } else { slot.known() }.copied();
            let spoke = advertised_self_at.as_deref().is_some_and(|s| {
                s[usize::from(right)]
                    .is_some_and(|at| now.saturating_since(at) < ADVERTISED_SELF_MS)
            });
            placements[usize::from(right)] = match prior {
                Some(p) if right != sender_right && spoke => (p.in_ear, p.in_case),
                _ => placement(sight, right, prior),
            };
            let (in_ear, in_case) = placements[usize::from(right)];
            report.note_placement(right, in_ear, in_case, now);
        }
        if decision.encrypted {
            if let Some(keys) = keys {
                let plain = air::open_block(&keys.encryption, &sight.encrypted);
                let levels = air::levels(&plain, sight.primary_left, sight.this_in_case, false);
                for (right, cell) in [(false, levels.left), (true, levels.right)] {
                    let (in_ear, in_case) = placements[usize::from(right)];
                    let prior =
                        if right { report.right.as_fresh() } else { report.left.as_fresh() };
                    let battery = match cell {
                        Some(c) => Battery::new(c.level, c.charging),
                        None => prior.map(|p| p.battery),
                    };
                    if let Some(battery) = battery {
                        let in_case = in_case.or_else(|| {
                            cell.filter(|c| c.charging && in_ear != Some(true)).map(|_| true)
                        });
                        report.note_pod(right, Pod { battery, in_ear, in_case }, now);
                    }
                }
                if let Some(b) = levels.case.and_then(|c| Battery::new(c.level, c.charging)) {
                    report.note_case(b, now);
                }
                encrypted = true;
            }
        }
    } else if apply_levels && decision.encrypted {
        if let Some(keys) = keys {
            let plain = air::open_block(&keys.encryption, &sight.encrypted);
            if let Some(b) = air::levels(&plain, sight.primary_left, sight.this_in_case, true)
                .headset
                .and_then(|c| Battery::new(c.level, c.charging))
            {
                report.note_headset(b, now);
            }
            encrypted = true;
        }
    }
    if decision.case_battery {
        if let Some(b) = sight.case_level.and_then(|l| Battery::new(l, sight.case_charging)) {
            report.note_case(b, now);
        }
    }
    Some((buds, encrypted))
}

pub(crate) fn host_id(address: Option<Address>) -> HostId {
    let mut bytes = [0u8; 16];
    if let Some(address) = address {
        bytes[..6].copy_from_slice(&address.bytes());
    }
    HostId::new(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::members::{GroupKey, Member};
    use crate::step::{Effect, Input};

    fn clock() -> Clock {
        Clock::new(1_000, 1_700_000_000_000)
    }

    fn addr(n: u8) -> Address {
        Address::new([n, 2, 3, 4, 5, 6]).unwrap()
    }

    fn fleet(id: u8, key: u8) -> Fleet {
        Fleet {
            id: FleetId::new([id; 16]),
            key: GroupKey::new([key; 32]),
            members: vec![
                Member { address: addr(1), label: "xps".into() },
                Member { address: addr(2), label: "gram".into() },
            ],
        }
    }

    fn advertised(effects: &[Effect]) -> &[u8] {
        effects
            .iter()
            .find_map(|e| if let Effect::Advertise(b) = e { Some(b.as_slice()) } else { None })
            .expect("an advertisement")
    }

    #[test]
    fn enrolled_presence_is_sealed_only_and_reseals_on_new_fleet() {
        let now = clock();
        let mut sender = Daemon::new("xps");
        sender.set_local_address(Some(addr(1)));
        sender.restore_fleet(fleet(3, 0x11));
        let mut unenrolled = Daemon::new("gram");
        unenrolled.set_local_address(Some(addr(2)));
        let mut member = Daemon::new("gram");
        member.set_local_address(Some(addr(2)));
        member.restore_fleet(fleet(3, 0x11));

        let out = sender.step(Input::Tick, now);
        let frame = advertised(&out.effects);
        assert!(!presence::is_public(frame) && frame[0] == presence::SEALED_SESSION);
        unenrolled.step(Input::Advertisement(frame.to_vec()), now);
        member.step(Input::Advertisement(frame.to_vec()), now);
        assert!(unenrolled.saved_fleet().is_none() && unenrolled.discovery.hosts().is_empty());
        assert!(member.discovery.hosts().iter().any(|h| h.address == addr(1) && h.authenticated));

        assert!(sender.membership.mark_confirmed_empty());
        sender.restore_fleet(fleet(4, 0x22));
        let next = sender.step(Input::Tick, Clock::new(1_500, 1_700_000_000_500));
        let frame2 = advertised(&next.effects);
        let old = FleetKeys { id: [3; 16], key: [0x11; 32] };
        let new = FleetKeys { id: [4; 16], key: [0x22; 32] };
        assert!(presence::observe(frame2, Some(addr(2)), now.unix, Some(&new)).is_some());
        assert!(presence::observe(frame2, Some(addr(2)), now.unix, Some(&old)).is_none());
    }

    #[test]
    fn roster_watermark_rejects_replays_across_restart() {
        let now = clock();
        let pods = Address::parse("A0:00:00:00:00:03").unwrap();
        let keys = FleetKeys { id: [3; 16], key: [0x11; 32] };
        let session = [9u8; 16];
        let mut daemon = Daemon::new("gram");
        daemon.set_local_address(Some(addr(1)));
        daemon.select_accessory(Some(pods));
        daemon.restore_fleet(fleet(3, 0x11));
        let seen =
            presence::advertise_sealed(addr(2), "xps", now.unix, &keys, Some(session)).unwrap();
        daemon.step(Input::Advertisement(seen.clone()), now);
        let packet = roster_air::advertise(
            &RosterSnapshot {
                reporter: addr(2),
                session,
                sequence: 3,
                sent: now.unix,
                accessory: pods,
                peers: vec![addr(2)],
                audio_source: Some(addr(2)),
                last_use: now.unix,
                flag: RosterFlag::AudioIdle,
            },
            &keys,
        )
        .unwrap();
        let stored = daemon.step(Input::Advertisement(packet.clone()), now);
        let saved = stored
            .effects
            .iter()
            .find_map(|e| if let Effect::StoreWatermark(b) = e { Some(b.clone()) } else { None })
            .expect("watermark");
        assert!(daemon
            .step(Input::Advertisement(packet.clone()), now)
            .effects
            .iter()
            .all(|e| !matches!(e, Effect::StoreWatermark(_))));

        let mut restarted = Daemon::new("other");
        restarted.import_roster_watermark(&saved);
        restarted.set_local_address(Some(addr(1)));
        restarted.select_accessory(Some(pods));
        restarted.restore_fleet(fleet(3, 0x11));
        restarted.step(Input::Advertisement(seen), now);
        let rejected = restarted.step(Input::Advertisement(packet), now);
        assert!(rejected.effects.iter().all(|e| !matches!(e, Effect::StoreWatermark(_))));
        assert!(restarted.status_value(now)["fleet"]["roster"].as_object().unwrap().is_empty());
    }

    #[test]
    fn plaintext_letter_cannot_confirm_or_grant_and_expiry_clears_pake() {
        let now = clock();
        let mut daemon = Daemon::new("gram");
        daemon.set_local_address(Some(addr(1)));
        let id = InvitationId::new([7; 16]);
        assert!(daemon.receive_invite(addr(2), "xps", id, now));
        daemon.take_letters();
        for (idx, body) in [
            format!("{{\"type\":\"grant\",\"invitation_id\":\"{}\",\"confirm\":\"{}\",\"proposal\":{{\"id\":\"{}\",\"key\":\"{}\",\"members\":[{{\"address\":\"{}\",\"label\":\"xps\"}}]}}}}", id.hex(), "11".repeat(32), "22".repeat(16), "33".repeat(32), addr(2).display()),
            format!("{{\"type\":\"done\",\"invitation_id\":\"{}\"}}", id.hex()),
            format!("{{\"type\":\"commit\",\"invitation_id\":\"{}\"}}", id.hex()),
        ].into_iter().enumerate() {
            for part in crate::fleet::radio::fragments(body.as_bytes(), addr(2), addr(1), [idx as u8 + 1; 8]) {
                let res = daemon.step(Input::Advertisement(part), now);
                assert_eq!(daemon.enrollment.phase(), EnrollPhase::WaitingOffer);
                assert!(daemon.saved_fleet().is_none());
                assert!(!res.effects.iter().any(|e| matches!(e, Effect::WriteKeyring(_))));
            }
        }
        let (pake, offer) = Pake::start(true, b"123456", b"ctx");
        daemon.offer = Some(offer);
        daemon.pake = Some(pake);
        daemon.step(Input::Tick, Clock::new(now.mono.0 + 600_000, now.unix.0 + 600_000));
        assert!(daemon.pake.is_none() && daemon.offer.is_none());
    }
}
