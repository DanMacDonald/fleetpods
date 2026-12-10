use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use serde_json::Value;

use crate::audio::mic::{self, Decoder, MicConsumer, MicPath, MicProducer, Microphone};
use crate::audio::other_use::{self, OtherUse};
use crate::audio::play::{Audio, PlayReply};
use crate::audio::route::{Graph, Health, Router};
use crate::audio::seat::{Holder, Inputs as SeatInputs, Resolved, Seat};
use crate::fleet::activity::{Preference as ActivityPref, Record as ActivityRecord};
use crate::fleet::cppmsg::Letter;
use crate::fleet::enroll::{Enrollment, Phase as EnrollPhase};
use crate::fleet::members::{AccessoryKeys, Fleet, Membership, Reject};
use crate::fleet::pod_state::{Identity as PodStateId, Packet as PodStatePacket, Sharing};
use crate::fleet::presence::{self, Discovery, FleetKeys};
use crate::fleet::radio::{
    Inbox, PresenceAir, PresenceMark, RosterAir, RosterKind, RosterMark, Schedule,
};
use crate::fleet::roster::{
    self as roster_air, Ingest, Peers, RosterFlag, RosterReport, Snapshot as RosterSnapshot,
};
use crate::fleet::route::{
    self as route_air, Answer, Kind as RouteKind, Message as RouteMessage, Phase, Routing,
};
use crate::linux::keyring::{KeyringCleared, KeyringStoredFleet};
use crate::linux::os;
use crate::panel::ipc::{reply_line, Command, FleetCommand};
use crate::panel::status;
use crate::pods::air;
use crate::pods::lifecycle::Lifecycle;
use crate::pods::link::{Connection, InterruptReason, Stage};
use crate::pods::nearby::Nearby;
use crate::pods::reports::{Accessory, Config, PairPrefs, Pod, SourceKind};
use crate::pods::setup;
use crate::types::{
    Address, Battery, Clock, Code, Evidence, FleetId, Generation, InvitationId, LidState, Model,
    MonoMs, NoiseMode, UnixMs,
};

mod session;

const REOPEN_HOLD_MS: u64 = 15_000;
/// How long this computer waits without playing before giving borrowed AirPods back.
const RETURN_IDLE_MS: u64 = 5_000;
/// How long after giving them back nothing passive reopens the link.
const HANDED_BACK_MS: u64 = 10 * 60_000;
const ADVERTISED_SELF_MS: u64 = 1_500;
const SLOT_HOLD_MS: u64 = 30_000;
const DISPLACEMENT_HOLD_MS: u64 = 5_000;
const ROSTER_PROBE_MS: u64 = 5_000;
const ROSTER_PROBE_INTERVAL_MS: u64 = 15_000;
const REJOIN_DELAY_MS: u64 = other_use::KICK_MS;
const REJOIN_WINDOW_MS: u64 = 20_000;
const JOIN_WITNESS_MS: u64 = 30_000;

