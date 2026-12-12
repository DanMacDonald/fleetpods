use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use serde_json::Value;

use crate::audio::mic::{self, Decoder, MicConsumer, MicPath, MicProducer, Microphone};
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

pub const OUTSIDE_PLAYING_HOLD_MS: u64 = 10 * 60_000;
const REOPEN_HOLD_MS: u64 = 15_000;
const ADVERTISED_SELF_MS: u64 = 1_500;
const SLOT_HOLD_MS: u64 = 30_000;
const DISPLACEMENT_HOLD_MS: u64 = 5_000;
const ROSTER_PROBE_MS: u64 = 5_000;
const ROSTER_PROBE_INTERVAL_MS: u64 = 15_000;
const REJOIN_DELAY_MS: u64 = 2_000;
const REJOIN_WINDOW_MS: u64 = 20_000;
const JOIN_WITNESS_MS: u64 = 30_000;

#[cfg(feature = "formal")]
pub mod formal_reopen {
    pub use super::session::StemPhase;
    pub use super::{ReopenHold, OUTSIDE_PLAYING_HOLD_MS};
    pub const REOPEN_HOLD_MS: u64 = super::REOPEN_HOLD_MS;
    pub const SLOT_HOLD_MS: u64 = super::SLOT_HOLD_MS;
    pub const PAUSE_OWNERSHIP_HOLD_MS: u64 = super::PAUSE_OWNERSHIP_HOLD_MS;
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
    displaced: Option<Option<MonoMs>>,
    slot_until: Option<MonoMs>,
    owner: OwnerHold,
}