#[cfg(feature = "formal")]
pub mod formal_reopen {
    pub use super::ReopenHold;
    pub use crate::audio::other_use::GRACE_MS;
    pub const HANDED_BACK_MS: u64 = super::HANDED_BACK_MS;
    pub const REOPEN_HOLD_MS: u64 = super::REOPEN_HOLD_MS;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum OwnerHold {
    #[default]
    Idle,
    Pending,
    Grace(MonoMs),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ReopenHold {
    displaced: bool,
    handed_back: Option<MonoMs>,
    other: OtherUse,
    slot_until: Option<MonoMs>,
    owner: OwnerHold,
}

impl ReopenHold {
    pub fn clear(&mut self) {
        *self = Self::default();
    }
    pub fn is_displaced(&self) -> bool {
        self.displaced
    }
    #[cfg(feature = "formal")]
    pub fn slot_until(&self) -> Option<MonoMs> {
        self.slot_until
    }
    pub fn mark_displaced(&mut self) {
        self.displaced = true;
    }
    pub fn clear_displacement(&mut self) {
        self.displaced = false;
    }
    pub fn clear_slot_loss(&mut self) {
        (self.displaced, self.slot_until) = (false, None);
    }
    /// Another device is using the AirPods: see [`OtherUse`].
    pub fn other_busy(&mut self, now: MonoMs) {
        self.other.busy(now);
    }
    pub fn other_kicked(&mut self, now: MonoMs) {
        self.other.kicked(now);
    }
    pub fn other_in_use(&self, now: MonoMs) -> bool {
        self.other.active(now)
    }
    /// The AirPods were given back to another device: nothing passive takes them again.
    pub fn mark_handed_back(&mut self, now: MonoMs) {
        self.handed_back = Some(now.saturating_add(HANDED_BACK_MS));
    }
    pub fn is_handed_back(&self, now: MonoMs) -> bool {
        self.handed_back.is_some_and(|u| now.0 < u.0)
    }
    /// The user asked for the AirPods: whatever the other device was doing, this wins.
    pub fn take_over(&mut self) {
        (self.other, self.handed_back) = (OtherUse::default(), None);
    }
    pub fn hold_slot(&mut self, until: MonoMs) {
        if self.slot_until.is_none_or(|h| h.0 < until.0) {
            self.slot_until = Some(until);
        }
    }
    pub fn wait_for_owner(&mut self) {
        self.owner = OwnerHold::Pending;
    }
    pub fn owner_landed(&mut self) {
        self.owner = OwnerHold::Idle;
    }
    pub fn slot_held(&mut self, now: MonoMs) -> bool {
        self.slot_until.take_if(|u| now.0 >= u.0);
        self.slot_until.is_some()
    }
    pub fn owner_blocked(&mut self, now: MonoMs) -> bool {
        let until = match self.owner {
            OwnerHold::Idle => return false,
            OwnerHold::Pending => {
                let u = now.saturating_add(REOPEN_HOLD_MS);
                self.owner = OwnerHold::Grace(u);
                u
            }
            OwnerHold::Grace(u) => u,
        };
        let blocked = now.0 < until.0;
        if !blocked {
            self.owner = OwnerHold::Idle;
        }
        blocked
    }
    pub fn passive_blocked(&mut self, now: MonoMs) -> bool {
        self.is_displaced()
            || self.is_handed_back(now)
            || self.other_in_use(now)
            || self.slot_held(now)
            || self.owner_blocked(now)
    }
}

#[derive(Default)]
pub(crate) struct PendingEffects {
    pub queued: Vec<crate::step::Effect>,
    pub control_out: Vec<(Generation, Vec<u8>)>,
    pub drop_link: bool,
    pub pause_players: Vec<String>,
    pub keyring_dirty: bool,
}

pub(crate) struct MicRing {
    producer: MicProducer,
    pub(crate) consumer: Option<MicConsumer>,
}

impl Default for MicRing {
    fn default() -> Self {
        let (producer, consumer) = mic::spsc();
        Self { producer, consumer: Some(consumer) }
    }
}

#[derive(Default)]
pub(crate) struct SelectedAccessory {
    pub(crate) staged_controls: Vec<Vec<u8>>,
    pub(crate) priority_until: Option<MonoMs>,
    pub(crate) transport_active: bool,
    pub(crate) pods_volume: Option<(u8, Option<UnixMs>)>,
    pub(crate) pair_audio_owner: Option<Address>,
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

type TimedFrame = (UnixMs, Vec<u8>);

#[derive(Default)]
pub(crate) struct RouteAirState {
    seq: u64,
    tx: Option<u64>,
    air_at: Option<MonoMs>,
    wait_from: Option<MonoMs>,
    water: BTreeMap<Address, ([u8; 16], u64)>,
    seen: Vec<(Address, [u8; 16], u64, RouteKind, u64)>,
    reply: Option<(Address, [u8; 16], u64, TimedFrame)>,
    pub(crate) pending_admission: Option<PendingAdmission>,
    packet: Option<TimedFrame>,
    connection: Option<TimedFrame>,
}

impl RouteAirState {
    fn clear_tx(&mut self) {
        (self.tx, self.air_at, self.wait_from, self.packet, self.connection) =
            (None, None, None, None, None);
    }
    fn retry_due(&self, now: MonoMs) -> bool {
        self.air_at.is_none_or(|at| now.saturating_since(at) >= route_air::RETRY_MS)
    }
    fn record_water(&mut self, source: Address, session: [u8; 16], seq: u64) {
        let next = match self.water.get(&source) {
            Some(&(prev_ses, prev_seq)) if prev_ses == session => prev_seq.max(seq),
            _ => seq,
        };
        self.water.insert(source, (session, next));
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

#[derive(Default)]
pub struct Daemon {
    pub(crate) session: session::Session,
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
    pub(crate) mic_ring: MicRing,
    mic_decoder: Option<Decoder>,
    mic_started: bool,
    mic_source: Option<(Address, u32, String)>,
    pub(crate) outbox: Vec<(Address, Letter)>,
    pub(crate) keyring_locked: bool,
    pub(crate) effects: PendingEffects,
    priority_generation: u64,
    pub(crate) seat: Seat,
    pub(crate) hold: ReopenHold,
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
    pub(crate) roster_air: RosterAir,
    pub(crate) roster_dirty: bool,
    local_use: Option<UnixMs>,
    pub(crate) pod_peers: Vec<Address>,
    pub(crate) pod_peers_at: Option<UnixMs>,
    pub(crate) roster_probe: Option<(Generation, MonoMs)>,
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
        Self {
            local_name: local_name.into(),
            air_session: os::random_array().unwrap_or([0; 16]),
            ..Self::default()
        }
    }
    pub(crate) fn fleet_keys(&self) -> Option<FleetKeys> {
        self.membership.fleet().map(|f| FleetKeys { id: f.id.bytes(), key: *f.key.as_bytes() })
    }
    pub(crate) fn ready(&self) -> bool {
        self.connection.stage() == Stage::Ready
    }
    pub(crate) fn link_up(&self) -> bool {
        self.ready() && self.connection.socket == Some(true)
    }
    pub(crate) fn radio_quiet(&self) -> bool {
        self.suspending || self.adapter_down
    }
    pub(crate) fn routing_busy(&self) -> bool {
        self.routing.phase.busy() || self.connection.apple_reconnect()
    }
    pub(crate) fn disconnected(&self) -> bool {
        self.connection.interrupt_reason() == Some(InterruptReason::Disconnect)
    }
    pub(crate) fn owns_airpods(&self) -> bool {
        self.accessory.ownership.as_fresh() == Some(&true)
    }
    pub fn select_accessory(&mut self, address: Option<Address>) {
        if self.config.accessory != address {
            self.bluetooth_bonded = None;
            self.activity_preference.select_accessory(address);
            self.pod_state.scope(None);
            self.outbound.pod_state = None;
            self.effects.queued.push(crate::step::Effect::SelectAccessory { accessory: address });
        }
        self.config.accessory = address;
    }
    pub(crate) fn activate_accessory(&mut self, address: Address, now: Clock) {
        if self.config.accessory == Some(address) {
            return;
        }
        let switched = self.config.accessory.is_some();
        if let Some(old) = self.config.accessory {
            self.config.saved_prefs.insert(old, self.config.prefs.clone());
            let mut report = std::mem::take(&mut self.accessory);
            report.drop_control_reports();
            report.bluez_connected = false;
            self.tracked.insert(old, report);
            if !matches!(self.connection.stage(), Stage::Idle | Stage::Waiting) {
                self.effects.queued.push(crate::step::Effect::Disconnect { accessory: old });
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
            Some(prefs) => self.config.prefs = prefs,
            None if switched => self.config.prefs = PairPrefs::default(),
            None => {}
        }
        self.accessory.pairing_at = None;
        self.hold.clear();
        self.select_accessory(Some(address));
    }
    pub(crate) fn abort_routing(&mut self) {
        self.routing.restart();
        self.route_air.pending_admission = None;
    }
    pub(crate) fn queue_control(&mut self, bytes: Vec<u8>) {
        self.effects.control_out.push((self.connection.generation, bytes));
    }
    pub(crate) fn pod_peers_known(&self) -> bool {
        self.pod_peers_at.is_some()
    }
    pub(crate) fn is_fleet_peer(&self, address: Address) -> bool {
        Some(address) != self.local_address && self.membership.contains(address)
    }
    pub(crate) fn fresh_roster(&self, now: Clock) -> Option<&RosterReport> {
        self.config.accessory.and_then(|a| self.peers.fresh(now, a))
    }
    pub(crate) fn refresh_nearby_accessory(&mut self, now: MonoMs) {
        if self.config.accessory.is_none() {
            if let Some(report) = self.nearby_pods.selected_report(now) {
                self.accessory = report;
            }
        }
    }
    fn reset_selected_accessory(&mut self) {
        self.drop_reports();
        self.connection.interrupt(InterruptReason::Switch);
        self.connection.wait_for_request();
        self.connection.bluez = Some(false);
        self.session.reset_accessory();
        (self.seat, self.lifecycle, self.selected) = Default::default();
        self.output.release();
        self.output.fail_acquisition();
        self.abort_routing();
        self.route_air.clear_tx();
        self.effects.control_out.clear();
        self.hold.clear();
        self.audio.reset_accessory();
        self.output_health.forget_server();
    }
    pub fn set_local_address(&mut self, address: Option<Address>) {
        self.local_address = address;
        if let Some(source) = address {
            self.outbound.note_source(source, os::random_array);
        }
    }
    pub fn set_identity(&mut self, name: impl Into<String>, sku: &str) {
        self.accessory.set_identity(name, sku);
    }
    pub fn connection(&self) -> &Connection {
        &self.connection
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
        format!("{}\n", self.status_value(now))
    }
    pub fn handle(&mut self, command: Command, now: Clock) -> Option<String> {
        let model = self.accessory.model;
        let allows = |ok: bool| model == Model::Unknown || ok;
        match command {
            Command::Status => reply_line(self.status_line(now)),
            Command::FleetReset => reply_line("error: fleet reset requires the keyring worker"),
            Command::Activity => reply_line(self.activity(None, now)),
            Command::ActivityAt(at) => reply_line(self.activity(Some(at), now)),
            Command::DeskIdle { idle, at } => reply_line(match session::recent_input(at, now) {
                Some(t) => {
                    if self.session.desk.is_none_or(|(_, seen)| t >= seen) {
                        self.session.desk = Some((idle, t));
                    }
                    "ok"
                }
                None => "ignored",
            }),
            Command::Connect => reply_line(self.connect(now)),
            Command::AudioReset => reply_line(self.reset_audio_output()),
            Command::ReconnectPeer => {
                let reply = self.reconnect_peer(now);
                eprintln!("fleetpodsd: reconnect-peer requested: {reply}");
                reply_line(reply)
            }
            Command::HandoffRelease => reply_line(self.release(now)),
            Command::HandoffClaim => reply_line(self.claim_handoff(now)),
            Command::Noise(mode) => {
                self.request_noise(mode);
                None
            }
            Command::Adaptive(v) => {
                if allows(model.supports_adaptive()) {
                    self.config.prefs.adaptive = Some(v);
                    self.queue_setting(setup::adaptive_level(v));
                }
                None
            }
            Command::Conversation(v) => {
                if allows(model.supports_conversation_awareness()) {
                    self.config.prefs.conversation = Some(v);
                    self.queue_setting(setup::conversation(v));
                }
                None
            }
            Command::OneBud(v) => {
                if allows(model.supports_one_bud_anc()) {
                    self.config.prefs.one_bud = Some(v);
                    self.queue_setting(setup::one_bud(v));
                }
                None
            }
            Command::Ear(b) => {
                self.config.prefs.ear = b;
                None
            }
            Command::Fleet(Ok(cmd)) => reply_line(self.fleet(cmd, now)),
            Command::Fleet(Err(())) => reply_line("error: invalid fleet JSON"),
            Command::Playback(Ok(event)) => reply_line(self.playback(&event, now)),
            Command::Playback(Err(())) => reply_line("invalid_json"),
            Command::Reopen => reply_line("error: this daemon runs headless and has no window"),
            Command::ScanPause | Command::ScanResume => {
                reply_line("error: discovery control is not available")
            }
            Command::Disconnect => {
                self.effects.drop_link = true;
                self.interrupt(InterruptReason::Disconnect, now);
                reply_line("ok")
            }
            Command::Forget => reply_line(match self.config.accessory {
                Some(accessory) => {
                    self.effects.queued.push(crate::step::Effect::RemoveDevice { accessory });
                    self.unpaired(accessory, now);
                    "ok"
                }
                None => "error: no accessory",
            }),
            Command::Select(a) if self.config.accessory == Some(a) => reply_line("ok"),
            Command::Select(a)
                if self.tracked.contains_key(&a)
                    || self.membership.accessory_keys.contains_key(&a) =>
            {
                self.activate_accessory(a, now);
                reply_line("ok")
            }
            Command::Select(_) => reply_line("error: unknown accessory"),
            Command::NoiseCycle => {
                self.cycle_noise();
                None
            }
            Command::Solo => reply_line(self.send_priority(None, now)),
            Command::Priority(peer) => reply_line(match Address::parse(peer.trim()) {
                Some(addr) => self.send_priority(Some(addr), now),
                None => "invalid_address",
            }),
            Command::Incoming(Ok(request)) => reply_line(self.incoming_route(&request, now)),
            Command::Incoming(Err(())) => reply_line(incoming_reply(false, "invalid_json", 0)),
            Command::Unknown => None,
        }
    }
    pub(crate) fn pod_pair_other(&self) -> Option<Address> {
        let local = self.local_address?;
        (self.pod_peers_known() && self.pod_peers.len() == 2 && self.pod_peers.contains(&local))
            .then(|| self.pod_peers.iter().copied().find(|p| *p != local))
            .flatten()
    }
    pub(crate) fn note_link_returned(&mut self, at: MonoMs) {
        if self.radio_quiet()
            || self.connection.interrupt_reason() == Some(InterruptReason::LinkLost)
            || self.connection.arm_resume(at.saturating_add(crate::pods::link::RESUME_GRACE_MS))
        {
            return;
        }
        self.effects.queued.push(crate::step::Effect::FollowLink);
    }
    pub(crate) fn pairing_elsewhere(&self, now: MonoMs) -> bool {
        self.config.accessory.is_some_and(|a| self.membership.accessory_keys.contains_key(&a))
            && self.accessory.pairing_at.is_some_and(|at| now.saturating_since(at) < 3_000)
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
            self.discovery.observe(from, name, now.unix, false, None);
        }
    }
    pub(crate) fn offer_presence(&mut self, now: Clock) {
        let Some(address) = self.local_address else {
            self.outbound.presence = None;
            return;
        };
        if self.keyring_locked
            || matches!(self.membership.store, crate::fleet::members::Store::Unavailable)
        {
            self.outbound.presence = None;
            self.presence_air = Default::default();
            return;
        }
        let mark = self.presence_plan(address, now.mono);
        if !self.presence_air.due(&mark, now.mono, presence::REFRESH_MS) {
            return;
        }
        let frame = match self.fleet_keys().filter(|_| mark.fleet.is_some()) {
            Some(keys) => {
                presence::advertise_sealed(address, &self.local_name, now.unix, &keys, mark.session)
            }
            None => presence::advertise_setup(address, &self.local_name, now.unix, Some(false)),
        };
        self.outbound.presence = frame.map(|f| (f, mark.handoff));
    }
    pub(crate) fn presence_plan(&mut self, address: Address, now: MonoMs) -> PresenceMark {
        let fleet = self.membership.fleet().map(|f| f.id);
        let session = fleet.map(|id| self.routing_session(Some(id)));
        let handoff = self.routing.phase.busy()
            || self.outbound.route.as_ref().is_some_and(|r| now <= r.until);
        PresenceMark { address, name: self.local_name.clone(), fleet, session, handoff }
    }
    fn routing_session(&mut self, fleet: Option<FleetId>) -> [u8; 16] {
        if self.session_fleet != fleet {
            self.session_fleet = fleet;
            self.air_session = os::random_array().unwrap_or([0; 16]);
        }
        self.air_session
    }
    pub(crate) fn offer_roster(&mut self, now: Clock) {
        let (Some(reporter), Some(fleet), Some(accessory)) =
            (self.local_address, self.membership.fleet().map(|f| f.id), self.config.accessory)
        else {
            self.outbound.roster = None;
            return;
        };
        let session = self.routing_session(Some(fleet));
        if session == [0; 16] || now.unix.0 == 0 {
            self.outbound.roster = None;
            return;
        }
        let peers = if self.selected.pod_list_seen || self.pod_peers_known() {
            self.pod_broadcast(now)
        } else {
            self.seated_members()
        };
        let (audio_source, audio_idle) = self.roster_audio(now);
        let audio_source = audio_source.filter(|owner| peers.contains(owner));
        if let (Some(r), Some(at)) = (self.accessory.source.known(), self.accessory.source.at()) {
            let observed = now.unix_at(at);
            if r.local && self.local_use.is_none_or(|prev| observed > prev) {
                self.local_use = Some(observed);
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
        let mark =
            RosterMark { fleet, session, accessory, peers: peers.clone(), audio_source, flag };
        let changed = self.roster_air.mark.as_ref() != Some(&mark);
        let aged = self
            .roster_air
            .aired
            .is_none_or(|at| now.mono.saturating_since(at) >= presence::REFRESH_MS);
        if !changed && (!aged || self.outbound.roster.is_some()) {
            return;
        }
        self.roster_air.seq = self.roster_air.seq.saturating_add(1);
        let air = RosterSnapshot {
            reporter,
            session,
            sequence: self.roster_air.seq,
            sent: now.unix,
            accessory,
            peers,
            audio_source,
            last_use,
            flag,
        };
        let Some(frame) = self.fleet_keys().and_then(|k| roster_air::advertise(&air, &k)) else {
            self.outbound.roster = None;
            return;
        };
        let kind = match (changed && self.roster_air.mark.is_some(), flag.is_intent()) {
            (true, true) => RosterKind::Intent,
            (true, false) => RosterKind::Change,
            (false, _) => RosterKind::Routine,
        };
        self.outbound.offer_roster(frame, kind);
        self.roster_air.mark = Some(mark);
    }
    pub(crate) fn hear_roster(&mut self, s: RosterSnapshot, now: Clock) {
        if Some(s.reporter) == self.local_address
            || !roster_air::fresh(s.sent, now.unix)
            || !self.membership.contains(s.reporter)
            || !self.discovery.refresh_session(s.reporter, s.session, s.sent)
        {
            return;
        }
        let remembered = s.peers.clone();
        let outcome = self.peers.ingest_air(
            RosterReport {
                reporter_address: s.reporter,
                accessory: s.accessory,
                seq: s.sequence,
                at: now.mono,
                sent: s.sent,
                peers: s.peers,
                audio_source: s.audio_source,
                flag: s.flag,
                air_session: s.session,
            },
            self.config.accessory,
        );
        if outcome == Ingest::Stored {
            if !remembered.is_empty() {
                if !self.selected.pod_order_seen
                    && same_set(&remembered, &self.selected.pod_order)
                    && remembered != self.selected.pod_order
                {
                    self.selected.pod_order.clone_from(&remembered);
                    if same_set(&remembered, &self.pod_peers) {
                        self.pod_peers.clone_from(&remembered);
                        self.roster_dirty = true;
                    }
                }
                self.selected.held_peers.clone_from(&remembered);
                self.selected.held_reporter = Some(s.reporter);
            } else if self.selected.held_reporter == Some(s.reporter) {
                self.selected.held_peers.clear();
                self.selected.held_reporter = None;
            }
            if let Some(local) = self.local_address.filter(|local| {
                !s.flag.is_pending()
                    && self.ready()
                    && !self.connection.apple_reconnect()
                    && self.pod_peers_known()
                    && self.pod_peers.len() == 2
                    && self.pod_peers.contains(local)
                    && remembered.len() == 2
                    && remembered.contains(&s.reporter)
                    && !remembered.contains(local)
                    && self.roster_probe.is_none()
                    && self.roster_probe_after.is_none_or(|at| now.mono >= at)
            }) {
                let _ = local;
                self.roster_probe =
                    Some((self.connection.generation, now.mono.saturating_add(ROSTER_PROBE_MS)));
                self.roster_probe_after = Some(now.mono.saturating_add(ROSTER_PROBE_INTERVAL_MS));
                self.queue_control(setup::request_keys().to_vec());
            }
            if s.flag.is_intent() {
                self.note_fleet_intent(s.reporter, now);
            }
        }
        self.roster_dirty |= outcome != Ingest::Replay;
    }
    pub fn import_roster_watermark(&mut self, bytes: &[u8]) {
        self.peers.import_air(bytes);
    }
    pub fn restore_activity_preference(&mut self, bytes: &[u8]) {
        self.activity_preference.restore(bytes);
    }
    pub(crate) fn queue_outgoing_route(&mut self, now: Clock) {
        if !self.routing.phase.busy() {
            self.route_air.clear_tx();
            return;
        }
        let tx = self.routing.tx;
        if self.route_air.tx != Some(tx) {
            self.route_air.clear_tx();
            (self.route_air.tx, self.route_air.wait_from) = (Some(tx), Some(now.mono));
        }
        if self
            .route_air
            .wait_from
            .is_some_and(|at| now.mono.saturating_since(at) >= route_air::LIFETIME_MS)
        {
            let _ = self.routing.fail(tx, "timed_out", now.unix);
            self.outbound.route = None;
            self.session.background_requested = false;
            if self.output.wants_output() {
                self.begin_direct_open(now);
            }
            return;
        }
        let (kind, retain, note) = match self.routing.phase {
            Phase::WaitingAdmission if self.route_air.retry_due(now.mono) => {
                (RouteKind::Request, None, false)
            }
            Phase::Connecting if self.ready() => (RouteKind::Connection, self.routing.retain, true),
            Phase::WaitingCompletion if self.route_air.retry_due(now.mono) => {
                if let Some((sent, frame)) = self.route_air.connection.clone() {
                    self.route_air.air_at = Some(now.mono);
                    self.offer_route_frame(sent, frame, now);
                }
                return;
            }
            _ => return,
        };
        let cached = if note { &self.route_air.connection } else { &self.route_air.packet }.clone();
        let framed = cached.or_else(|| {
            let (source, target, accessory) =
                (self.local_address?, self.routing.peer?, self.config.accessory?);
            if (note && retain.is_none())
                || (kind == RouteKind::Request && !self.membership.contains(target))
            {
                return None;
            }
            let target_session = self.discovery.hosts().iter().find_map(|h| {
                (h.address == target && h.authenticated).then_some(h.session).flatten()
            })?;
            let fleet = self.membership.fleet()?.id;
            let frame = self.make_route_frame(
                RouteMessage {
                    kind,
                    result: Answer::Ok,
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
            )?;
            Some((now.unix, frame))
        });
        if let Some((sent, frame)) = framed {
            *(if note { &mut self.route_air.connection } else { &mut self.route_air.packet }) =
                Some((sent, frame.clone()));
            if !note || self.routing.note_connecting(tx) {
                self.route_air.air_at = Some(now.mono);
                self.offer_route_frame(sent, frame, now);
            }
        }
    }
    fn offer_route_frame(&mut self, sent: UnixMs, frame: Vec<u8>, now: Clock) {
        if !route_air::fresh(sent, now.unix) {
            return;
        }
        let remaining = sent.0.saturating_add(route_air::LIFETIME_MS).saturating_sub(now.unix.0);
        self.outbound.offer_route(frame, now.mono.saturating_add(remaining));
    }
    fn seated_members(&self) -> Vec<Address> {
        let (Some(reporter), Some(accessory)) = (self.local_address, self.config.accessory) else {
            return Vec::new();
        };
        let mut peers = Vec::new();
        let mut add = |p: Address| {
            if p != accessory
                && self.membership.contains(p)
                && !peers.contains(&p)
                && peers.len() < 2
            {
                peers.push(p);
            }
        };
        if self.ready() {
            add(reporter);
        }
        for &peer in &self.selected.held_peers {
            add(peer);
        }
        if let Some(&remote) = self.accessory.remote_address.as_fresh() {
            add(remote);
        }
        peers
    }
    pub(crate) fn pod_broadcast(&self, now: Clock) -> Vec<Address> {
        let Some(local) = self.local_address else { return Vec::new() };
        if !self.ready() || !self.pod_peers.contains(&local) || self.pod_peers.len() > 2 {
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
        if self.pod_peers_known() && same_set(&self.pod_peers, &peers) {
            return;
        }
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
            self.selected.pod_order_seen |= self.selected.pod_order.len() < 2;
            for &peer in &peers {
                if !self.selected.pod_order.contains(&peer) {
                    self.selected.pod_order.push(peer);
                }
            }
        }
        (self.selected.pod_list_seen, self.pod_peers_at) = (true, Some(now));
        self.pod_peers.clone_from(&self.selected.pod_order);
        self.peer_playback.retain(|p, _| self.pod_peers.contains(p));
    }
    pub(crate) fn note_peer_playback(&mut self, peer: Address, playing: bool, now: Clock) {
        if self.local_address == Some(peer) || !self.pod_peers.contains(&peer) {
            return;
        }
        if self.peer_playback.get(&peer).is_none_or(|old| old.0 != playing) {
            self.idle_claimed = None;
        }
        self.peer_playback.insert(peer, (playing, now.mono));
        if playing
            && self.membership.contains(peer)
            && self.owns_airpods()
            && !self.audio.local_playing
        {
            if let Some((_, resume_at)) = &mut self.session.stem_pause {
                *resume_at = Some(now.mono.saturating_add(600));
            }
        }
    }
    fn remote_playback(&self, peer: Address, now: Clock) -> Option<(bool, MonoMs)> {
        let linked = self.ready();
        let relay = self.peer_playback.get(&peer).copied().filter(|(_, at)| {
            linked || now.mono.saturating_since(*at) <= crate::pods::reports::REPORT_TTL_MS
        });
        let roster = self
            .fresh_roster(now)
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
            self.apple_labels_dirty |= self.apple_labels.remove(&address).is_some();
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
        if !self.ready() || !self.pod_peers_known() {
            return;
        }
        let Some(local) = self.local_address.filter(|l| self.pod_peers.contains(l)) else {
            return;
        };
        let gen = self.connection.generation;
        if self.selected.introduced_peers.0 != gen {
            self.selected.introduced_peers = (gen, Vec::new());
            self.selected.peer_media_sent.clear();
        }
        self.selected.peer_media_sent.retain(|p, _| self.pod_peers.contains(p));
        self.selected.introduced_peers.1.retain(|p| self.pod_peers.contains(p));
        let playing = self.audio.local_playing && !self.accessory.playback_blocked();
        for &peer in &self.pod_peers {
            if peer == local {
                continue;
            }
            if !self.selected.introduced_peers.1.contains(&peer) {
                for pkt in setup::introduction(local, peer, &self.local_name, playing) {
                    self.effects.control_out.push((gen, pkt));
                }
                self.selected.introduced_peers.1.push(peer);
            } else if self.selected.peer_media_sent.get(&peer) != Some(&playing) {
                let pkt = setup::media_information(local, peer, &self.local_name, playing);
                self.effects.control_out.push((gen, pkt));
            }
            self.selected.peer_media_sent.insert(peer, playing);
        }
    }
    fn make_route_frame(&mut self, mut msg: RouteMessage, fleet: FleetId) -> Option<Vec<u8>> {
        let keys = self.fleet_keys()?;
        msg.source_session = self.routing_session(Some(fleet));
        self.route_air.seq = self.route_air.seq.checked_add(1)?;
        if msg.source_session == [0; 16] || msg.sent.0 == 0 {
            return None;
        }
        msg.sequence = self.route_air.seq;
        route_air::advertise(&msg, &keys)
    }
    pub(crate) fn hear_route(&mut self, msg: RouteMessage, now: Clock) {
        let Some(local) = self.local_address else { return };
        if msg.target != local || !route_air::fresh(msg.sent, now.unix) {
            return;
        }
        let Some(fleet) = self.membership.fleet().map(|f| f.id) else { return };
        if msg.target_session != self.routing_session(Some(fleet))
            || !self.membership.contains(msg.source)
            || !self.discovery.refresh_session(msg.source, msg.source_session, msg.sent)
        {
            return;
        }
        if msg.kind == RouteKind::Request {
            self.hear_request(msg, now);
            return;
        }
        let tx = u64::from_be_bytes(msg.transaction);
        if self.routing.tx != tx || self.routing.peer != Some(msg.source) {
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
                if !self.routing.admit(tx, msg.retain) {
                    return;
                }
                if self.seat.user_intent_fresh(now.mono) {
                    self.claim_seat(now, true);
                }
                self.open_connection(now.mono);
            }
            (RouteKind::Admission, Answer::Busy) => {
                let _ = self.routing.peer_busy(tx);
            }
            (RouteKind::Admission, other) => {
                let _ = self.routing.fail(tx, other.text(), now.unix);
                if other == Answer::Unavailable && self.output.wants_output() {
                    self.session.background_requested = false;
                    self.begin_direct_open(now);
                } else if other == Answer::Unavailable && self.session.background_requested {
                    self.open_background_connection(now);
                } else {
                    self.session.background_requested = false;
                }
            }
            (RouteKind::Connection, _) => {
                if self.route_air.pending_admission.is_some() {
                    return;
                }
                if self.routing.phase != Phase::WaitingConnection {
                    self.replay_saved_route(&msg, now);
                    return;
                }
                self.reply_route(&msg, RouteKind::Complete, Answer::Ok, msg.retain, now);
                let _ =
                    self.routing.complete(tx, self.routing.retain == Some(msg.target), now.unix);
            }
            (RouteKind::Complete, _) => {
                let _ =
                    self.routing.complete(tx, self.routing.retain == Some(msg.source), now.unix);
            }
            (RouteKind::Request, _) => {}
        }
    }
    fn replay_saved_route(&mut self, msg: &RouteMessage, now: Clock) {
        if let Some((sent, pkt)) =
            self.route_air.reply.as_ref().and_then(|(src, ses, seq, timed)| {
                (*src == msg.source && *ses == msg.source_session && *seq == msg.sequence)
                    .then(|| timed.clone())
            })
        {
            self.offer_route_frame(sent, pkt, now);
        }
    }
    fn hear_request(&mut self, msg: RouteMessage, now: Clock) {
        if self
            .route_air
            .water
            .get(&msg.source)
            .is_some_and(|&(ses, seq)| ses == msg.source_session && msg.sequence <= seq)
        {
            self.replay_saved_route(&msg, now);
            return;
        }
        let mut seated = self.seated_members();
        seated.retain(|p| *p != msg.source);
        let holder = self.resolved(now).holder;
        let full_retain = self.local_address.filter(|local| {
            seated.len() == 2
                && seated.contains(local)
                && !seated.contains(&msg.source)
                && !matches!(holder, Holder::Remote { playing: true, .. })
        });
        let (answer, retain, take) =
            if self.routing_busy() || self.selected.priority_until.is_some() {
                (Answer::Busy, None, false)
            } else if !self.ready() {
                (Answer::Unavailable, None, false)
            } else if let Holder::Remote { address: Some(peer), playing: true } = holder {
                if self.pod_peers_known()
                    && self.pod_peers.contains(&peer)
                    && Some(peer) != self.local_address
                    && peer != msg.source
                {
                    (Answer::Ok, Some(peer), true)
                } else {
                    (Answer::RosterChanged, None, false)
                }
            } else if let Some(keep) = (seated.len() == 1).then(|| seated[0]).or(full_retain) {
                (Answer::Ok, Some(keep), true)
            } else {
                (Answer::RosterChanged, None, false)
            };
        if take {
            let tx = u64::from_be_bytes(msg.transaction);
            if !self.routing.accept_request(msg.source, tx) || !self.routing.grant(tx, retain) {
                if self.reply_route(&msg, RouteKind::Admission, Answer::Busy, None, now) {
                    self.route_air.record_water(msg.source, msg.source_session, msg.sequence);
                }
                return;
            }
            if let Some(stay) = retain {
                let prereq = if Some(stay) != self.local_address {
                    self.step_back(now);
                    self.effects.drop_link = true;
                    Some((8_000, Some(self.connection.generation)))
                } else if self.pod_peers_known()
                    && self.pod_peers.len() == 2
                    && !self.pod_peers.contains(&msg.source)
                {
                    self.queue_priority(setup::priority(stay, Some(msg.source)).unwrap(), now);
                    Some((5_000, None))
                } else {
                    None
                };
                if let Some((timeout_ms, release)) = prereq {
                    self.route_air.record_water(msg.source, msg.source_session, msg.sequence);
                    self.route_air.pending_admission = Some(PendingAdmission {
                        until: now.mono.saturating_add(timeout_ms),
                        release,
                        request: msg,
                    });
                    return;
                }
            }
        }
        if self.reply_route(&msg, RouteKind::Admission, answer, retain, now) {
            self.route_air.record_water(msg.source, msg.source_session, msg.sequence);
        }
    }
    pub(crate) fn finish_admission(&mut self, result: Answer, now: Clock) {
        let Some(pending) = self.route_air.pending_admission.take() else { return };
        let req = pending.request;
        self.selected.priority_until = None;
        let tx = u64::from_be_bytes(req.transaction);
        if self.routing.tx != tx || self.routing.phase != Phase::WaitingConnection {
            return;
        }
        let retain = self.routing.retain;
        if result != Answer::Ok {
            self.routing.fail(tx, result.text(), now.unix);
        }
        self.reply_route(&req, RouteKind::Admission, result, retain, now);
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
        let Some(pkt) = self.make_route_frame(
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
        self.route_air.reply = Some((
            incoming.source,
            incoming.source_session,
            incoming.sequence,
            (now.unix, pkt.clone()),
        ));
        self.offer_route_frame(now.unix, pkt, now);
        true
    }
    pub fn invite(
        &mut self,
        peer: Address,
        name: &str,
        code: Code,
        id: InvitationId,
        now: Clock,
    ) -> bool {
        self.local_address.is_some_and(|local| {
            self.enrollment.begin_invite(local, peer, name, code, id, now.mono)
        })
    }
    pub fn persist_enrollment(&mut self, id: InvitationId) -> Result<(), Reject> {
        let proposal = self
            .enrollment
            .current
            .as_ref()
            .and_then(|e| e.proposal.clone())
            .ok_or(Reject::Empty)?;
        let addresses: Vec<Address> = proposal.members.iter().map(|m| m.address).collect();
        self.membership.apply(proposal)?;
        for address in addresses {
            self.discovery.clear_unjoined(address);
        }
        self.enrollment.note_persisted(id).then_some(()).ok_or(Reject::Empty)
    }
    pub fn saved_fleet(&self) -> Option<Fleet> {
        self.membership.fleet().cloned()
    }
    pub(crate) fn queue_accessory_keys(&mut self) {
        if !self.membership.accessory_keys.is_empty() {
            self.effects.queued.push(crate::step::Effect::WriteSecret {
                name: crate::linux::keyring::KEYS_ITEM.into(),
                bytes: crate::linux::keyring::encode_keys(&self.membership.accessory_keys),
            });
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
        if let Some(fleet) = fleet {
            self.restore_fleet(fleet);
        }
        match keys {
            Some(keys) if self.membership.accessory_keys.is_empty() => {
                self.membership.accessory_keys.extend(keys);
            }
            Some(_) => {}
            None => self.queue_accessory_keys(),
        }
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
            || self.enrollment.pending_fleet().is_some()
            || self.effects.keyring_dirty
            || self.routing.phase.busy()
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
        self.route_air.water.remove(&peer);
        for list in [&mut self.selected.held_peers, &mut self.selected.introduced_peers.1] {
            list.retain(|a| *a != peer);
        }
        if self.selected.held_reporter == Some(peer) {
            self.selected.held_reporter = None;
            self.selected.held_peers.clear();
        }
        self.peer_playback.remove(&peer);
        self.selected.peer_media_sent.remove(&peer);
        self.roster_dirty = true;
    }
    pub(crate) fn take_invitation(&mut self, id: InvitationId) -> Result<Enrollment, &'static str> {
        if !self
            .enrollment
            .current
            .as_ref()
            .is_some_and(|e| e.id == id && e.phase == EnrollPhase::Incoming && e.proposal.is_none())
        {
            return Err("error: this invitation is no longer awaiting a code\n");
        }
        Ok(std::mem::take(&mut self.enrollment))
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
        (self.keyring_locked, self.effects.keyring_dirty) = (false, false);
        (
            self.enrollment,
            self.radio_inbox,
            self.outbound,
            self.discovery,
            self.routing,
            self.route_air,
            self.roster_air,
            self.presence_air,
        ) = Default::default();
        self.outbox.clear();
        self.activity_preference.clear();
        self.pod_state.scope(None);
        self.peers = Default::default();
        self.roster_dirty = true;
        self.selected.held_peers.clear();
        self.selected.held_reporter = None;
        if self.output.wants_output() {
            self.routing.claim_audio();
        }
        self.session.intent_hold = None;
        self.routing_session(None);
    }
    pub fn restore_fleet(&mut self, fleet: Fleet) {
        let _ = self.membership.apply(fleet);
    }
    pub fn note_lid(&mut self, open: bool, now: MonoMs) {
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
        self.accessory.lid.observe(if open { LidState::Open } else { LidState::Closed }, now);
        self.enforce_connection_admission(now);
        if !open && self.hold.is_displaced() && self.accessory.wearing() != Some(true) {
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
            if let Some(owner) = owner {
                if Some(owner) == selected {
                    if self.membership.accessory_keys.contains_key(&owner) {
                        self.accessory.pairing_at = Some(now.mono);
                        self.enforce_connection_admission(now.mono);
                    }
                } else {
                    self.tracked.entry(owner).or_default().pairing_at = Some(now.mono);
                }
            }
            return;
        }
        let (Some(sight), Some(owner)) = (air::parse(payload), owner) else { return };
        let keys = self.membership.accessory_keys.get(&owner).cloned();
        let irk_match = keys.as_ref().is_some_and(|k| air::resolves(&k.irk, address));
        if Some(owner) != selected {
            let was_worn = self.tracked.get(&owner).is_some_and(|r| r.wearing() == Some(true));
            let report = self.tracked.entry(owner).or_default();
            if apply_proximity_frame(report, &sight, keys.as_ref(), irk_match, true, now.mono)
                .is_some()
            {
                if let Some(state) = sight.lid {
                    report.lid.observe(state, now.mono);
                }
            }
            if !was_worn && self.tracked.get(&owner).is_some_and(|r| r.wearing() == Some(true)) {
                self.maybe_promote(owner, now);
            }
            return;
        }
        if !irk_match && selected != Some(address) {
            return;
        }
        let apply_levels = !self.ready();
        let Some((buds, encrypted)) = apply_proximity_frame(
            &mut self.accessory,
            &sight,
            keys.as_ref(),
            irk_match,
            apply_levels,
            now.mono,
        ) else {
            return;
        };
        if sight.head_worn.is_some() || buds {
            self.note_ears(now.mono);
        }
        if buds && encrypted {
            self.enforce_connection_admission(now.mono);
        }
        if let Some(state) = sight.lid {
            self.note_lid(state == LidState::Open, now.mono);
        }
    }
    pub(crate) fn maybe_promote(&mut self, candidate: Address, now: Clock) {
        let bond_verified = self.tracked.get(&candidate).is_some_and(|r| r.bluez_connected);
        if self.config.accessory == Some(candidate)
            || (!self.membership.accessory_keys.contains_key(&candidate) && !bond_verified)
            || self.accessory.wearing() == Some(true)
            || (self.audio.local_playing && self.selected.transport_active)
        {
            return;
        }
        self.activate_accessory(candidate, now);
    }
    pub(crate) fn note_ears(&mut self, now: MonoMs) {
        let (left, right) = self.accessory.wear_state();
        let action = self.audio.ears(
            left,
            right,
            self.config.prefs.ear,
            self.accessory.model.is_headset(),
            now,
        );
        self.apply_ear_action(action);
        let Some(worn) = self.accessory.wearing() else { return };
        if !worn {
            self.selected.inserted_at = None;
        }
        match self.selected.worn {
            Some((prev, _)) if prev == worn => {}
            Some((false, since)) if now.saturating_since(since) >= 1_000 => {
                (self.selected.inserted_at, self.selected.worn) = (Some(now), Some((true, now)));
            }
            _ => self.selected.worn = Some((worn, now)),
        }
    }
    pub(crate) fn apply_ear_action(&mut self, action: crate::audio::play::EarAction) {
        match action {
            crate::audio::play::EarAction::Hold => {}
            crate::audio::play::EarAction::Pause(p) => self.effects.pause_players.extend(p),
            crate::audio::play::EarAction::Resume(p) => self.queue_resume(p),
        }
    }
    pub(crate) fn begin_capture(&mut self, now: MonoMs) {
        let on = self.accessory.conversation.as_fresh() == Some(&true);
        self.audio.conversation_suspended.get_or_insert(on);
        if on {
            self.queue_setting(setup::conversation(false));
        }
        self.mic_decoder =
            mic::format_for_sku(&self.accessory.sku).and_then(|fmt| Decoder::open(&fmt));
        self.mic_started = true;
        self.mic_path.delivering.store(self.mic_decoder.is_some(), Ordering::Relaxed);
        self.mic_path.discard.store(true, Ordering::Relaxed);
        self.queue_setting(mic::start_command());
        self.microphone.arm(now);
    }
    pub(crate) fn end_capture(&mut self) {
        let started = std::mem::take(&mut self.mic_started);
        self.mic_path.delivering.store(false, Ordering::Relaxed);
        self.mic_decoder = None;
        self.mic_path.discard.store(true, Ordering::Relaxed);
        if started && self.link_up() {
            self.effects.control_out.push((
                self.connection.generation,
                vec![0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x00, 0x00, 0x02, 0x00, 0x03, 0x01],
            ));
        }
        if self.audio.conversation_suspended.take() == Some(true) {
            self.queue_setting(setup::conversation(true));
        }
    }
    pub(crate) fn hear_microphone(&mut self, packet: &[u8], now: MonoMs) -> bool {
        let Some(res) = mic::audio_units(packet) else { return false };
        if !self.microphone.capturing() {
            return true;
        }
        match res {
            Err(()) => self.microphone.malformed = self.microphone.malformed.saturating_add(1),
            Ok(units) => {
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
        }
        true
    }
    pub(crate) fn pace_microphone(&mut self) -> Option<crate::step::Effect> {
        let next =
            match (self.link_up(), mic::format_for_sku(&self.accessory.sku), self.config.accessory)
            {
                (true, Some(fmt), Some(address)) => {
                    let name = self.accessory.name.trim();
                    Some((
                        address,
                        fmt.delivery_hz,
                        if name.is_empty() { "AirPods" } else { name }.into(),
                    ))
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
        if self.disconnected() {
            self.connection.prepare();
        }
    }
    pub(crate) fn preferred_connector(&self) -> Option<ActivityRecord> {
        let rec = self
            .activity_preference
            .record(self.membership.fleet()?.id.bytes(), self.config.accessory?)?;
        (Some(rec.owner) == self.local_address || self.membership.contains(rec.owner))
            .then_some(rec)
    }
    pub(crate) fn preferred_connection_allowed(&self) -> bool {
        !self.keyring_locked
            && (self.membership.fleet().is_none()
                || self.preferred_connector().is_some_and(|r| Some(r.owner) == self.local_address))
    }
    pub(crate) fn offer_activity(&mut self, now: Clock) {
        let (Some(record), Some(local), Some(keys)) =
            (self.preferred_connector(), self.local_address, self.fleet_keys())
        else {
            self.outbound.activity = None;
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
            && self.ready()
            && self.local_address.is_some()
            && self.roster_audio(now).0 == self.local_address;
        let (true, Some((_, accessory)), Some(local), Some(keys)) =
            (eligible, scope, self.local_address, self.fleet_keys())
        else {
            (self.pod_state.offered, self.outbound.pod_state) = (None, None);
            return;
        };
        let session = self.routing_session(self.membership.fleet().map(|f| f.id));
        if session != [0; 16] {
            let id = PodStateId { reporter: local, accessory, session };
            if let Some(frame) = self.pod_state.offer(id, &self.accessory, now, &keys) {
                self.outbound.pod_state = Some(frame);
            }
        }
    }
    pub(crate) fn fleet_pod_state(&self, now: Clock) -> Option<&PodStatePacket> {
        let (fleet, accessory) = (
            (!self.keyring_locked).then(|| self.membership.fleet()).flatten()?,
            self.config.accessory?,
        );
        let Holder::Remote { address: Some(address), .. } = self.resolved(now).holder else {
            return None;
        };
        let report = self
            .membership
            .contains(address)
            .then(|| self.peers.fresh_from(now, accessory, address))
            .flatten()
            .filter(|r| {
                !r.flag.is_pending()
                    && r.audio_source == Some(address)
                    && r.peers.contains(&address)
            })?;
        self.pod_state.current(
            fleet.id.bytes(),
            PodStateId { reporter: address, accessory, session: report.air_session },
            now,
        )
    }
    /// Evidence over the control link that a device outside the fleet is playing on the shared
    /// AirPods: the resolved holder, the fleet roster, or the pods' own per-peer playback report.
    fn outside_playback_evidence(&self, now: Clock) -> bool {
        let outside = |a: Address| Some(a) != self.local_address && !self.membership.contains(a);
        matches!(self.resolved(now).holder, Holder::Remote { address: Some(a), playing: true } if outside(a))
            || matches!(self.resolved(now).holder, Holder::Remote { address: None, playing: true })
            || self.config.accessory.and_then(|a| self.peers.fresh(now, a)).is_some_and(|r| {
                !r.flag.is_pending()
                    && !r.flag.is_audio_idle()
                    && r.audio_source.is_some_and(outside)
            })
            || self.pod_pair_other().is_some_and(|other| {
                outside(other) && self.peer_playback.get(&other).is_some_and(|(p, _)| *p)
            })
    }
    /// Without a link of our own the AirPods' advertisement still says whether they are playing.
    fn advertised_use(&self, now: MonoMs) -> bool {
        !self.ready()
            && self.connection.bluez != Some(true)
            && self
                .accessory
                .advertised_at
                .is_some_and(|at| now.saturating_since(at) <= other_use::ADVERTISEMENT_FRESH_MS)
            && self.accessory.ble_connection.is_some_and(other_use::advertised_busy)
    }
    /// Reads the evidence once per step, and again just before a link ends and takes it away.
    pub(crate) fn refresh_other_use(&mut self, now: Clock) {
        if self.outside_playback_evidence(now) || self.advertised_use(now.mono) {
            self.hold.other_busy(now.mono);
            self.session.other_seen = true;
        }
    }
    /// A phone or Mac is using the AirPods: nothing passive may take them from it.
    pub(crate) fn other_in_use(&self, now: Clock) -> bool {
        self.hold.other_in_use(now.mono)
    }
    pub(crate) fn claim_idle_on_activity(&mut self, now: Clock) -> bool {
        let Some(at) = self.activity_at else { return false };
        if now.mono.saturating_since(at) > 5_000 {
            self.activity_at = None;
            return false;
        }
        if self.session.manual_output
            || !self.ready()
            || self.routing_busy()
            || self.accessory.playback_blocked()
            || self.audio.local_playing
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
            let p = r.reporter_address;
            (p != local
                && self.membership.contains(p)
                && !r.flag.is_pending()
                && r.audio_source == Some(p)
                && r.flag.is_audio_idle()
                && self.pod_peers.len() == 2
                && self.pod_peers.contains(&local)
                && self.pod_peers.contains(&p)
                && r.peers.contains(&local)
                && r.peers.contains(&p))
            .then_some(p)
        });
        let Some(peer) = peer else { return false };
        let Some((false, reported_at)) = self.remote_playback(peer, now) else { return false };
        if (!self.membership.contains(peer) && now.mono.saturating_since(reported_at) < 10_000)
            || self
                .idle_claimed
                .is_some_and(|(prev, req)| prev == peer && now.mono.saturating_since(req) < 2_000)
        {
            return false;
        }
        (self.activity_at, self.idle_claimed) = (None, Some((peer, now.mono)));
        self.emit_ownership_claim();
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
        if !self.pod_peers_known() {
            return Vec::new();
        }
        self.pod_peers.iter().copied().filter(|p| self.is_fleet_peer(*p)).collect()
    }
    fn fleet(&mut self, command: FleetCommand, now: Clock) -> &'static str {
        if self.routing.phase.busy() && matches!(command, FleetCommand::Invite { .. }) {
            return "error: fleet request could not be completed";
        }
        let ok = match command {
            FleetCommand::LeaveInvitation { .. } | FleetCommand::Join { leave: true, .. } => {
                return "error: leaving a fleet requires the keyring worker"
            }
            FleetCommand::Remove { .. } => {
                return "error: removing a fleet member requires the keyring worker"
            }
            FleetCommand::Invite { address, name } => self.invite_os(address, &name, now),
            FleetCommand::Join { address, name, leave: false } => self.join_os(address, &name, now),
            FleetCommand::Submit { id, code } => {
                let ok = self.enrollment.submit_code(id, code);
                if ok {
                    self.answer_submit();
                }
                ok
            }
            FleetCommand::Cancel { id } => {
                let peer = self.enrollment.peer().map(|(a, _)| a);
                let ok = self.enrollment.cancel(id);
                if ok {
                    if let Some(peer) = peer {
                        self.send(peer, Letter::Cancel { id });
                    }
                }
                ok
            }
            FleetCommand::Dismiss { id } => {
                if self.enrollment.current.as_ref().is_some_and(|e| e.id == id && !e.phase.active())
                {
                    self.enrollment.current = None;
                }
                true
            }
            FleetCommand::Bad => false,
        };
        if ok {
            "ok"
        } else {
            "error: fleet request could not be completed"
        }
    }
    pub(crate) fn join_os(&mut self, peer: Address, name: &str, now: Clock) -> bool {
        let (Some(local), Some(id)) = (
            (!self.keyring_locked
                && self.membership.fleet().is_none()
                && !self.enrollment.phase().active())
            .then_some(self.local_address)
            .flatten(),
            os::random_array().map(InvitationId::new),
        ) else {
            return false;
        };
        if !self.enrollment.receive_invite(local, peer, name, id, now.mono) {
            return false;
        }
        self.send(peer, Letter::JoinRequest { id, name: self.local_name.clone() });
        true
    }
    fn invite_os(&mut self, peer: Address, name: &str, now: Clock) -> bool {
        let (Some(code), Some(id)) = (
            (!self.keyring_locked).then(|| Code::from_os().ok()).flatten(),
            os::random_array().map(InvitationId::new),
        ) else {
            return false;
        };
        let prev =
            self.enrollment.current.as_ref().filter(|e| e.phase.active()).map(|e| (e.id, e.peer));
        if !self.invite(peer, name, code, id, now) {
            return false;
        }
        if let Some((old_id, old_peer)) = prev {
            self.send(old_peer, Letter::Cancel { id: old_id });
        }
        self.send(peer, Letter::Hello { id, name: self.local_name.clone() });
        true
    }
    pub(crate) fn follow_insertion(&mut self, now: Clock) {
        let Some(at) = self.selected.inserted_at else { return };
        if now.mono.saturating_since(at) > 15_000 || self.output.wants_output() {
            self.selected.inserted_at = None;
            return;
        }
        if !self.ready() || self.routing_busy() || self.accessory.playback_blocked() {
            return;
        }
        let Some(graph) = self.last_graph.as_ref() else { return };
        let returning = self.session.manual_output || self.session.moved_off_ear;
        if !returning && !crate::audio::route::playing_on_speakers(graph, self.output.source_sink())
        {
            return;
        }
        let free = match self.resolved(now).holder {
            Holder::Local { .. } => true,
            Holder::Remote { address: Some(peer), playing: false } => {
                self.audio.local_playing
                    && matches!(self.remote_playback(peer, now), Some((false, _)))
            }
            _ => false,
        };
        if !free || self.other_in_use(now) {
            return;
        }
        (self.selected.inserted_at, self.session.moved_off_ear, self.session.manual_output) =
            (None, false, false);
        self.remember_activity(now);
        self.claim_playback(now);
    }
    pub(crate) fn playback(
        &mut self,
        event: &crate::types::PlaybackEvent,
        now: Clock,
    ) -> &'static str {
        let reply = self.audio.player_event(event, now.unix);
        if let PlayReply::Accepted { claim: true } = reply {
            self.remember_activity(now);
            self.claim_playback(now);
        }
        match reply {
            PlayReply::Ok => "ok",
            PlayReply::Accepted { .. } => "accepted",
            PlayReply::InvalidOrStale => "invalid_or_stale",
            PlayReply::InvalidEvent => "invalid_event",
            PlayReply::Duplicate => "duplicate",
        }
    }
    fn cycle_noise(&mut self) {
        let cur = self
            .accessory
            .noise
            .as_fresh()
            .copied()
            .or(self.config.prefs.noise)
            .unwrap_or(NoiseMode::Off);
        let order = [NoiseMode::Off, NoiseMode::Anc, NoiseMode::Transparency, NoiseMode::Adaptive];
        let start = order.iter().position(|m| *m == cur).unwrap_or(0);
        if let Some(next) = (1..order.len())
            .map(|i| order[(start + i) % order.len()])
            .find(|&m| self.accessory.model == Model::Unknown || self.accessory.model.allows(m))
        {
            self.request_noise(next);
        }
    }
    fn request_noise(&mut self, mode: NoiseMode) {
        if self.accessory.model == Model::Unknown || self.accessory.model.allows(mode) {
            self.config.prefs.noise = Some(mode);
            self.queue_setting(setup::noise_mode(mode));
        }
    }
    pub(crate) fn unpaired(&mut self, address: Address, now: Clock) {
        if self.config.accessory != Some(address) {
            return;
        }
        self.interrupt(InterruptReason::Disconnect, now);
        self.reset_selected_accessory();
        self.select_accessory(None);
        self.effects.drop_link = false;
        self.effects.queued.retain(|e| !matches!(e, crate::step::Effect::FollowLink));
        self.accessory = self.nearby_pods.selected_report(now.mono).unwrap_or_default();
    }
    fn send_priority(&mut self, peer: Option<Address>, now: Clock) -> &'static str {
        let Some(local) = self.local_address else { return "control_unavailable" };
        let (first, second) = peer.map_or((local, None), |p| (p, Some(local)));
        self.write_priority(first, second, now).map_or_else(|e| e, |_| "written_waiting_for_ack")
    }
    fn incoming_route(&mut self, req: &Value, now: Clock) -> String {
        let Some(peer) = req
            .get("peer")
            .and_then(Value::as_str)
            .and_then(Address::parse)
            .filter(|p| self.local_address != Some(*p))
        else {
            return incoming_reply(false, "invalid_peer", 0);
        };
        let Some(local) = self.local_address else {
            return incoming_reply(false, "control_unavailable", 0);
        };
        let yield_seat = req.get("yield").and_then(Value::as_bool).unwrap_or(true);
        let (first, second) = if yield_seat { (peer, local) } else { (local, peer) };
        match self.write_priority(first, Some(second), now) {
            Ok(id) => {
                if yield_seat {
                    self.step_back(now);
                }
                incoming_reply(true, "written_waiting_for_ack", id)
            }
            Err(reason) => incoming_reply(false, reason, 0),
        }
    }
    fn write_priority(
        &mut self,
        first: Address,
        second: Option<Address>,
        now: Clock,
    ) -> Result<u64, &'static str> {
        if self.routing.phase.busy() {
            return Err("fleet_routing_busy");
        }
        if !self.link_up() {
            return Err("control_unavailable");
        }
        if self.selected.priority_until.is_some() {
            return Err("request_pending");
        }
        let pkt = setup::priority(first, second).ok_or("invalid_priority_pair")?;
        Ok(self.queue_priority(pkt, now))
    }
    fn queue_priority(&mut self, packet: Vec<u8>, now: Clock) -> u64 {
        self.priority_generation = self.priority_generation.saturating_add(1);
        self.selected.priority_until = Some(now.mono.saturating_add(5_000));
        self.effects.control_out.push((self.connection.generation, packet));
        self.priority_generation
    }
    fn queue_setting(&mut self, bytes: Vec<u8>) {
        if self.link_up() {
            self.effects.control_out.push((self.connection.generation, bytes));
        } else {
            self.selected.staged_controls.push(bytes);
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
                local_playing: self.audio.local_playing,
                routed_here: self.audio.routed,
                observed_local: self.audio.observed_playback().or(media_ended.then_some(false)),
                playback_blocked: self.accessory.playback_blocked(),
            },
            &|peer| self.remote_playback(peer, now).map(|(observed, _)| observed),
        )
    }
}

fn same_set(a: &[Address], b: &[Address]) -> bool {
    a.len() == b.len() && a.iter().all(|p| b.contains(p))
}

fn incoming_reply(ok: bool, reason: &str, id: u64) -> String {
    format!("{{\"ok\":{ok},\"reason\":\"{reason}\",\"request_id\":{id}}}")
}

fn apply_proximity_frame(
    report: &mut Accessory,
    sight: &air::Frame,
    keys: Option<&AccessoryKeys>,
    irk_match: bool,
    apply_levels: bool,
    now: MonoMs,
) -> Option<(bool, bool)> {
    let recognized = sight.model != Model::Unknown;
    let headset = if recognized { sight.model } else { report.model }.is_headset();
    let decision = air::decide(irk_match, recognized, headset, keys.is_some())?;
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
    let buds = apply_levels && !headset;
    let mut placements = [(None, None); 2];
    if buds {
        let sender_right = !sight.primary_left;
        report.advertised_self_at[usize::from(sender_right)] = Some(now);
        for right in [false, true] {
            let slot = if right { &report.right_placement } else { &report.left_placement };
            let prior = slot.as_fresh().copied();
            let spoke = report.advertised_self_at[usize::from(right)]
                .is_some_and(|at| now.saturating_since(at) < ADVERTISED_SELF_MS);
            let p = if let Some(p) = prior.filter(|_| right != sender_right && spoke) {
                (p.in_ear, p.in_case)
            } else if right == sender_right && sight.this_in_case {
                (Some(false), Some(true))
            } else if sight.both_in_case {
                let worn = prior.is_some_and(|p| p.in_ear == Some(true));
                (Some(worn), Some(!worn))
            } else {
                let in_ear = if right { sight.right_in_ear } else { sight.left_in_ear };
                (
                    Some(in_ear),
                    (in_ear || right == sender_right || sight.this_in_case).then_some(false),
                )
            };
            placements[usize::from(right)] = p;
            report.note_placement(right, p.0, p.1, now);
        }
    }
    let mut encrypted = false;
    if let Some(keys) = keys.filter(|_| apply_levels && decision.encrypted) {
        let plain = air::open_block(&keys.encryption, &sight.encrypted);
        let levels = air::levels(&plain, sight.primary_left, sight.this_in_case, headset);
        if headset {
            if let Some(b) = levels.headset.and_then(|c| Battery::new(c.level, c.charging)) {
                report.headset = Evidence::fresh(b, now);
            }
        } else {
            for (right, cell) in [(false, levels.left), (true, levels.right)] {
                let (in_ear, in_case) = placements[usize::from(right)];
                let prior = if right { report.right.as_fresh() } else { report.left.as_fresh() };
                let battery = cell.map_or_else(
                    || prior.map(|p| p.battery),
                    |c| Battery::new(c.level, c.charging),
                );
                if let Some(battery) = battery {
                    let in_case = in_case.or_else(|| {
                        cell.filter(|c| c.charging && in_ear != Some(true)).map(|_| true)
                    });
                    report.note_pod(right, Pod { battery, in_ear, in_case }, now);
                }
            }
            if let Some(b) = levels.case.and_then(|c| Battery::new(c.level, c.charging)) {
                report.case_battery = Evidence::fresh(b, now);
            }
        }
        encrypted = true;
    }
    if decision.case_battery {
        if let Some(b) = sight.case_level.and_then(|l| Battery::new(l, sight.case_charging)) {
            report.case_battery = Evidence::fresh(b, now);
        }
    }
    Some((buds, encrypted))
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

    fn make_daemon(name: &str, address: u8, f: Option<(u8, u8)>, pods: Option<Address>) -> Daemon {
        let mut d = Daemon::new(name);
        d.set_local_address(Some(addr(address)));
        if let Some(p) = pods {
            d.select_accessory(Some(p));
        }
        if let Some((id, key)) = f {
            d.restore_fleet(fleet(id, key));
        }
        d
    }

    #[test]
    fn enrolled_presence_is_sealed_only_and_reseals_on_new_fleet() {
        let now = clock();
        let mut sender = make_daemon("xps", 1, Some((3, 0x11)), None);
        let mut unenrolled = make_daemon("gram", 2, None, None);
        let mut member = make_daemon("gram", 2, Some((3, 0x11)), None);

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
        let mut daemon = make_daemon("gram", 1, Some((3, 0x11)), Some(pods));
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

        let mut restarted = make_daemon("other", 1, Some((3, 0x11)), Some(pods));
        restarted.import_roster_watermark(&saved);
        restarted.step(Input::Advertisement(seen.clone()), now);
        let rejected = restarted.step(Input::Advertisement(packet.clone()), now);
        assert!(rejected.effects.iter().all(|e| !matches!(e, Effect::StoreWatermark(_))));
        assert!(restarted.status_value(now)["fleet"]["roster"].as_object().unwrap().is_empty());

        for reason in
            [InterruptReason::Disconnect, InterruptReason::Suspend, InterruptReason::Bluez]
        {
            daemon.interrupt(reason, now);
            let after_outage = daemon.step(Input::Advertisement(packet.clone()), now);
            assert!(after_outage.effects.iter().all(|e| !matches!(e, Effect::StoreWatermark(_))));
            assert!(daemon.status_value(now)["fleet"]["roster"].as_object().unwrap().is_empty());
        }
    }

    #[test]
    fn locked_keyring_suppresses_presence_and_route_watermarks_stay_per_peer() {
        let now = clock();
        let mut locked = make_daemon("xps", 1, None, None);
        locked.keyring_locked = true;
        locked.membership.store = crate::fleet::members::Store::Unavailable;
        let out = locked.step(Input::Tick, now);
        assert!(out.effects.iter().all(|e| !matches!(e, Effect::Advertise(_))));

        locked.keyring_unlocked(Some(fleet(3, 0x11)), None);
        let unlocked = locked.step(Input::Tick, Clock::new(now.mono.0 + 100, now.unix.0 + 100));
        let frame = advertised(&unlocked.effects);
        assert!(!presence::is_public(frame) && frame[0] == presence::SEALED_SESSION);

        let mut water = RouteAirState::default();
        water.record_water(addr(2), [2; 16], 5);
        for seq in 1..=140 {
            water.record_water(addr(3), [3; 16], seq);
        }
        assert_eq!(water.water.get(&addr(2)), Some(&([2; 16], 5)));
        assert_eq!(water.water.get(&addr(3)), Some(&([3; 16], 140)));
    }

    #[test]
    fn plaintext_letter_cannot_confirm_or_grant_and_expiry_clears_pake() {
        let now = clock();
        let mut daemon = Daemon::new("gram");
        daemon.set_local_address(Some(addr(1)));
        let id = InvitationId::new([7; 16]);
        assert!(daemon.enrollment.receive_invite(addr(1), addr(2), "xps", id, now.mono));
        daemon.outbox.clear();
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
        let (pake, offer) = crate::fleet::crypto::Pake::start(true, b"123456", b"ctx");
        let e = daemon.enrollment.current.as_mut().unwrap();
        (e.offer, e.pake) = (Some(offer), Some(pake));
        daemon.step(Input::Tick, Clock::new(now.mono.0 + 600_000, now.unix.0 + 600_000));
        let e = daemon.enrollment.current.as_ref().unwrap();
        assert!(e.pake.is_none() && e.offer.is_none());
    }

    #[test]
    fn secondary_accessory_removal_does_not_flicker_across_bud_advertisements() {
        let mut daemon = make_daemon("xps", 1, None, Some(addr(9)));
        let pro = addr(8);
        daemon.tracked.insert(pro, Accessory::default());
        let frame = |status: u8| {
            let mut p = vec![0x07, 0x19, 0x01, 0x27, 0x20, status, 0x00, 0x0a, 0x00, 0x00, 0x00];
            p.extend_from_slice(&[0u8; 16]);
            p
        };
        let left_out = frame(0x20); // primary_left=true, this_in_case=false, both_in_case=false
        let right_in = frame(0x40); // primary_left=false, this_in_case=true, both_in_case=false
        for (dt, pkt) in [
            (0, &left_out),
            (200, &right_in),
            (400, &left_out),
            (600, &right_in),
            (2_600, &right_in),
        ] {
            let at = Clock::new(1_000 + dt, 1_700_000_000_000 + dt);
            daemon.step(Input::Proximity { address: pro, payload: pkt.clone() }, at);
            let acc = &daemon.tracked[&pro];
            assert_eq!(acc.left_placement.as_fresh().and_then(|p| p.in_case), Some(false));
            if dt >= 200 {
                assert_eq!(acc.right_placement.as_fresh().and_then(|p| p.in_case), Some(true));
            }
        }
    }

    #[test]
    fn dismiss_clears_finished_enrollment_and_persist_clears_unjoined_discovery() {
        let now = clock();
        let mut d = make_daemon("xps", 1, None, None);
        let peer = addr(2);
        d.discovery.observe_presence(crate::fleet::presence::Sight {
            address: peer,
            name: "gram".into(),
            sent: now.unix,
            authenticated: false,
            session: None,
            enrolled: Some(false),
        });
        let id = InvitationId::new([9; 16]);
        let code = crate::types::Code::parse("123456").unwrap();
        assert!(d.enrollment.begin_invite(addr(1), peer, "gram", code, id, now.mono));
        assert!(d.enrollment.mark_delivered(id));
        // Dismiss must not clear an active invitation.
        let active = Command::Fleet(Ok(FleetCommand::Dismiss { id }));
        d.step(Input::Command(active.clone()), now);
        assert_eq!(d.enrollment.phase(), EnrollPhase::Inviting);

        let proposal = crate::fleet::members::Proposal {
            id: FleetId::new([3; 16]),
            key: GroupKey::new([4; 32]),
            members: vec![
                Member { address: addr(1), label: "xps".into() },
                Member { address: peer, label: "gram".into() },
            ],
        };
        assert!(d.enrollment.auth_accepted(id, proposal, [5; 32]));
        d.persist_enrollment(id).unwrap();
        assert!(d.discovery.hosts().iter().all(|h| h.address != peer));
        assert!(d.enrollment.note_confirmed(id));
        assert_eq!(d.enrollment.phase(), EnrollPhase::Success);

        // Dismiss clears finished enrollment so every monitor sees idle.
        d.step(Input::Command(active), now);
        assert_eq!(d.enrollment.phase(), EnrollPhase::Idle);
    }

    #[test]
    fn idle_non_mpris_stream_does_not_steal_from_playing_remote_device() {
        use crate::audio::play::AudibleStream;
        use crate::audio::route::StreamTarget;
        use crate::fleet::route::Intent;
        use crate::pods::reports::SourceKind;
        use crate::pods::setup::Observation;

        let mut d = make_daemon("xps", 1, None, Some(addr(9)));
        let t0 = Clock::new(10_000, 1_700_000_010_000);
        d.accessory.model = crate::types::Model::AirPodsPro;
        d.step(Input::Command(Command::Connect), t0);
        let generation = d.connection.generation;
        d.step(Input::ControlSocket { up: true, generation }, t0);
        for packet in [
            vec![0x01, 0x00, 0x04, 0x00, 0x01],
            vec![0x04, 0x00, 0x04, 0x00, 0x2b, 0x00, 0x01],
            vec![
                0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03, 0x04, 0x01, 80, 0x02, 0x01, 0x02, 0x01,
                60, 0x01, 0x01, 0x08, 0x01, 40, 0x02, 0x01,
            ],
            vec![0x04, 0x00, 0x04, 0x00, 0x06, 0x00, 0x00, 0x02],
        ] {
            d.step(Input::Accessory { generation, packet }, t0);
        }
        assert!(d.ready());
        // After the connect window, iPhone takes audio and desktop goes idle for 5s.
        let t_idle = Clock::new(50_000, 1_700_000_050_000);
        d.step(Input::Command(Command::HandoffRelease), t_idle);
        d.step(Input::Observation(Observation::Ownership(false)), t_idle);
        d.step(
            Input::Observation(Observation::Source {
                local: false,
                kind: SourceKind::Media.wire(),
                remote: Some(addr(7)),
            }),
            t_idle,
        );
        d.step(Input::Command(Command::DeskIdle { idle: true, at: t_idle.unix }), t_idle);
        assert_ne!(d.routing.intent, Intent::Claim);
        let t1 = Clock::new(55_000, 1_700_000_055_000);
        let chime =
            AudibleStream { target: StreamTarget { id: 42, generation: 42 }, initial: false };
        d.step(Input::AudibleStreams(vec![chime]), t1);
        assert!(!d.audio.local_playing);
        assert_ne!(d.routing.intent, Intent::Claim);

        // An unattended MPRIS start (autoplaying tab) is held to the same rule.
        // It arrives after the post-yield rebound window, which pauses earlier ones.
        let t_tab = Clock::new(65_000, 1_700_000_065_000);
        d.step(Input::Players(Vec::new()), t_tab);
        d.step(Input::Player { service: "browser".into(), playing: Some(true) }, t_tab);
        assert_ne!(d.routing.intent, Intent::Claim);
        d.step(Input::Player { service: "browser".into(), playing: Some(false) }, t_tab);

        // Once the desktop is active, a new non-MPRIS playback stream can claim.
        let t2 = Clock::new(70_000, 1_700_000_070_000);
        d.step(Input::Command(Command::DeskIdle { idle: false, at: t2.unix }), t2);
        let video =
            AudibleStream { target: StreamTarget { id: 43, generation: 43 }, initial: false };
        d.step(Input::AudibleStreams(vec![video]), t2);
        // The phone is still playing, so even an attended stream waits to show it is sustained.
        assert!(!d.audio.local_playing);
        assert_ne!(d.routing.intent, Intent::Claim);
        d.step(Input::AudibleStreams(vec![video]), Clock::new(71_000, 1_700_000_071_000));
        d.step(Input::Tick, Clock::new(71_000, 1_700_000_071_000));
        assert_ne!(d.routing.intent, Intent::Claim);
        d.step(Input::AudibleStreams(vec![video]), Clock::new(73_000, 1_700_000_073_000));
        d.step(Input::Tick, Clock::new(73_000, 1_700_000_073_000));
        assert!(!d.audio.yielded);
        assert!(d.audio.local_playing);
        assert_eq!(d.routing.intent, Intent::Claim);
    }

    #[test]
    fn short_attended_sound_never_takes_the_airpods_from_a_playing_phone() {
        use crate::audio::play::AudibleStream;
        use crate::audio::route::StreamTarget;
        use crate::fleet::route::Intent;

        let mut d = ready_and_playing(true);
        d.step(
            Input::Player { service: "music".into(), playing: Some(false) },
            Clock::new(41_000, 1_700_000_041_000),
        );
        d.step(
            Input::Observation(crate::pods::setup::Observation::Ownership(false)),
            Clock::new(41_000, 1_700_000_041_000),
        );
        let t = Clock::new(45_000, 1_700_000_045_000);
        d.step(Input::Command(Command::DeskIdle { idle: false, at: t.unix }), t);
        let ding =
            AudibleStream { target: StreamTarget { id: 50, generation: 50 }, initial: false };
        d.step(Input::AudibleStreams(vec![ding]), t);
        d.step(Input::AudibleStreams(Vec::new()), Clock::new(46_000, 1_700_000_046_000));
        for at in [47_000, 50_000, 60_000] {
            d.step(Input::Tick, Clock::new(at, 1_700_000_000_000 + at));
        }
        assert!(!d.audio.local_playing);
        assert!(d.session.claim_waiting.is_none());
        assert_ne!(d.routing.intent, Intent::Claim);
    }

    #[test]
    fn unattended_stream_waits_for_the_other_device_then_claims() {
        use crate::audio::play::AudibleStream;
        use crate::audio::route::StreamTarget;
        use crate::fleet::route::Intent;
        use crate::pods::reports::SourceKind;
        use crate::pods::setup::Observation;

        let mut d = make_daemon("xps", 1, None, Some(addr(9)));
        let t0 = Clock::new(10_000, 1_700_000_010_000);
        d.accessory.model = crate::types::Model::AirPodsPro;
        d.step(Input::Command(Command::Connect), t0);
        let generation = d.connection.generation;
        d.step(Input::ControlSocket { up: true, generation }, t0);
        for packet in [
            vec![0x01, 0x00, 0x04, 0x00, 0x01],
            vec![0x04, 0x00, 0x04, 0x00, 0x2b, 0x00, 0x01],
            vec![
                0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03, 0x04, 0x01, 80, 0x02, 0x01, 0x02, 0x01,
                60, 0x01, 0x01, 0x08, 0x01, 40, 0x02, 0x01,
            ],
            vec![0x04, 0x00, 0x04, 0x00, 0x06, 0x00, 0x00, 0x02],
        ] {
            d.step(Input::Accessory { generation, packet }, t0);
        }
        let t_idle = Clock::new(50_000, 1_700_000_050_000);
        d.step(Input::Command(Command::HandoffRelease), t_idle);
        d.step(Input::Observation(Observation::Ownership(false)), t_idle);
        let source = |kind: SourceKind| Observation::Source {
            local: false,
            kind: kind.wire(),
            remote: Some(addr(7)),
        };
        d.step(Input::Observation(source(SourceKind::Media)), t_idle);
        d.step(Input::Command(Command::DeskIdle { idle: true, at: t_idle.unix }), t_idle);

        let t1 = Clock::new(56_000, 1_700_000_056_000);
        let video =
            AudibleStream { target: StreamTarget { id: 44, generation: 44 }, initial: false };
        d.step(Input::AudibleStreams(vec![video]), t1);
        assert!(d.session.claim_waiting.is_some());
        assert_ne!(d.routing.intent, Intent::Claim);

        // Still in use during the grace after the phone stops; then the stream claims.
        let t2 = Clock::new(58_000, 1_700_000_058_000);
        d.step(Input::Observation(source(SourceKind::Inactive)), t2);
        d.step(Input::Tick, Clock::new(59_000, 1_700_000_059_000));
        assert_ne!(d.routing.intent, Intent::Claim);
        d.step(Input::Tick, Clock::new(62_000, 1_700_000_062_000));
        assert!(d.audio.local_playing);
        assert_eq!(d.routing.intent, Intent::Claim);
        assert!(d.session.claim_waiting.is_none());
    }

    #[test]
    fn explicit_connect_overrides_another_device_in_use() {
        let mut d = ready_and_playing(true);
        let now = Clock::new(41_000, 1_700_000_041_000);
        assert!(d.hold.other_in_use(now.mono));
        d.step(Input::Command(Command::Connect), now);
        assert!(!d.hold.other_in_use(now.mono));
    }

    #[test]
    fn advertisement_states_map_to_use() {
        use crate::audio::other_use::advertised_busy;
        assert!([0, 4, 8, 255].iter().all(|s| !advertised_busy(*s)));
        assert!([5, 6, 7, 9, 13].iter().all(|s| advertised_busy(*s)));
    }

    fn ready_and_playing(phone_playing: bool) -> Daemon {
        use crate::fleet::route::Intent;
        use crate::pods::setup::Observation;

        let mut d = make_daemon("xps", 1, None, Some(addr(9)));
        let t0 = Clock::new(10_000, 1_700_000_010_000);
        d.accessory.model = crate::types::Model::AirPodsPro;
        d.step(Input::Command(Command::Connect), t0);
        let generation = d.connection.generation;
        d.step(Input::ControlSocket { up: true, generation }, t0);
        for packet in [
            vec![0x01, 0x00, 0x04, 0x00, 0x01],
            vec![0x04, 0x00, 0x04, 0x00, 0x2b, 0x00, 0x01],
            vec![
                0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03, 0x04, 0x01, 80, 0x02, 0x01, 0x02, 0x01,
                60, 0x01, 0x01, 0x08, 0x01, 40, 0x02, 0x01,
            ],
            vec![0x04, 0x00, 0x04, 0x00, 0x06, 0x00, 0x00, 0x02],
        ] {
            d.step(Input::Accessory { generation, packet }, t0);
        }
        assert!(d.ready());
        let t1 = Clock::new(40_000, 1_700_000_040_000);
        d.step(Input::Players(Vec::new()), t1);
        d.step(Input::Player { service: "music".into(), playing: Some(true) }, t1);
        assert!(d.output.wants_output() && d.audio.local_playing);
        assert_eq!(d.routing.intent, Intent::Claim);
        let (local, phone) = (d.local_address.unwrap(), addr(7));
        let peers = Observation::PodPeers { peers: vec![local, phone], owner: Some(local) };
        d.step(Input::Observation(peers), t1);
        if phone_playing {
            let playing = Observation::PeerPlaying { address: phone, playing: true };
            d.step(Input::Observation(playing), t1);
        }
        d.step(Input::ControlSocket { up: false, generation }, t1);
        d
    }

    /// This computer owns the AirPods and is playing; the phone is connected to them but idle.
    fn borrowing_from_idle_phone() -> Daemon {
        use crate::pods::setup::Observation;

        let mut d = ready_and_playing(false);
        // `ready_and_playing` ends with the link dropped: bring it back.
        let t = Clock::new(41_000, 1_700_000_041_000);
        let generation = d.connection.generation;
        d.step(Input::ControlSocket { up: true, generation }, t);
        for packet in [
            vec![0x01, 0x00, 0x04, 0x00, 0x01],
            vec![0x04, 0x00, 0x04, 0x00, 0x2b, 0x00, 0x01],
            vec![
                0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03, 0x04, 0x01, 80, 0x02, 0x01, 0x02, 0x01,
                60, 0x01, 0x01, 0x08, 0x01, 40, 0x02, 0x01,
            ],
            vec![0x04, 0x00, 0x04, 0x00, 0x06, 0x00, 0x00, 0x02],
        ] {
            d.step(Input::Accessory { generation, packet }, t);
        }
        // Once this computer has the link the pods list only it; the phone was seen before.
        let local = d.local_address.unwrap();
        let peers = Observation::PodPeers { peers: vec![local], owner: Some(local) };
        d.step(Input::Observation(peers), t);
        d.session.played = true;
        d.session.other_seen = true;
        d
    }

    #[test]
    fn borrowed_airpods_go_back_to_the_phone_after_idle() {
        let mut d = borrowing_from_idle_phone();
        assert!(d.ready());
        d.step(
            Input::Player { service: "music".into(), playing: Some(false) },
            Clock::new(42_000, 1_700_000_042_000),
        );
        assert!(!d.audio.local_playing);
        let disconnects = |d: &mut Daemon, at: u64| {
            let step = d.step(Input::Tick, Clock::new(at, 1_700_000_000_000 + at));
            step.effects.iter().any(|e| matches!(e, Effect::Disconnect { .. }))
        };
        assert!(!disconnects(&mut d, 43_000));
        assert!(!disconnects(&mut d, 46_000));
        assert!(disconnects(&mut d, 48_500));
        assert!(d.hold.is_handed_back(MonoMs(48_500)));

        // Nothing passive pulls them back before the phone can use them.
        let t = Clock::new(90_000, 1_700_000_090_000);
        d.step(Input::Tick, t);
        let step = d.step(Input::Command(Command::ActivityAt(t.unix)), t);
        assert!(!step.effects.iter().any(|e| matches!(e, Effect::OpenLink { .. })));
        assert!(!d.connection.stage().is_opening());

        // Playing again takes them straight back.
        let t = Clock::new(95_000, 1_700_000_095_000);
        d.step(Input::Player { service: "music".into(), playing: Some(true) }, t);
        assert!(!d.hold.is_handed_back(t.mono));
        assert!(d.output.wants_output());
    }

    #[test]
    fn hand_back_lands_within_one_poll_of_five_idle_seconds() {
        let mut d = borrowing_from_idle_phone();
        d.step(
            Input::Player { service: "music".into(), playing: Some(false) },
            Clock::new(42_000, 1_700_000_042_000),
        );
        // The daemon ticks every 200 ms; the first idle tick starts the count.
        let mut dropped_at = None;
        let mut at = 42_200;
        while at <= 50_000 && dropped_at.is_none() {
            let step = d.step(Input::Tick, Clock::new(at, 1_700_000_000_000 + at));
            if step.effects.iter().any(|e| matches!(e, Effect::Disconnect { .. })) {
                dropped_at = Some(at);
            }
            at += 200;
        }
        let idle = dropped_at.expect("the AirPods were handed back") - 42_200;
        assert!((RETURN_IDLE_MS..=RETURN_IDLE_MS + 200).contains(&idle), "{idle}");
    }

    #[test]
    fn playing_resets_the_hand_back_count() {
        let mut d = borrowing_from_idle_phone();
        let player = |d: &mut Daemon, at: u64, playing: bool| {
            d.step(
                Input::Player { service: "music".into(), playing: Some(playing) },
                Clock::new(at, 1_700_000_000_000 + at),
            );
        };
        let ticks = |d: &mut Daemon, from: u64, to: u64| {
            (from..=to).step_by(200).any(|at| {
                let step = d.step(Input::Tick, Clock::new(at, 1_700_000_000_000 + at));
                step.effects.iter().any(|e| matches!(e, Effect::Disconnect { .. }))
            })
        };
        player(&mut d, 42_000, false);
        assert!(!ticks(&mut d, 42_200, 45_000));
        // A 3 s pause, then playing again: the AirPods stay and the count starts over.
        player(&mut d, 45_100, true);
        assert!(!ticks(&mut d, 45_200, 52_000));
        player(&mut d, 52_100, false);
        assert!(!ticks(&mut d, 52_200, 57_000));
        assert!(ticks(&mut d, 57_200, 57_600));
    }

    #[test]
    fn apple_reconnect_hands_the_airpods_over_and_stays_off() {
        let mut d = borrowing_from_idle_phone();
        let t = Clock::new(42_000, 1_700_000_042_000);
        d.step(Input::Player { service: "music".into(), playing: Some(false) }, t);
        d.step(Input::Bluez(true), t);
        assert_eq!(d.reconnect_peer(t), "accepted");
        let mut dropped = false;
        for at in (42_200..=44_000).step_by(200) {
            let step = d.step(Input::Tick, Clock::new(at, 1_700_000_000_000 + at));
            dropped |= step.effects.iter().any(|e| matches!(e, Effect::Disconnect { .. }));
            if dropped {
                break;
            }
        }
        assert!(dropped, "reconnect drops this computer's link");
        let t = Clock::new(44_500, 1_700_000_044_500);
        let generation = d.connection.generation;
        d.step(Input::ControlSocket { up: false, generation }, t);
        d.step(Input::Bluez(false), t);

        // No rejoin, no background reopen, nothing passive: the Apple device keeps them.
        for at in (44_600..=120_000).step_by(200) {
            let now = Clock::new(at, 1_700_000_000_000 + at);
            let step = d.step(Input::Tick, now);
            assert!(!step.effects.iter().any(|e| matches!(e, Effect::OpenLink { .. })), "{at}");
        }
        assert!(!d.connection.apple_reconnect());
        assert!(!d.connection.stage().is_attempting());
        assert!(d.hold.is_handed_back(MonoMs(120_000)));
        let t = Clock::new(121_000, 1_700_000_121_000);
        let step = d.step(Input::Command(Command::ActivityAt(t.unix)), t);
        assert!(!step.effects.iter().any(|e| matches!(e, Effect::OpenLink { .. })));

        // Connect on this computer takes them back.
        let t = Clock::new(122_000, 1_700_000_122_000);
        d.step(Input::Command(Command::Connect), t);
        assert!(!d.hold.is_handed_back(t.mono));
        assert!(d.connection.stage().is_attempting());
    }

    fn pods_graph() -> crate::audio::route::Graph {
        use crate::audio::route::{Graph, Sink};
        Graph {
            default_sink: "omarchy_speaker_tuning".into(),
            sinks: vec![
                Sink { name: "omarchy_speaker_tuning".into(), address: None, profile: None },
                Sink {
                    name: "bluez_output.pods".into(),
                    address: Some(addr(9)),
                    profile: Some("a2dp-sink-sbc_xq".into()),
                },
            ],
            streams: Vec::new(),
            cards: Vec::new(),
        }
    }

    fn setup_packets(d: &mut Daemon, at: Clock) {
        let generation = d.connection.generation;
        d.step(Input::ControlSocket { up: true, generation }, at);
        for packet in [
            vec![0x01, 0x00, 0x04, 0x00, 0x01],
            vec![0x04, 0x00, 0x04, 0x00, 0x2b, 0x00, 0x01],
            vec![
                0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03, 0x04, 0x01, 80, 0x02, 0x01, 0x02, 0x01,
                60, 0x01, 0x01, 0x08, 0x01, 40, 0x02, 0x01,
            ],
            vec![0x04, 0x00, 0x04, 0x00, 0x06, 0x00, 0x00, 0x02],
        ] {
            d.step(Input::Accessory { generation, packet }, at);
        }
    }

    fn pauses(step: &crate::step::StepOutcome) -> bool {
        step.effects
            .iter()
            .any(|e| matches!(e, Effect::PausePlayers(p) if p.iter().any(|n| n == "video")))
    }
    fn resumes(step: &crate::step::StepOutcome) -> bool {
        step.effects
            .iter()
            .any(|e| matches!(e, Effect::ResumePlayers(p) if p.iter().any(|n| n == "video")))
    }

    fn video_starts_cold() -> (Daemon, crate::step::StepOutcome) {
        let mut d = make_daemon("xps", 1, None, Some(addr(9)));
        d.accessory.model = crate::types::Model::AirPodsPro;
        let t = Clock::new(10_000, 1_700_000_010_000);
        d.step(Input::Players(Vec::new()), t);
        d.step(Input::Command(Command::DeskIdle { idle: false, at: t.unix }), t);
        let step = d.step(Input::Player { service: "video".into(), playing: Some(true) }, t);
        (d, step)
    }

    #[test]
    fn video_waits_paused_for_the_airpods_then_resumes() {
        let (mut d, step) = video_starts_cold();
        assert!(pauses(&step));
        assert!(d.session.connect_pause.is_some());
        // The player reports our pause: that is not the user, and the claim stays alive.
        let t = Clock::new(10_300, 1_700_000_010_300);
        d.step(Input::Player { service: "video".into(), playing: Some(false) }, t);
        assert!(d.session.connect_pause.is_some());
        assert!(d.output.wants_output());
        assert!(!d.hold.is_handed_back(t.mono));

        // Still waiting while the link comes up without the pods' audio.
        let t = Clock::new(11_000, 1_700_000_011_000);
        setup_packets(&mut d, t);
        let step = d.step(Input::Tick, Clock::new(11_500, 1_700_000_011_500));
        assert!(!resumes(&step));

        d.step(
            Input::Observation(crate::pods::setup::Observation::Ownership(true)),
            Clock::new(12_000, 1_700_000_012_000),
        );
        let graph_step = d.step(Input::Audio(pods_graph()), Clock::new(12_100, 1_700_000_012_100));
        let tick_step = d.step(Input::Tick, Clock::new(12_500, 1_700_000_012_500));
        assert!(resumes(&graph_step) || resumes(&tick_step));
        assert!(d.session.connect_pause.is_none());
    }

    #[test]
    fn video_plays_on_the_speakers_if_the_airpods_never_connect() {
        let (mut d, _) = video_starts_cold();
        let step = d.step(Input::Tick, Clock::new(15_000, 1_700_000_015_000));
        assert!(!resumes(&step));
        let step = d.step(Input::Tick, Clock::new(23_000, 1_700_000_023_000));
        assert!(resumes(&step));
        assert!(d.session.connect_pause.is_none());
        // The same failing claim does not pause it again.
        d.step(
            Input::Player { service: "video".into(), playing: Some(false) },
            Clock::new(23_100, 1_700_000_023_100),
        );
        let step = d.step(
            Input::Player { service: "video".into(), playing: Some(true) },
            Clock::new(24_000, 1_700_000_024_000),
        );
        assert!(!pauses(&step));
    }

    #[test]
    fn pausing_the_video_yourself_while_it_waits_keeps_it_paused() {
        let (mut d, _) = video_starts_cold();
        d.step(
            Input::Player { service: "video".into(), playing: Some(false) },
            Clock::new(10_300, 1_700_000_010_300),
        );
        // A second pause report is the user's.
        d.step(
            Input::Player { service: "video".into(), playing: Some(false) },
            Clock::new(11_000, 1_700_000_011_000),
        );
        assert!(d.session.connect_pause.is_none());
        let step = d.step(Input::Tick, Clock::new(30_000, 1_700_000_030_000));
        assert!(!resumes(&step));
    }

    #[test]
    fn video_is_not_paused_when_the_airpods_are_already_ours() {
        let mut d = borrowing_from_idle_phone();
        d.step(
            Input::Observation(crate::pods::setup::Observation::Ownership(true)),
            Clock::new(41_500, 1_700_000_041_500),
        );
        assert!(d.owns_airpods());
        let t = Clock::new(45_000, 1_700_000_045_000);
        d.step(Input::Command(Command::DeskIdle { idle: false, at: t.unix }), t);
        let step = d.step(Input::Player { service: "video".into(), playing: Some(true) }, t);
        assert!(!pauses(&step));
        assert!(d.session.connect_pause.is_none());
    }

    #[test]
    fn playing_again_before_the_idle_delay_keeps_the_airpods() {
        let mut d = borrowing_from_idle_phone();
        d.step(
            Input::Player { service: "music".into(), playing: Some(false) },
            Clock::new(42_000, 1_700_000_042_000),
        );
        d.step(Input::Tick, Clock::new(60_000, 1_700_000_060_000));
        d.step(
            Input::Player { service: "music".into(), playing: Some(true) },
            Clock::new(63_000, 1_700_000_063_000),
        );
        let step = d.step(Input::Tick, Clock::new(100_000, 1_700_000_100_000));
        assert!(!step.effects.iter().any(|e| matches!(e, Effect::Disconnect { .. })));
        assert!(!d.hold.is_handed_back(MonoMs(100_000)));
    }

    #[test]
    fn airpods_with_no_other_device_waiting_are_kept() {
        let mut d = borrowing_from_idle_phone();
        d.session.other_seen = false;
        d.step(
            Input::Player { service: "music".into(), playing: Some(false) },
            Clock::new(42_000, 1_700_000_042_000),
        );
        for at in [43_000, 80_000, 200_000] {
            let step = d.step(Input::Tick, Clock::new(at, 1_700_000_000_000 + at));
            assert!(!step.effects.iter().any(|e| matches!(e, Effect::Disconnect { .. })));
        }
    }

    #[test]
    fn playing_phone_that_takes_the_link_is_not_evicted_back() {
        use crate::fleet::route::Intent;

        let mut d = ready_and_playing(true);
        assert!(d.session.rejoin.is_none());
        assert!(d.hold.other_in_use(Clock::new(41_000, 0).mono));
        for at in [43_000, 52_000, 70_000] {
            let step = d.step(Input::Tick, Clock::new(at, 1_700_000_000_000 + at));
            assert!(!step.effects.iter().any(|e| matches!(e, Effect::OpenLink { .. })));
        }
        assert!(!d.connection.stage().is_opening());
        assert_ne!(d.routing.intent, Intent::Claim);
    }

    #[test]
    fn desk_activity_does_not_reopen_after_a_playing_phone_takes_the_link() {
        use crate::pods::reports::SourceKind;
        use crate::pods::setup::Observation;

        let mut d = make_daemon("xps", 1, None, Some(addr(9)));
        let t0 = Clock::new(10_000, 1_700_000_010_000);
        d.accessory.model = crate::types::Model::AirPodsPro;
        d.step(Input::Command(Command::Connect), t0);
        let generation = d.connection.generation;
        d.step(Input::ControlSocket { up: true, generation }, t0);
        for packet in [
            vec![0x01, 0x00, 0x04, 0x00, 0x01],
            vec![0x04, 0x00, 0x04, 0x00, 0x2b, 0x00, 0x01],
            vec![
                0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03, 0x04, 0x01, 80, 0x02, 0x01, 0x02, 0x01,
                60, 0x01, 0x01, 0x08, 0x01, 40, 0x02, 0x01,
            ],
            vec![0x04, 0x00, 0x04, 0x00, 0x06, 0x00, 0x00, 0x02],
        ] {
            d.step(Input::Accessory { generation, packet }, t0);
        }
        let t1 = Clock::new(40_000, 1_700_000_040_000);
        d.step(Input::Observation(Observation::Ownership(false)), t1);
        let source = Observation::Source {
            local: false,
            kind: SourceKind::Media.wire(),
            remote: Some(addr(7)),
        };
        d.step(Input::Observation(source), t1);
        d.step(Input::ControlSocket { up: false, generation }, t1);
        // Without a link the AirPods' own advertisement keeps saying something is playing.
        let t2 = Clock::new(60_000, 1_700_000_060_000);
        d.accessory.note_advertisement(t2.mono, 5);
        d.step(Input::Tick, t2);
        let step = d.step(Input::Command(Command::ActivityAt(t2.unix)), t2);
        assert!(!step.effects.iter().any(|e| matches!(e, Effect::OpenLink { .. })));
        assert!(!d.connection.stage().is_opening());
        assert!(d.hold.other_in_use(t2.mono));

        // Once it reports idle and the grace passes, the same activity may open the link.
        let t3 = Clock::new(70_000, 1_700_000_070_000);
        d.accessory.note_advertisement(t3.mono, 4);
        d.step(Input::Tick, t3);
        let step = d.step(Input::Command(Command::ActivityAt(t3.unix)), t3);
        assert_eq!(step.reply.as_deref(), Some("accepted\n"));
    }

    #[test]
    fn suspend_while_phone_plays_does_not_resume_the_link() {
        use crate::pods::link::InterruptReason;
        use crate::pods::reports::SourceKind;
        use crate::pods::setup::Observation;

        let mut d = make_daemon("xps", 1, None, Some(addr(9)));
        let t0 = Clock::new(10_000, 1_700_000_010_000);
        d.accessory.model = crate::types::Model::AirPodsPro;
        d.step(Input::Command(Command::Connect), t0);
        let generation = d.connection.generation;
        d.step(Input::ControlSocket { up: true, generation }, t0);
        for packet in [
            vec![0x01, 0x00, 0x04, 0x00, 0x01],
            vec![0x04, 0x00, 0x04, 0x00, 0x2b, 0x00, 0x01],
            vec![
                0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03, 0x04, 0x01, 80, 0x02, 0x01, 0x02, 0x01,
                60, 0x01, 0x01, 0x08, 0x01, 40, 0x02, 0x01,
            ],
            vec![0x04, 0x00, 0x04, 0x00, 0x06, 0x00, 0x00, 0x02],
        ] {
            d.step(Input::Accessory { generation, packet }, t0);
        }
        let t1 = Clock::new(40_000, 1_700_000_040_000);
        d.step(Input::Observation(Observation::Ownership(false)), t1);
        let source = Observation::Source {
            local: false,
            kind: SourceKind::Media.wire(),
            remote: Some(addr(7)),
        };
        d.step(Input::Observation(source), t1);
        d.interrupt(InterruptReason::Suspend, t1);
        assert!(d.hold.other_in_use(t1.mono));
        d.connection.bluez = Some(true);
        for at in [42_000, 45_000, 60_000] {
            let step = d.step(Input::Tick, Clock::new(at, 1_700_000_000_000 + at));
            assert!(!step.effects.iter().any(|e| matches!(e, Effect::OpenLink { .. })));
        }
        assert!(!d.connection.stage().is_opening());
    }

    #[test]
    fn eviction_without_a_playing_device_still_rejoins() {
        let mut d = ready_and_playing(false);
        assert!(d.session.rejoin.is_some());
        // The link ended unasked, so the AirPods advertisement gets a moment to say who took it.
        let early = d.step(Input::Tick, Clock::new(43_000, 1_700_000_043_000));
        assert!(!early.effects.iter().any(|e| matches!(e, Effect::OpenLink { .. })));
        let step = d.step(Input::Tick, Clock::new(47_000, 1_700_000_047_000));
        assert!(step.effects.iter().any(|e| matches!(e, Effect::OpenLink { .. })));
    }

    #[test]
    fn unowned_airpods_default_sink_is_evicted_to_speakers_on_xps_and_gram() {
        use crate::audio::play::PlayerSeen;
        use crate::audio::route::{Graph, LiveStream, Output, Sink, SinkState};

        let pods = addr(9);
        let pods_sink = "bluez_output.09_02_03_04_05_06.1";
        let t0 = Clock::new(10_000, 1_700_000_010_000);

        // 1. XPS: control link disconnected (Holder::None), WirePlumber promoted AirPods to
        //    default sink and a stream sits on it. Must immediately return to omarchy_speaker_tuning.
        let mut xps = make_daemon("xps", 1, None, Some(pods));
        let xps_graph = Graph {
            default_sink: pods_sink.into(),
            sinks: vec![
                Sink { name: "omarchy_speaker_tuning".into(), address: None, profile: None },
                Sink {
                    name: "alsa_output.pci-0000_00_1f.3.HiFi__Speaker__sink".into(),
                    address: None,
                    profile: None,
                },
                Sink {
                    name: pods_sink.into(),
                    address: Some(pods),
                    profile: Some("a2dp-sink-sbc_xq".into()),
                },
            ],
            streams: vec![LiveStream {
                id: 55,
                generation: 55,
                sink: pods_sink.into(),
                role: String::new(),
                node: "Telegram".into(),
                binary: "telegram-desktop".into(),
                mute: false,
                temporarily_muted: false,
                volume: 1.0,
                corked: false,
                pinned: false,
            }],
            cards: Vec::new(),
        };
        xps.step(Input::Transport { accessory: pods, active: true }, t0);
        let out = xps.step(Input::Audio(xps_graph), t0);
        assert!(out.effects.iter().any(|e| matches!(
            e,
            Effect::SetDefaultSink { name } if name == "omarchy_speaker_tuning"
        )));
        assert!(out.effects.iter().any(|e| matches!(
            e,
            Effect::MoveStreams(m)
                if m.sink == "omarchy_speaker_tuning" && m.streams.iter().any(|s| s.id == 55)
        )));
        // Once the sink becomes idle while transport is still up, suspend it so A2DP closes.
        let t1 = Clock::new(10_200, 1_700_000_010_200);
        let out = xps.step(
            Input::Outputs(vec![Output {
                name: pods_sink.into(),
                index: 1,
                address: Some(pods),
                profile: Some("a2dp-sink-sbc_xq".into()),
                state: SinkState::Idle,
                muted: false,
                volume_percent: 80.0,
            }]),
            t1,
        );
        assert!(out.effects.iter().any(|e| matches!(
            e,
            Effect::SuspendOutput { name } if name == pods_sink
        )));

        // 2. LG Gram: speaker sink is analog-stereo (no "speaker" substring) alongside HDMI.
        let mut gram = make_daemon("gram", 2, None, Some(pods));
        let gram_graph = Graph {
            default_sink: pods_sink.into(),
            sinks: vec![
                Sink {
                    name: "alsa_output.pci-0000_00_1f.3.hdmi-stereo".into(),
                    address: None,
                    profile: None,
                },
                Sink {
                    name: "alsa_output.pci-0000_00_1f.3.analog-stereo".into(),
                    address: None,
                    profile: None,
                },
                Sink {
                    name: pods_sink.into(),
                    address: Some(pods),
                    profile: Some("a2dp-sink-sbc_xq".into()),
                },
            ],
            streams: Vec::new(),
            cards: Vec::new(),
        };
        let out = gram.step(Input::Audio(gram_graph), t0);
        assert!(out.effects.iter().any(|e| matches!(
            e,
            Effect::SetDefaultSink { name } if name == "alsa_output.pci-0000_00_1f.3.analog-stereo"
        )));

        // 3. Restart while already playing locally on AirPods must not blast speakers before AAP links.
        let mut restarted = make_daemon("xps", 1, None, Some(pods));
        restarted.step(
            Input::Players(vec![PlayerSeen {
                service: "org.mpris.MediaPlayer2.brave".into(),
                playing: true,
            }]),
            t0,
        );
        let out = restarted.step(
            Input::Audio(Graph {
                default_sink: pods_sink.into(),
                sinks: vec![
                    Sink { name: "omarchy_speaker_tuning".into(), address: None, profile: None },
                    Sink {
                        name: pods_sink.into(),
                        address: Some(pods),
                        profile: Some("a2dp-sink-sbc_xq".into()),
                    },
                ],
                streams: Vec::new(),
                cards: Vec::new(),
            }),
            t0,
        );
        assert!(!out.effects.iter().any(|e| matches!(e, Effect::SetDefaultSink { .. })));
    }
}