impl ReopenHold {
    pub fn clear(&mut self) {
        *self = Self::default();
    }
    pub fn is_displaced(&self) -> bool {
        self.displaced.is_some()
    }
    #[cfg(feature = "formal")]
    pub fn slot_until(&self) -> Option<MonoMs> {
        self.slot_until
    }
    pub fn mark_displaced(&mut self, until: Option<MonoMs>) {
        self.displaced = Some(until);
    }
    pub fn clear_displacement(&mut self) {
        self.displaced = None;
    }
    pub fn clear_slot_loss(&mut self) {
        (self.displaced, self.slot_until) = (None, None);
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
    pub fn outside_playing_blocks_input(&self, now: MonoMs) -> bool {
        self.displaced.flatten().is_some_and(|u| now.0 < u.0)
    }
    pub fn passive_blocked(&mut self, now: MonoMs) -> bool {
        self.is_displaced() || self.slot_held(now) || self.owner_blocked(now)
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
    pub(crate) bluetooth_config: crate::step::BluetoothConfig,
    fleet_sync_pending: Option<Fleet>,
    peer_playback: HashMap<Address, PeerPlayback>,
    idle_claimed: Option<(Address, MonoMs)>,
    activity_at: Option<MonoMs>,
    pub(crate) activity_preference: ActivityPref,
    pub(crate) pod_state: Sharing,
    pub(crate) route_air: RouteAirState,
    pub(crate) panel_open_until: Option<MonoMs>,
    pub(crate) presence_public_next: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PeerPlayback {
    playing: bool,
    at: MonoMs,
    last_played_at: Option<MonoMs>,
}

pub(crate) const PAUSE_OWNERSHIP_HOLD_MS: u64 = 15_000;
pub const PANEL_OPEN_TTL_MS: u64 = 300_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Promotion {
    NewlyPaired,
    Worn,
    ExplicitSink,
    Playback,
    FleetPeer,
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
            let disconnecting = !matches!(self.connection.stage(), Stage::Idle | Stage::Waiting);
            report.bluez_connected = !disconnecting && self.connection.bluez == Some(true);
            self.tracked.insert(old, report);
            if disconnecting {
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
    pub(crate) fn fresh_active_roster(&self, now: Clock) -> Option<&RosterReport> {
        self.fresh_roster(now).filter(|r| !r.flag.is_pending())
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
            self.sync_local_member_label(source);
        }
    }
    fn sync_local_member_label(&mut self, local: Address) {
        if self.membership.contains(local) {
            let label = self.local_name.clone();
            self.sync_authenticated_member(local, &label);
        }
    }
    fn apply_fleet(&mut self, fleet: Fleet) -> Result<(), Reject> {
        let addresses: Vec<Address> = fleet.members.iter().map(|m| m.address).collect();
        self.membership.apply(fleet)?;
        for address in addresses {
            self.discovery.clear_unjoined(address);
            self.apple_labels_dirty |= self.apple_labels.remove(&address).is_some();
        }
        Ok(())
    }
    pub(crate) fn finish_fleet_sync(&mut self, ok: bool) {
        let Some(fleet) = self.fleet_sync_pending.take() else { return };
        if ok {
            let _ = self.apply_fleet(fleet);
        }
    }
    pub(crate) fn sync_authenticated_member(&mut self, address: Address, label: &str) {
        if self.keyring_locked
            || self.enrollment.phase().active()
            || self.enrollment.pending_fleet().is_some()
            || self.effects.keyring_dirty
            || self.fleet_sync_pending.is_some()
            || !crate::types::valid_name(label)
        {
            return;
        }
        let Some(fleet) = self.membership.fleet() else { return };
        if fleet.removed.contains(&address)
            || fleet.members.iter().any(|m| m.address == address && m.label == label)
        {
            return;
        }
        let proposal = Fleet {
            id: fleet.id,
            key: fleet.key.clone(),
            members: vec![crate::fleet::members::Member { address, label: label.to_string() }],
            removed: Default::default(),
        };
        let Ok(updated) = self.membership.prepare(proposal) else { return };
        self.fleet_sync_pending = Some(updated.clone());
        self.effects.queued.push(crate::step::Effect::SyncFleet(updated));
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
                        if !idle {
                            self.promote_idle_remote_play(now);
                        }
                    }
                    "ok"
                }
                None => "ignored",
            }),
            Command::Connect => reply_line(self.connect(now)),
            Command::AudioReset => reply_line(self.reset_audio_output()),
            Command::ReconnectPeer => reply_line(self.reconnect_peer(now)),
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
            Command::ScanPause | Command::ScanResume => {
                reply_line("error: discovery control is not available")
            }
            Command::PanelOpen => {
                self.panel_open_until = Some(now.mono.saturating_add(PANEL_OPEN_TTL_MS));
                None
            }
            Command::PanelClosed => {
                self.panel_open_until = None;
                None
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
            && self.accessory.pairing(now)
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
    pub(crate) fn panel_open(&self, now: MonoMs) -> bool {
        self.panel_open_until.is_some_and(|until| now <= until)
    }
    pub(crate) fn accepts_unsolicited_invite(&self, now: MonoMs) -> bool {
        !self.keyring_locked
            && !matches!(self.membership.store, crate::fleet::members::Store::Unavailable)
            && (self.membership.fleet().is_none() || self.panel_open(now))
    }
    pub(crate) fn accepts_join_request(&self, now: MonoMs) -> bool {
        !self.keyring_locked
            && !matches!(self.membership.store, crate::fleet::members::Store::Unavailable)
            && self.membership.fleet().is_some()
            && self.panel_open(now)
            && !self.enrollment.phase().active()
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
                self.presence_public_next = mark.public_setup
                    && (self.presence_public_next
                        || self.presence_air.mark.as_ref().is_none_or(|m| !m.public_setup));
                if self.presence_public_next {
                    presence::advertise_setup(address, &self.local_name, now.unix, Some(true))
                } else {
                    presence::advertise_sealed(
                        address,
                        &self.local_name,
                        now.unix,
                        &keys,
                        mark.session,
                    )
                }
            }
            None => {
                self.presence_public_next = false;
                presence::advertise_setup(address, &self.local_name, now.unix, Some(false))
            }
        };
        self.outbound.presence = frame.map(|f| (f, mark.handoff));
    }
    pub(crate) fn presence_plan(&mut self, address: Address, now: MonoMs) -> PresenceMark {
        let fleet = self.membership.fleet().map(|f| f.id);
        let session = fleet.map(|id| self.routing_session(Some(id)));
        let handoff = self.routing.phase.busy()
            || self.outbound.route.as_ref().is_some_and(|r| now <= r.until);
        let public_setup = fleet.is_some() && !handoff && self.panel_open(now);
        PresenceMark {
            address,
            name: self.local_name.clone(),
            fleet,
            session,
            handoff,
            public_setup,
        }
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
    fn should_follow_peer_accessory(&self, report: &RosterReport, now: Clock) -> bool {
        let peer_owns = report.audio_source == Some(report.reporter_address);
        let peer_playing = peer_owns && !report.flag.is_audio_idle() && !report.flag.is_pending();
        let local_owns = matches!(self.resolved(now).holder, Holder::Local { .. });
        !self.ready()
            || report.flag.is_intent()
            || peer_playing
            || (peer_owns && !local_owns && !self.output.wants_output())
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
        let report = RosterReport {
            reporter_address: s.reporter,
            accessory: s.accessory,
            seq: s.sequence,
            at: now.mono,
            sent: s.sent,
            peers: s.peers,
            audio_source: s.audio_source,
            flag: s.flag,
            air_session: s.session,
        };
        let mut outcome = self.peers.ingest_air(report.clone(), self.config.accessory);
        if outcome == Ingest::Mismatched
            && self.tracked.contains_key(&report.accessory)
            && report.peers.contains(&report.reporter_address)
            && self.should_follow_peer_accessory(&report, now)
            && self.try_promote(report.accessory, Promotion::FleetPeer, now)
        {
            self.peers.store_air(report);
            outcome = Ingest::Stored;
        }
        if outcome == Ingest::Stored {
            if !s.flag.is_pending() && !s.flag.is_audio_idle() {
                if let Some(source) = s.audio_source {
                    self.note_peer_active_playback(source, now.mono);
                }
            }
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
            self.session.pending_join.clear_background();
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
    pub(crate) fn note_peer_active_playback(&mut self, peer: Address, now: MonoMs) {
        if self.local_address == Some(peer) || !self.pod_peers.contains(&peer) {
            return;
        }
        self.peer_playback
            .entry(peer)
            .and_modify(|p| p.last_played_at = Some(now))
            .or_insert(PeerPlayback { playing: true, at: now, last_played_at: Some(now) });
    }
    pub(crate) fn peer_recently_played(&self, peer: Address, now: MonoMs) -> bool {
        self.peer_playback
            .get(&peer)
            .and_then(|p| p.last_played_at)
            .is_some_and(|at| now.saturating_since(at) < PAUSE_OWNERSHIP_HOLD_MS)
    }
    pub(crate) fn note_peer_playback(&mut self, peer: Address, playing: bool, now: Clock) {
        if self.local_address == Some(peer) || !self.pod_peers.contains(&peer) {
            return;
        }
        let prev = self.peer_playback.get(&peer).copied();
        if prev.is_none_or(|old| old.playing != playing) {
            self.idle_claimed = None;
        }
        let last_played_at = if playing || prev.is_some_and(|old| old.playing) {
            Some(now.mono)
        } else {
            prev.and_then(|old| old.last_played_at)
        };
        self.peer_playback.insert(peer, PeerPlayback { playing, at: now.mono, last_played_at });
        if playing
            && self.membership.contains(peer)
            && self.owns_airpods()
            && !self.audio.local_playing
        {
            if let session::HandoffGuard::StemPause { phase, .. } = &mut self.session.handoff {
                if matches!(
                    *phase,
                    session::StemPhase::Reassert { until, .. }
                        | session::StemPhase::Armed { until }
                        if now.mono.0 < until.0
                ) {
                    *phase = session::StemPhase::Resume { at: now.mono.saturating_add(600) };
                }
            }
        }
    }
    fn remote_playback(&self, peer: Address, now: Clock) -> Option<(bool, MonoMs)> {
        let linked = self.ready();
        let relay = self
            .peer_playback
            .get(&peer)
            .copied()
            .filter(|p| {
                linked || now.mono.saturating_since(p.at) <= crate::pods::reports::REPORT_TTL_MS
            })
            .map(|p| (p.playing, p.at));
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
        if self.config.accessory != Some(msg.accessory) {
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
                    self.session.pending_join.clear_background();
                    self.begin_direct_open(now);
                } else if other == Answer::Unavailable && self.session.pending_join.is_background()
                {
                    self.open_background_connection(now);
                } else {
                    self.session.pending_join.clear_background();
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
    fn admission_retain(&self, requester: Address, now: Clock) -> Option<Address> {
        let mut seated = self.seated_members();
        seated.retain(|p| *p != requester);
        let holder = self.resolved(now).holder;
        let keep_remote = matches!(holder, Holder::Remote { playing: true, .. })
            || (seated.len() == 2 && matches!(holder, Holder::Remote { .. }));
        if keep_remote {
            let address = match holder {
                Holder::Remote { address, .. } => address,
                _ => None,
            };
            let peer = address.or_else(|| self.pod_pair_other()).or_else(|| {
                (seated.len() == 2)
                    .then(|| seated.iter().copied().find(|&p| Some(p) != self.local_address))
                    .flatten()
            });
            return peer.filter(|&peer| {
                ((self.pod_peers_known() && self.pod_peers.contains(&peer))
                    || seated.contains(&peer))
                    && Some(peer) != self.local_address
                    && peer != requester
            });
        }
        if seated.len() == 1 {
            return Some(seated[0]);
        }
        self.local_address.filter(|local| {
            seated.len() == 2 && seated.contains(local) && !seated.contains(&requester)
        })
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
        let (answer, retain, take) =
            if self.routing_busy() || self.selected.priority_until.is_some() {
                (Answer::Busy, None, false)
            } else if !self.ready() || self.config.accessory != Some(msg.accessory) {
                (Answer::Unavailable, None, false)
            } else if let Some(keep) = self.admission_retain(msg.source, now) {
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
        self.fleet_sync_pending = None;
        self.apply_fleet(proposal)?;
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
            || self.fleet_sync_pending.is_some()
            || self.routing.phase.busy()
        {
            return Err("finish or cancel the current fleet operation, then retry");
        }
        let Some(mut fleet) = self.saved_fleet().filter(|_| self.membership.contains(peer)) else {
            return Ok(None);
        };
        fleet.members.retain(|m| m.address != peer);
        fleet.removed.insert(peer);
        crate::fleet::members::cap_removed(&mut fleet.removed);
        if fleet.members.is_empty() {
            return Err("use fleet reset to clear the last saved fleet member");
        }
        Ok(Some(fleet))
    }
    pub(crate) fn remove_fleet_member(&mut self, peer: Address, _stored: KeyringStoredFleet) {
        self.activity_preference.forget_owner(peer);
        self.fleet_sync_pending = None;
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
        self.fleet_sync_pending = None;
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
        self.session.handoff = session::HandoffGuard::None;
        self.routing_session(None);
    }
    pub fn restore_fleet(&mut self, fleet: Fleet) {
        if self.apply_fleet(fleet).is_ok() {
            if let Some(local) = self.local_address {
                self.sync_local_member_label(local);
            }
        }
    }
    pub fn restore_accessory_keys(
        &mut self,
        keys: BTreeMap<Address, crate::fleet::members::AccessoryKeys>,
    ) {
        self.membership.accessory_keys.extend(keys);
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
                self.refresh_nearby_accessory(now.mono);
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
            let paired_owner = owner.filter(|&a| {
                (Some(a) == selected && self.bluetooth_bonded != Some(false))
                    || self.tracked.contains_key(&a)
            });
            if let Some(owner) = paired_owner {
                if Some(owner) == selected {
                    if let Some(keys) = self.membership.accessory_keys.get(&owner) {
                        if air::resolves(&keys.irk, address) {
                            self.accessory.pairing_at = Some(now.mono);
                            self.enforce_connection_admission(now.mono);
                        }
                    }
                } else if self
                    .membership
                    .accessory_keys
                    .get(&owner)
                    .is_none_or(|keys| air::resolves(&keys.irk, address))
                {
                    self.tracked.entry(owner).or_default().pairing_at = Some(now.mono);
                }
            } else {
                self.effects.queued.push(crate::step::Effect::PauseForPairing);
            }
            return;
        }
        let (Some(sight), Some(owner)) = (air::parse(payload), owner) else { return };
        let keys = self.membership.accessory_keys.get(&owner).cloned();
        let irk_match = keys.as_ref().is_some_and(|k| air::resolves(&k.irk, address));
        if Some(owner) != selected {
            let was_worn = self.tracked.get(&owner).is_some_and(|r| r.wearing() == Some(true));
            let report = self.tracked.entry(owner).or_default();
            if apply_proximity_frame(report, &sight, keys.as_ref(), irk_match, false, now.mono)
                .is_some()
            {
                if let Some(state) = sight.lid {
                    report.lid.observe(state, now.mono);
                }
                let _ = report.observe_wear_edge(now.mono);
                if !was_worn
                    && report.wearing() == Some(true)
                    && self.try_promote(owner, Promotion::Worn, now)
                {
                    self.selected.inserted_at = Some(now.mono);
                }
            }
            return;
        }
        if !irk_match && selected != Some(address) {
            return;
        }
        let linked = self.ready();
        let Some((buds, encrypted)) = apply_proximity_frame(
            &mut self.accessory,
            &sight,
            keys.as_ref(),
            irk_match,
            linked,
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
    pub(crate) fn passive_promotion(&self, candidate: Address, playing: bool) -> Promotion {
        if playing {
            Promotion::Playback
        } else if self.tracked.get(&candidate).is_some_and(|r| r.wearing() == Some(true)) {
            Promotion::Worn
        } else {
            Promotion::NewlyPaired
        }
    }
    pub(crate) fn try_promote(
        &mut self,
        candidate: Address,
        reason: Promotion,
        now: Clock,
    ) -> bool {
        if self.config.accessory == Some(candidate) {
            return false;
        }
        if reason != Promotion::ExplicitSink {
            let has_keys = self.membership.accessory_keys.contains_key(&candidate);
            let tracked = self.tracked.get(&candidate);
            let bond_verified = tracked.is_some_and(|r| r.bluez_connected);
            let allowed = match reason {
                Promotion::NewlyPaired => !has_keys && bond_verified,
                Promotion::Worn => tracked.is_some_and(|r| r.wearing() == Some(true)),
                Promotion::Playback | Promotion::FleetPeer => has_keys || bond_verified,
                Promotion::ExplicitSink => true,
            };
            if !allowed
                || self.accessory.wearing() == Some(true)
                || (self.audio.local_playing && self.selected.transport_active)
            {
                return false;
            }
        }
        self.activate_accessory(candidate, now);
        self.config.accessory == Some(candidate)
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
        if self.accessory.observe_wear_edge(now) {
            self.selected.inserted_at = Some(now);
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
            self.queue_control(vec![
                0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x00, 0x00, 0x02, 0x00, 0x03, 0x01,
            ]);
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
    pub(crate) fn microphone_available(&self) -> bool {
        self.link_up() && self.owns_airpods() && mic::format_for_sku(&self.accessory.sku).is_some()
    }
    pub(crate) fn pace_microphone(&mut self) -> Option<crate::step::Effect> {
        let next = match (
            self.link_up() && self.owns_airpods(),
            mic::format_for_sku(&self.accessory.sku),
            self.config.accessory,
        ) {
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
        if next.is_none() && matches!(self.microphone.note_live(false), mic::Motion::Stop) {
            self.end_capture();
        }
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
    pub(crate) fn log_stream_claim(&self, streams: &[crate::audio::play::AudibleStream]) {
        let names: Vec<String> =
            streams
                .iter()
                .filter_map(|a| {
                    self.last_graph.as_ref()?.streams.iter().find(|s| s.id == a.target.id).map(
                        |s| format!("{} [{}] role={} sink={}", s.node, s.binary, s.role, s.sink),
                    )
                })
                .collect();
        if !names.is_empty() {
            eprintln!("fleetpodsd: audio stream claims the AirPods: {}", names.join(", "));
        }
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
    fn outside_device_playing(&self, now: Clock) -> bool {
        let outside = |a: Address| Some(a) != self.local_address && !self.membership.contains(a);
        matches!(self.resolved(now).holder, Holder::Remote { address: Some(a), playing: true } if outside(a))
            || self.config.accessory.and_then(|a| self.peers.fresh(now, a)).is_some_and(|r| {
                !r.flag.is_pending()
                    && !r.flag.is_audio_idle()
                    && r.audio_source.is_some_and(outside)
            })
    }
    pub(crate) fn claim_idle_on_activity(&mut self, now: Clock) -> bool {
        let Some(at) = self.activity_at else { return false };
        if now.mono.saturating_since(at) > 5_000 {
            self.activity_at = None;
            return false;
        }
        if self.session.speaker_return.is_manual()
            || !self.ready()
            || self.routing_busy()
            || self.accessory.playback_blocked()
        {
            return false;
        }
        let holder = self.resolved(now).holder;
        if matches!(holder, Holder::Local { .. }) {
            self.activity_at = None;
            return false;
        }
        if self.audio.local_playing {
            return false;
        }
        let Holder::Remote { address, playing: false } = holder else { return false };
        let peer = address.or_else(|| {
            let local = self.local_address?;
            let r = self.fresh_active_roster(now)?;
            let p = r.reporter_address;
            (p != local
                && self.membership.contains(p)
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
        if !self.membership.contains(peer) {
            self.activity_at = None;
            return false;
        }
        if self.peer_recently_played(peer, now.mono) {
            self.activity_at = None;
            return false;
        }
        let Some((false, reported_at)) = self.remote_playback(peer, now) else { return false };
        if self.accessory.ownership.at().is_some_and(|own_at| reported_at < own_at) {
            return false;
        }
        if self
            .idle_claimed
            .is_some_and(|(prev, req)| prev == peer && now.mono.saturating_since(req) < 2_000)
        {
            return false;
        }
        let peer_label = self
            .membership
            .fleet()
            .and_then(|f| f.members.iter().find(|m| m.address == peer).map(|m| m.label.as_str()))
            .unwrap_or("peer");
        eprintln!("fleetpodsd: desktop activity claiming idle ownership from {peer_label}");
        (self.activity_at, self.idle_claimed) = (None, Some((peer, now.mono)));
        self.emit_ownership_claim();
        true
    }
    pub(super) fn evictable_seated_peer(&self, now: Clock) -> Option<Address> {
        let local = self.local_address?;
        let roster = self.fresh_active_roster(now)?;
        if roster.peers.len() < 2 || roster.peers.contains(&local) {
            return None;
        }
        match self.activity_target(now) {
            ActivityTarget::One(peer) => Some(peer),
            ActivityTarget::None | ActivityTarget::Several => None,
        }
    }
    fn activity_target(&self, now: Clock) -> ActivityTarget {
        let local_available = self.accessory.connection_available(now.mono);
        let reachable = |addr: Address| {
            Some(addr) != self.local_address
                && self.membership.contains(addr)
                && self
                    .discovery
                    .hosts()
                    .iter()
                    .any(|h| h.address == addr && h.authenticated && h.session.is_some())
        };
        if let Some(roster) = self.fresh_active_roster(now) {
            let seated: Vec<Address> =
                roster.peers.iter().copied().filter(|&p| reachable(p)).collect();
            if !seated.is_empty() {
                let target = if seated.len() >= 2 {
                    roster
                        .audio_source
                        .and_then(|owner| seated.iter().copied().find(|&p| p != owner))
                        .or_else(|| seated.iter().copied().find(|&p| p == roster.reporter_address))
                        .unwrap_or(seated[0])
                } else {
                    seated[0]
                };
                return ActivityTarget::One(target);
            }
            if !roster.peers.is_empty() {
                return ActivityTarget::None;
            }
        }
        let mut found = None;
        for host in self.discovery.hosts() {
            if !reachable(host.address) {
                continue;
            }
            let roster = self.config.accessory.and_then(|a| {
                self.peers
                    .fresh_from(now, a, host.address)
                    .filter(|r| Some(r.air_session) == host.session && !r.flag.is_pending())
            });
            if !roster.map_or(local_available, |r| r.peers.contains(&host.address)) {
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
                if let Some((peer, dismissal)) = self.enrollment.dismiss(id) {
                    self.send(
                        peer,
                        Letter::Dismiss {
                            id,
                            proof: dismissal.local,
                            sealed_done: dismissal.sealed_done,
                        },
                    );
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
        if let Some(e) = self.enrollment.current.as_mut() {
            e.requested_join = true;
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
        if self.routing_busy() || self.accessory.playback_blocked() {
            return;
        }
        let Some(graph) = self.last_graph.as_ref() else { return };
        let ready = if !self.ready() {
            !self.session.speaker_return.is_manual()
                && self.audio.local_playing
                && !self.radio_quiet()
                && !self.disconnected()
                && !self.pairing_elsewhere(now.mono)
                && !self.session.pending_join.is_apple_reconnect()
                && self.config.accessory.is_some()
                && crate::audio::route::playing_on_speakers(graph, self.output.source_sink())
                && !self.remote_is_playing(now)
                && !self.accessory.ble_streaming()
        } else {
            (self.session.speaker_return.is_returning()
                || crate::audio::route::playing_on_speakers(graph, self.output.source_sink()))
                && match self.resolved(now).holder {
                    Holder::Local { .. } => true,
                    Holder::Remote { address: Some(peer), playing: false } => {
                        self.audio.local_playing
                            && matches!(self.remote_playback(peer, now), Some((false, _)))
                    }
                    _ => false,
                }
        };
        if !ready || self.outside_device_playing(now) {
            return;
        }
        self.selected.inserted_at = None;
        self.session.speaker_return = session::SpeakerReturn::None;
        self.claim_playback(now);
    }
    pub(crate) fn playback(
        &mut self,
        event: &crate::types::PlaybackEvent,
        now: Clock,
    ) -> &'static str {
        let reply = self.audio.player_event(event, now.unix);
        if let PlayReply::Accepted { claim: true } = reply {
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
    fn queue_priority(&mut self, packet: Vec<u8>, now: Clock) {
        self.selected.priority_until = Some(now.mono.saturating_add(5_000));
        self.queue_control(packet);
    }
    fn queue_setting(&mut self, bytes: Vec<u8>) {
        if self.link_up() {
            self.queue_control(bytes);
        } else {
            self.selected.staged_controls.push(bytes);
        }
    }
    pub(crate) fn resolved(&self, now: Clock) -> Resolved {
        let fleet = self.fresh_roster(now);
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

fn apply_proximity_frame(
    report: &mut Accessory,
    sight: &air::Frame,
    keys: Option<&AccessoryKeys>,
    irk_match: bool,
    linked: bool,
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
    let apply_levels = !linked;
    let buds = (!linked || !report.control_ear_reported()) && !headset;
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
            report.note_ble_placement(right, p.0, p.1, now);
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
                    report.note_ble_pod(right, Pod { battery, in_ear, in_case }, now);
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
    use crate::audio::play::{AudibleStream, PlayerSeen};
    use crate::audio::route::{Graph, LiveStream, Output, Sink, SinkState, StreamTarget};
    use crate::fleet::members::{GroupKey, Member};
    use crate::fleet::route::Intent;
    use crate::pods::reports::SourceKind;
    use crate::pods::setup::Observation;
    use crate::step::{Effect, Input};

    const BRAVE: &str = "org.mpris.MediaPlayer2.brave";
    const T0_MONO: u64 = 10_000;
    const T0_UNIX: u64 = 1_700_000_010_000;

    fn clock() -> Clock {
        Clock::new(1_000, 1_700_000_000_000)
    }
    fn at(ms: u64) -> Clock {
        Clock::new(T0_MONO + ms, T0_UNIX + ms)
    }
    fn addr(n: u8) -> Address {
        Address::new([n, 2, 3, 4, 5, 6]).unwrap()
    }
    fn fleet_with(id: u8, key: u8, members: &[(Address, &str)]) -> Fleet {
        Fleet {
            id: FleetId::new([id; 16]),
            key: GroupKey::new([key; 32]),
            members: members
                .iter()
                .map(|&(address, label)| Member { address, label: label.into() })
                .collect(),
            removed: Default::default(),
        }
    }
    fn fleet(id: u8, key: u8) -> Fleet {
        fleet_with(id, key, &[(addr(1), "xps"), (addr(2), "gram")])
    }
    fn advertised(effects: &[Effect]) -> &[u8] {
        effects
            .iter()
            .find_map(|e| if let Effect::Advertise(b) = e { Some(b.as_slice()) } else { None })
            .expect("an advertisement")
    }
    fn claims_ownership(effects: &[Effect]) -> bool {
        effects.iter().any(
            |e| matches!(e, Effect::WriteControl { bytes, .. } if *bytes == setup::ownership(true)),
        )
    }
    fn brave(playing: bool) -> Input {
        Input::Player { service: BRAVE.into(), playing: Some(playing) }
    }
    fn sink(name: &str, address: Option<Address>, profile: Option<&str>) -> Sink {
        Sink { name: name.into(), address, profile: profile.map(str::to_string) }
    }
    fn stream(id: u32, sink: &str, node: &str, binary: &str) -> LiveStream {
        LiveStream {
            id,
            generation: u64::from(id),
            sink: sink.into(),
            role: if binary.is_empty() { String::new() } else { "Music".into() },
            node: node.into(),
            binary: binary.into(),
            mute: false,
            temporarily_muted: false,
            volume: 1.0,
            corked: false,
            pinned: false,
        }
    }
    fn graph(default_sink: &str, sinks: Vec<Sink>, streams: Vec<LiveStream>) -> Graph {
        Graph { default_sink: default_sink.into(), sinks, streams, cards: Vec::new() }
    }
    #[allow(clippy::too_many_arguments)]
    fn roster_ad(
        reporter: Address,
        session: [u8; 16],
        sequence: u64,
        sent: UnixMs,
        accessory: Address,
        peers: Vec<Address>,
        audio_source: Option<Address>,
        flag: RosterFlag,
        keys: &FleetKeys,
    ) -> Vec<u8> {
        roster_air::advertise(
            &RosterSnapshot {
                reporter,
                session,
                sequence,
                sent,
                accessory,
                peers,
                audio_source,
                last_use: sent,
                flag,
            },
            keys,
        )
        .unwrap()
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
    fn connect_ready(d: &mut Daemon, model: Model, t: Clock) -> Vec<Effect> {
        d.accessory.model = model;
        d.step(Input::Command(Command::Connect), t);
        finish_setup(d, t)
    }
    fn finish_setup(d: &mut Daemon, t: Clock) -> Vec<Effect> {
        let generation = d.connection.generation;
        d.step(Input::ControlSocket { up: true, generation }, t);
        let battery = if d.accessory.model.is_headset() {
            vec![0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x01, 0x01, 0x01, 80, 0x02, 0x01]
        } else {
            vec![
                0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03, 0x04, 0x01, 80, 0x02, 0x01, 0x02, 0x01,
                60, 0x01, 0x01, 0x08, 0x01, 40, 0x02, 0x01,
            ]
        };
        let mut all = Vec::new();
        for packet in [
            vec![0x01, 0x00, 0x04, 0x00, 0x01],
            vec![0x04, 0x00, 0x04, 0x00, 0x2b, 0x00, 0x01],
            battery,
            vec![0x04, 0x00, 0x04, 0x00, 0x06, 0x00, 0x00, 0x02],
        ] {
            all.extend(d.step(Input::Accessory { generation, packet }, t).effects);
        }
        assert!(d.ready());
        all
    }

    fn cold_player() -> Daemon {
        let mut d = make_daemon("xps", 1, None, Some(addr(9)));
        d.accessory.model = Model::AirPodsPro;
        d.step(Input::Players(vec![]), at(0));
        d
    }

    fn paused(effects: &[Effect]) -> bool {
        effects.iter().any(|e| matches!(e, Effect::PausePlayers(p) if p == &[BRAVE]))
    }
    fn resumed(effects: &[Effect]) -> bool {
        effects.iter().any(|e| matches!(e, Effect::ResumePlayers(p) if p == &[BRAVE]))
    }

    #[test]
    fn cold_playback_waits_for_ownership_and_the_actual_output_route() {
        let mut d = cold_player();
        let start = d.step(brave(true), at(0));
        assert!(paused(&start.effects));
        assert!(!resumed(&d.step(brave(false), at(50)).effects));
        let setup = finish_setup(&mut d, at(1_000));
        assert!(claims_ownership(&setup));
        assert!(!resumed(&setup));
        let speakers = sink("speakers", None, None);
        let pods = sink("pods", Some(addr(9)), Some("a2dp-sink"));
        let sinks = vec![speakers, pods];
        let audio = |default| Input::Audio(graph(default, sinks.clone(), vec![]));
        assert!(!resumed(&d.step(audio("speakers"), at(1_100)).effects));
        assert!(!resumed(
            &d.step(Input::Observation(Observation::Ownership(true)), at(1_200)).effects
        ));
        assert!(resumed(&d.step(audio("pods"), at(1_300)).effects));
        assert!(!resumed(&d.step(Input::Tick, at(1_400)).effects));
        assert!(!paused(&d.step(brave(true), at(1_500)).effects));
        d.step(brave(false), at(1_600));
        assert!(!paused(&d.step(brave(true), at(1_700)).effects));
    }

    #[test]
    fn cold_playback_waits_for_a_late_speaker_stream_to_move() {
        let mut d = cold_player();
        d.step(brave(true), at(0));
        d.step(brave(false), at(50));
        finish_setup(&mut d, at(500));
        d.step(Input::Observation(Observation::Ownership(true)), at(600));
        let mut audio = graph(
            "pods",
            vec![sink("speakers", None, None), sink("pods", Some(addr(9)), Some("a2dp-sink"))],
            vec![stream(7, "speakers", "video", "video")],
        );
        let moving = d.step(Input::Audio(audio.clone()), at(700));
        assert!(moving.effects.iter().any(|e| matches!(e, Effect::MoveStreams(_))));
        assert!(!resumed(&moving.effects));
        audio.streams[0].sink = "pods".into();
        assert!(resumed(&d.step(Input::Audio(audio), at(800)).effects));
    }

    #[test]
    fn cold_players_share_one_deadline_and_only_waiting_players_resume() {
        let mut d = cold_player();
        let other = "org.mpris.MediaPlayer2.second";
        let report = |playing| Input::Player { service: other.into(), playing };
        assert!(paused(&d.step(brave(true), at(0)).effects));
        let second = d.step(report(Some(true)), at(100));
        assert!(second
            .effects
            .iter()
            .any(|e| matches!(e, Effect::PausePlayers(p) if p == &[other])));
        d.step(brave(false), at(150));
        d.step(report(Some(false)), at(200));
        d.step(report(None), at(300));
        assert!(resumed(&d.step(Input::Tick, at(12_000)).effects));
    }

    #[test]
    fn cold_playback_timeout_resumes_once_and_does_not_immediately_pause_again() {
        let mut d = cold_player();
        assert!(paused(&d.step(brave(true), at(0)).effects));
        d.step(brave(false), at(50));
        // The speaker stream can appear well after the player reports Play.
        let speakers = graph(
            "speakers",
            vec![sink("speakers", None, None)],
            vec![stream(7, "speakers", "video", "video")],
        );
        let audio = d.step(Input::Audio(speakers), at(2_000));
        assert!(audio.effects.iter().any(|e| matches!(e, Effect::MuteStreams(_))));
        assert!(!resumed(&d.step(Input::Tick, at(11_999)).effects));
        let end = d.step(Input::Tick, at(12_000));
        assert!(resumed(&end.effects));
        assert!(end.effects.iter().any(|e| matches!(e, Effect::Restore(_))));
        assert!(!d.output.wants_output());
        assert!(!resumed(&d.step(Input::Tick, at(12_001)).effects));
        d.step(brave(true), at(12_100));
        d.step(brave(false), at(12_200));
        assert!(!paused(&d.step(brave(true), at(12_300)).effects));
    }

    #[test]
    fn cold_playback_restores_streams_on_the_pods_before_resuming_the_player() {
        for mpris in [false, true] {
            let mut d = cold_player();
            let target = StreamTarget { id: 7, generation: 7 };
            let mut audio = graph(
                "speakers",
                vec![sink("speakers", None, None)],
                vec![stream(7, "speakers", "video", "video")],
            );
            d.step(Input::Audio(audio.clone()), at(0));
            let play = if mpris {
                brave(true)
            } else {
                Input::AudibleStreams(vec![AudibleStream { target, initial: false }])
            };
            let start = d.step(play, at(100));
            assert!(start
                .effects
                .iter()
                .any(|e| matches!(e, Effect::MuteStreams(s) if s == &[target])));
            assert_eq!(paused(&start.effects), mpris);
            if mpris {
                d.step(brave(false), at(150));
            }
            audio.streams[0].temporarily_muted = true;
            d.step(Input::Audio(audio.clone()), at(200));
            finish_setup(&mut d, at(500));
            d.step(Input::Observation(Observation::Ownership(true)), at(600));
            audio.sinks.push(sink("pods", Some(addr(9)), Some("a2dp-sink")));
            audio.default_sink = "pods".into();
            let moving = d.step(Input::Audio(audio.clone()), at(700));
            assert!(moving
                .effects
                .iter()
                .any(|e| matches!(e, Effect::MoveStreams(m) if m.streams == [target])));
            assert!(!resumed(&moving.effects));
            audio.streams[0].sink = "pods".into();
            let restore = d.step(Input::Audio(audio.clone()), at(800));
            assert!(restore
                .effects
                .iter()
                .any(|e| matches!(e, Effect::Restore(s) if s.len() == 1 && s[0].id == 7)));
            assert!(!resumed(&restore.effects));
            audio.streams[0].temporarily_muted = false;
            assert_eq!(resumed(&d.step(Input::Audio(audio), at(900)).effects), mpris);
        }
    }

    #[test]
    fn cold_playback_user_override_exit_or_handoff_cancels_resume() {
        for input in [
            brave(true),
            brave(false),
            Input::Player { service: BRAVE.into(), playing: None },
            Input::Command(Command::HandoffRelease),
        ] {
            let mut d = cold_player();
            assert!(paused(&d.step(brave(true), at(0)).effects));
            d.step(brave(false), at(50));
            let changed = d.step(input, at(100));
            assert!(!paused(&changed.effects) && !resumed(&changed.effects));
            assert!(!resumed(&d.step(Input::Tick, at(13_000)).effects));
        }
    }

    #[test]
    fn cold_non_mpris_playback_mutes_the_stream_and_restores_it_on_timeout() {
        let mut d = cold_player();
        let speakers = graph(
            "speakers",
            vec![sink("speakers", None, None)],
            vec![stream(7, "speakers", "video", "video")],
        );
        d.step(Input::Audio(speakers), at(0));
        let target = StreamTarget { id: 7, generation: 7 };
        let start =
            d.step(Input::AudibleStreams(vec![AudibleStream { target, initial: false }]), at(100));
        assert!(start
            .effects
            .iter()
            .any(|e| matches!(e, Effect::MuteStreams(s) if s == &[target])));
        assert!(!start.effects.iter().any(|e| matches!(e, Effect::PausePlayers(_))));
        let end = d.step(Input::Tick, at(12_100));
        assert!(end
            .effects
            .iter()
            .any(|e| matches!(e, Effect::Restore(s) if s.len() == 1 && s[0].id == 7)));
        assert!(!end.effects.iter().any(|e| matches!(e, Effect::ResumePlayers(_))));
    }

    fn seat_peers(d: &mut Daemon, peers: Vec<Address>, owner: Option<Address>, t: Clock) {
        d.step(Input::Observation(Observation::PodPeers { peers, owner }), t);
    }
    fn ready_restarted_max2(with_airpods_sink: bool) -> (Daemon, Address, Address) {
        let (pods, xps, local) = (addr(9), addr(1), addr(2));
        let mut mbp = make_daemon("mbp", 2, Some((3, 0x11)), Some(pods));
        mbp.step(Input::Players(vec![PlayerSeen { service: BRAVE.into(), playing: true }]), at(0));
        if with_airpods_sink {
            mbp.step(
                Input::Audio(graph(
                    "bluez_output.airpods",
                    vec![sink("bluez_output.airpods", Some(pods), Some("a2dp-sink"))],
                    Vec::new(),
                )),
                at(0),
            );
        }
        connect_ready(&mut mbp, Model::AirPodsMax2, at(0));
        assert!(!mbp.output.wants_output());
        seat_peers(&mut mbp, vec![xps, local], Some(local), at(100));
        mbp.step(Input::Observation(Observation::Ownership(true)), at(100));
        (mbp, xps, local)
    }
    fn secondary_max_daemon(worn: bool) -> (Daemon, Address, Address) {
        let (pro, max) = (addr(10), addr(11));
        let mut d = make_daemon("mbp", 1, Some((1, 9)), Some(pro));
        d.step(Input::Players(Vec::new()), at(0));
        d.membership
            .accessory_keys
            .insert(max, AccessoryKeys { irk: [0x22; 16], encryption: [0x33; 16] });
        d.accessory.note_placement(false, Some(false), Some(true), at(0).mono);
        d.accessory.note_placement(true, Some(false), Some(true), at(0).mono);
        let mut max_report = Accessory::default();
        max_report.model = Model::AirPodsMax2;
        max_report.note_advertisement(at(0).mono, air::BleLinkState::from_raw(8));
        max_report.note_head_worn(worn, at(0).mono);
        d.tracked.insert(max, max_report);
        (d, pro, max)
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
        let packet = roster_ad(
            addr(2),
            session,
            3,
            now.unix,
            pods,
            vec![addr(2)],
            Some(addr(2)),
            RosterFlag::AudioIdle,
            &keys,
        );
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
        restarted.step(Input::Advertisement(seen), now);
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
        assert!(locked
            .step(Input::Tick, now)
            .effects
            .iter()
            .all(|e| !matches!(e, Effect::Advertise(_))));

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
        let mut daemon = make_daemon("gram", 1, None, None);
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
            p.resize(27, 0);
            p
        };
        let (left_out, right_in) = (frame(0x20), frame(0x40));
        for (dt, pkt) in [
            (0, &left_out),
            (200, &right_in),
            (400, &left_out),
            (600, &right_in),
            (2_600, &right_in),
        ] {
            daemon.step(
                Input::Proximity { address: pro, payload: pkt.clone() },
                Clock::new(1_000 + dt, 1_700_000_000_000 + dt),
            );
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
            removed: Default::default(),
        };
        assert!(d.enrollment.auth_accepted(id, proposal, [5; 32]));
        d.persist_enrollment(id).unwrap();
        assert!(d.discovery.hosts().iter().all(|h| h.address != peer));
        assert!(d.enrollment.note_confirmed(id));
        assert_eq!(d.enrollment.phase(), EnrollPhase::Success);
        d.step(Input::Command(active), now);
        assert_eq!(d.enrollment.phase(), EnrollPhase::Idle);
    }

    #[test]
    fn idle_non_mpris_stream_does_not_steal_from_playing_remote_device() {
        let mut d = make_daemon("xps", 1, None, Some(addr(9)));
        connect_ready(&mut d, Model::AirPodsPro, at(0));
        d.step(Input::Command(Command::HandoffRelease), at(40_000));
        d.step(Input::Observation(Observation::Ownership(false)), at(40_000));
        d.step(
            Input::Observation(Observation::Source {
                local: false,
                kind: SourceKind::Media.wire(),
                remote: Some(addr(7)),
            }),
            at(40_000),
        );
        d.step(Input::Command(Command::DeskIdle { idle: true, at: at(40_000).unix }), at(40_000));
        assert_ne!(d.routing.intent, Intent::Claim);
        d.step(
            Input::AudibleStreams(vec![AudibleStream {
                target: StreamTarget { id: 42, generation: 42 },
                initial: false,
            }]),
            at(45_000),
        );
        assert!(!d.audio.local_playing && d.routing.intent != Intent::Claim);

        d.step(Input::Command(Command::DeskIdle { idle: false, at: at(46_000).unix }), at(46_000));
        d.step(
            Input::AudibleStreams(vec![AudibleStream {
                target: StreamTarget { id: 43, generation: 43 },
                initial: false,
            }]),
            at(46_000),
        );
        assert!(!d.audio.yielded && d.audio.local_playing && d.routing.intent == Intent::Claim);
    }

    #[test]
    fn unowned_airpods_default_sink_is_evicted_to_speakers_on_xps_and_gram() {
        let pods = addr(9);
        let pods_sink = "bluez_output.09_02_03_04_05_06.1";
        let pods_s = || sink(pods_sink, Some(pods), Some("a2dp-sink-sbc_xq"));

        // 1. XPS: unowned default AirPods sink returns to omarchy_speaker_tuning and suspends once idle.
        let mut xps = make_daemon("xps", 1, None, Some(pods));
        xps.step(Input::Transport { accessory: pods, active: true }, at(0));
        let out = xps.step(
            Input::Audio(graph(
                pods_sink,
                vec![
                    sink("omarchy_speaker_tuning", None, None),
                    sink("alsa_output.pci-0000_00_1f.3.HiFi__Speaker__sink", None, None),
                    pods_s(),
                ],
                vec![stream(55, pods_sink, "Telegram", "")],
            )),
            at(0),
        );
        assert!(out.effects.iter().any(
            |e| matches!(e, Effect::SetDefaultSink { name } if name == "omarchy_speaker_tuning")
        ));
        assert!(out.effects.iter().any(|e| matches!(e, Effect::MoveStreams(m) if m.sink == "omarchy_speaker_tuning" && m.streams.iter().any(|s| s.id == 55))));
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
            at(200),
        );
        assert!(out
            .effects
            .iter()
            .any(|e| matches!(e, Effect::SuspendOutput { name } if name == pods_sink)));

        // 2. LG Gram: analog-stereo preferred over HDMI.
        let mut gram = make_daemon("gram", 2, None, Some(pods));
        let out = gram.step(
            Input::Audio(graph(
                pods_sink,
                vec![
                    sink("alsa_output.pci-0000_00_1f.3.hdmi-stereo", None, None),
                    sink("alsa_output.pci-0000_00_1f.3.analog-stereo", None, None),
                    pods_s(),
                ],
                Vec::new(),
            )),
            at(0),
        );
        assert!(out.effects.iter().any(|e| matches!(e, Effect::SetDefaultSink { name } if name == "alsa_output.pci-0000_00_1f.3.analog-stereo")));

        // 3. Restart while playing locally on AirPods must not blast speakers before AAP links.
        let mut restarted = make_daemon("xps", 1, None, Some(pods));
        restarted
            .step(Input::Players(vec![PlayerSeen { service: BRAVE.into(), playing: true }]), at(0));
        let out = restarted.step(
            Input::Audio(graph(
                pods_sink,
                vec![sink("omarchy_speaker_tuning", None, None), pods_s()],
                Vec::new(),
            )),
            at(0),
        );
        assert!(!out.effects.iter().any(|e| matches!(e, Effect::SetDefaultSink { .. })));
    }

    #[test]
    fn unworn_airpods_max2_activity_does_not_route_or_connect() {
        let now = clock();
        let keys = FleetKeys { id: [3; 16], key: [0x11; 32] };
        let mut xps = make_daemon("xps", 1, Some((3, 0x11)), Some(addr(9)));
        xps.accessory.model = Model::AirPodsMax2;
        xps.step(
            Input::Advertisement(
                presence::advertise_sealed(addr(2), "gram", now.unix, &keys, Some([7; 16]))
                    .unwrap(),
            ),
            now,
        );
        for (dt, worn, reply, phase) in [
            (0, None, "ignored\n", Phase::Idle),
            (1_000, Some(false), "ignored\n", Phase::Idle),
            (2_000, Some(true), "accepted\n", Phase::WaitingAdmission),
        ] {
            let t = Clock::new(now.mono.0 + dt, now.unix.0 + dt);
            if let Some(w) = worn {
                xps.accessory.note_head_worn(w, t.mono);
            }
            let r = xps.step(Input::Command(Command::Activity), t);
            assert_eq!(r.reply.as_deref(), Some(reply));
            assert_eq!(xps.routing.phase, phase);
            if phase == Phase::Idle {
                assert!(!xps.connection.stage().is_attempting());
            }
        }
    }

    #[test]
    fn desktop_activity_never_claims_outside_device_but_claims_idle_fleet_peer() {
        let (local, gram, iphone) = (addr(1), addr(2), addr(7));
        let mut xps = make_daemon("xps", 1, Some((3, 0x11)), Some(addr(9)));
        connect_ready(&mut xps, Model::AirPodsPro, at(0));
        xps.step(Input::Command(Command::HandoffRelease), at(0));

        seat_peers(&mut xps, vec![iphone, local], Some(iphone), at(0));
        xps.step(
            Input::Observation(Observation::PeerPlaying { address: iphone, playing: false }),
            at(0),
        );
        let r = xps.step(Input::Command(Command::Activity), at(15_000));
        assert_eq!(r.reply.as_deref(), Some("ignored\n"));
        assert!(!claims_ownership(&r.effects));

        seat_peers(&mut xps, vec![gram, local], Some(gram), at(15_000));
        xps.step(
            Input::Observation(Observation::PeerPlaying { address: gram, playing: false }),
            at(15_000),
        );
        let r = xps.step(Input::Command(Command::Activity), at(16_000));
        assert_eq!(r.reply.as_deref(), Some("accepted\n"));
        assert!(claims_ownership(&r.effects));
    }

    #[test]
    fn peer_takeover_while_local_playing_does_not_reclaim_on_pause_or_stale_activity() {
        let (local, mbp) = (addr(1), addr(2));
        let mut xps = make_daemon("xps", 1, Some((3, 0x11)), Some(addr(9)));
        connect_ready(&mut xps, Model::AirPodsPro3, at(0));
        seat_peers(&mut xps, vec![local, mbp], Some(local), at(100));
        xps.step(Input::Observation(Observation::Ownership(true)), at(100));
        xps.step(
            Input::Observation(Observation::PeerPlaying { address: mbp, playing: false }),
            at(100),
        );
        xps.step(brave(true), at(200));
        xps.step(Input::Command(Command::Activity), at(500));

        assert!(!claims_ownership(&xps.step(brave(false), at(1_000)).effects));
        assert!(!claims_ownership(
            &xps.step(Input::Observation(Observation::Ownership(false)), at(1_100)).effects
        ));
        assert!(!claims_ownership(&xps.step(Input::Tick, at(2_000)).effects));

        assert!(paused(&xps.step(brave(true), at(3_000)).effects));
        xps.step(brave(false), at(3_020));
        xps.step(Input::Observation(Observation::Ownership(true)), at(3_050));
        let route = graph("pods", vec![sink("pods", Some(addr(9)), Some("a2dp-sink"))], vec![]);
        assert!(resumed(&xps.step(Input::Audio(route), at(3_100)).effects));
        xps.step(brave(true), at(3_150));
        assert!(!claims_ownership(&xps.step(brave(false), at(4_000)).effects));
        assert!(!claims_ownership(&xps.step(Input::Tick, at(4_500)).effects));
        assert!(claims_ownership(&xps.step(Input::Tick, at(4_900)).effects));
    }

    #[test]
    fn ready_link_without_aap_ear_report_seeds_placement_from_ble_without_overwriting_battery() {
        let pods = addr(9);
        let mut xps = make_daemon("xps", 1, None, Some(pods));
        xps.accessory.model = Model::AirPodsPro3;
        xps.step(Input::Command(Command::Connect), at(0));
        let generation = xps.connection.generation;
        xps.step(Input::ControlSocket { up: true, generation }, at(0));
        let mut roster = vec![0x04, 0x00, 0x04, 0x00, 0x2e, 0x00, 0x00, 0x00, 0x01];
        roster.extend_from_slice(&addr(2).bytes());
        roster.extend_from_slice(&[0x02, 0x00]);
        for packet in [
            vec![0x01, 0x00, 0x04, 0x00, 0x01],
            vec![0x04, 0x00, 0x04, 0x00, 0x2b, 0x00, 0x01],
            vec![
                0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x02, 0x04, 0x01, 25, 0x02, 0x01, 0x02, 0x01,
                24, 0x02, 0x01,
            ],
            roster,
        ] {
            xps.step(Input::Accessory { generation, packet }, at(0));
        }
        assert!(xps.ready() && !xps.accessory.ear_reported);
        assert_eq!(xps.accessory.left.as_fresh().map(|p| p.battery.level()), Some(25));
        assert_eq!(xps.accessory.right.as_fresh().map(|p| p.battery.level()), Some(24));

        let mut payload = vec![0x07, 0x19, 0x01, 0x27, 0x20, 0x2a, 0x80, 0x08, 0x00, 0x00, 0x09];
        payload.resize(27, 0);
        xps.step(Input::Proximity { address: pods, payload }, at(500));
        assert!(xps.accessory.ear_reported);
        assert_eq!(xps.accessory.left_placement.as_fresh().and_then(|p| p.in_ear), Some(true));
        assert_eq!(xps.accessory.left_placement.as_fresh().and_then(|p| p.in_case), Some(false));
        assert_eq!(xps.accessory.right_placement.as_fresh().and_then(|p| p.in_ear), Some(true));
        assert_eq!(xps.accessory.right_placement.as_fresh().and_then(|p| p.in_case), Some(false));
        assert_eq!(xps.accessory.left.as_fresh().map(|p| p.battery.level()), Some(25));
        assert_eq!(xps.accessory.right.as_fresh().map(|p| p.battery.level()), Some(24));
    }

    #[test]
    fn hires_microphone_stays_hidden_and_stopped_unless_local_owns_airpods() {
        const MIC_STOP: [u8; 12] =
            [0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x00, 0x00, 0x02, 0x00, 0x03, 0x01];
        let mut xps = make_daemon("xps", 1, None, Some(addr(9)));
        xps.accessory.sku = "A3063".into();
        let ready_fx = connect_ready(&mut xps, Model::AirPodsPro3, at(0));
        assert!(!ready_fx.iter().any(|e| matches!(e, Effect::ShowMicrophone { .. })));

        let out = xps.step(Input::Observation(Observation::Ownership(false)), at(0));
        assert!(!out.effects.iter().any(|e| matches!(e, Effect::ShowMicrophone { .. })));
        let out = xps.step(Input::Microphone { streaming: true, muted: false }, at(0));
        assert!(!xps.microphone.capturing());
        assert!(!out.effects.iter().any(
            |e| matches!(e, Effect::WriteControl { bytes, .. } if *bytes == mic::start_command())
        ));

        let out = xps.step(Input::Observation(Observation::Ownership(true)), at(1_000));
        assert!(out.effects.iter().any(|e| matches!(e, Effect::ShowMicrophone { .. })));
        let out = xps.step(Input::Microphone { streaming: true, muted: false }, at(1_000));
        assert!(xps.microphone.capturing());
        assert!(out.effects.iter().any(
            |e| matches!(e, Effect::WriteControl { bytes, .. } if *bytes == mic::start_command())
        ));

        let out = xps.step(Input::Observation(Observation::Ownership(false)), at(2_000));
        assert!(!xps.microphone.capturing());
        assert!(out.effects.iter().any(|e| matches!(e, Effect::HideMicrophone)));
        assert!(out.effects.iter().any(
            |e| matches!(e, Effect::WriteControl { bytes, .. } if bytes.as_slice() == MIC_STOP)
        ));
    }

    #[test]
    fn closed_case_airpods_pro_activity_ignores_unseated_peer_but_routes_to_seated_peer() {
        let (t0, pods, gram) = (clock(), addr(9), addr(2));
        let keys = FleetKeys { id: [3; 16], key: [0x11; 32] };
        let mut xps = make_daemon("xps", 1, Some((3, 0x11)), Some(pods));
        xps.accessory.model = Model::AirPodsPro3;

        xps.step(Input::Lid { open: false }, t0);
        let t1 = Clock::new(t0.mono.0 + 300_000, t0.unix.0 + 300_000);
        xps.step(Input::Tick, t1);
        assert_eq!(xps.accessory.lid.last_known, Some(crate::types::LidState::Closed));
        assert!(!xps.accessory.connection_available(t1.mono));

        xps.step(
            Input::Advertisement(
                presence::advertise_sealed(gram, "gram", t1.unix, &keys, Some([7; 16])).unwrap(),
            ),
            t1,
        );
        let r = xps.step(Input::Command(Command::Activity), t1);
        assert_eq!(r.reply.as_deref(), Some("ignored\n"));
        assert_eq!(xps.routing.phase, Phase::Idle);
        assert!(!xps.connection.stage().is_attempting());

        let frame = roster_ad(
            gram,
            [7; 16],
            1,
            t1.unix,
            pods,
            vec![gram],
            Some(gram),
            RosterFlag::AudioIdle,
            &keys,
        );
        let t2 = Clock::new(t1.mono.0 + 1_000, t1.unix.0 + 1_000);
        xps.step(Input::Advertisement(frame), t2);
        let r = xps.step(Input::Command(Command::Activity), t2);
        assert_eq!(r.reply.as_deref(), Some("accepted\n"));
        assert_eq!(xps.routing.phase, Phase::WaitingAdmission);
    }

    #[test]
    fn pairing_ad_pauses_radio_for_unpaired_second_pair_but_not_already_bonded_pair() {
        let max = Address::parse("02:00:00:00:00:10").unwrap();
        let mut daemon = make_daemon("mbp", 1, None, Some(max));
        let t0 = Clock::new(1000, 1000);
        daemon.step(Input::Bonded { address: max, saved: true }, t0);
        daemon
            .membership
            .accessory_keys
            .insert(max, AccessoryKeys { irk: [1; 16], encryption: [2; 16] });
        let mut pro_pairing =
            vec![0x07, 0x19, 0x07, 0x27, 0x20, 0x55, 0x87, 0xb1, 0x31, 0x00, 0x04];
        pro_pairing.resize(27, 0);

        let other_rpa = Address::parse("40:11:22:33:44:55").unwrap();
        let out =
            daemon.step(Input::Proximity { address: other_rpa, payload: pro_pairing.clone() }, t0);
        assert!(out.effects.iter().any(|e| matches!(e, Effect::PauseForPairing)));

        let out = daemon.step(Input::Proximity { address: max, payload: pro_pairing.clone() }, t0);
        assert!(!out.effects.iter().any(|e| matches!(e, Effect::PauseForPairing)));
        assert_eq!(daemon.accessory.pairing_at, None);

        let max_rpa = air::rpa_for_irk(&[1; 16], [0x41, 0x22, 0x33]);
        assert!(air::resolves(&[1; 16], max_rpa));
        let out = daemon.step(Input::Proximity { address: max_rpa, payload: pro_pairing }, t0);
        assert!(!out.effects.iter().any(|e| matches!(e, Effect::PauseForPairing)));
        assert_eq!(daemon.accessory.pairing_at, Some(t0.mono));
    }

    #[test]
    fn tracked_sink_switch_promotes_and_only_claims_when_playing_or_explicit() {
        let max = Address::parse("70:F9:4A:BA:19:81").unwrap();
        let pro = Address::parse("CC:22:FE:54:DF:C7").unwrap();
        let max_s = sink("bluez_output.70_F9_4A_BA_19_81.1", Some(max), Some("a2dp-sink"));
        let pro_s = sink("bluez_output.CC_22_FE_54_DF_C7.1", Some(pro), Some("a2dp-sink"));
        let spk = sink("alsa_output.speakers", None, None);

        // 1. Active stream on switched tracked sink promotes and keeps audio claimed.
        let mut d = make_daemon("mbp", 1, None, Some(max));
        d.tracked.insert(pro, Accessory::default());
        d.output.claim();
        d.audio.routed = true;
        d.step(
            Input::Audio(graph(&max_s.name, vec![max_s.clone(), pro_s.clone()], Vec::new())),
            at(0),
        );
        let out = d.step(
            Input::Audio(graph(
                &pro_s.name,
                vec![max_s.clone(), pro_s.clone()],
                vec![stream(1, &pro_s.name, "Brave", "")],
            )),
            at(1_000),
        );
        assert_eq!(d.config.accessory, Some(pro));
        assert!(out
            .effects
            .iter()
            .any(|e| matches!(e, Effect::SelectAccessory { accessory: Some(a) } if *a == pro)));
        assert!(d.output.wants_output());

        // 2. Idle auto-switch to newly appearing tracked sink promotes without claiming;
        //    explicit switch to already-present tracked sink claims audio.
        let mut d = make_daemon("omarchy-mbp", 1, Some((5, 6)), Some(max));
        d.tracked.insert(pro, Accessory::default());
        d.step(Input::Audio(graph(&spk.name, vec![spk.clone()], Vec::new())), at(0));
        d.step(
            Input::Audio(graph(&pro_s.name, vec![spk.clone(), pro_s.clone()], Vec::new())),
            at(1_000),
        );
        assert_eq!(d.config.accessory, Some(pro));
        assert!(!d.output.wants_output());
        d.step(
            Input::Audio(graph(
                &pro_s.name,
                vec![spk.clone(), pro_s.clone(), max_s.clone()],
                Vec::new(),
            )),
            at(2_000),
        );
        d.step(
            Input::Audio(graph(&max_s.name, vec![spk, pro_s, max_s.clone()], Vec::new())),
            at(3_000),
        );
        assert_eq!(d.config.accessory, Some(max));
        assert!(d.output.wants_output());
    }

    #[test]
    fn unworn_known_accessory_passive_connect_does_not_hijack_selection() {
        let pro = Address::parse("CC:22:FE:54:DF:C7").unwrap();
        let max = Address::parse("70:F9:4A:BA:19:81").unwrap();
        let mut daemon = make_daemon("mbp", 1, None, Some(pro));
        daemon
            .membership
            .accessory_keys
            .insert(max, AccessoryKeys { irk: [3; 16], encryption: [4; 16] });
        daemon.effects.queued.clear();
        let out = daemon.step(
            Input::KnownAccessory {
                address: max,
                name: "Dan’s AirPods Max".into(),
                connected: true,
            },
            Clock::new(1000, 1000),
        );
        assert_eq!(daemon.config.accessory, Some(pro));
        assert!(!out.effects.iter().any(|e| matches!(e, Effect::SelectAccessory { .. })));
        assert!(daemon.tracked.get(&max).is_some_and(|r| r.bluez_connected));
    }

    #[test]
    fn fleet_roster_for_tracked_pair_syncs_selection_without_ping_pong() {
        let pro = Address::parse("CC:22:FE:54:DF:C7").unwrap();
        let max = Address::parse("70:F9:4A:BA:19:81").unwrap();
        let (xps, iphone) = (addr(1), addr(9));
        let mut daemon = make_daemon("mbp", 2, Some((5, 6)), Some(max));
        daemon
            .membership
            .accessory_keys
            .insert(pro, AccessoryKeys { irk: [1; 16], encryption: [2; 16] });
        daemon.tracked.insert(pro, Accessory::default());
        let keys = daemon.fleet_keys().unwrap();
        daemon.step(
            Input::Advertisement(
                presence::advertise_sealed(xps, "xps", at(0).unix, &keys, Some([7; 16])).unwrap(),
            ),
            at(0),
        );
        daemon.effects.queued.clear();

        let frame = roster_ad(
            xps,
            [7; 16],
            1,
            at(0).unix,
            pro,
            vec![iphone, xps],
            Some(xps),
            RosterFlag::AudioIdle,
            &keys,
        );
        let out = daemon.step(Input::Advertisement(frame), at(0));
        assert_eq!(daemon.config.accessory, Some(pro));
        assert!(out
            .effects
            .iter()
            .any(|e| matches!(e, Effect::SelectAccessory { accessory: Some(a) } if *a == pro)));
        assert_eq!(daemon.selected.held_peers, vec![iphone, xps]);

        daemon.accessory.left = Evidence::fresh(
            crate::pods::reports::Pod {
                battery: Battery::new(80, false).unwrap(),
                in_ear: Some(true),
                in_case: Some(false),
            },
            at(10_000).mono,
        );
        let max_frame = roster_ad(
            xps,
            [7; 16],
            2,
            at(10_000).unix,
            max,
            vec![iphone, xps],
            Some(xps),
            RosterFlag::AudioIdle,
            &keys,
        );
        daemon.step(Input::Advertisement(max_frame), at(10_000));
        assert_eq!(daemon.config.accessory, Some(pro));
    }

    #[test]
    fn authenticated_presence_adopts_third_member_syncs_rename_and_respects_removal() {
        let mbp = Address::parse("70:13:84:E6:89:84").unwrap();
        let iphone = Address::parse("28:02:2E:BF:7F:7D").unwrap();
        let mut gram = make_daemon("gram", 2, Some((5, 6)), None);
        gram.apple_labels.insert(mbp, "MacBook Pro".into());
        gram.apple_labels.insert(iphone, "iPhone".into());
        let keys = gram.fleet_keys().unwrap();
        gram.effects.queued.clear();

        let unauth = presence::advertise_setup(mbp, "omarchy-mbp", at(0).unix, Some(true)).unwrap();
        let out = gram.step(Input::Advertisement(unauth), at(0));
        assert!(!gram.membership.contains(mbp));
        assert!(!out.effects.iter().any(|e| matches!(e, Effect::SyncFleet(_))));

        let sealed = |t: Clock| {
            presence::advertise_sealed(mbp, "omarchy-mbp", t.unix, &keys, Some([8; 16])).unwrap()
        };
        let out = gram.step(Input::Advertisement(sealed(at(1_000))), at(1_000));
        assert!(out.effects.iter().any(
            |e| matches!(e, Effect::SyncFleet(f) if f.members.iter().any(|m| m.address == mbp))
        ));
        assert!(!gram.membership.contains(mbp));
        gram.step(Input::FleetSyncFailed, at(1_000));
        assert!(!gram.membership.contains(mbp));

        let out = gram.step(Input::Advertisement(sealed(at(1_500))), at(1_500));
        assert!(out.effects.iter().any(|e| matches!(e, Effect::SyncFleet(_))));
        let out = gram.step(Input::FleetSynced, at(1_500));
        assert!(gram.membership.contains(mbp));
        assert!(!gram.apple_labels.contains_key(&mbp));
        assert_eq!(gram.apple_labels.get(&iphone).map(String::as_str), Some("iPhone"));
        assert!(out.effects.iter().any(|e| matches!(e, Effect::StoreDevices(_))));
        let parsed: serde_json::Value = serde_json::from_str(&gram.status_line(at(1_000))).unwrap();
        let mbp_row = parsed["devices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["address"] == mbp.display())
            .unwrap();
        assert_eq!(mbp_row["discovered"], false);
        assert_eq!(mbp_row["nearby"], true);
        assert_eq!(mbp_row["label"], "omarchy-mbp");

        let without = gram.fleet_without(mbp).unwrap().unwrap();
        assert!(without.removed.contains(&mbp));
        gram.remove_fleet_member(mbp, crate::linux::keyring::KeyringStoredFleet::for_test());
        assert!(!gram.membership.contains(mbp));
        let persisted =
            crate::linux::keyring::decode(&crate::linux::keyring::encode(&without)).unwrap();
        let mut restarted = make_daemon("gram", 2, None, None);
        restarted.restore_fleet(persisted);
        let out = restarted.step(Input::Advertisement(sealed(at(2_000))), at(2_000));
        assert!(!out.effects.iter().any(|e| matches!(e, Effect::SyncFleet(_))));
        assert!(!restarted.membership.contains(mbp));

        restarted.apply_fleet(fleet_with(5, 6, &[(mbp, "omarchy-mbp")])).unwrap();
        assert!(restarted.membership.contains(mbp));
        assert!(!restarted.saved_fleet().unwrap().removed.contains(&mbp));

        let mut renamed = make_daemon("omarchy-mbp", 1, None, None);
        renamed.apple_labels.insert(mbp, "MacBook Pro".into());
        renamed.effects.queued.clear();
        renamed.restore_fleet(fleet_with(
            5,
            6,
            &[(addr(1), "dmac-apple-macbookpro"), (mbp, "omarchy-mbp")],
        ));
        assert!(!renamed.apple_labels.contains_key(&mbp) && renamed.apple_labels_dirty);
        assert!(renamed.effects.queued.iter().any(|e| matches!(
            e,
            Effect::SyncFleet(f) if f.members[0].label == "omarchy-mbp"
        )));
        renamed.step(Input::FleetSynced, at(2_000));
        assert_eq!(renamed.saved_fleet().unwrap().members[0].label, "omarchy-mbp");
    }

    #[test]
    fn replayed_sealed_presence_cannot_roll_back_member_label_and_mismatched_route_is_unavailable()
    {
        let (local, peer, pods_a, pods_b) = (addr(1), addr(2), addr(10), addr(11));
        let mut daemon = make_daemon("xps", 1, None, Some(pods_a));
        daemon.restore_fleet(fleet_with(1, 9, &[(local, "xps"), (peer, "gram-new")]));
        let keys = daemon.fleet_keys().unwrap();
        let old_frame =
            presence::advertise_sealed(peer, "gram-old", at(0).unix, &keys, Some([5; 16])).unwrap();
        let new_frame =
            presence::advertise_sealed(peer, "gram-new", at(1_000).unix, &keys, Some([5; 16]))
                .unwrap();

        daemon.step(Input::Advertisement(new_frame), at(1_000));
        let out = daemon.step(Input::Advertisement(old_frame), at(1_000));
        assert!(out.effects.iter().all(|e| !matches!(e, Effect::SyncFleet(_))));

        let target_session = daemon.routing_session(Some(FleetId::new([1; 16])));
        let gen = daemon.connection.generation;
        daemon.connection.mark_ready(gen);
        let req = route_air::advertise(
            &RouteMessage {
                kind: RouteKind::Request,
                result: Answer::Ok,
                source: peer,
                target: local,
                source_session: [5; 16],
                target_session,
                sequence: 1,
                transaction: 42u64.to_be_bytes(),
                sent: at(2_000).unix,
                accessory: pods_b,
                retain: None,
            },
            &keys,
        )
        .unwrap();
        let out = daemon.step(Input::Advertisement(req), at(2_000));
        assert!(!daemon.effects.drop_link);
        let reply = out.effects.iter().find_map(|e| match e {
            Effect::Advertise(b) => route_air::read(b, &keys),
            _ => None,
        });
        assert_eq!(
            reply.map(|m| (m.kind, m.result)),
            Some((RouteKind::Admission, Answer::Unavailable))
        );
    }

    #[test]
    fn playback_promoting_worn_secondary_airpods_claims_preference_for_promoted_pair() {
        let (mut daemon, _pro, max) = secondary_max_daemon(true);
        daemon.step(brave(true), at(1_000));
        daemon.step(Input::Tick, at(1_500));
        assert_eq!(daemon.config.accessory, Some(max));
        assert!(daemon.preferred_connection_allowed());
        assert!(daemon.output.wants_output());
        assert!(daemon.connection.stage().is_attempting());
    }

    #[test]
    fn putting_on_secondary_airpods_while_playing_on_speakers_promotes_and_connects() {
        let (mut daemon, pro, max) = secondary_max_daemon(false);
        let speakers = "audio_effect.j316-convolver";
        daemon.step(
            Input::Audio(graph(
                speakers,
                vec![sink(speakers, None, None)],
                vec![stream(1, speakers, "brave", "brave")],
            )),
            at(0),
        );
        daemon.step(brave(true), at(0));
        daemon.step(Input::Tick, at(35_000));
        assert_eq!(daemon.config.accessory, Some(pro));

        let max_rpa = air::rpa_for_irk(&[0x22; 16], [0x51, 0x22, 0x33]);
        let mut payload = vec![0x07, 0x19, 0x01, 0x2D, 0x20, 0x23, 0xFF, 0xFF, 0xFF, 0x00, 0x08];
        payload.resize(27, 0);
        daemon.step(Input::Proximity { address: max_rpa, payload }, at(36_000));
        daemon.step(Input::Tick, at(36_200));
        assert_eq!(daemon.config.accessory, Some(max));
        assert!(daemon.preferred_connection_allowed());
        assert!(daemon.output.wants_output());
        assert!(daemon.connection.stage().is_attempting());
    }

    #[test]
    fn putting_on_disconnected_airpods_while_playing_on_speakers_routes_unless_outside_playing() {
        let (xps, iphone, max) = (addr(2), addr(3), addr(11));
        let mut daemon = make_daemon("mbp", 1, Some((1, 9)), Some(max));
        let keys = daemon.fleet_keys().unwrap();
        daemon.step(Input::Players(Vec::new()), at(0));
        daemon.accessory.model = Model::AirPodsMax2;
        daemon.accessory.note_advertisement(at(0).mono, air::BleLinkState::from_raw(8));
        daemon.accessory.note_head_worn(false, at(0).mono);
        daemon.note_ears(at(0).mono);
        daemon.activity_preference.note_local(keys.id, max, xps, at(0).unix);
        let see_xps = |d: &mut Daemon, t: Clock| {
            d.step(
                Input::Advertisement(
                    presence::advertise_sealed(xps, "xps", t.unix, &keys, Some([7; 16])).unwrap(),
                ),
                t,
            );
        };
        see_xps(&mut daemon, at(0));
        let speakers = "audio_effect.j316-convolver";
        daemon.step(
            Input::Audio(graph(
                speakers,
                vec![sink(speakers, None, None)],
                vec![stream(1, speakers, "brave", "brave")],
            )),
            at(0),
        );
        daemon.step(brave(true), at(0));
        daemon.step(Input::Tick, at(35_000));
        see_xps(&mut daemon, at(35_000));
        let busy = roster_ad(
            xps,
            [7; 16],
            1,
            at(35_000).unix,
            max,
            vec![iphone, xps],
            Some(iphone),
            RosterFlag::Plain,
            &keys,
        );
        daemon.step(Input::Advertisement(busy), at(35_000));
        daemon.accessory.note_head_worn(true, at(35_000).mono);
        daemon.note_ears(at(35_000).mono);
        daemon.step(Input::Tick, at(35_200));
        assert_eq!(daemon.routing.phase, Phase::Idle);

        daemon.accessory.note_advertisement(at(37_000).mono, air::BleLinkState::from_raw(8));
        let idle = roster_ad(
            xps,
            [7; 16],
            2,
            at(37_000).unix,
            max,
            vec![iphone, xps],
            Some(iphone),
            RosterFlag::AudioIdle,
            &keys,
        );
        daemon.step(Input::Advertisement(idle), at(37_000));
        daemon.step(Input::Tick, at(37_200));
        assert!(daemon.preferred_connection_allowed());
        assert!(daemon.output.wants_output());
        assert_eq!(daemon.routing.phase, Phase::WaitingAdmission);
        assert_eq!(daemon.routing.peer, Some(xps));
    }

    #[test]
    fn activity_while_peer_plays_or_briefly_paused_does_not_steal_ownership_or_preference() {
        let (pods, local, mbp) = (addr(9), addr(1), addr(2));
        let mut xps = make_daemon("xps", 1, Some((3, 0x11)), Some(pods));
        connect_ready(&mut xps, Model::AirPodsMax2, at(0));
        xps.step(Input::Command(Command::HandoffRelease), at(0));

        xps.activity_preference.note_local([3; 16], pods, mbp, at(100).unix);
        seat_peers(&mut xps, vec![local, mbp], Some(mbp), at(100));
        xps.step(Input::Observation(Observation::Ownership(false)), at(100));
        xps.step(
            Input::Observation(Observation::PeerPlaying { address: mbp, playing: true }),
            at(100),
        );

        let while_playing = xps.step(Input::Command(Command::Activity), at(1_000));
        assert_eq!(while_playing.reply.as_deref(), Some("ignored\n"));
        assert!(!claims_ownership(&while_playing.effects));
        assert_eq!(xps.preferred_connector().map(|r| r.owner), Some(mbp));

        assert!(!claims_ownership(
            &xps.step(
                Input::Observation(Observation::PeerPlaying { address: mbp, playing: false }),
                at(3_000),
            )
            .effects
        ));
        assert!(!claims_ownership(&xps.step(Input::Tick, at(3_500)).effects));

        let during_hold = xps.step(Input::Command(Command::Activity), at(6_000));
        assert_eq!(during_hold.reply.as_deref(), Some("ignored\n"));
        assert!(!claims_ownership(&during_hold.effects));
        assert_eq!(xps.preferred_connector().map(|r| r.owner), Some(mbp));

        let after_hold = xps.step(Input::Command(Command::Activity), at(19_000));
        assert_eq!(after_hold.reply.as_deref(), Some("accepted\n"));
        assert!(claims_ownership(&after_hold.effects));
        assert_eq!(xps.preferred_connector().map(|r| r.owner), Some(local));
    }

    #[test]
    fn idle_non_owner_crown_play_repauses_without_stealing_while_local_play_claims() {
        let (local, mbp) = (addr(1), addr(2));
        let mut xps = make_daemon("xps", 1, Some((3, 0x11)), Some(addr(9)));
        connect_ready(&mut xps, Model::AirPodsMax2, at(0));
        xps.step(Input::Players(vec![PlayerSeen { service: BRAVE.into(), playing: false }]), at(0));
        seat_peers(&mut xps, vec![local, mbp], Some(mbp), at(100));
        xps.step(Input::Observation(Observation::Ownership(false)), at(100));
        xps.step(
            Input::Observation(Observation::PeerPlaying { address: mbp, playing: false }),
            at(100),
        );
        xps.step(Input::Command(Command::DeskIdle { idle: true, at: at(200).unix }), at(200));

        let crown = xps.step(brave(true), at(1_000));
        assert!(
            !claims_ownership(&crown.effects)
                && !xps.output.wants_output()
                && !paused(&crown.effects)
        );

        let spk = "omarchy_speaker_tuning";
        let g = xps.step(
            Input::Audio(graph(
                spk,
                vec![sink(spk, None, None)],
                vec![stream(7, spk, "Chromium", "brave")],
            )),
            at(1_020),
        );
        assert!(g.effects.iter().any(
            |e| matches!(e, Effect::MuteStreams(t) if t == &[StreamTarget { id: 7, generation: 7 }])
        ));

        let audible = xps.step(
            Input::AudibleStreams(vec![AudibleStream {
                target: StreamTarget { id: 7, generation: 7 },
                initial: false,
            }]),
            at(1_050),
        );
        assert!(!claims_ownership(&audible.effects) && !xps.output.wants_output());

        let settled = xps.step(Input::Tick, at(1_150));
        assert!(paused(&settled.effects) && !claims_ownership(&settled.effects));
        assert!(!xps.output.wants_output() && !xps.audio.local_playing);

        let restored = xps.step(Input::Tick, at(1_700));
        assert!(restored.effects.iter().any(
            |e| matches!(e, Effect::Restore(snaps) if snaps.iter().any(|s| s.id == 7 && !s.mute))
        ));

        xps.step(brave(false), at(1_750));
        assert!(!claims_ownership(&xps.step(brave(true), at(2_000)).effects));
        let woke = xps
            .step(Input::Command(Command::DeskIdle { idle: false, at: at(2_020).unix }), at(2_020));
        assert!(xps.output.wants_output() && claims_ownership(&woke.effects));
        assert!(paused(&woke.effects));
        xps.step(brave(false), at(2_040));
        let route = graph("pods", vec![sink("pods", Some(addr(9)), Some("a2dp-sink"))], vec![]);
        assert!(!resumed(&xps.step(Input::Audio(route), at(2_100)).effects));
        assert!(resumed(
            &xps.step(Input::Observation(Observation::Ownership(true)), at(3_200)).effects
        ));
    }

    #[test]
    fn stem_pause_reasserts_resumes_and_expires_after_pause_hold() {
        // 1. Mid-playback restart without AirPods default sink: reasserts after 800ms and resumes on blip.
        let (mut mbp, xps, _) = ready_restarted_max2(false);
        assert!(!claims_ownership(&mbp.step(brave(false), at(1_000)).effects));
        assert!(claims_ownership(&mbp.step(Input::Tick, at(1_850)).effects));
        mbp.step(
            Input::Observation(Observation::PeerPlaying { address: xps, playing: true }),
            at(2_000),
        );
        mbp.step(
            Input::Observation(Observation::PeerPlaying { address: xps, playing: false }),
            at(2_150),
        );
        let resumed = mbp.step(Input::Tick, at(2_650));
        assert!(resumed
            .effects
            .iter()
            .any(|e| matches!(e, Effect::ResumePlayers(n) if n == &[BRAVE.to_string()])));

        // 2. Expired StemPause after PAUSE_OWNERSHIP_HOLD_MS must not resume on a later peer blip.
        let (mut mbp, xps, _) = ready_restarted_max2(false);
        mbp.step(brave(false), at(1_000));
        mbp.step(Input::Tick, at(1_850));
        mbp.step(Input::Tick, at(1_000 + PAUSE_OWNERSHIP_HOLD_MS + 100));
        mbp.step(
            Input::Observation(Observation::PeerPlaying { address: xps, playing: true }),
            at(1_000 + PAUSE_OWNERSHIP_HOLD_MS + 500),
        );
        mbp.step(
            Input::Observation(Observation::PeerPlaying { address: xps, playing: false }),
            at(1_000 + PAUSE_OWNERSHIP_HOLD_MS + 650),
        );
        let later = mbp.step(Input::Tick, at(1_000 + PAUSE_OWNERSHIP_HOLD_MS + 1_500));
        assert!(!later.effects.iter().any(|e| matches!(e, Effect::ResumePlayers(_))));

        // 3. Restart mid-playback with AirPods already default sink reconciles wants_output.
        let (mut mbp, _, _) = ready_restarted_max2(true);
        mbp.step(Input::Tick, at(150));
        assert!(mbp.output.wants_output());
    }

    #[test]
    fn ble_streaming_expires_and_nearby_hear_keeps_ble_placement_mutable() {
        let mut acc = Accessory::default();
        acc.note_advertisement(MonoMs(1_000), air::BleLinkState::from_raw(0x05));
        assert!(acc.ble_streaming());
        acc.expire(MonoMs(1_000 + crate::pods::reports::BLE_LINK_TTL_MS), false);
        assert!(acc.ble_streaming());
        acc.expire(MonoMs(1_000 + crate::pods::reports::BLE_LINK_TTL_MS + 1), false);
        assert!(!acc.ble_streaming() && acc.ble.as_fresh().is_none());

        let mut nearby = crate::pods::nearby::Nearby::default();
        let payload: [u8; 27] = [
            0x07, 0x19, 0x01, 0x14, 0x20, 0x75, 0xaa, 0xb8, 0x31, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        assert!(nearby.hear(addr(9), &payload, MonoMs(1_000)));
        let mut report = nearby.selected_report(MonoMs(1_000)).expect("nearby report");
        assert!(!report.left_placement.as_fresh().is_some_and(|p| p.from_control));
        report.note_ble_placement(false, Some(true), Some(false), MonoMs(2_000));
        assert_eq!(report.left_placement.as_fresh().and_then(|p| p.in_ear), Some(true));
        report.note_ble_placement(false, Some(false), Some(true), MonoMs(3_000));
        assert_eq!(report.left_placement.as_fresh().and_then(|p| p.in_ear), Some(false));
    }
}
