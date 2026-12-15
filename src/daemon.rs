use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use serde_json::Value;

use crate::audio::mic::{self, Decoder, MicConsumer, MicPath, MicProducer, Microphone};
use crate::audio::play::{Audio, PlayReply};
use crate::audio::route::{Graph, Health, Router};
use crate::audio::seat::{Holder, Inputs as SeatInputs, Resolved, Seat};
use crate::fleet::activity::{Preference as ActivityPref, Record as ActivityRecord};
use crate::fleet::beacon::{
    self, ActivitySection, ChallengeSection, FleetBeacon, PodStateSection, ProofEntry,
    RosterSection,
};
use crate::fleet::cppmsg::Letter;
use crate::fleet::crypto::{
    fresh_within, upgrade_hello_mac, verify_upgrade_hello_mac, FleetKeys, RosterAckProof,
    SealedRosterAck,
};
use crate::fleet::enroll::{Enrollment, Exchange, Phase as EnrollPhase};
use crate::fleet::envelope::{
    open_envelope, validate_passphrase_for_set, AdminKeybox, AdminSession, DeviceKeypair,
    SealedEnvelope, SealedRevocation,
};
use crate::fleet::members::{
    AccessoryKeys, Fleet, Membership, Reject, UnlockedAdmin, CONFIRMATION_LEASE_MS,
};
use crate::fleet::pod_state::{self, Identity as PodStateId, Packet as PodStatePacket, Sharing};
use crate::fleet::presence::{self, Discovery};
use crate::fleet::radio::{Inbox, PresenceAir, PresenceMark, RepeatKind, Schedule};
use crate::fleet::revalidation::RosterChannel;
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
const SOLO_RETAIN_GRACE_MS: u64 = 5_000;
const ROUTE_REPLY_AIR_MS: u64 = 6_000;
const ROUTE_COMPLETE_AIR_MS: u64 = 3_000;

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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Displacement {
    #[default]
    None,
    PassiveOnly,
    BlockInputUntil(MonoMs),
    BlockInputForever,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ReopenHold {
    displaced: Displacement,
    slot_until: Option<MonoMs>,
    owner: OwnerHold,
}

impl ReopenHold {
    pub fn clear(&mut self) {
        *self = Self::default();
    }
    pub fn is_displaced(&self) -> bool {
        self.displaced != Displacement::None
    }
    #[cfg(feature = "formal")]
    pub fn slot_until(&self) -> Option<MonoMs> {
        self.slot_until
    }
    pub fn mark_displaced(&mut self, displacement: Displacement) {
        self.displaced = displacement;
    }
    pub fn clear_displacement(&mut self) {
        self.displaced = Displacement::None;
    }
    pub fn clear_slot_loss(&mut self) {
        (self.displaced, self.slot_until) = (Displacement::None, None);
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
        match self.displaced {
            Displacement::BlockInputForever => true,
            Displacement::BlockInputUntil(u) => now.0 < u.0,
            Displacement::None | Displacement::PassiveOnly => false,
        }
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
}

pub(crate) enum PendingWrite {
    Enrollment {
        id: crate::step::WriteId,
        invitation: InvitationId,
        fleet: Fleet,
        admin: Option<UnlockedAdmin>,
    },
    RosterSync {
        id: crate::step::WriteId,
        fleet: Fleet,
        from: Address,
        ack: SealedRosterAck,
    },
    Revocation {
        entry: crate::linux::keyring::StoredRevocation,
        retry: crate::retry::Task,
        requests: crate::retry::Requests,
        in_flight: Option<(crate::step::WriteId, crate::pods::lifecycle::RequestId, u32)>,
    },
}

pub(crate) struct PendingKeyringCleanup {
    retry: crate::retry::Task,
    requests: crate::retry::Requests,
    in_flight: Option<(crate::step::WriteId, crate::pods::lifecycle::RequestId)>,
}

const REVOCATION_PERSIST_POLICY: crate::retry::Policy = crate::retry::Policy {
    delay: crate::retry::Delay::Staged(&[1_000, 5_000, 15_000, 60_000]),
    limit: crate::retry::Limit::UntilCancelled,
    request_timeout_ms: None,
    confirmation_timeout_ms: None,
};

impl PendingWrite {
    fn write_id(&self) -> Option<crate::step::WriteId> {
        match *self {
            Self::Enrollment { id, .. } | Self::RosterSync { id, .. } => Some(id),
            Self::Revocation { in_flight, .. } => in_flight.map(|(id, _, _)| id),
        }
    }
}

pub(crate) struct RotationTarget {
    pub fleet: Fleet,
    pub device_key: DeviceKeypair,
    pub unlocked_admin: Option<AdminSession>,
    pub persist_admin: bool,
    pub prune_chain: bool,
    pub prune_revocation_chain: bool,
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
    pub(crate) pod_pair_seen: bool,
    pub(crate) acl_up_at: Option<UnixMs>,
    pub(crate) case_opened_at: Option<MonoMs>,
    pub(crate) introduced_peers: (Generation, Vec<Address>),
    pub(crate) peer_media_sent: HashMap<Address, bool>,
    pub(crate) inserted_at: Option<MonoMs>,
}

type TimedFrame = (UnixMs, Vec<u8>);

struct ActiveRouteTx {
    tx: u64,
    wait_from: MonoMs,
    air_at: Option<MonoMs>,
    packet: Option<TimedFrame>,
    connection: Option<TimedFrame>,
}

impl ActiveRouteTx {
    fn new(tx: u64, now: MonoMs) -> Self {
        Self { tx, wait_from: now, air_at: None, packet: None, connection: None }
    }
    fn retry_due(&self, now: MonoMs) -> bool {
        self.air_at.is_none_or(|at| now.saturating_since(at) >= route_air::RETRY_MS)
    }
}

pub(crate) const OBSERVED_HANDOVER_MS: u64 = 15_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ObservedHandover {
    pub(crate) outgoing: Address,
    pub(crate) incoming: Address,
    pub(crate) tx: u64,
    pub(crate) until: MonoMs,
}

#[derive(Default)]
pub(crate) struct RouteAirState {
    seq: u64,
    active: Option<ActiveRouteTx>,
    water: BTreeMap<Address, ([u8; 16], u64)>,
    seen: Vec<(Address, [u8; 16], u64, RouteKind, u64)>,
    reply: Option<(Address, [u8; 16], u64, TimedFrame)>,
    pub(crate) pending_admission: Option<PendingAdmission>,
    pub(crate) observed_handover: Option<ObservedHandover>,
}

impl RouteAirState {
    fn clear_tx(&mut self) {
        self.active = None;
    }
    fn record_water(&mut self, source: Address, session: [u8; 16], seq: u64) {
        let next = match self.water.get(&source) {
            Some(&(prev_ses, prev_seq)) if prev_ses == session => prev_seq.max(seq),
            _ => seq,
        };
        self.water.insert(source, (session, next));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AdmissionPrereq {
    PriorityAck,
    DropLink(Generation),
}

pub(crate) struct PendingAdmission {
    pub(crate) request: RouteMessage,
    pub(crate) until: MonoMs,
    pub(crate) prereq: AdmissionPrereq,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum RosterProbe {
    #[default]
    Idle,
    Armed {
        generation: Generation,
        deadline: MonoMs,
        cooldown: MonoMs,
    },
    Cooldown(MonoMs),
}

impl RosterProbe {
    pub(crate) fn can_arm(&self, now: MonoMs) -> bool {
        match *self {
            Self::Idle => true,
            Self::Cooldown(until) => now >= until,
            Self::Armed { .. } => false,
        }
    }
    pub(crate) fn arm(&mut self, generation: Generation, deadline: MonoMs, cooldown: MonoMs) {
        *self = Self::Armed { generation, deadline, cooldown };
    }
    pub(crate) fn clear_for(&mut self, generation: Generation) {
        if let Self::Armed { generation: cur, cooldown, .. } = *self {
            if cur == generation {
                *self = Self::Cooldown(cooldown);
            }
        }
    }
    pub(crate) fn tick_expired(
        &mut self,
        generation: Generation,
        ready: bool,
        now: MonoMs,
    ) -> Option<Generation> {
        let Self::Armed { generation: cur, deadline, cooldown } = *self else { return None };
        if cur != generation || !ready {
            *self = Self::Cooldown(cooldown);
            return None;
        }
        if now >= deadline {
            *self = Self::Cooldown(cooldown);
            Some(cur)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct IdleClaim {
    pub(crate) pending: Option<MonoMs>,
    pub(crate) cooldown: Option<(Address, MonoMs)>,
}

impl IdleClaim {
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }
}

#[derive(Clone, Copy)]
enum ActivityTarget {
    None,
    One(Address),
    Several,
}

struct ActiveCapture {
    decoder: Option<Decoder>,
    restore_conversation: bool,
}

const BEACON_ACTIVE_HEARTBEAT_MS: u64 = 10_000;
const BEACON_IDLE_HEARTBEAT_MS: u64 = 12_000;
const BEACON_PROOF_COALESCE_MS: u64 = 500;
const BEACON_OVERFLOW_RETRY_MS: u64 = 1_000;
const SETUP_REFRESH_MS: u64 = 10_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PeerChallenge {
    pub(crate) challenge_id: u8,
    pub(crate) nonce: [u8; 16],
    pub(crate) proof: [u8; 16],
    pub(crate) seen_at: MonoMs,
    pub(crate) acked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BeaconSnapshot {
    pub(crate) fleet: FleetId,
    pub(crate) active: bool,
    pub(crate) session: [u8; 16],
    pub(crate) roster_mark: Option<(Address, Vec<Address>, Option<Address>, RosterFlag)>,
    pub(crate) activity: Option<ActivitySection>,
    pub(crate) pod_state: Option<(Address, pod_state::State)>,
    pub(crate) challenge_id: Option<u8>,
    pub(crate) unacked_proofs: Vec<(u8, u8)>,
}

#[derive(Default)]
pub(crate) struct BeaconAir {
    pub(crate) seq: u64,
    pub(crate) last_sent: Option<MonoMs>,
    pub(crate) last_pod_state_change: Option<MonoMs>,
    pub(crate) last_snapshot: Option<BeaconSnapshot>,
    pub(crate) had_nonempty_roster: bool,
    pub(crate) on_air: bool,
    pub(crate) control_on_air: bool,
    pub(crate) setup_on_air: bool,
    pub(crate) setup_on_control: bool,
    pub(crate) setup_aired: Option<MonoMs>,
    pub(crate) interrupted_by_control: bool,
    pub(crate) single_slot_counter: u8,
    pub(crate) proof_cursor: usize,
    pub(crate) seen: BTreeMap<Address, ([u8; 16], u64, UnixMs)>,
    pub(crate) peer_challenges: BTreeMap<Address, PeerChallenge>,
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
    mic_capture: Option<ActiveCapture>,
    mic_source: Option<(Address, u32, String)>,
    pub(crate) outbox: Vec<(Address, Letter)>,
    pub(crate) effects: PendingEffects,
    pub(crate) seat: Seat,
    pub(crate) hold: ReopenHold,
    pub(crate) lifecycle: Lifecycle,
    pub(crate) selected: SelectedAccessory,
    pub(crate) transport_states: HashMap<Address, bool>,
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
    pub(crate) air_channels: u8,
    pub(crate) beacon_air: BeaconAir,
    air_session: [u8; 16],
    session_fleet: Option<FleetId>,
    pub(crate) roster_dirty: bool,
    local_use: Option<UnixMs>,
    pub(crate) pod_peers: Vec<Address>,
    pub(crate) pod_peers_at: Option<UnixMs>,
    pub(crate) roster_probe: RosterProbe,
    pub(crate) apple_labels: HashMap<Address, String>,
    pub(crate) apple_labels_dirty: bool,
    pub(crate) bluetooth_config: crate::step::BluetoothConfig,
    next_write_seq: u64,
    pub(crate) pending_write: Option<PendingWrite>,
    admin_clear: Option<PendingKeyringCleanup>,
    legacy_v1_clear: Option<PendingKeyringCleanup>,
    peer_playback: HashMap<Address, PeerPlayback>,
    pub(crate) idle_claim: IdleClaim,
    pub(crate) activity_preference: ActivityPref,
    pub(crate) pod_state: Sharing,
    pub(crate) route_air: RouteAirState,
    pub(crate) panel_open_until: Option<MonoMs>,
    pub(crate) device_key: DeviceKeypair,
    admin_fail_until: Option<MonoMs>,
    roster_sync_sent: BTreeMap<Address, (MonoMs, u8)>,
    pub(crate) peer_current_epoch_seen: BTreeMap<Address, MonoMs>,
    stale_presence_seen: BTreeMap<Address, UnixMs>,
    local_revocations: Vec<crate::linux::keyring::StoredRevocation>,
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
    Active,
}

impl Daemon {
    pub fn new(local_name: impl Into<String>) -> Self {
        Self {
            local_name: local_name.into(),
            air_channels: 1,
            air_session: os::random_array().unwrap_or([0; 16]),
            ..Self::default()
        }
    }
    pub(crate) fn revocation_pending(&self) -> bool {
        matches!(self.pending_write, Some(PendingWrite::Revocation { .. }))
    }
    pub(crate) fn pending_revocation_entry(
        &self,
    ) -> Option<crate::linux::keyring::StoredRevocation> {
        match &self.pending_write {
            Some(PendingWrite::Revocation { entry, .. }) => Some(entry.clone()),
            _ => None,
        }
    }
    pub(crate) fn is_fleet_revoked(&self, fleet: &Fleet) -> bool {
        crate::linux::keyring::fleet_is_revoked(fleet, &self.device_key, &self.local_revocations)
    }
    pub fn restore_revocations(
        &mut self,
        revocations: Vec<crate::linux::keyring::StoredRevocation>,
    ) {
        for entry in revocations {
            crate::linux::keyring::upsert_revocation(&mut self.local_revocations, entry);
        }
    }
    pub(crate) fn expire_fleet(&mut self, now: MonoMs) {
        let expired = self.membership.expire_confirmations(now);
        if !expired.is_empty() {
            let names: Vec<String> = expired
                .iter()
                .map(|&addr| {
                    self.membership
                        .fleet()
                        .and_then(|f| f.members.iter().find(|m| m.address == addr))
                        .map_or_else(|| addr.display(), |m| m.label.clone())
                })
                .collect();
            eprintln!("fleetpodsd: fleet paused (peer confirmation expired: {})", names.join(", "));
            self.pause_fleet_keep_checks();
        }
        self.membership.expire_admin(now);
    }
    pub(crate) fn pause_fleet(&mut self) {
        self.fail_enrollment_on_pause();
        self.retire_fleet_traffic();
    }
    fn pause_fleet_keep_checks(&mut self) {
        self.fail_enrollment_on_pause();
        self.retire_fleet_operational_traffic();
    }
    fn fail_enrollment_on_pause(&mut self) {
        if self.enrollment.phase().active() {
            if let Some(cur) = &self.enrollment.current {
                self.enrollment.fail(
                    cur.id,
                    "Fleet confirmation expired. Bring the other laptops nearby and retry.",
                );
            }
        }
    }
    fn retire_fleet_operational_state(&mut self) {
        self.abort_routing();
        self.route_air.clear_tx();
        self.route_air.reply = None;
        self.peers.invalidate();
        self.pod_state.scope(None);
        self.selected.held_peers.clear();
        self.selected.held_reporter = None;
        self.session.handoff = session::HandoffGuard::None;
        self.presence_air = Default::default();
        self.beacon_air.last_snapshot = None;
        self.beacon_air.last_sent = None;
        self.beacon_air.had_nonempty_roster = false;
        self.beacon_air.setup_aired = None;
    }
    pub(crate) fn release_aux_air(&mut self, effects: &mut Vec<crate::step::Effect>) {
        if self.beacon_air.control_on_air || self.beacon_air.setup_on_control {
            self.beacon_air.control_on_air = false;
            self.beacon_air.setup_on_control = false;
            effects.push(crate::step::Effect::ReleaseControl);
        }
        if self.beacon_air.setup_on_air {
            self.beacon_air.setup_on_air = false;
            effects.push(crate::step::Effect::ReleaseSetup);
        }
        self.beacon_air.setup_aired = None;
    }
    pub(crate) fn release_all_air(&mut self, effects: &mut Vec<crate::step::Effect>) {
        self.release_aux_air(effects);
        self.beacon_air.on_air = false;
        self.beacon_air.interrupted_by_control = false;
        effects.push(crate::step::Effect::ReleaseAir);
    }
    fn retire_fleet_traffic(&mut self) {
        self.retire_fleet_operational_state();
        self.beacon_air.peer_challenges.clear();
        self.outbox.clear();
        let was_beacon = std::mem::take(&mut self.beacon_air.on_air);
        self.beacon_air.interrupted_by_control = false;
        let mut aux = Vec::new();
        self.release_aux_air(&mut aux);
        if self.outbound.retire_all() || was_beacon {
            self.effects.queued.push(crate::step::Effect::ReleaseAir);
        }
        self.effects.queued.extend(aux);
    }
    fn retire_fleet_operational_traffic(&mut self) {
        self.retire_fleet_operational_state();
        self.outbox.clear();
        let mut aux = Vec::new();
        self.release_aux_air(&mut aux);
        let was_control = !aux.is_empty();
        self.effects.queued.extend(aux);
        if self.outbound.retire_all() && !was_control && !self.beacon_air.on_air {
            self.effects.queued.push(crate::step::Effect::ReleaseAir);
        }
    }
    pub(crate) fn active_fleet(&self) -> Option<&Fleet> {
        if self.revocation_pending() {
            return None;
        }
        self.membership.active_fleet()
    }
    pub(crate) fn fleet_active(&self) -> bool {
        self.active_fleet().is_some()
    }
    pub(crate) fn active_admin(&self) -> Option<&UnlockedAdmin> {
        if self.revocation_pending() {
            return None;
        }
        self.membership.admin()
    }
    pub(crate) fn admin_persisted(&self) -> bool {
        self.active_admin().is_some_and(|a| a.persisted)
    }
    pub(crate) fn fleet_keys(&self) -> Option<FleetKeys> {
        self.active_fleet().map(|f| FleetKeys { id: f.id.bytes(), key: *f.key.as_bytes() })
    }
    pub(crate) fn revalidation_keys(&self) -> Option<FleetKeys> {
        if self.membership.is_unavailable() || self.revocation_pending() {
            return None;
        }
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
            self.selected.transport_active =
                address.and_then(|a| self.transport_states.get(&a).copied()).unwrap_or(false);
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
            let disconnecting = self.connection.stage() != Stage::Idle;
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
        self.route_air.reply = None;
        self.route_air.observed_handover = None;
        self.outbound.route = None;
    }
    pub(crate) fn queue_control(&mut self, bytes: Vec<u8>) {
        self.effects.control_out.push((self.connection.generation, bytes));
    }
    pub(crate) fn pod_peers_known(&self) -> bool {
        self.pod_peers_at.is_some()
    }
    pub(crate) fn is_fleet_peer(&self, address: Address) -> bool {
        Some(address) != self.local_address
            && self.fleet_active()
            && self.membership.contains(address)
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
        self.mic_capture = None;
        self.mic_path.delivering.store(false, Ordering::Relaxed);
        self.audio.reset_accessory();
        self.output_health.forget_server();
    }
    pub fn set_device_key(&mut self, key: DeviceKeypair) {
        if self.device_key.public() != key.public() {
            self.pause_fleet();
            self.device_key = key;
            self.membership.identify_local(self.local_address, self.device_key.public());
        } else {
            self.device_key = key;
        }
    }
    pub fn set_admin_session(&mut self, session: Option<AdminSession>, persisted: bool) {
        match session {
            Some(session) => {
                let _ =
                    self.membership.unlock_admin(UnlockedAdmin::new(session, persisted, MonoMs(0)));
            }
            None => self.membership.lock_admin(),
        }
    }
    pub fn admin_unlocked(&self) -> bool {
        self.active_admin().is_some()
    }
    pub fn set_local_address(&mut self, address: Option<Address>) {
        if self.local_address != address {
            self.pause_fleet();
        }
        self.local_address = address;
        // BlueZ may report the controller after the saved roster is loaded.
        self.membership.identify_local(address, self.device_key.public());
        if let Some(source) = address {
            self.outbound.note_source(source, os::random_array);
        }
    }
    pub fn set_air_channels(&mut self, channels: u8) {
        self.air_channels = channels.max(1);
    }
    pub(crate) fn next_write_id(&mut self) -> crate::step::WriteId {
        self.next_write_seq = self.next_write_seq.wrapping_add(1).max(1);
        crate::step::WriteId(self.next_write_seq)
    }
    pub(crate) fn queue_keyring_write(&mut self, pending: PendingWrite) {
        if self.pending_write.is_some() {
            return;
        }
        let (id, fleet, admin) = match &pending {
            PendingWrite::Enrollment { id, fleet, admin, .. } => (
                *id,
                fleet.clone(),
                admin.as_ref().filter(|a| a.persisted).map(|a| a.session.clone()),
            ),
            PendingWrite::RosterSync { id, fleet, .. } => (*id, fleet.clone(), None),
            PendingWrite::Revocation { .. } => return,
        };
        self.pending_write = Some(pending);
        self.effects.queued.push(crate::step::Effect::WriteKeyring {
            id,
            fleet: Box::new(fleet),
            admin: admin.map(Box::new),
        });
    }
    fn schedule_cleanup(
        slot: &mut Option<PendingKeyringCleanup>,
        next_write_seq: &mut u64,
        queued: &mut Vec<crate::step::Effect>,
        make_effect: fn(crate::step::WriteId) -> crate::step::Effect,
    ) {
        if slot.is_some() {
            return;
        }
        let mut retry = crate::retry::Task::new(REVOCATION_PERSIST_POLICY);
        let mut requests = crate::retry::Requests::default();
        let Some(req_id) = retry.launch(&mut requests, Generation(0), MonoMs(0)) else {
            return;
        };
        *next_write_seq = next_write_seq.wrapping_add(1).max(1);
        let id = crate::step::WriteId(*next_write_seq);
        *slot = Some(PendingKeyringCleanup { retry, requests, in_flight: Some((id, req_id)) });
        queued.push(make_effect(id));
    }
    fn finish_cleanup(
        slot: &mut Option<PendingKeyringCleanup>,
        id: crate::step::WriteId,
        ok: bool,
        now: MonoMs,
        label: &str,
    ) {
        let Some(pending) = slot.as_mut() else { return };
        let Some((cur_id, req_id)) = pending.in_flight else { return };
        if cur_id != id {
            return;
        }
        pending.in_flight = None;
        if ok {
            *slot = None;
        } else {
            pending.retry.reply(req_id, false, now);
            eprintln!("fleetpodsd: could not clear {label}; will retry");
        }
    }
    fn retry_cleanup(
        slot: &mut Option<PendingKeyringCleanup>,
        next_write_seq: &mut u64,
        queued: &mut Vec<crate::step::Effect>,
        now: MonoMs,
        make_effect: fn(crate::step::WriteId) -> crate::step::Effect,
    ) {
        let next_id = next_write_seq.wrapping_add(1).max(1);
        let Some(pending) = slot.as_mut() else { return };
        if pending.in_flight.is_some() {
            return;
        }
        let Some(req_id) = pending.retry.launch(&mut pending.requests, Generation(0), now) else {
            return;
        };
        *next_write_seq = next_id;
        let id = crate::step::WriteId(next_id);
        pending.in_flight = Some((id, req_id));
        queued.push(make_effect(id));
    }
    pub(crate) fn schedule_admin_clear(&mut self) {
        Self::schedule_cleanup(
            &mut self.admin_clear,
            &mut self.next_write_seq,
            &mut self.effects.queued,
            |id| crate::step::Effect::ClearAdminKey { id },
        );
    }
    pub(crate) fn finish_admin_clear(&mut self, id: crate::step::WriteId, ok: bool, now: MonoMs) {
        Self::finish_cleanup(&mut self.admin_clear, id, ok, now, "stale fleet admin key");
    }
    pub(crate) fn retry_pending_admin_clear(&mut self, now: MonoMs) {
        Self::retry_cleanup(
            &mut self.admin_clear,
            &mut self.next_write_seq,
            &mut self.effects.queued,
            now,
            |id| crate::step::Effect::ClearAdminKey { id },
        );
    }
    pub(crate) fn schedule_legacy_v1_clear(&mut self) {
        Self::schedule_cleanup(
            &mut self.legacy_v1_clear,
            &mut self.next_write_seq,
            &mut self.effects.queued,
            |id| crate::step::Effect::ClearLegacyV1 { id },
        );
    }
    pub(crate) fn finish_legacy_v1_clear(
        &mut self,
        id: crate::step::WriteId,
        ok: bool,
        now: MonoMs,
    ) {
        Self::finish_cleanup(&mut self.legacy_v1_clear, id, ok, now, "legacy fleet-v1 item");
    }
    pub(crate) fn retry_pending_legacy_v1_clear(&mut self, now: MonoMs) {
        Self::retry_cleanup(
            &mut self.legacy_v1_clear,
            &mut self.next_write_seq,
            &mut self.effects.queued,
            now,
            |id| crate::step::Effect::ClearLegacyV1 { id },
        );
    }
    fn apply_fleet(&mut self, fleet: Fleet) -> Result<(), Reject> {
        self.apply_fleet_with_admin(fleet, None)
    }
    fn apply_fleet_with_admin(
        &mut self,
        fleet: Fleet,
        replacement_admin: Option<UnlockedAdmin>,
    ) -> Result<(), Reject> {
        if self.revocation_pending() || self.is_fleet_revoked(&fleet) {
            return Err(Reject::StaleEpoch);
        }
        let old_hash = self.membership.fleet().map(Fleet::envelope_hash);
        let old_key = self.membership.fleet().map(|f| f.key.clone());
        let old_addresses: Vec<Address> = self
            .membership
            .fleet()
            .map(|f| f.members.iter().map(|m| m.address).collect())
            .unwrap_or_default();
        let addresses: Vec<Address> = fleet.members.iter().map(|m| m.address).collect();
        let roster_changed = old_hash != Some(fleet.envelope_hash());
        let key_changed = old_key.as_ref() != Some(&fleet.key);
        let clear_admin = self.membership.apply(fleet, replacement_admin)?;
        self.membership.identify_local(self.local_address, self.device_key.public());
        if roster_changed || key_changed {
            if old_hash.is_some() {
                self.retire_fleet_traffic();
            }
            self.beacon_air.peer_challenges.clear();
            self.beacon_air.last_snapshot = None;
            self.beacon_air.last_sent = None;
            self.peer_current_epoch_seen.clear();
            self.roster_sync_sent.clear();
        }
        if clear_admin {
            self.schedule_admin_clear();
        }
        for address in old_addresses {
            if Some(address) != self.local_address && !addresses.contains(&address) {
                self.forget_removed_peer(address);
            }
        }
        for address in addresses {
            self.discovery.clear_unjoined(address);
            self.apple_labels_dirty |= self.apple_labels.remove(&address).is_some();
        }
        Ok(())
    }
    pub(crate) fn finish_keyring_write(
        &mut self,
        id: crate::step::WriteId,
        ok: bool,
        admin_persisted: bool,
        legacy_v1_clear_needed: bool,
        now: MonoMs,
    ) {
        if self.revocation_pending()
            || self.pending_write.as_ref().and_then(PendingWrite::write_id) != Some(id)
        {
            return;
        }
        let Some(pending) = self.pending_write.take() else { return };
        if ok && legacy_v1_clear_needed {
            self.schedule_legacy_v1_clear();
        }
        match pending {
            PendingWrite::Enrollment { invitation, fleet, admin, .. } => {
                if !ok {
                    let _ = self.enrollment.fail(invitation, "keyring write failed");
                    return;
                }
                let replacement = admin
                    .map(|a| UnlockedAdmin::new(a.session, a.persisted && admin_persisted, now));
                let envelope = fleet.raw_envelope.clone();
                if let Err(reject) = self.apply_fleet_with_admin(fleet, replacement) {
                    self.reject_enrollment(invitation, reject);
                    return;
                }
                if let Some((to, initiator, confirm)) = self.enrollment.note_persisted(invitation) {
                    if initiator {
                        if let Some(confirm) = confirm {
                            self.send(to, Letter::Grant { id: invitation, confirm, envelope });
                        }
                    } else {
                        self.send(to, Letter::Saved { id: invitation });
                    }
                }
            }
            PendingWrite::RosterSync { fleet, from, ack, .. } => {
                if ok && self.apply_fleet(fleet).is_ok() {
                    self.send(from, Letter::RosterAck(ack));
                }
            }
            PendingWrite::Revocation { .. } => {}
        }
    }
    pub(crate) fn finish_revocation(&mut self, id: crate::step::WriteId, ok: bool, now: MonoMs) {
        let Some(PendingWrite::Revocation { entry, retry, in_flight, .. }) =
            &mut self.pending_write
        else {
            return;
        };
        let Some((cur_id, req_id, persisted_epoch)) = *in_flight else {
            return;
        };
        if cur_id != id {
            return;
        }
        *in_flight = None;
        if !ok {
            retry.reply(req_id, false, now);
            eprintln!(
                "fleetpodsd: could not persist fleet revocation at epoch {}; keeping fleet suspended and retrying",
                entry.notice.epoch
            );
            return;
        }
        if entry.notice.epoch > persisted_epoch {
            retry.reset();
            self.retry_pending_revocation(now);
            return;
        }
        let Some(PendingWrite::Revocation { entry, .. }) = self.pending_write.take() else {
            return;
        };
        let epoch = entry.notice.epoch;
        crate::linux::keyring::upsert_revocation(&mut self.local_revocations, entry);
        self.clear_local_fleet_state();
        eprintln!("fleetpodsd: removed from fleet by admin at epoch {epoch}; cleared local fleet");
    }
    pub(crate) fn retry_pending_revocation(&mut self, now: MonoMs) {
        let next_id = self.next_write_seq.wrapping_add(1).max(1);
        let Some(PendingWrite::Revocation { entry, retry, requests, in_flight }) =
            &mut self.pending_write
        else {
            return;
        };
        if in_flight.is_some() {
            return;
        }
        let Some(req_id) = retry.launch(requests, Generation(0), now) else {
            return;
        };
        self.next_write_seq = next_id;
        let id = crate::step::WriteId(next_id);
        *in_flight = Some((id, req_id, entry.notice.epoch));
        let entry = entry.clone();
        self.effects
            .queued
            .push(crate::step::Effect::PersistRevocation { id, entry: Box::new(entry) });
    }
    fn roster_channel(&self, peer: Address) -> Option<RosterChannel<'_>> {
        if self.membership.is_unavailable() || self.pending_write.is_some() {
            return None;
        }
        RosterChannel::new(self.membership.fleet()?, &self.device_key, self.local_address?, peer)
    }
    fn sign_sealed_roster_ack(
        &self,
        fleet_id: FleetId,
        fleet_key: &[u8; 32],
        epoch: u32,
        envelope_hash: &[u8; 32],
        target: Address,
        target_pk: [u8; 32],
    ) -> Option<SealedRosterAck> {
        let local = self.local_address?;
        let dh = self.device_key.diffie_hellman(target_pk)?;
        let proof =
            RosterAckProof::sign(fleet_id, fleet_key, epoch, envelope_hash, local, target, &dh);
        let keys = FleetKeys { id: fleet_id.bytes(), key: *fleet_key };
        proof.seal_wire(&keys)
    }
    pub(crate) fn apply_roster_sync(
        &mut self,
        from: Address,
        raw_envelope: SealedEnvelope,
        now: Clock,
    ) -> bool {
        if self.membership.is_unavailable()
            || self.enrollment.phase().active()
            || self.pending_write.is_some()
        {
            return false;
        }
        let Some(local) = self.local_address else { return false };
        if from == local {
            return false;
        }
        let Some(current) = self.membership.fleet() else { return false };
        let Ok(opened) = open_envelope(raw_envelope.as_bytes(), &self.device_key) else {
            return false;
        };
        let local_pk = self.device_key.public();
        if !opened.body.members.iter().any(|m| m.x25519_pk == local_pk && m.address == local) {
            return false;
        }
        // Only accept RosterSync attributed to a member present in the incoming signed roster
        // (never a just-removed peer) so RosterAck cannot be redirected away from the admin.
        let Some(sender_pk) =
            opened.body.members.iter().find(|m| m.address == from).map(|m| m.x25519_pk)
        else {
            return false;
        };
        if opened.hash == current.envelope_hash() {
            // Re-acknowledge if a previous ACK was lost, rate-limited by roster_sync_due,
            // but only after this host has confirmed its own membership on startup.
            if self.fleet_active() && self.roster_sync_due(from, now.mono) {
                if let Some(ack) = self.sign_sealed_roster_ack(
                    current.id,
                    current.key.as_bytes(),
                    current.epoch,
                    &current.envelope_hash(),
                    from,
                    sender_pk,
                ) {
                    self.note_roster_sync_sent(from, now.mono);
                    self.send(from, Letter::RosterAck(ack));
                }
            }
            return true;
        }
        if self.membership.needs_revalidation() && opened.body.epoch <= current.epoch {
            return false;
        }
        let Some(ack) = self.sign_sealed_roster_ack(
            opened.body.fleet_id,
            opened.fleet_key.as_bytes(),
            opened.body.epoch,
            &opened.hash,
            from,
            sender_pk,
        ) else {
            return false;
        };
        let candidate = Fleet::from_opened(opened, VecDeque::new());
        let Ok(updated) = self.membership.prepare(candidate) else { return false };
        if self.is_fleet_revoked(&updated) {
            return false;
        }
        let id = self.next_write_id();
        self.queue_keyring_write(PendingWrite::RosterSync { id, fleet: updated, from, ack });
        true
    }
    pub(crate) fn on_roster_ack(
        &mut self,
        from: Address,
        sealed: SealedRosterAck,
        now: Clock,
    ) -> bool {
        if !self.fleet_active() {
            return false;
        }
        let Some(local) = self.local_address else { return false };
        let Some(fleet) = self.membership.fleet() else { return false };
        let Some(sender_pk) = fleet.members.iter().find(|m| m.address == from).map(|m| m.x25519_pk)
        else {
            return false;
        };
        let keys = FleetKeys { id: fleet.id.bytes(), key: *fleet.key.as_bytes() };
        let Some(ack) = sealed.open(&keys) else { return false };
        let Some(dh) = self.device_key.diffie_hellman(sender_pk) else { return false };
        if ack.verify(
            fleet.id,
            fleet.key.as_bytes(),
            fleet.epoch,
            &fleet.envelope_hash(),
            from,
            local,
            &dh,
        ) {
            self.peer_current_epoch_seen.insert(from, now.mono);
            self.roster_sync_sent.remove(&from);
            if !self.enrollment.phase().active() {
                self.outbound.stop_repeat_for(from, RepeatKind::RosterSync);
            }
            return true;
        }
        false
    }
    pub(crate) fn other_members_at_current_epoch(&self, exclude: Option<Address>) -> bool {
        let Some(fleet) = self.membership.fleet() else { return false };
        fleet
            .members
            .iter()
            .filter(|m| Some(m.address) != self.local_address && Some(m.address) != exclude)
            .all(|m| self.peer_current_epoch_seen.contains_key(&m.address))
    }
    fn roster_sync_due(&self, peer: Address, now: MonoMs) -> bool {
        const BACKOFF_MS: [u64; 4] = [7_000, 12_000, 20_000, 60_000];
        self.roster_sync_sent.get(&peer).is_none_or(|&(at, attempts)| {
            let wait = BACKOFF_MS[usize::from(attempts.min(3))];
            now.saturating_since(at) >= wait
        })
    }
    fn note_roster_sync_sent(&mut self, peer: Address, now: MonoMs) {
        let attempts =
            self.roster_sync_sent.get(&peer).map_or(0, |&(_, n)| n.saturating_add(1).min(3));
        self.roster_sync_sent.insert(peer, (now, attempts));
    }
    pub(crate) fn queue_roster_sync_others(&mut self, exclude: Address, now: Clock) {
        if self.enrollment.phase().active() {
            return;
        }
        let Some(fleet) = self.membership.fleet() else { return };
        let envelope = fleet.raw_envelope.clone();
        let targets: Vec<Address> = fleet
            .members
            .iter()
            .map(|m| m.address)
            .filter(|&a| Some(a) != self.local_address && a != exclude)
            .collect();
        for peer in targets {
            self.roster_sync_sent.insert(peer, (now.mono, 0));
            self.send(peer, Letter::RosterSync { envelope: envelope.clone() });
        }
    }
    pub(crate) fn apply_revoked(&mut self, sealed: SealedRevocation, now: MonoMs) -> bool {
        if self.membership.is_unavailable() {
            return false;
        }
        let Some(local) = self.local_address else { return false };
        let Some(fleet) = self.membership.fleet() else { return false };
        let Some(notice) = sealed.open(&self.device_key) else { return false };
        if !notice.verify(fleet.id, fleet.epoch, fleet.admin_pk, local, self.device_key.public()) {
            return false;
        }
        if let Some(PendingWrite::Revocation { entry, retry, in_flight, .. }) =
            &mut self.pending_write
        {
            if notice.epoch > entry.notice.epoch {
                entry.notice = notice;
                crate::linux::keyring::upsert_revocation(
                    &mut self.local_revocations,
                    entry.clone(),
                );
                if in_flight.is_none() {
                    retry.reset();
                }
                return true;
            }
            return false;
        }
        let epoch = notice.epoch;
        let entry = crate::linux::keyring::StoredRevocation {
            fleet_id: fleet.id,
            device_pk: self.device_key.public(),
            address: local,
            notice,
        };
        let mut retry = crate::retry::Task::new(REVOCATION_PERSIST_POLICY);
        let mut requests = crate::retry::Requests::default();
        let Some(req_id) = retry.launch(&mut requests, Generation(0), now) else {
            return false;
        };
        let id = self.next_write_id();
        crate::linux::keyring::upsert_revocation(&mut self.local_revocations, entry.clone());
        self.pending_write = Some(PendingWrite::Revocation {
            entry: entry.clone(),
            retry,
            requests,
            in_flight: Some((id, req_id, epoch)),
        });
        self.membership.reset_confirmations();
        self.membership.lock_session_admin();
        self.enrollment = Default::default();
        self.retire_fleet_traffic();
        self.effects
            .queued
            .push(crate::step::Effect::PersistRevocation { id, entry: Box::new(entry) });
        true
    }
    pub(crate) fn check_stale_epoch_presence(&mut self, bytes: &[u8], now: Clock) -> bool {
        if self.membership.is_unavailable()
            || self.revocation_pending()
            || bytes.first() != Some(&beacon::VERSION)
        {
            return false;
        }
        let Some(fleet) = self.membership.fleet() else { return false };
        if fleet.old_keys.is_empty() {
            return false;
        }
        let fleet_id = fleet.id.bytes();
        let matched = fleet.old_keys.iter().find_map(|old_key| {
            let keys = FleetKeys { id: fleet_id, key: *old_key.as_bytes() };
            FleetBeacon::decode(bytes, &keys, self.local_address, now.unix)
                .map(|b| (b.reporter, b.sent))
        });
        let Some((peer, sent)) = matched else { return false };
        let revoked = fleet.revoked_proofs.get(&peer);
        if revoked.is_none() && !self.membership.contains(peer) {
            return false;
        }
        if self.stale_presence_seen.get(&peer).is_some_and(|&prev| sent <= prev) {
            return true;
        }
        self.stale_presence_seen.insert(peer, sent);
        if self.enrollment.phase().active() || !self.roster_sync_due(peer, now.mono) {
            return true;
        }

        let reply = if let Some(notice) = revoked {
            Letter::Revoked(notice.clone())
        } else {
            // A missed rotation can leave two restarting peers on different epochs.
            // Relay only the already signed, sealed roster. Neither sending it nor
            // receiving its ACK grants this host membership.
            if self.peer_current_epoch_seen.contains_key(&peer)
                || self.roster_channel(peer).is_none()
            {
                return true;
            }
            Letter::RosterSync { envelope: fleet.raw_envelope.clone() }
        };
        self.note_roster_sync_sent(peer, now.mono);
        self.send(peer, reply);
        true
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
                    if self.session.desk.observe(idle, t) && !idle {
                        self.promote_idle_remote_play(now);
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
    pub(crate) fn accepts_legacy_upgrade(&self, peer: Address) -> bool {
        !self.membership.is_unavailable()
            && self.pending_write.is_none()
            && self.membership.legacy_v1().is_some_and(|l| l.has_member(peer))
    }
    pub(crate) fn verify_upgrade_hello(
        &self,
        from: Address,
        id: InvitationId,
        name: &str,
        sent: UnixMs,
        mac: &[u8; 16],
        now: Clock,
    ) -> Option<zeroize::Zeroizing<[u8; 32]>> {
        if !self.accepts_legacy_upgrade(from) || !fresh_within(sent, now.unix, 5_000, 30_000, true)
        {
            return None;
        }
        let local = self.local_address?;
        let secret = self.membership.legacy_v1()?.upgrade_secret();
        verify_upgrade_hello_mac(&secret, id, from, local, name, sent, mac).then_some(secret)
    }
    pub(crate) fn accepts_unsolicited_invite(&self, now: MonoMs) -> bool {
        !self.membership.is_unavailable()
            && self.pending_write.is_none()
            && !self.membership.needs_revalidation()
            && (self.membership.fleet().is_none() || self.panel_open(now))
    }
    pub(crate) fn accepts_join_request(&self, now: MonoMs) -> bool {
        !self.membership.is_unavailable()
            && self.pending_write.is_none()
            && self.fleet_active()
            && self.panel_open(now)
            && !self.enrollment.phase().active()
    }
    pub(crate) fn offer_presence(&mut self, now: Clock) {
        let Some(address) = self.local_address else {
            self.outbound.presence = None;
            return;
        };
        if self.membership.is_unavailable() || self.revocation_pending() {
            self.outbound.presence = None;
            self.presence_air = Default::default();
            return;
        }
        let mark = PresenceMark { address, name: self.local_name.clone() };
        if !self.presence_air.due(&mark, now.mono, presence::REFRESH_MS) {
            return;
        }
        self.outbound.presence =
            presence::advertise_setup(address, &self.local_name, now.unix, Some(false));
    }
    fn routing_session(&mut self, fleet: Option<FleetId>) -> [u8; 16] {
        if self.session_fleet != fleet {
            self.session_fleet = fleet;
            self.air_session = os::random_array().unwrap_or([0; 16]);
        }
        self.air_session
    }
    fn build_roster_section(&mut self, reporter: Address, now: Clock) -> Option<RosterSection> {
        let accessory = self.config.accessory?;
        let peers = if self.selected.pod_list_seen || self.pod_peers_known() {
            self.pod_broadcast(now)
        } else {
            self.seated_members()
        };
        let peers = if peers.contains(&reporter) { peers } else { Vec::new() };
        if peers.is_empty() && !self.beacon_air.had_nonempty_roster {
            return None;
        }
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
        Some(RosterSection { accessory, peers, audio_source, last_use, flag })
    }
    pub(crate) fn build_due_beacon(&mut self, now: Clock, force: bool) -> Option<Vec<u8>> {
        let (Some(reporter), Some(keys)) = (self.local_address, self.revalidation_keys()) else {
            return None;
        };
        let fleet_id = FleetId::new(keys.id);
        let session = self.routing_session(Some(fleet_id));
        if session == [0; 16] || now.unix.0 == 0 {
            return None;
        }
        let active = self.fleet_active();
        let scope = self.active_fleet().zip(self.config.accessory).map(|(f, a)| (f.id.bytes(), a));
        self.pod_state.scope(scope);

        let (roster, activity, pod_state) = if active {
            let roster = self.build_roster_section(reporter, now);
            let activity = self.preferred_connector().map(|r| ActivitySection {
                accessory: r.accessory,
                owner: r.owner,
                at: r.at,
            });
            let pod_state = if !self.membership.is_unavailable()
                && self.ready()
                && self.roster_audio(now).0 == Some(reporter)
            {
                self.config.accessory.and_then(|accessory| {
                    let state = pod_state::State::capture(&self.accessory, now);
                    (state != pod_state::State::default())
                        .then_some(PodStateSection { accessory, state })
                })
            } else {
                None
            };
            (roster, activity, pod_state)
        } else {
            (None, None, None)
        };

        let fleet = self.membership.fleet()?;
        let has_challenge = fleet.members.len() >= 2;
        self.beacon_air.peer_challenges.retain(|peer, pc| {
            now.mono.saturating_since(pc.seen_at) < CONFIRMATION_LEASE_MS
                && fleet.members.iter().any(|m| m.address == *peer)
        });
        let mut unacked: Vec<ProofEntry> = self
            .beacon_air
            .peer_challenges
            .iter()
            .filter(|(_, pc)| !pc.acked)
            .filter_map(|(&peer, pc)| {
                Some(ProofEntry {
                    target_idx: fleet.member_index(peer)?,
                    challenge_id: pc.challenge_id,
                    tag: pc.proof,
                })
            })
            .collect();
        unacked.sort_by_key(|p| p.target_idx);
        let max_fit = beacon::max_proofs_for(
            roster.is_some(),
            activity.is_some(),
            pod_state.is_some(),
            has_challenge,
        );
        let overflow = unacked.len() > max_fit && max_fit > 0;
        let proofs: Vec<ProofEntry> = if unacked.len() <= max_fit {
            unacked
        } else if max_fit == 0 {
            Vec::new()
        } else {
            let start = self.beacon_air.proof_cursor % unacked.len();
            (0..max_fit).map(|i| unacked[(start + i) % unacked.len()]).collect()
        };

        let roster_mark =
            roster.as_ref().map(|r| (r.accessory, r.peers.clone(), r.audio_source, r.flag));
        let pod_mark = pod_state.map(|p| (p.accessory, p.state));
        let unacked_ids: Vec<(u8, u8)> =
            proofs.iter().map(|p| (p.target_idx, p.challenge_id)).collect();
        let current_challenge_id = self.membership.current_broadcast_challenge().map(|c| c.id);

        let heartbeat_ms =
            if pod_state.is_some() || roster.as_ref().is_some_and(|r| !r.peers.is_empty()) {
                BEACON_ACTIVE_HEARTBEAT_MS
            } else {
                BEACON_IDLE_HEARTBEAT_MS
            };
        let heartbeat_due = self
            .beacon_air
            .last_sent
            .is_none_or(|at| now.mono.saturating_since(at) >= heartbeat_ms);
        let overflow_due = overflow
            && self
                .beacon_air
                .last_sent
                .is_none_or(|at| now.mono.saturating_since(at) >= BEACON_OVERFLOW_RETRY_MS);

        let (core_changed, pod_changed, new_unacked_proof) = match &self.beacon_air.last_snapshot {
            None => (true, pod_mark.is_some(), !unacked_ids.is_empty()),
            Some(prev) => {
                let core = prev.fleet != fleet_id
                    || prev.active != active
                    || prev.session != session
                    || prev.roster_mark != roster_mark
                    || prev.activity != activity
                    || prev.challenge_id != current_challenge_id;
                let pod = match (prev.pod_state, pod_mark) {
                    (None, None) => false,
                    (Some((a1, s1)), Some((a2, s2))) => a1 != a2 || !s1.same_values(&s2),
                    _ => true,
                };
                let new_proof = unacked_ids.iter().any(|id| !prev.unacked_proofs.contains(id));
                (core, pod, new_proof)
            }
        };
        let pod_change_due = pod_changed
            && self
                .beacon_air
                .last_pod_state_change
                .is_none_or(|at| now.mono.saturating_since(at) >= pod_state::CHANGE_MS);
        let proof_due = new_unacked_proof
            && (!active
                || self
                    .beacon_air
                    .last_sent
                    .is_none_or(|at| now.mono.saturating_since(at) >= BEACON_PROOF_COALESCE_MS));
        let piggyback =
            force || core_changed || pod_change_due || proof_due || heartbeat_due || overflow_due;
        let challenge_due =
            has_challenge && self.membership.broadcast_challenge_due(now.mono, piggyback);

        if !(piggyback || challenge_due) {
            return None;
        }

        let challenge = if has_challenge {
            self.membership.ensure_broadcast_challenge(now.mono, piggyback).map(|(c, _)| {
                ChallengeSection { id: c.id, nonce: c.nonce, confirmed_mask: c.confirmed }
            })
        } else {
            None
        };

        self.beacon_air.seq = self.beacon_air.seq.saturating_add(1);
        let packet = FleetBeacon {
            sent: now.unix,
            reporter,
            session,
            seq: self.beacon_air.seq,
            roster: roster.clone(),
            activity,
            pod_state,
            challenge,
            proofs,
        };
        let frame = packet.encode(&keys)?;

        if overflow {
            self.beacon_air.proof_cursor = self.beacon_air.proof_cursor.wrapping_add(max_fit);
        }
        if pod_changed {
            self.beacon_air.last_pod_state_change = Some(now.mono);
        }
        self.beacon_air.had_nonempty_roster = roster.as_ref().is_some_and(|r| !r.peers.is_empty());
        self.beacon_air.last_sent = Some(now.mono);
        self.beacon_air.last_snapshot = Some(BeaconSnapshot {
            fleet: fleet_id,
            active,
            session,
            roster_mark,
            activity,
            pod_state: pod_mark,
            challenge_id: challenge.map(|c| c.id),
            unacked_proofs: unacked_ids,
        });
        Some(frame)
    }
    fn due_setup_frame(&mut self, now: Clock, active_slot: bool) -> Option<Vec<u8>> {
        let refresh = self
            .beacon_air
            .setup_aired
            .is_none_or(|at| now.mono.saturating_since(at) >= SETUP_REFRESH_MS);
        if active_slot && !refresh {
            return None;
        }
        let frame =
            presence::advertise_setup(self.local_address?, &self.local_name, now.unix, Some(true))?;
        self.beacon_air.setup_aired = Some(now.mono);
        Some(frame)
    }
    pub(crate) fn collect_enrolled_air(
        &mut self,
        now: Clock,
        effects: &mut Vec<crate::step::Effect>,
    ) {
        use crate::fleet::radio::Duty;
        use crate::step::Effect;

        self.outbound.presence = None;
        self.queue_outgoing_route(now);

        let want_setup = self.fleet_active()
            && self.panel_open(now.mono)
            && !self.enrollment.phase().active()
            && self.outbound.route.is_none();

        if self.air_channels >= 2 {
            if let Some(bytes) = self.build_due_beacon(now, !self.beacon_air.on_air) {
                self.beacon_air.on_air = true;
                effects.push(Effect::Advertise(bytes));
            }
            match self.outbound.due_control(now.mono) {
                Duty::Publish(item) => {
                    self.beacon_air.control_on_air = true;
                    self.beacon_air.setup_on_control = false;
                    effects.push(Effect::AdvertiseControl(item.into_bytes()));
                }
                Duty::Release if std::mem::take(&mut self.beacon_air.control_on_air) => {
                    effects.push(Effect::ReleaseControl);
                }
                Duty::Release | Duty::Hold => {}
            }
            if self.air_channels >= 3 {
                if want_setup {
                    if let Some(frame) = self.due_setup_frame(now, self.beacon_air.setup_on_air) {
                        self.beacon_air.setup_on_air = true;
                        effects.push(Effect::AdvertiseSetup(frame));
                    }
                } else if std::mem::take(&mut self.beacon_air.setup_on_air) {
                    self.beacon_air.setup_aired = None;
                    effects.push(Effect::ReleaseSetup);
                }
            } else {
                if std::mem::take(&mut self.beacon_air.setup_on_air) {
                    effects.push(Effect::ReleaseSetup);
                }
                if !self.outbound.has_control_work() && !self.beacon_air.control_on_air {
                    if want_setup {
                        if let Some(frame) =
                            self.due_setup_frame(now, self.beacon_air.setup_on_control)
                        {
                            self.beacon_air.setup_on_control = true;
                            effects.push(Effect::AdvertiseControl(frame));
                        }
                    } else if std::mem::take(&mut self.beacon_air.setup_on_control) {
                        self.beacon_air.setup_aired = None;
                        effects.push(Effect::ReleaseControl);
                    }
                }
            }
        } else {
            self.release_aux_air(effects);
            if self.outbound.has_control_work() {
                let slot = self.beacon_air.single_slot_counter;
                self.beacon_air.single_slot_counter = slot.wrapping_add(1);
                if slot.is_multiple_of(4)
                    && self
                        .beacon_air
                        .last_sent
                        .is_none_or(|at| now.mono.saturating_since(at) >= 2_000)
                {
                    if let Some(bytes) = self.build_due_beacon(now, false) {
                        self.beacon_air.on_air = true;
                        self.beacon_air.interrupted_by_control = false;
                        effects.push(Effect::Advertise(bytes));
                        return;
                    }
                }
                match self.outbound.due_control(now.mono) {
                    Duty::Publish(item) => {
                        self.beacon_air.interrupted_by_control = true;
                        effects.push(Effect::Advertise(item.into_bytes()));
                    }
                    Duty::Release => {
                        self.beacon_air.interrupted_by_control = true;
                        if let Some(bytes) = self.build_due_beacon(now, true) {
                            self.beacon_air.on_air = true;
                            self.beacon_air.interrupted_by_control = false;
                            effects.push(Effect::Advertise(bytes));
                        }
                    }
                    Duty::Hold => {}
                }
            } else if want_setup
                && self
                    .beacon_air
                    .setup_aired
                    .is_none_or(|at| now.mono.saturating_since(at) >= SETUP_REFRESH_MS)
            {
                if let Some(frame) = self.due_setup_frame(now, false) {
                    self.beacon_air.interrupted_by_control = true;
                    effects.push(Effect::Advertise(frame));
                }
            } else {
                let restore = self.beacon_air.interrupted_by_control
                    && self
                        .beacon_air
                        .setup_aired
                        .is_none_or(|at| now.mono.saturating_since(at) >= 500);
                if let Some(bytes) = self.build_due_beacon(now, restore || !self.beacon_air.on_air)
                {
                    self.beacon_air.on_air = true;
                    self.beacon_air.interrupted_by_control = false;
                    effects.push(Effect::Advertise(bytes));
                }
            }
        }
    }
    pub(crate) fn hear_beacon(&mut self, bytes: &[u8], now: Clock) -> bool {
        let (Some(keys), Some(local)) = (self.revalidation_keys(), self.local_address) else {
            return false;
        };
        let Some(b) = FleetBeacon::decode(bytes, &keys, Some(local), now.unix) else {
            return false;
        };
        let (reporter_label, local_idx) = {
            let Some(fleet) = self.membership.fleet() else { return false };
            let Some(member) = fleet.members.iter().find(|m| m.address == b.reporter) else {
                return false;
            };
            (member.label.clone(), fleet.member_index(local))
        };

        if let Some(&(old_session, old_seq, old_sent)) = self.beacon_air.seen.get(&b.reporter) {
            let stale = b.sent < old_sent
                || if b.session == old_session { b.seq <= old_seq } else { b.sent == old_sent };
            if stale {
                return true;
            }
        }
        let new_session = self
            .beacon_air
            .seen
            .get(&b.reporter)
            .is_none_or(|&(old_session, _, _)| old_session != b.session);
        self.beacon_air.seen.insert(b.reporter, (b.session, b.seq, b.sent));

        self.discovery.observe_presence(presence::Sight {
            address: b.reporter,
            name: reporter_label,
            sent: b.sent,
            authenticated: true,
            session: Some(b.session),
            enrolled: Some(true),
        });
        if new_session {
            self.beacon_air.last_sent = None;
        }

        // Always process broadcast challenges and proofs (even while paused) so peers can re-confirm.
        if let (Some(ch), Some(my_idx)) = (b.challenge, local_idx) {
            let my_bit = 1u32.checked_shl(u32::from(my_idx)).unwrap_or(0);
            let acked = (ch.confirmed_mask & my_bit) != 0;
            let same = self
                .beacon_air
                .peer_challenges
                .get(&b.reporter)
                .is_some_and(|pc| pc.challenge_id == ch.id && pc.nonce == ch.nonce);
            if same {
                if let Some(pc) = self.beacon_air.peer_challenges.get_mut(&b.reporter) {
                    pc.seen_at = now.mono;
                    pc.acked |= acked;
                }
            } else if let Some(proof) =
                self.roster_channel(b.reporter).and_then(|rc| rc.proof(&ch.nonce))
            {
                self.beacon_air.peer_challenges.insert(
                    b.reporter,
                    PeerChallenge {
                        challenge_id: ch.id,
                        nonce: ch.nonce,
                        proof,
                        seen_at: now.mono,
                        acked,
                    },
                );
            }
        }

        if let Some(my_idx) = local_idx {
            for entry in &b.proofs {
                if entry.target_idx != my_idx {
                    continue;
                }
                let Some(challenge_nonce) = self
                    .membership
                    .find_broadcast_challenge(entry.challenge_id, now.mono)
                    .map(|c| c.nonce)
                else {
                    continue;
                };
                if !self
                    .roster_channel(b.reporter)
                    .is_some_and(|rc| rc.verify_proof(&challenge_nonce, &entry.tag))
                {
                    continue;
                }
                let waiting = self.membership.needs_revalidation();
                if self
                    .membership
                    .confirm_peer_broadcast(b.reporter, entry.challenge_id, now.mono)
                    .is_some()
                {
                    self.peer_current_epoch_seen.insert(b.reporter, now.mono);
                    if waiting && self.fleet_active() {
                        eprintln!("fleetpodsd: fleet active (all peers confirmed)");
                    }
                }
            }
        }

        // Fail-closed gate: reject operational sections unless fleet is fully revalidated & active.
        if !self.fleet_active() {
            return true;
        }

        if let Some(r) = b.roster {
            let snap = r.into_snapshot(b.reporter, b.session, b.seq, b.sent);
            self.hear_roster(snap, now);
        }
        if let Some(a) = b.activity {
            if let Some(fleet) = self.membership.fleet() {
                let selected = self.config.accessory;
                let tracked = &self.tracked;
                let acc_keys = &self.membership.accessory_keys;
                let discovery = &self.discovery;
                self.activity_preference.hear_beacon(
                    b.reporter,
                    b.session,
                    b.sent,
                    ActivityRecord {
                        fleet: keys.id,
                        accessory: a.accessory,
                        owner: a.owner,
                        at: a.at,
                    },
                    |pods| {
                        selected == Some(pods)
                            || tracked.contains_key(&pods)
                            || acc_keys.contains_key(&pods)
                    },
                    Some(local),
                    now.unix,
                    |addr| addr == local || fleet.members.iter().any(|m| m.address == addr),
                    |r, s| discovery.has_authenticated_session(r, s),
                );
            }
        }
        if let (Some(p), Some(fleet), Some(selected)) =
            (b.pod_state, self.membership.fleet(), self.config.accessory)
        {
            let discovery = &self.discovery;
            let packet = PodStatePacket {
                identity: PodStateId {
                    reporter: b.reporter,
                    accessory: p.accessory,
                    session: b.session,
                },
                sequence: b.seq,
                sent: b.sent,
                state: p.state,
            };
            self.pod_state.hear_packet(
                packet,
                keys.id,
                selected,
                now,
                |r| r != local && fleet.members.iter().any(|m| m.address == r),
                |r, s| discovery.has_authenticated_session(r, s),
            );
        }
        true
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
        if !roster_air::fresh(s.sent, now.unix)
            || !self.is_fleet_peer(s.reporter)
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
            && self.try_promote(report.accessory, Promotion::Active, now)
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
                if !self.ready()
                    && !s.flag.is_pending()
                    && self
                        .route_air
                        .observed_handover
                        .is_some_and(|h| remembered.contains(&h.incoming))
                {
                    self.route_air.observed_handover = None;
                }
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
                    && self.roster_probe.can_arm(now.mono)
            }) {
                let _ = local;
                self.roster_probe.arm(
                    self.connection.generation,
                    now.mono.saturating_add(ROSTER_PROBE_MS),
                    now.mono.saturating_add(ROSTER_PROBE_INTERVAL_MS),
                );
                self.queue_control(setup::request_keys().to_vec());
            }
            if s.flag.is_intent() {
                self.note_fleet_intent(s.reporter, now);
            }
        }
        self.roster_dirty |= outcome != Ingest::Replay;
    }
    pub fn import_roster_watermark(&mut self, bytes: &[u8]) -> bool {
        self.peers.import_air(bytes)
    }
    pub fn restore_activity_preference(&mut self, bytes: &[u8]) -> bool {
        self.activity_preference.restore(bytes)
    }
    pub(crate) fn queue_outgoing_route(&mut self, now: Clock) {
        if !self.routing.phase.busy() {
            self.route_air.clear_tx();
            return;
        }
        let tx = self.routing.tx;
        if self.route_air.active.as_ref().is_none_or(|a| a.tx != tx) {
            self.route_air.active = Some(ActiveRouteTx::new(tx, now.mono));
        }
        let ready = self.ready();
        let active = self.route_air.active.as_mut().unwrap();
        if now.mono.saturating_since(active.wait_from) >= route_air::LIFETIME_MS {
            let _ = self.routing.fail(tx, "timed_out", now.unix);
            self.outbound.route = None;
            self.session.pending_join.clear_background();
            if self.output.wants_output() {
                self.begin_direct_open(now);
            }
            return;
        }
        let (kind, retain, note) = match self.routing.phase {
            Phase::WaitingAdmission if active.retry_due(now.mono) => {
                (RouteKind::Request, None, false)
            }
            Phase::Connecting if ready => (RouteKind::Connection, self.routing.retain, true),
            Phase::WaitingCompletion if active.retry_due(now.mono) => {
                if let Some((sent, frame)) = active.connection.clone() {
                    active.air_at = Some(now.mono);
                    self.offer_route_frame(sent, frame, route_air::LIFETIME_MS, now);
                }
                return;
            }
            _ => return,
        };
        let cached = if note { &active.connection } else { &active.packet }.clone();
        let framed = cached.or_else(|| {
            let (source, target, accessory) =
                (self.local_address?, self.routing.peer?, self.config.accessory?);
            if (note && retain.is_none())
                || (kind == RouteKind::Request && !self.is_fleet_peer(target))
            {
                return None;
            }
            let target_session = self.discovery.hosts().iter().find_map(|h| {
                (h.address == target && h.authenticated).then_some(h.session).flatten()
            })?;
            let fleet = self.active_fleet()?.id;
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
            let active = self.route_air.active.as_mut().unwrap();
            *(if note { &mut active.connection } else { &mut active.packet }) =
                Some((sent, frame.clone()));
            if !note || self.routing.note_connecting(tx) {
                active.air_at = Some(now.mono);
                self.offer_route_frame(sent, frame, route_air::LIFETIME_MS, now);
            }
        }
    }
    fn offer_route_frame(&mut self, sent: UnixMs, frame: Vec<u8>, max_air_ms: u64, now: Clock) {
        if !route_air::fresh(sent, now.unix) {
            return;
        }
        let remaining = sent
            .0
            .saturating_add(route_air::LIFETIME_MS)
            .saturating_sub(now.unix.0)
            .min(max_air_ms);
        self.outbound.offer_route(frame, now.mono.saturating_add(remaining));
    }
    fn seated_members(&self) -> Vec<Address> {
        let (Some(reporter), Some(accessory)) = (self.local_address, self.config.accessory) else {
            return Vec::new();
        };
        let mut peers = Vec::new();
        let mut add = |p: Address| {
            if p != accessory
                && (Some(p) == self.local_address || self.is_fleet_peer(p))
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
        let list = crate::fleet::roster::complete_solo_list(
            &self.pod_peers,
            local,
            self.selected.held_reporter,
            report.unwrap_or(&[]),
        );
        if list.len() == 1 && list[0] == local {
            if let Some(peer) = self.solo_list_companion(local, now) {
                return vec![peer, local];
            }
        }
        list
    }
    fn solo_list_companion(&self, local: Address, now: Clock) -> Option<Address> {
        if self.selected.pod_pair_seen {
            return None;
        }
        let still_present = |peer: Address| {
            self.config
                .accessory
                .and_then(|a| self.peers.fresh_from(now, a, peer))
                .is_none_or(|r| r.peers.contains(&peer))
        };
        if self.accessory.source.known().is_none_or(|s| !s.local)
            && self.accessory.ownership.known() != Some(&true)
        {
            if let Some(&remote) = self
                .accessory
                .remote_address
                .as_fresh()
                .filter(|&&r| r != local && self.is_fleet_peer(r) && still_present(r))
            {
                return Some(remote);
            }
        }
        if matches!(
            self.routing.phase,
            crate::fleet::route::Phase::Connecting
                | crate::fleet::route::Phase::WaitingCompletion
                | crate::fleet::route::Phase::Success
        ) && self
            .selected
            .acl_up_at
            .is_none_or(|at| now.unix.0.saturating_sub(at.0) <= SOLO_RETAIN_GRACE_MS)
        {
            if let Some(kept) = self
                .routing
                .retain
                .filter(|&k| k != local && self.routing.peer != Some(k) && still_present(k))
            {
                return Some(kept);
            }
        }
        None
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
        self.selected.pod_pair_seen |= self.pod_peers.len() >= 2;
        self.peer_playback.retain(|p, _| self.pod_peers.contains(p));
        if self.route_air.observed_handover.is_some_and(|h| self.pod_peers.contains(&h.incoming)) {
            self.route_air.observed_handover = None;
        }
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
            self.idle_claim.cooldown = None;
        }
        let last_played_at = if playing || prev.is_some_and(|old| old.playing) {
            Some(now.mono)
        } else {
            prev.and_then(|old| old.last_played_at)
        };
        self.peer_playback.insert(peer, PeerPlayback { playing, at: now.mono, last_played_at });
        if playing && self.is_fleet_peer(peer) && self.owns_airpods() && !self.audio.local_playing {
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
        if !route_air::fresh(msg.sent, now.unix) {
            return;
        }
        if msg.target != local {
            self.observe_peer_route(&msg, now);
            return;
        }
        let Some(fleet) = self.active_fleet().map(|f| f.id) else { return };
        if msg.target_session != self.routing_session(Some(fleet))
            || !self.is_fleet_peer(msg.source)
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
                self.outbound.route = None;
                if self.seat.user_intent_fresh(now.mono) {
                    self.claim_seat(now, true);
                }
                self.open_connection(now.mono);
            }
            (RouteKind::Admission, Answer::Busy) => {
                let _ = self.routing.peer_busy(tx);
            }
            (RouteKind::Admission, other) => {
                if self.routing.fail(tx, other.text(), now.unix) {
                    self.outbound.route = None;
                }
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
                if self.routing.complete(tx, self.routing.retain == Some(msg.source), now.unix) {
                    self.outbound.route = None;
                }
            }
            (RouteKind::Request, _) => {}
        }
    }
    fn observe_peer_route(&mut self, msg: &RouteMessage, now: Clock) {
        let Some(local) = self.local_address else { return };
        if self.routing_busy()
            || self.config.accessory != Some(msg.accessory)
            || !self.is_fleet_peer(msg.source)
            || !self.is_fleet_peer(msg.target)
            || self.active_fleet().is_none()
        {
            return;
        }
        let ready = self.ready();
        let (seated, other_owns_audio): (Vec<Address>, bool) = if ready {
            let owns = matches!(self.resolved(now).holder, Holder::Local { .. })
                || matches!(
                    self.resolved(now).holder,
                    Holder::Remote { address: Some(a), .. } if a != msg.target
                );
            (self.pod_peers.clone(), owns)
        } else if let Some(roster) = self.fresh_active_roster(now) {
            (roster.peers.clone(), roster.audio_source.is_some_and(|a| a != msg.target))
        } else {
            return;
        };
        let tx = u64::from_be_bytes(msg.transaction);
        let retain_keeps_other = |outgoing: Address| {
            if ready {
                msg.retain == Some(local)
            } else {
                msg.retain.is_some_and(|r| r != outgoing)
            }
        };
        match msg.kind {
            RouteKind::Request => {
                if seated.len() >= 2
                    && seated.contains(&msg.target)
                    && !seated.contains(&msg.source)
                    && other_owns_audio
                {
                    self.route_air.observed_handover = Some(ObservedHandover {
                        outgoing: msg.target,
                        incoming: msg.source,
                        tx,
                        until: now.mono.saturating_add(OBSERVED_HANDOVER_MS),
                    });
                }
            }
            RouteKind::Admission => {
                if matches!(msg.result, Answer::Ok | Answer::VerifyConnection)
                    && retain_keeps_other(msg.source)
                    && !seated.contains(&msg.target)
                {
                    self.route_air.observed_handover = Some(ObservedHandover {
                        outgoing: msg.source,
                        incoming: msg.target,
                        tx,
                        until: now.mono.saturating_add(OBSERVED_HANDOVER_MS),
                    });
                } else if self.route_air.observed_handover.is_some_and(|h| h.tx == tx) {
                    self.route_air.observed_handover = None;
                }
            }
            RouteKind::Connection => {
                if retain_keeps_other(msg.target) && !seated.contains(&msg.source) {
                    self.route_air.observed_handover = Some(ObservedHandover {
                        outgoing: msg.target,
                        incoming: msg.source,
                        tx,
                        until: now.mono.saturating_add(OBSERVED_HANDOVER_MS),
                    });
                }
            }
            RouteKind::Complete => {
                if self.route_air.observed_handover.is_some_and(|h| h.tx == tx) {
                    self.route_air.observed_handover = None;
                }
            }
        }
    }
    fn replay_saved_route(&mut self, msg: &RouteMessage, now: Clock) -> bool {
        if let Some((sent, pkt)) =
            self.route_air.reply.as_ref().and_then(|(src, ses, seq, timed)| {
                (*src == msg.source && *ses == msg.source_session && *seq == msg.sequence)
                    .then(|| timed.clone())
            })
        {
            let max_air =
                if self.routing.phase.busy() { route_air::LIFETIME_MS } else { ROUTE_REPLY_AIR_MS };
            self.offer_route_frame(sent, pkt, max_air, now);
            return true;
        }
        false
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
            if !self.replay_saved_route(&msg, now)
                && !self.routing_busy()
                && self.route_air.pending_admission.is_none()
                && self.route_air.water.get(&msg.source)
                    == Some(&(msg.source_session, msg.sequence))
                && (!self.ready() || self.config.accessory != Some(msg.accessory))
            {
                self.reply_route(&msg, RouteKind::Admission, Answer::Unavailable, None, now);
            }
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
                    Some((8_000, AdmissionPrereq::DropLink(self.connection.generation)))
                } else if self.pod_peers_known()
                    && self.pod_peers.len() == 2
                    && !self.pod_peers.contains(&msg.source)
                {
                    self.queue_priority(setup::priority(stay, Some(msg.source)).unwrap(), now);
                    Some((5_000, AdmissionPrereq::PriorityAck))
                } else {
                    None
                };
                if let Some((timeout_ms, prereq)) = prereq {
                    self.route_air.record_water(msg.source, msg.source_session, msg.sequence);
                    self.route_air.pending_admission = Some(PendingAdmission {
                        until: now.mono.saturating_add(timeout_ms),
                        prereq,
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
        let Some(fleet) = self.active_fleet().map(|f| f.id) else { return false };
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
        let max_air =
            if kind == RouteKind::Admission && result == Answer::Ok && self.routing.phase.busy() {
                route_air::LIFETIME_MS
            } else if kind == RouteKind::Complete {
                ROUTE_COMPLETE_AIR_MS
            } else {
                ROUTE_REPLY_AIR_MS
            };
        self.offer_route_frame(now.unix, pkt, max_air, now);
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
    pub(crate) fn keyring_loaded(
        &mut self,
        load: crate::linux::keyring::Load,
        keys: Option<BTreeMap<Address, AccessoryKeys>>,
        revocations: Vec<crate::linux::keyring::StoredRevocation>,
    ) {
        use crate::linux::keyring::Load;
        self.restore_revocations(revocations);
        match load {
            Load::Locked => return,
            Load::Invalid(err) => {
                if !self.membership.is_unavailable() {
                    return;
                }
                eprintln!("fleetpodsd: {err}; run 'fleetpods fleet-reset' to clear it");
                self.membership.mark_unavailable(true);
                return;
            }
            Load::Open { device_key, fleet, admin_session } => {
                if !self.membership.is_unavailable() || self.revocation_pending() {
                    return;
                }
                self.retire_fleet_traffic();
                self.device_key = device_key;
                self.membership.clear_to_empty();
                if self.is_fleet_revoked(&fleet) {
                    self.clear_local_fleet_state();
                    return;
                }
                self.restore_saved_fleet(*fleet, admin_session);
            }
            Load::LegacyV1 { device_key, legacy } => {
                if !self.membership.is_unavailable() || self.revocation_pending() {
                    return;
                }
                self.clear_local_fleet_state();
                self.device_key = device_key;
                self.membership.set_legacy_v1(legacy);
            }
            Load::Missing { device_key } => {
                if !self.membership.is_unavailable() || self.revocation_pending() {
                    return;
                }
                self.clear_local_fleet_state();
                self.device_key = device_key;
            }
        }
        match keys {
            Some(loaded) => {
                for (addr, k) in &loaded {
                    self.membership.accessory_keys.entry(*addr).or_insert_with(|| k.clone());
                }
                if self.membership.accessory_keys != loaded {
                    self.queue_accessory_keys();
                }
            }
            None => self.queue_accessory_keys(),
        }
    }
    pub(crate) fn check_create_fleet(
        &self,
        peer: Address,
        name: &str,
        passphrase: &str,
    ) -> Result<(), &'static str> {
        if self.local_address.is_none() {
            return Err("Bluetooth adapter is not ready");
        }
        if self.local_address == Some(peer) || !crate::types::valid_name(name) {
            return Err("invalid peer for fleet creation");
        }
        if self.membership.is_unavailable() {
            return Err("unlock the keyring before starting a fleet");
        }
        if self.membership.fleet().is_some() {
            return Err("this computer is already in a fleet");
        }
        if self.routing.phase.busy()
            || self.enrollment.phase().active()
            || self.pending_write.is_some()
        {
            return Err("finish or cancel the current fleet operation, then retry");
        }
        validate_passphrase_for_set(passphrase).map_err(|e| e.message())
    }
    #[allow(clippy::too_many_arguments)]
    pub fn begin_create_fleet(
        &mut self,
        peer: Address,
        name: &str,
        fleet_id: FleetId,
        admin: AdminSession,
        keybox: AdminKeybox,
        stay_signed_in: bool,
        now: Clock,
    ) -> bool {
        if self.membership.is_unavailable()
            || self.membership.fleet().is_some()
            || self.pending_write.is_some()
            || self.enrollment.phase().active()
            || self.routing.phase.busy()
        {
            return false;
        }
        let Some(id) = os::random_array().map(InvitationId::new) else {
            return false;
        };
        let legacy_secret = self
            .membership
            .legacy_v1()
            .filter(|l| l.has_member(peer))
            .map(crate::fleet::members::LegacyV1::upgrade_secret);
        let letter = if let Some(secret) = legacy_secret {
            let Some(local) = self.local_address else { return false };
            let mac = upgrade_hello_mac(&secret, id, local, peer, &self.local_name, now.unix);
            if !self.enrollment.begin_legacy_upgrade(local, peer, name, secret, id, now.mono) {
                return false;
            }
            Letter::UpgradeHello { id, name: self.local_name.clone(), sent: now.unix, mac }
        } else {
            let Ok(code) = Code::from_os() else { return false };
            if !self.invite(peer, name, code, id, now) {
                return false;
            }
            Letter::Hello { id, name: self.local_name.clone() }
        };
        if let Some(e) = self.enrollment.current.as_mut() {
            e.pending_admin = Some((fleet_id, admin, keybox, stay_signed_in));
        }
        self.send(peer, letter);
        true
    }
    pub(crate) fn admin_unlock_target(
        &self,
        now: Clock,
    ) -> Result<(FleetId, [u8; 32], AdminKeybox), &'static str> {
        if self.admin_fail_until.is_some_and(|until| now.mono < until) {
            return Err("wait a moment before trying the fleet passphrase again");
        }
        if self.membership.is_unavailable() {
            return Err("unlock the keyring before signing in as fleet admin");
        }
        if self.revocation_pending() {
            return Err("fleet revocation is pending persistence");
        }
        let Some(fleet) = self.active_fleet() else {
            return Err(if self.membership.needs_revalidation() {
                "waiting for all other fleet computers to confirm membership"
            } else {
                "this computer is not in a fleet"
            });
        };
        Ok((fleet.id, fleet.admin_pk, fleet.admin_keybox.clone()))
    }
    pub(crate) fn note_admin_fail(&mut self, now: Clock) {
        self.admin_fail_until = Some(now.mono.saturating_add(1_000));
    }
    pub fn on_admin_unlocked(&mut self, admin: AdminSession, persisted: bool, now: Clock) -> bool {
        if !self.fleet_active() {
            return false;
        }
        if !self.membership.unlock_admin(UnlockedAdmin::new(admin, persisted, now.mono)) {
            return false;
        }
        self.admin_clear = None;
        self.admin_fail_until = None;
        if self.enrollment.phase() == EnrollPhase::AwaitingAdmin {
            if let Ok(code) = Code::from_os() {
                if self.enrollment.approve_join_after_admin(code).is_some() {
                    self.send_offer();
                }
            }
        }
        true
    }
    pub fn on_admin_locked(&mut self) {
        self.admin_clear = None;
        self.membership.lock_admin();
    }
    pub(crate) fn rotation_target(
        &self,
        remove: Option<Address>,
        has_passphrase: bool,
        new_passphrase: Option<&str>,
        now: Clock,
    ) -> Result<RotationTarget, &'static str> {
        if self.admin_fail_until.is_some_and(|until| now.mono < until) {
            return Err("wait a moment before trying the fleet passphrase again");
        }
        if self.local_address.is_none() {
            return Err("Bluetooth adapter is not ready");
        }
        if self.membership.is_unavailable() {
            return Err("unlock the keyring before updating the fleet");
        }
        if self.enrollment.phase().active()
            || self.pending_write.is_some()
            || self.routing.phase.busy()
        {
            return Err("finish or cancel the current fleet operation, then retry");
        }
        if let Some(new_pw) = new_passphrase {
            validate_passphrase_for_set(new_pw).map_err(|e| e.message())?;
        }
        let Some(fleet) = self.active_fleet().cloned() else {
            return Err(if self.revocation_pending() {
                "fleet revocation is pending persistence"
            } else if self.membership.needs_revalidation() {
                "waiting for all other fleet computers to confirm membership"
            } else {
                "this computer is not in a fleet"
            });
        };
        let unlocked = self.active_admin().map(|a| a.session.clone());
        if !has_passphrase && unlocked.is_none() {
            return Err("sign in as fleet admin first");
        }
        if let Some(peer) = remove {
            if self.local_address == Some(peer) {
                return Err("use fleet reset to remove this machine from its fleet");
            }
            if !self.is_fleet_peer(peer) {
                return Err("device is not a member of this fleet");
            }
            if fleet.members.iter().filter(|m| m.address != peer).count() == 0 {
                return Err("use fleet reset to clear the last saved fleet member");
            }
        }
        Ok(RotationTarget {
            prune_chain: self.other_members_at_current_epoch(remove),
            prune_revocation_chain: remove
                .is_some_and(|peer| self.peer_current_epoch_seen.contains_key(&peer)),
            fleet,
            device_key: self.device_key.clone(),
            unlocked_admin: unlocked,
            persist_admin: self.admin_persisted(),
        })
    }
    #[cfg(feature = "accept")]
    pub fn apply_rotated_for_test(
        &mut self,
        mut next: Fleet,
        new_admin: AdminSession,
        removed: Option<(Address, Option<SealedRevocation>)>,
        now: Clock,
    ) {
        if self.revocation_pending() {
            return;
        }
        self.pending_write = None;
        self.admin_fail_until = None;
        let persisted = self.admin_persisted();
        if let Some((peer, Some(notice))) = &removed {
            next.record_revoked_proof(*peer, notice.clone());
        }
        if self
            .apply_fleet_with_admin(next, Some(UnlockedAdmin::new(new_admin, persisted, now.mono)))
            .is_err()
        {
            return;
        }
        if let Some((peer, notice)) = removed {
            self.forget_removed_peer(peer);
            if let Some(notice) = notice {
                self.roster_sync_sent.insert(peer, (now.mono, 0));
                self.send(peer, Letter::Revoked(notice));
            }
            self.queue_roster_sync_others(peer, now);
        } else if let Some(local) = self.local_address {
            self.queue_roster_sync_others(local, now);
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_rotated_fleet(
        &mut self,
        mut next: Fleet,
        new_admin: Option<AdminSession>,
        admin_persisted: bool,
        admin_clear_needed: bool,
        removed: Option<(Address, SealedRevocation)>,
        stored: KeyringStoredFleet,
        now: Clock,
    ) -> bool {
        if self.revocation_pending() {
            if admin_clear_needed {
                self.schedule_admin_clear();
            }
            return false;
        }
        self.pending_write = None;
        self.admin_fail_until = None;
        if admin_persisted {
            self.admin_clear = None;
        }
        if let Some((peer, notice)) = &removed {
            next.record_revoked_proof(*peer, notice.clone());
        }
        let replacement =
            new_admin.map(|session| UnlockedAdmin::new(session, admin_persisted, now.mono));
        if self.apply_fleet_with_admin(next, replacement).is_err() {
            if admin_clear_needed {
                self.schedule_admin_clear();
            }
            return false;
        }
        if admin_clear_needed {
            self.schedule_admin_clear();
        }
        if stored.legacy_v1_clear_needed {
            self.schedule_legacy_v1_clear();
        }
        if let Some((peer, notice)) = removed {
            self.forget_removed_peer(peer);
            self.roster_sync_sent.insert(peer, (now.mono, 0));
            self.send(peer, Letter::Revoked(notice));
            self.queue_roster_sync_others(peer, now);
        } else if let Some(local) = self.local_address {
            self.queue_roster_sync_others(local, now);
        }
        true
    }
    fn forget_removed_peer(&mut self, peer: Address) {
        self.activity_preference.forget_owner(peer);
        self.discovery.forget(peer);
        self.peers.forget(peer);
        self.route_air.water.remove(&peer);
        self.roster_sync_sent.remove(&peer);
        for list in [&mut self.selected.held_peers, &mut self.selected.introduced_peers.1] {
            list.retain(|a| *a != peer);
        }
        if self.selected.held_reporter == Some(peer) {
            self.selected.held_reporter = None;
            self.selected.held_peers.clear();
        }
        self.peer_playback.remove(&peer);
        self.selected.peer_media_sent.remove(&peer);
        self.beacon_air.peer_challenges.remove(&peer);
        self.beacon_air.seen.remove(&peer);
        self.roster_dirty = true;
    }
    pub(crate) fn take_invitation(&mut self, id: InvitationId) -> Result<Enrollment, &'static str> {
        if !self
            .enrollment
            .current
            .as_ref()
            .is_some_and(|e| e.id == id && e.phase() == EnrollPhase::Incoming)
        {
            return Err("error: this invitation is no longer awaiting a code\n");
        }
        Ok(std::mem::take(&mut self.enrollment))
    }
    pub(crate) fn check_rejoin(&self, peer: Address) -> Result<(), &'static str> {
        if self.enrollment.phase().active()
            || self.pending_write.is_some()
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
        self.clear_local_fleet_state();
    }
    fn clear_local_fleet_state(&mut self) {
        self.pending_write = None;
        self.admin_clear = None;
        self.legacy_v1_clear = None;
        self.admin_fail_until = None;
        self.roster_sync_sent.clear();
        self.peer_current_epoch_seen.clear();
        self.stale_presence_seen.clear();
        self.membership.clear_to_empty();
        let was_beacon = std::mem::take(&mut self.beacon_air.on_air);
        if self.outbound.retire_all() || was_beacon {
            self.effects.queued.push(crate::step::Effect::ReleaseAir);
        }
        if self.beacon_air.control_on_air || self.beacon_air.setup_on_control {
            self.effects.queued.push(crate::step::Effect::ReleaseControl);
        }
        if self.beacon_air.setup_on_air {
            self.effects.queued.push(crate::step::Effect::ReleaseSetup);
        }
        (
            self.enrollment,
            self.radio_inbox,
            self.outbound,
            self.discovery,
            self.routing,
            self.route_air,
            self.presence_air,
            self.beacon_air,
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
    pub fn restore_saved_fleet(&mut self, fleet: Fleet, admin: Option<AdminSession>) {
        let replacement = admin.map(UnlockedAdmin::persisted);
        if self.apply_fleet_with_admin(fleet, replacement).is_ok() {
            self.membership.reset_confirmations();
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
            Promotion::Active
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
                Promotion::Active => has_keys || bond_verified,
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
    pub(crate) fn off_ear_settled(&self, now: MonoMs) -> bool {
        matches!(self.accessory.last_worn, Some((false, since)) if now.saturating_since(since) >= 1_000)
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
            if self.session.speaker_return.is_manual() {
                self.session.speaker_return = session::SpeakerReturn::None;
            }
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
        let restore_conversation = self.mic_capture.as_ref().map_or(on, |c| c.restore_conversation);
        if on {
            self.queue_setting(setup::conversation(false));
        }
        let decoder = mic::format_for_sku(&self.accessory.sku).and_then(|fmt| Decoder::open(&fmt));
        self.mic_path.delivering.store(decoder.is_some(), Ordering::Relaxed);
        self.mic_capture = Some(ActiveCapture { decoder, restore_conversation });
        self.mic_path.discard.store(true, Ordering::Relaxed);
        self.queue_setting(mic::start_command());
        self.microphone.arm(now);
    }
    pub(crate) fn end_capture(&mut self) {
        let capture = self.mic_capture.take();
        self.mic_path.delivering.store(false, Ordering::Relaxed);
        self.mic_path.discard.store(true, Ordering::Relaxed);
        if let Some(capture) = capture {
            if self.link_up() {
                self.queue_control(vec![
                    0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x00, 0x00, 0x02, 0x00, 0x03, 0x01,
                ]);
            }
            if capture.restore_conversation {
                self.queue_setting(setup::conversation(true));
            }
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
                    match self
                        .mic_capture
                        .as_mut()
                        .and_then(|c| c.decoder.as_mut())
                        .and_then(|d| d.decode(unit))
                    {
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
    pub(crate) fn microphone_available(&self, now: MonoMs) -> bool {
        let wear_blocked = self.accessory.playback_blocked()
            && (self.mic_source.is_none()
                || self.accessory.stowed()
                || self.accessory.both_docked()
                || self.off_ear_settled(now));
        self.link_up()
            && self.owns_airpods()
            && !self.session.speaker_return.is_returning()
            && !wear_blocked
            && mic::format_for_sku(&self.accessory.sku).is_some()
    }
    pub(crate) fn pace_microphone(&mut self, now: MonoMs) -> Option<crate::step::Effect> {
        let next = match (
            self.microphone_available(now),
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
        if self.revocation_pending() {
            return;
        }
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
        let fleet = self.active_fleet()?;
        let rec = self.activity_preference.record(fleet.id.bytes(), self.config.accessory?)?;
        (Some(rec.owner) == self.local_address || self.is_fleet_peer(rec.owner)).then_some(rec)
    }
    pub(crate) fn preferred_connection_allowed(&self) -> bool {
        !self.membership.is_unavailable()
            && (self.active_fleet().is_none()
                || self.preferred_connector().is_some_and(|r| Some(r.owner) == self.local_address))
    }
    pub(crate) fn fleet_pod_state(&self, now: Clock) -> Option<&PodStatePacket> {
        let (fleet, accessory) = (self.active_fleet()?, self.config.accessory?);
        let Holder::Remote { address: Some(address), .. } = self.resolved(now).holder else {
            return None;
        };
        let report = self
            .is_fleet_peer(address)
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
        let outside = |a: Address| Some(a) != self.local_address && !self.is_fleet_peer(a);
        matches!(self.resolved(now).holder, Holder::Remote { address: Some(a), playing: true } if outside(a))
            || self.config.accessory.and_then(|a| self.peers.fresh(now, a)).is_some_and(|r| {
                !r.flag.is_pending()
                    && !r.flag.is_audio_idle()
                    && r.audio_source.is_some_and(outside)
            })
    }
    pub(crate) fn claim_idle_on_activity(&mut self, now: Clock) -> bool {
        let Some(at) = self.idle_claim.pending else { return false };
        if now.mono.saturating_since(at) > 5_000 {
            self.idle_claim.pending = None;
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
            self.idle_claim.pending = None;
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
            (self.is_fleet_peer(p)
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
        if !self.is_fleet_peer(peer) {
            self.idle_claim.pending = None;
            return false;
        }
        if self.peer_recently_played(peer, now.mono) {
            self.idle_claim.pending = None;
            return false;
        }
        let Some((false, reported_at)) = self.remote_playback(peer, now) else { return false };
        if self.accessory.ownership.at().is_some_and(|own_at| reported_at < own_at) {
            return false;
        }
        if self
            .idle_claim
            .cooldown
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
        self.idle_claim = IdleClaim { pending: None, cooldown: Some((peer, now.mono)) };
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
            self.is_fleet_peer(addr)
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
        if self.revocation_pending() {
            return "error: fleet revocation is pending persistence";
        }
        if self.routing.phase.busy() && matches!(command, FleetCommand::Invite { .. }) {
            return "error: fleet request could not be completed";
        }
        let ok = match command {
            FleetCommand::LeaveInvitation { .. } | FleetCommand::Join { leave: true, .. } => {
                return "error: leaving a fleet requires the keyring worker"
            }
            FleetCommand::Create { .. }
            | FleetCommand::Remove { .. }
            | FleetCommand::AdminUnlock { .. }
            | FleetCommand::AdminLock
            | FleetCommand::ChangePassphrase { .. } => {
                return "error: fleet admin operation requires the keyring worker"
            }
            FleetCommand::Invite { address, name } => {
                if !self.fleet_active() {
                    return if self.membership.needs_revalidation() {
                        "error: waiting for all other fleet computers to confirm membership"
                    } else {
                        "error: start a fleet with a passphrase first"
                    };
                }
                if !self.admin_unlocked() {
                    return "error: sign in as fleet admin first";
                }
                self.invite_os(address, &name, now)
            }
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
                let sealed = self.enrollment.current.as_ref().and_then(Exchange::seal_cancel);
                let ok = self.enrollment.cancel(id);
                if ok {
                    if let Some(peer) = peer {
                        self.send(peer, Letter::Cancel { id, sealed });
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
                            proof: dismissal.local_bytes(),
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
            (!self.membership.is_unavailable()
                && self.pending_write.is_none()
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
        self.enrollment.mark_requested_join();
        self.send(peer, Letter::JoinRequest { id, name: self.local_name.clone() });
        true
    }
    pub(crate) fn invite_os(&mut self, peer: Address, name: &str, now: Clock) -> bool {
        let (Some(code), Some(id)) = (
            (!self.membership.is_unavailable() && self.pending_write.is_none())
                .then(|| Code::from_os().ok())
                .flatten(),
            os::random_array().map(InvitationId::new),
        ) else {
            return false;
        };
        let prev = self
            .enrollment
            .current
            .as_ref()
            .filter(|e| e.phase().active())
            .map(|e| (e.id, e.peer, e.seal_cancel()));
        if !self.invite(peer, name, code, id, now) {
            return false;
        }
        if let Some((old_id, old_peer, sealed)) = prev {
            self.send(old_peer, Letter::Cancel { id: old_id, sealed });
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
            self.audio.local_playing
                && !self.radio_quiet()
                && !self.disconnected()
                && !self.pairing_elsewhere(now.mono)
                && !self.session.pending_join.is_apple_reconnect()
                && self.config.accessory.is_some()
                && crate::audio::route::playing_on_speakers(graph, self.output.source_sink())
                && !self.remote_is_playing(now)
                && !self.accessory.ble_streaming()
        } else {
            match self.resolved(now).holder {
                Holder::Local { .. } => true,
                Holder::Remote { address: Some(peer), playing: false } => {
                    (self.session.speaker_return.is_returning()
                        || crate::audio::route::playing_on_speakers(
                            graph,
                            self.output.source_sink(),
                        ))
                        && self.audio.local_playing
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
        self.tracked.remove(&address);
        self.transport_states.remove(&address);
        self.config.saved_prefs.remove(&address);
        if self.membership.accessory_keys.remove(&address).is_some() {
            self.effects.queued.push(crate::step::Effect::WriteSecret {
                name: crate::linux::keyring::KEYS_ITEM.into(),
                bytes: crate::linux::keyring::encode_keys(&self.membership.accessory_keys),
            });
        }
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
    use crate::fleet::members::GroupKey;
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
    fn dev_key_for(a: Address) -> DeviceKeypair {
        let b = a.bytes();
        let mut seed = [0x5a; 32];
        seed[4..10].copy_from_slice(&b);
        DeviceKeypair::from_secret(seed)
    }
    fn admin_for(id: u8) -> crate::fleet::envelope::AdminKeypair {
        crate::fleet::envelope::AdminKeypair::from_secret([id.wrapping_add(100); 32])
    }
    fn fleet_with_epoch(
        id: u8,
        key: u8,
        epoch: u32,
        issued_at: u64,
        admin: &crate::fleet::envelope::AdminKeypair,
        chain: Vec<crate::fleet::envelope::AdminRotationLink>,
        members: &[(Address, &str)],
    ) -> Fleet {
        use crate::fleet::envelope::{
            seal_envelope, RosterBody, RosterMember, KDF_PROFILE_TEST_FAST,
        };
        let fleet_id = FleetId::new([id; 16]);
        let keybox = AdminKeybox::wrap("secret", fleet_id, admin, KDF_PROFILE_TEST_FAST).unwrap();
        let body = RosterBody {
            fleet_id,
            epoch,
            prev_hash: [0; 32],
            issued_at: UnixMs(issued_at),
            admin_pk: admin.public(),
            admin_keybox: keybox,
            admin_key_chain: chain,
            members: members
                .iter()
                .map(|&(address, label)| RosterMember {
                    x25519_pk: dev_key_for(address).public(),
                    address,
                    label: label.into(),
                })
                .collect(),
        };
        let raw = seal_envelope(&body, &GroupKey::new([key; 32]), admin).unwrap();
        let opened = open_envelope(raw.as_bytes(), &dev_key_for(members[0].0)).unwrap();
        Fleet::from_opened(opened, VecDeque::new())
    }
    fn fleet_with(id: u8, key: u8, members: &[(Address, &str)]) -> Fleet {
        fleet_with_epoch(id, key, 1, 100, &admin_for(id), vec![], members)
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
        FleetBeacon {
            sent,
            reporter,
            session,
            seq: sequence,
            roster: Some(RosterSection { accessory, peers, audio_source, last_use: sent, flag }),
            activity: None,
            pod_state: None,
            challenge: None,
            proofs: Vec::new(),
        }
        .encode(keys)
        .unwrap()
    }
    fn beacon_ad(
        reporter: Address,
        session: [u8; 16],
        seq: u64,
        sent: UnixMs,
        keys: &FleetKeys,
    ) -> Vec<u8> {
        FleetBeacon {
            sent,
            reporter,
            session,
            seq,
            roster: None,
            activity: None,
            pod_state: None,
            challenge: None,
            proofs: Vec::new(),
        }
        .encode(keys)
        .unwrap()
    }
    #[allow(clippy::too_many_arguments)]
    fn proof_beacon(
        fleet: &Fleet,
        reporter: Address,
        target: Address,
        challenge_id: u8,
        nonce: &[u8; 16],
        session: [u8; 16],
        seq: u64,
        sent: UnixMs,
    ) -> Vec<u8> {
        let keys = FleetKeys { id: fleet.id.bytes(), key: *fleet.key.as_bytes() };
        let tag = RosterChannel::new(fleet, &dev_key_for(reporter), reporter, target)
            .unwrap()
            .proof(nonce)
            .unwrap();
        FleetBeacon {
            sent,
            reporter,
            session,
            seq,
            roster: None,
            activity: None,
            pod_state: None,
            challenge: None,
            proofs: vec![ProofEntry {
                target_idx: fleet.member_index(target).unwrap(),
                challenge_id,
                tag,
            }],
        }
        .encode(&keys)
        .unwrap()
    }
    impl Daemon {
        pub(crate) fn confirm_roster(&mut self, now: MonoMs) {
            let members = self.saved_fleet().unwrap().members;
            if members.iter().any(|m| Some(m.address) != self.local_address) {
                let (ch, _) = self.membership.ensure_broadcast_challenge(now, true).unwrap();
                let id = ch.id;
                for member in members {
                    if Some(member.address) != self.local_address {
                        assert!(self
                            .membership
                            .confirm_peer_broadcast(member.address, id, now)
                            .is_some());
                    }
                }
            }
            assert!(self.fleet_active());
        }
        fn restore_fleet(&mut self, fleet: Fleet) {
            self.apply_fleet(fleet).unwrap();
            self.confirm_roster(MonoMs(T0_MONO));
        }
    }

    fn make_daemon(name: &str, address: u8, f: Option<(u8, u8)>, pods: Option<Address>) -> Daemon {
        let mut d = Daemon::new(name);
        let a = addr(address);
        d.set_device_key(dev_key_for(a));
        d.set_local_address(Some(a));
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
        assert_eq!(frame[0], beacon::VERSION);
        unenrolled.step(Input::Advertisement(frame.to_vec()), now);
        member.step(Input::Advertisement(frame.to_vec()), now);
        assert!(unenrolled.saved_fleet().is_none() && unenrolled.discovery.hosts().is_empty());
        assert!(member.discovery.hosts().iter().any(|h| h.address == addr(1) && h.authenticated));

        sender.membership.clear_to_empty();
        sender.restore_fleet(fleet(4, 0x22));
        let next = sender.step(Input::Tick, Clock::new(1_500, 1_700_000_000_500));
        let frame2 = advertised(&next.effects);
        let old = FleetKeys { id: [3; 16], key: [0x11; 32] };
        let new = FleetKeys { id: [4; 16], key: [0x22; 32] };
        assert!(FleetBeacon::decode(frame2, &new, Some(addr(2)), now.unix).is_some());
        assert!(FleetBeacon::decode(frame2, &old, Some(addr(2)), now.unix).is_none());
    }

    #[test]
    fn roster_watermark_rejects_replays_across_restart() {
        let now = clock();
        let pods = Address::parse("A0:00:00:00:00:03").unwrap();
        let keys = FleetKeys { id: [3; 16], key: [0x11; 32] };
        let session = [9u8; 16];
        let mut daemon = make_daemon("gram", 1, Some((3, 0x11)), Some(pods));
        let seen = beacon_ad(addr(2), session, 1, now.unix, &keys);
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
        locked.membership.mark_unavailable(false);
        assert!(locked
            .step(Input::Tick, now)
            .effects
            .iter()
            .all(|e| !matches!(e, Effect::Advertise(_))));

        locked.keyring_loaded(
            crate::linux::keyring::Load::Open {
                device_key: locked.device_key.clone(),
                fleet: Box::new(fleet(3, 0x11)),
                admin_session: None,
            },
            None,
            Vec::new(),
        );
        let unlocked = locked.step(Input::Tick, Clock::new(now.mono.0 + 100, now.unix.0 + 100));
        let frame = advertised(&unlocked.effects);
        assert_eq!(frame[0], beacon::VERSION);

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
                assert!(!res.effects.iter().any(|e| matches!(e, Effect::WriteKeyring { .. })));
            }
        }
        let (_, offer) = crate::fleet::crypto::Pake::start(true, b"123456", b"ctx");
        assert!(daemon.enrollment.offer(id, 0, offer).is_some());
        let code = crate::types::Code::parse("123456").unwrap();
        daemon.step(Input::Command(Command::Fleet(Ok(FleetCommand::Submit { id, code }))), now);
        let e = daemon.enrollment.current.as_ref().unwrap();
        assert!(e.pake().is_some() && e.offer_bytes().is_some());
        daemon.step(Input::Tick, Clock::new(now.mono.0 + 600_000, now.unix.0 + 600_000));
        let e = daemon.enrollment.current.as_ref().unwrap();
        assert!(e.pake().is_none() && e.offer_bytes().is_none());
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
        d.send_offer();
        let active = Command::Fleet(Ok(FleetCommand::Dismiss { id }));
        d.step(Input::Command(active.clone()), now);
        assert_eq!(d.enrollment.phase(), EnrollPhase::Inviting);

        let proposal = fleet_with(3, 4, &[(addr(1), "xps"), (peer, "gram")]);
        assert!(d.enrollment.auth_accepted(id, [5; 16]));
        let write_id = d.next_write_id();
        d.queue_keyring_write(PendingWrite::Enrollment {
            id: write_id,
            invitation: id,
            fleet: proposal,
            admin: None,
        });
        d.step(
            Input::KeyringWriteResult {
                id: write_id,
                ok: true,
                admin_persisted: false,
                legacy_v1_clear_needed: false,
            },
            now,
        );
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
        xps.step(Input::Advertisement(beacon_ad(addr(2), [7; 16], 1, now.unix, &keys)), now);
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
        xps.confirm_roster(t1.mono);
        assert_eq!(xps.accessory.lid.last_known, Some(crate::types::LidState::Closed));
        assert!(!xps.accessory.connection_available(t1.mono));

        xps.step(Input::Advertisement(beacon_ad(gram, [7; 16], 1, t1.unix, &keys)), t1);
        let r = xps.step(Input::Command(Command::Activity), t1);
        assert_eq!(r.reply.as_deref(), Some("ignored\n"));
        assert_eq!(xps.routing.phase, Phase::Idle);
        assert!(!xps.connection.stage().is_attempting());

        let frame = roster_ad(
            gram,
            [7; 16],
            2,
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
        daemon.step(Input::Advertisement(beacon_ad(xps, [7; 16], 1, at(0).unix, &keys)), at(0));
        daemon.effects.queued.clear();

        let frame = roster_ad(
            xps,
            [7; 16],
            2,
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
    fn presence_never_adopts_unknown_member_while_signed_roster_sync_and_revocation_work() {
        let mbp = Address::parse("70:13:84:E6:89:84").unwrap();
        let iphone = Address::parse("28:02:2E:BF:7F:7D").unwrap();
        let mut gram = make_daemon("gram", 2, Some((5, 6)), None);
        gram.apple_labels.insert(mbp, "MacBook Pro".into());
        gram.apple_labels.insert(iphone, "iPhone".into());
        let keys = gram.fleet_keys().unwrap();
        gram.effects.queued.clear();

        // Neither unauthenticated nor sealed presence from an unknown device can save membership.
        let unauth = presence::advertise_setup(mbp, "omarchy-mbp", at(0).unix, Some(true)).unwrap();
        let out = gram.step(Input::Advertisement(unauth), at(0));
        assert!(!gram.membership.contains(mbp));
        assert!(!out.effects.iter().any(|e| matches!(e, Effect::WriteKeyring { .. })));

        let sealed_unknown = beacon_ad(mbp, [8; 16], 1, at(1_000).unix, &keys);
        let out = gram.step(Input::Advertisement(sealed_unknown), at(1_000));
        assert!(!gram.membership.contains(mbp));
        assert!(!out.effects.iter().any(|e| matches!(e, Effect::WriteKeyring { .. })));

        // Admin-signed RosterSync (epoch 2) adds mbp and prunes its stale Apple label.
        let admin1 = admin_for(5);
        let epoch2 = fleet_with_epoch(
            5,
            7,
            2,
            2_000,
            &admin1,
            vec![],
            &[(addr(1), "xps"), (addr(2), "gram"), (mbp, "omarchy-mbp")],
        );
        gram.deliver_wire(
            addr(1),
            Letter::RosterSync { envelope: epoch2.raw_envelope.clone() },
            None,
            at(2_000),
        );
        let out = gram.step(Input::Tick, at(2_000));
        let fail_id = out
            .effects
            .iter()
            .find_map(|e| match e {
                Effect::WriteKeyring { id, fleet, .. }
                    if fleet.epoch == 2 && fleet.members.iter().any(|m| m.address == mbp) =>
                {
                    Some(*id)
                }
                _ => None,
            })
            .expect("WriteKeyring queued for RosterSync");
        assert!(!gram.membership.contains(mbp));
        gram.step(
            Input::KeyringWriteResult {
                id: fail_id,
                ok: false,
                admin_persisted: false,
                legacy_v1_clear_needed: false,
            },
            at(2_000),
        );
        assert!(!gram.membership.contains(mbp));

        gram.deliver_wire(
            addr(1),
            Letter::RosterSync { envelope: epoch2.raw_envelope.clone() },
            None,
            at(2_500),
        );
        let out = gram.step(Input::Tick, at(2_500));
        let ok_id = out
            .effects
            .iter()
            .find_map(|e| match e {
                Effect::WriteKeyring { id, .. } => Some(*id),
                _ => None,
            })
            .unwrap();
        let out = gram.step(
            Input::KeyringWriteResult {
                id: ok_id,
                ok: true,
                admin_persisted: false,
                legacy_v1_clear_needed: false,
            },
            at(2_500),
        );
        assert!(gram.membership.contains(mbp));
        assert!(!gram.apple_labels.contains_key(&mbp));
        assert_eq!(gram.apple_labels.get(&iphone).map(String::as_str), Some("iPhone"));
        assert!(out.effects.iter().any(|e| matches!(e, Effect::StoreDevices(_))));

        // Rotating K_epoch + admin_sk (epoch 3, removing mbp) revokes mbp and triggers catch-up on stale presence.
        let admin2 = crate::fleet::envelope::AdminKeypair::from_secret([202; 32]);
        let admin2_session = AdminSession {
            keypair: admin2.clone(),
            wrap_key: crate::fleet::envelope::AdminWrapKey::from_parts(
                [212; 32],
                [2; 16],
                crate::fleet::envelope::KDF_PROFILE_TEST_FAST,
            ),
        };
        let link = crate::fleet::envelope::AdminRotationLink::sign(
            FleetId::new([5; 16]),
            &admin1,
            admin2.public(),
        );
        let epoch3 = fleet_with_epoch(
            5,
            8,
            3,
            3_000,
            &admin2,
            vec![link.clone()],
            &[(addr(1), "xps"), (addr(2), "gram")],
        );
        // Removed mbp cannot open epoch3.
        assert!(open_envelope(epoch3.raw_envelope.as_bytes(), &dev_key_for(mbp)).is_err());

        let mbp_rev = crate::fleet::envelope::RevocationNotice::sign(
            epoch2.id,
            3,
            mbp,
            dev_key_for(mbp).public(),
            &admin1,
            vec![],
        );
        let sealed_mbp_rev = mbp_rev.seal_for(dev_key_for(mbp).public()).unwrap();
        let rev_wire = crate::fleet::cppmsg::encode(
            addr(1),
            mbp,
            "xps",
            &Letter::Revoked(sealed_mbp_rev.clone()),
            None,
        )
        .unwrap();
        // Plaintext fleet_id and admin_pk must never appear in Letter::Revoked wire bytes.
        assert!(!rev_wire.windows(16).any(|w| w == epoch2.id.bytes()));
        assert!(!rev_wire.windows(32).any(|w| w == admin1.public()));

        let persisted = crate::linux::keyring::decode(
            &crate::linux::keyring::encode(&epoch3),
            &dev_key_for(addr(2)),
        )
        .unwrap();
        let mut xps = make_daemon("xps", 1, None, None);
        xps.restore_fleet(epoch2.clone());
        xps.set_admin_session(
            Some(AdminSession {
                keypair: admin1.clone(),
                wrap_key: crate::fleet::envelope::AdminWrapKey::from_parts(
                    [211; 32],
                    [1; 16],
                    crate::fleet::envelope::KDF_PROFILE_TEST_FAST,
                ),
            }),
            true,
        );
        xps.apply_rotated_fleet(
            persisted,
            Some(admin2_session),
            true,
            false,
            Some((mbp, sealed_mbp_rev.clone())),
            crate::linux::keyring::KeyringStoredFleet::for_test(),
            at(3_000),
        );
        // The rotated session is retained but unavailable until the new roster is confirmed.
        assert!(!xps.admin_unlocked());
        xps.confirm_roster(at(3_000).mono);
        assert!(xps.admin_unlocked());
        assert!(!xps.effects.queued.iter().any(|e| matches!(e, Effect::ClearAdminKey { .. })));
        assert!(!xps.membership.contains(mbp));
        assert_eq!(xps.saved_fleet().unwrap().epoch, 3);
        xps.outbox.clear();
        // Forged RosterAck with wrong MAC or wrong sender binding must not stop repeats or clear roster_sync_sent.
        let e3 = xps.saved_fleet().unwrap();
        let e3_keys = FleetKeys { id: e3.id.bytes(), key: *e3.key.as_bytes() };
        let dh = dev_key_for(addr(2)).diffie_hellman(dev_key_for(addr(1)).public()).unwrap();
        let valid_proof = RosterAckProof::sign(
            e3.id,
            e3.key.as_bytes(),
            3,
            &e3.envelope_hash(),
            addr(2),
            addr(1),
            &dh,
        );
        let mut forged_proof = valid_proof;
        forged_proof.mac = [0; 16];
        assert!(!xps.on_roster_ack(addr(2), forged_proof.seal_wire(&e3_keys).unwrap(), at(3_000)));
        assert!(xps.roster_sync_sent.contains_key(&addr(2)));
        // Replaying gram's valid proof under a different sender address must also be rejected.
        let valid_sealed = valid_proof.seal_wire(&e3_keys).unwrap();
        assert!(!xps.on_roster_ack(mbp, valid_sealed.clone(), at(3_000)));
        assert!(xps.on_roster_ack(addr(2), valid_sealed, at(3_000)));
        assert!(!xps.roster_sync_sent.contains_key(&addr(2)));
        assert!(xps.peer_current_epoch_seen.contains_key(&addr(2)));

        // Once gram has proven epoch 3, spoofed epoch-2 presence (even >30s later) must NOT
        // trigger RosterSync amplification from a revoked member holding an old key.
        let old_keys = FleetKeys { id: [5; 16], key: [7; 32] };
        let stale_gram_early = beacon_ad(addr(2), [4; 16], 1, at(10_000).unix, &old_keys);
        xps.step(Input::Advertisement(stale_gram_early), at(10_000));
        assert!(!xps.roster_sync_sent.contains_key(&addr(2)));
        let stale_gram_late = beacon_ad(addr(2), [4; 16], 2, at(45_000).unix, &old_keys);
        xps.step(Input::Advertisement(stale_gram_late), at(45_000));
        assert!(!xps.roster_sync_sent.contains_key(&addr(2)));

        // A genuinely sleeping peer (not yet seen at epoch 3) DOES trigger RosterSync on old presence.
        xps.peer_current_epoch_seen.remove(&addr(2));
        let stale_gram_sleeping = beacon_ad(addr(2), [4; 16], 3, at(50_000).unix, &old_keys);
        xps.step(Input::Advertisement(stale_gram_sleeping), at(50_000));
        assert!(xps.roster_sync_sent.contains_key(&addr(2)));

        // When revoked mbp wakes up with stale epoch-2 presence, xps re-sends Letter::Revoked.
        let stale_mbp = beacon_ad(mbp, [4; 16], 1, at(10_000).unix, &old_keys);
        let wake_out = xps.step(Input::Advertisement(stale_mbp), at(10_000));
        assert!(wake_out
            .effects
            .iter()
            .any(|e| matches!(e, Effect::Send { to, .. } if *to == mbp)));

        // Revoked mbp verifies sealed & signed Letter::Revoked (including across admin_pk rotation),
        // rejects forged/wrong-target/stale/keyring-locked notices, and clears its fleet.
        let mut mbp_daemon = Daemon::new("mbp");
        mbp_daemon.set_device_key(dev_key_for(mbp));
        mbp_daemon.set_local_address(Some(mbp));
        mbp_daemon.restore_fleet(epoch2.clone());
        mbp_daemon.membership.set_locked(true);
        assert!(!mbp_daemon.apply_revoked(sealed_mbp_rev.clone(), at(10_000).mono)); // keyring locked
        mbp_daemon.membership.set_locked(false);
        let mut stale_rev = mbp_rev.clone();
        stale_rev.epoch = 2;
        assert!(!mbp_daemon.apply_revoked(
            stale_rev.seal_for(dev_key_for(mbp).public()).unwrap(),
            at(10_000).mono
        ));
        let mut bad_sig = mbp_rev.clone();
        bad_sig.signature = [0; 64];
        assert!(!mbp_daemon
            .apply_revoked(bad_sig.seal_for(dev_key_for(mbp).public()).unwrap(), at(10_000).mono));
        assert!(!gram.apply_revoked(sealed_mbp_rev, at(10_000).mono)); // sealed to mbp, cannot open or revoke gram
        assert!(gram.membership.fleet().is_some());
        // Offline revocation signed by rotated admin2 with continuity chain [admin1 -> admin2] succeeds!
        let mut rev_admin2 = crate::fleet::envelope::RevocationNotice::sign(
            epoch2.id,
            4,
            mbp,
            dev_key_for(mbp).public(),
            &admin2,
            vec![],
        );
        assert!(!mbp_daemon.apply_revoked(
            rev_admin2.seal_for(dev_key_for(mbp).public()).unwrap(),
            at(10_000).mono,
        )); // missing chain
        rev_admin2.admin_key_chain = vec![link];
        let valid_sealed = rev_admin2.seal_for(dev_key_for(mbp).public()).unwrap();
        assert!(mbp_daemon.apply_revoked(valid_sealed, at(10_000).mono));
        // While revocation persistence is in flight, fleet keys are suspended and membership is
        // not yet cleared until durable persistence succeeds.
        assert!(mbp_daemon.membership.fleet().is_some());
        assert!(mbp_daemon.fleet_keys().is_none());
        let pending_out = mbp_daemon.step(Input::Tick, at(10_000));
        let fail_rev_id = pending_out
            .effects
            .iter()
            .find_map(|e| match e {
                Effect::PersistRevocation { id, entry } if entry.notice.epoch == 4 => Some(*id),
                _ => None,
            })
            .expect("PersistRevocation queued");
        // Failed persistence must keep the fleet suspended (fleet_keys() stays None!) and schedule
        // an automatic retry after backoff rather than dropping the pending revocation.
        mbp_daemon.step(Input::RevocationPersisted { id: fail_rev_id, ok: false }, at(10_100));
        assert!(mbp_daemon.membership.fleet().is_some());
        assert!(mbp_daemon.fleet_keys().is_none());
        assert!(mbp_daemon.revocation_pending());
        // Before backoff elapses, no duplicate PersistRevocation is emitted and keys stay suspended.
        let before_backoff = mbp_daemon.step(Input::Tick, at(10_500));
        assert!(!before_backoff
            .effects
            .iter()
            .any(|e| matches!(e, Effect::PersistRevocation { .. })));
        assert!(mbp_daemon.fleet_keys().is_none());

        // Once backoff elapses (1s), the daemon automatically retries PersistRevocation without
        // needing another over-the-air revocation letter.
        let retry_out = mbp_daemon.step(Input::Tick, at(11_200));
        let ok_rev_id = retry_out
            .effects
            .iter()
            .find_map(|e| match e {
                Effect::PersistRevocation { id, entry } if entry.notice.epoch == 4 => Some(*id),
                _ => None,
            })
            .expect("automatic PersistRevocation retry queued after backoff");
        assert_ne!(ok_rev_id, fail_rev_id);
        assert!(mbp_daemon.fleet_keys().is_none());
        mbp_daemon.step(Input::RevocationPersisted { id: ok_rev_id, ok: true }, at(11_300));
        assert!(mbp_daemon.membership.fleet().is_none());
        assert!(!mbp_daemon.revocation_pending());
        assert!(mbp_daemon.apply_fleet(epoch2.clone()).is_err());

        // Live local/peer hostname updates show in status without mutating the signed roster.
        let mut renamed = make_daemon("omarchy-mbp", 1, None, None);
        renamed.restore_fleet(fleet_with(
            5,
            6,
            &[(addr(1), "dmac-apple-macbookpro"), (mbp, "omarchy-mbp")],
        ));
        let parsed: serde_json::Value =
            serde_json::from_str(&renamed.status_line(at(2_000))).unwrap();
        let local_row = parsed["devices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["address"] == addr(1).display())
            .unwrap();
        assert_eq!(local_row["label"], "omarchy-mbp");
    }

    #[test]
    fn replayed_sealed_presence_cannot_roll_back_member_label_and_mismatched_route_is_unavailable()
    {
        let (local, peer, pods_a, pods_b) = (addr(1), addr(2), addr(10), addr(11));
        let mut daemon = make_daemon("xps", 1, None, Some(pods_a));
        daemon.restore_fleet(fleet_with(1, 9, &[(local, "xps"), (peer, "gram-new")]));
        let keys = daemon.fleet_keys().unwrap();
        let old_frame = beacon_ad(peer, [5; 16], 1, at(0).unix, &keys);
        let new_frame = beacon_ad(peer, [5; 16], 2, at(1_000).unix, &keys);

        daemon.step(Input::Advertisement(new_frame), at(1_000));
        let out = daemon.step(Input::Advertisement(old_frame), at(1_000));
        assert!(out.effects.iter().all(|e| !matches!(e, Effect::WriteKeyring { .. })));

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
        let mut xps_seq = 0u64;
        let mut see_xps = |d: &mut Daemon, t: Clock| {
            xps_seq += 1;
            d.step(Input::Advertisement(beacon_ad(xps, [7; 16], xps_seq, t.unix, &keys)), t);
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
        daemon.confirm_roster(at(35_000).mono);
        see_xps(&mut daemon, at(35_000));
        let busy = roster_ad(
            xps,
            [7; 16],
            3,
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
            4,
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

    #[test]
    fn secret_debug_redacts_keys_and_passphrases_and_session_admin_avoids_spurious_clear() {
        let secret_eff = Effect::WriteSecret {
            name: "accessory-keys".into(),
            bytes: crate::fleet::crypto::SecretBytes::new(b"SUPER_SECRET_IRK_BYTES".to_vec()),
        };
        let eff_dbg = format!("{secret_eff:?}");
        assert!(!eff_dbg.contains("SUPER_SECRET") && eff_dbg.contains("redacted"));

        let cmd = FleetCommand::AdminUnlock {
            passphrase: crate::fleet::crypto::SecretText::new("my-top-secret-pw".into()),
            stay_signed_in: false,
        };
        let cmd_dbg = format!("{cmd:?}");
        assert!(!cmd_dbg.contains("my-top-secret-pw") && cmd_dbg.contains("redacted"));

        let admin1 = admin_for(5);
        let admin2 = admin_for(6);
        let f1 = fleet_with_epoch(
            5,
            1,
            1,
            1_000,
            &admin1,
            vec![],
            &[(addr(1), "xps"), (addr(2), "gram")],
        );
        let link = crate::fleet::envelope::AdminRotationLink::sign(
            FleetId::new([5; 16]),
            &admin1,
            admin2.public(),
        );
        let f2 = fleet_with_epoch(
            5,
            2,
            2,
            2_000,
            &admin2,
            vec![link],
            &[(addr(1), "xps"), (addr(2), "gram")],
        );

        // Session-only (persisted: false) admin rotation must NOT queue Effect::ClearAdminKey.
        let mut session_only = make_daemon("xps", 1, None, None);
        session_only.restore_fleet(f1.clone());
        session_only.set_admin_session(
            Some(crate::fleet::envelope::AdminSession {
                keypair: admin1.clone(),
                wrap_key: crate::fleet::envelope::AdminWrapKey::from_parts(
                    [1; 32],
                    [2; 16],
                    crate::fleet::envelope::KDF_PROFILE_TEST_FAST,
                ),
            }),
            false,
        );
        session_only.effects.queued.clear();
        session_only.restore_fleet(f2.clone());
        assert!(!session_only.admin_unlocked());
        assert!(!session_only
            .effects
            .queued
            .iter()
            .any(|e| matches!(e, Effect::ClearAdminKey { .. })));

        // Persisted (persisted: true) admin rotation MUST queue Effect::ClearAdminKey and retry on failure.
        let mut persisted = make_daemon("xps", 1, None, None);
        persisted.restore_fleet(f1);
        persisted.set_admin_session(
            Some(crate::fleet::envelope::AdminSession {
                keypair: admin1,
                wrap_key: crate::fleet::envelope::AdminWrapKey::from_parts(
                    [1; 32],
                    [2; 16],
                    crate::fleet::envelope::KDF_PROFILE_TEST_FAST,
                ),
            }),
            true,
        );
        persisted.effects.queued.clear();
        persisted.restore_fleet(f2);
        assert!(!persisted.admin_unlocked());
        let first_clear_id = persisted
            .effects
            .queued
            .iter()
            .find_map(|e| match e {
                Effect::ClearAdminKey { id } => Some(*id),
                _ => None,
            })
            .expect("ClearAdminKey queued");
        persisted.effects.queued.clear();
        persisted.step(Input::AdminKeyCleared { id: first_clear_id, ok: false }, at(1_000));
        let before = persisted.step(Input::Tick, at(1_500));
        assert!(!before.effects.iter().any(|e| matches!(e, Effect::ClearAdminKey { .. })));
        let retry = persisted.step(Input::Tick, at(2_200));
        let retry_id = retry
            .effects
            .iter()
            .find_map(|e| match e {
                Effect::ClearAdminKey { id } => Some(*id),
                _ => None,
            })
            .expect("ClearAdminKey retried after backoff");
        assert_ne!(retry_id, first_clear_id);
        persisted.step(Input::AdminKeyCleared { id: retry_id, ok: true }, at(2_300));
        let after = persisted.step(Input::Tick, at(10_000));
        assert!(!after.effects.iter().any(|e| matches!(e, Effect::ClearAdminKey { .. })));
    }

    #[test]
    fn higher_epoch_revocation_during_in_flight_persist_is_persisted_before_clearing() {
        let mbp = addr(3);
        let admin = admin_for(5);
        let epoch2 = fleet_with_epoch(
            5,
            7,
            2,
            2_000,
            &admin,
            vec![],
            &[(addr(1), "xps"), (mbp, "omarchy-mbp")],
        );
        let mut d = Daemon::new("mbp");
        d.set_device_key(dev_key_for(mbp));
        d.set_local_address(Some(mbp));
        d.restore_fleet(epoch2.clone());

        let rev3 = crate::fleet::envelope::RevocationNotice::sign(
            epoch2.id,
            3,
            mbp,
            dev_key_for(mbp).public(),
            &admin,
            vec![],
        )
        .seal_for(dev_key_for(mbp).public())
        .unwrap();
        let rev5 = crate::fleet::envelope::RevocationNotice::sign(
            epoch2.id,
            5,
            mbp,
            dev_key_for(mbp).public(),
            &admin,
            vec![],
        )
        .seal_for(dev_key_for(mbp).public())
        .unwrap();

        assert!(d.apply_revoked(rev3, at(1_000).mono));
        let out1 = d.step(Input::Tick, at(1_000));
        let id3 = out1
            .effects
            .iter()
            .find_map(|e| match e {
                Effect::PersistRevocation { id, entry } if entry.notice.epoch == 3 => Some(*id),
                _ => None,
            })
            .unwrap();
        // Newer epoch 5 revocation arrives while epoch 3 write is still in flight.
        assert!(d.apply_revoked(rev5, at(1_100).mono));
        // Epoch 3 persistence completes, but daemon must immediately persist epoch 5 before clearing!
        let out2 = d.step(Input::RevocationPersisted { id: id3, ok: true }, at(1_200));
        assert!(d.revocation_pending());
        assert!(d.membership.fleet().is_some());
        let id5 = out2
            .effects
            .iter()
            .find_map(|e| match e {
                Effect::PersistRevocation { id, entry } if entry.notice.epoch == 5 => Some(*id),
                _ => None,
            })
            .expect("must persist higher epoch 5 before completing revocation");
        assert_ne!(id5, id3);
        d.step(Input::RevocationPersisted { id: id5, ok: true }, at(1_300));
        assert!(!d.revocation_pending());
        assert!(d.membership.fleet().is_none());
    }

    #[test]
    fn keyring_loaded_merges_accessory_keys_and_ignores_late_invalid_when_unlocked() {
        let mut d = Daemon::new("xps");
        let a1 = addr(10);
        let a2 = addr(11);
        let k1 = AccessoryKeys { irk: [1; 16], encryption: [2; 16] };
        let k2 = AccessoryKeys { irk: [3; 16], encryption: [4; 16] };
        d.membership.accessory_keys.insert(a2, k2.clone());
        // Already unlocked (e.g. freshly reset): a late Load::Invalid must be ignored.
        d.keyring_loaded(
            crate::linux::keyring::Load::Invalid("stale corrupt".into()),
            None,
            Vec::new(),
        );
        assert!(!d.membership.is_unavailable());

        // When unlocking from unavailable, loaded keys merge with existing in-memory keys and
        // re-queue KEYS_ITEM so neither pair is erased.
        d.membership.mark_unavailable(false);
        d.effects.queued.clear();
        d.keyring_loaded(
            crate::linux::keyring::Load::Missing { device_key: dev_key_for(addr(1)) },
            Some(BTreeMap::from([(a1, k1.clone())])),
            Vec::new(),
        );
        assert_eq!(d.membership.accessory_keys.get(&a1), Some(&k1));
        assert_eq!(d.membership.accessory_keys.get(&a2), Some(&k2));
        assert!(d.effects.queued.iter().any(|e| matches!(
            e,
            Effect::WriteSecret { name, .. } if name == crate::linux::keyring::KEYS_ITEM
        )));
    }

    #[test]
    fn suspended_member_retires_all_queued_letters_and_emits_no_advertisements() {
        let mbp = addr(3);
        let admin = admin_for(5);
        let epoch2 = fleet_with_epoch(
            5,
            7,
            2,
            2_000,
            &admin,
            vec![],
            &[(addr(1), "xps"), (mbp, "omarchy-mbp")],
        );
        let mut d = Daemon::new("mbp");
        d.set_device_key(dev_key_for(mbp));
        d.set_local_address(Some(mbp));
        d.restore_fleet(epoch2.clone());

        // Queue multi-fragment letter, repeat, and presence, and get on air.
        d.send(addr(1), Letter::RosterSync { envelope: epoch2.raw_envelope.clone() });
        let first = d.step(Input::Tick, at(2_000));
        assert!(first.effects.iter().any(|e| matches!(e, Effect::Advertise(_))));

        // Accepting revocation must retire all queued letters/repeats/presence and release air.
        let rev = crate::fleet::envelope::RevocationNotice::sign(
            epoch2.id,
            3,
            mbp,
            dev_key_for(mbp).public(),
            &admin,
            vec![],
        )
        .seal_for(dev_key_for(mbp).public())
        .unwrap();
        assert!(d.apply_revoked(rev, at(2_100).mono));
        let suspended = d.step(Input::Tick, at(2_200));
        assert!(suspended.effects.iter().any(|e| matches!(e, Effect::ReleaseAir)));
        assert!(!suspended.effects.iter().any(|e| matches!(e, Effect::Advertise(_))));

        // Subsequent ticks while suspended must emit zero BLE advertisements.
        for step_ms in [2_500, 3_000, 5_000, 10_000] {
            let out = d.step(Input::Tick, at(step_ms));
            assert!(
                !out.effects.iter().any(|e| matches!(e, Effect::Advertise(_))),
                "suspended member advertised at {step_ms}ms"
            );
        }
    }

    #[test]
    fn roster_commit_succeeds_independently_of_legacy_v1_cleanup_and_retries_cleanup() {
        let mut d = make_daemon("xps", 1, None, None);
        let f1 = fleet_with(5, 6, &[(addr(1), "xps"), (addr(2), "gram")]);
        let id = d.next_write_id();
        let inv = crate::types::InvitationId::new([0x44; 16]);
        d.queue_keyring_write(PendingWrite::Enrollment {
            id,
            invitation: inv,
            fleet: f1,
            admin: None,
        });
        d.effects.queued.clear();

        // Roster write succeeded, but deleting legacy fleet-v1 failed: roster MUST commit and
        // ClearLegacyV1 must be queued and retried independently.
        let out = d.step(
            Input::KeyringWriteResult {
                id,
                ok: true,
                admin_persisted: false,
                legacy_v1_clear_needed: true,
            },
            at(1_000),
        );
        assert!(d.membership.fleet().is_some());
        let clear_id = out
            .effects
            .iter()
            .find_map(|e| match e {
                Effect::ClearLegacyV1 { id } => Some(*id),
                _ => None,
            })
            .expect("ClearLegacyV1 queued");
        d.step(Input::LegacyV1Cleared { id: clear_id, ok: false }, at(1_100));
        let before = d.step(Input::Tick, at(1_500));
        assert!(!before.effects.iter().any(|e| matches!(e, Effect::ClearLegacyV1 { .. })));
        let retry = d.step(Input::Tick, at(2_200));
        let retry_id = retry
            .effects
            .iter()
            .find_map(|e| match e {
                Effect::ClearLegacyV1 { id } => Some(*id),
                _ => None,
            })
            .expect("ClearLegacyV1 retried after backoff");
        d.step(Input::LegacyV1Cleared { id: retry_id, ok: true }, at(2_300));
        let after = d.step(Input::Tick, at(10_000));
        assert!(!after.effects.iter().any(|e| matches!(e, Effect::ClearLegacyV1 { .. })));
    }

    #[test]
    fn forget_and_unpaired_remove_stored_accessory_keys_and_tracked_state() {
        let pods1 = addr(20);
        let pods2 = addr(21);
        let mut d = make_daemon("xps", 1, None, Some(pods1));
        let k1 = AccessoryKeys { irk: [1; 16], encryption: [2; 16] };
        let k2 = AccessoryKeys { irk: [3; 16], encryption: [4; 16] };
        d.membership.accessory_keys.insert(pods1, k1);
        d.membership.accessory_keys.insert(pods2, k2.clone());
        d.tracked.insert(pods2, Accessory::default());

        // Unpairing a non-selected tracked pair deletes its keys and tracked entry.
        let out_unpair = d.step(Input::Unpaired { address: pods2 }, at(1_000));
        assert!(!d.membership.accessory_keys.contains_key(&pods2));
        assert!(!d.tracked.contains_key(&pods2));
        assert!(d.membership.accessory_keys.contains_key(&pods1));
        assert!(out_unpair.effects.iter().any(|e| matches!(
            e,
            Effect::WriteSecret { name, .. } if name == crate::linux::keyring::KEYS_ITEM
        )));

        // Forgetting the selected pair removes its keys and writes the now-empty KEYS_ITEM.
        let out_forget = d.step(Input::Command(Command::Forget), at(2_000));
        assert!(d.membership.accessory_keys.is_empty());
        assert_eq!(d.config.accessory, None);
        assert!(out_forget.effects.iter().any(|e| matches!(
            e,
            Effect::WriteSecret { name, bytes }
                if name == crate::linux::keyring::KEYS_ITEM
                    && crate::linux::keyring::decode_keys(bytes) == Some(BTreeMap::new())
        )));
    }

    #[test]
    fn sole_member_waits_for_its_own_controller_and_device_key() {
        let local = addr(1);
        let solo = fleet_with(5, 6, &[(local, "xps")]);
        let mut d = Daemon::new("xps");
        d.set_device_key(dev_key_for(local));
        d.restore_saved_fleet(solo.clone(), None);
        assert!(d.fleet_keys().is_none());
        d.step(Input::Controller(addr(2)), at(100));
        assert!(d.fleet_keys().is_none());
        d.step(Input::Controller(local), at(200));
        assert!(d.fleet_keys().is_some());
        assert!(!d.membership.needs_revalidation());

        let mut other = make_daemon("other", 1, None, None);
        other.set_device_key(dev_key_for(addr(2)));
        other.restore_saved_fleet(solo, None);
        assert!(other.fleet_keys().is_none());
    }

    #[test]
    fn suspended_member_relays_only_its_saved_envelope_to_a_lagging_member() {
        let (local, peer) = (addr(1), addr(2));
        let mut saved = fleet_with_epoch(
            5,
            7,
            2,
            200,
            &admin_for(5),
            vec![],
            &[(local, "xps"), (peer, "gram")],
        );
        saved.old_keys.push_back(GroupKey::new([6; 32]));
        let old = FleetKeys { id: saved.id.bytes(), key: [6; 32] };
        let now = at(1_000);
        let presence = |address| beacon_ad(address, [4; 16], 1, now.unix, &old);
        let mut d = make_daemon("xps", 1, None, None);
        d.restore_saved_fleet(saved.clone(), None);
        assert!(!d.check_stale_epoch_presence(&presence(addr(3)), now));
        assert!(d.outbox.is_empty());
        let stale = presence(peer);
        assert!(d.check_stale_epoch_presence(&stale, now));
        assert!(d.check_stale_epoch_presence(&stale, now));
        assert!(matches!(d.outbox.as_slice(), [(to, Letter::RosterSync { envelope })]
            if *to == peer && envelope == &saved.raw_envelope));
        assert!(d.fleet_keys().is_none());

        let mut locked = make_daemon("xps", 1, None, None);
        locked.restore_saved_fleet(saved, None);
        locked.membership.mark_unavailable(false);
        assert!(!locked.check_stale_epoch_presence(&stale, now));
        assert!(locked.outbox.is_empty());
    }

    #[test]
    fn startup_restored_fleet_requires_fresh_membership_confirmation_before_activating() {
        let mut d = Daemon::new("mbp");
        let mbp = addr(3);
        let xps = addr(1);
        d.set_device_key(dev_key_for(mbp));
        d.set_local_address(Some(mbp));
        let f = fleet_with(5, 6, &[(xps, "xps"), (mbp, "mbp")]);
        let keys = FleetKeys { id: f.id.bytes(), key: *f.key.as_bytes() };

        // Restoring a saved fleet on startup keeps fleet operations suspended until confirmed.
        let envelope = f.raw_envelope.clone();
        d.restore_saved_fleet(f, None);
        assert!(d.membership.needs_revalidation());
        assert!(!d.fleet_active());
        assert!(d.fleet_keys().is_none());
        assert_eq!(d.status_value(at(1_000))["fleet"]["enrolled"], false);
        assert_eq!(d.status_value(at(1_000))["fleet"]["revalidating"], true);
        assert!(d.outbox.is_empty(), "restoration must not push an unsolicited roster");
        assert!(d.apply_roster_sync(xps, envelope, at(1_200)));
        assert!(d.outbox.is_empty(), "un-revalidated host must not send same-epoch RosterAck");

        let peer_beacon = beacon_ad(xps, [9; 16], 1, at(1_500).unix, &keys);
        let out = d.step(Input::Advertisement(peer_beacon), at(1_500));
        assert!(d.membership.needs_revalidation());
        assert!(d.fleet_keys().is_none());
        assert!(!d.peer_current_epoch_seen.contains_key(&xps));
        let mbp_beacon = advertised(&out.effects).to_vec();
        let dec = FleetBeacon::decode(&mbp_beacon, &keys, Some(xps), at(1_500).unix).unwrap();
        let ch = dec.challenge.expect("paused beacon must emit broadcast challenge");

        let mut peer = make_daemon("xps", 1, None, None);
        let saved = d.saved_fleet().unwrap();
        peer.restore_saved_fleet(saved.clone(), None);
        let receipt = peer
            .sign_sealed_roster_ack(
                saved.id,
                saved.key.as_bytes(),
                saved.epoch,
                &saved.envelope_hash(),
                mbp,
                d.device_key.public(),
            )
            .unwrap();
        assert!(!d.on_roster_ack(xps, receipt, at(1_550)));
        assert!(d.fleet_keys().is_none());
        let peer_out = peer.step(Input::Advertisement(mbp_beacon), at(1_600));
        assert!(peer.fleet_keys().is_none(), "answering cannot activate the responder");
        let peer_reply = advertised(&peer_out.effects).to_vec();
        d.step(Input::Advertisement(peer_reply.clone()), at(1_700));
        assert!(d.fleet_keys().is_some());
        assert_eq!(d.status_value(at(1_700))["fleet"]["enrolled"], true);

        // Restoring saved fleet clears challenges so a prior startup proof cannot reactivate.
        d.restore_saved_fleet(saved, None);
        let _ = d.step(Input::Tick, at(1_800));
        d.step(
            Input::Advertisement(
                FleetBeacon {
                    sent: at(1_900).unix,
                    reporter: xps,
                    session: [9; 16],
                    seq: 99,
                    roster: None,
                    activity: None,
                    pod_state: None,
                    challenge: None,
                    proofs: vec![ProofEntry {
                        target_idx: 1,
                        challenge_id: ch.id,
                        tag: FleetBeacon::decode(&peer_reply, &keys, Some(mbp), at(1_600).unix)
                            .unwrap()
                            .proofs[0]
                            .tag,
                    }],
                }
                .encode(&keys)
                .unwrap(),
            ),
            at(1_900),
        );
        assert!(d.fleet_keys().is_none(), "a prior startup response was accepted");
    }

    #[test]
    fn startup_confirmation_requires_the_challenged_peer_exact_roster_and_live_request() {
        let mut d = make_daemon("gram", 2, None, None);
        let (peer, local, other) = (addr(1), addr(2), addr(3));
        let members = &[(peer, "xps"), (local, "gram"), (other, "mbp")];
        let saved = fleet_with(5, 6, members);
        let keys = FleetKeys { id: saved.id.bytes(), key: *saved.key.as_bytes() };
        d.restore_saved_fleet(saved.clone(), None);
        let (ch, _) = d.membership.ensure_broadcast_challenge(MonoMs(100), true).unwrap();
        let (cid, nonce) = (ch.id, ch.nonce);
        let my_idx = saved.member_index(local).unwrap();

        // Proof computed by `other` claiming to be `peer` (or sent by `other` with `peer`'s tag) fails.
        let wrong_tag = RosterChannel::new(&saved, &dev_key_for(other), other, local)
            .unwrap()
            .proof(&nonce)
            .unwrap();
        let forged = FleetBeacon {
            sent: at(200).unix,
            reporter: peer,
            session: [4; 16],
            seq: 1,
            roster: None,
            activity: None,
            pod_state: None,
            challenge: None,
            proofs: vec![ProofEntry { target_idx: my_idx, challenge_id: cid, tag: wrong_tag }],
        }
        .encode(&keys)
        .unwrap();
        d.step(Input::Advertisement(forged), at(200));
        assert!(d.fleet_keys().is_none());

        // Proof computed under a different roster hash fails.
        let different = fleet_with(5, 6, members);
        assert_ne!(different.envelope_hash(), saved.envelope_hash());
        let wrong_roster_tag = RosterChannel::new(&different, &dev_key_for(peer), peer, local)
            .unwrap()
            .proof(&nonce)
            .unwrap();
        let wrong_roster = FleetBeacon {
            sent: at(300).unix,
            reporter: peer,
            session: [4; 16],
            seq: 2,
            roster: None,
            activity: None,
            pod_state: None,
            challenge: None,
            proofs: vec![ProofEntry {
                target_idx: my_idx,
                challenge_id: cid,
                tag: wrong_roster_tag,
            }],
        }
        .encode(&keys)
        .unwrap();
        d.step(Input::Advertisement(wrong_roster), at(300));
        assert!(d.fleet_keys().is_none());

        // Expired challenge (>30s) fails even with a valid proof.
        let late = proof_beacon(&saved, peer, local, cid, &nonce, [4; 16], 3, at(60_000).unix);
        d.step(Input::Advertisement(late), at(60_000));
        assert!(d.fleet_keys().is_none());
    }

    #[test]
    fn startup_trio_requires_fresh_confirmation_from_every_other_member() {
        let mut d = make_daemon("mbp", 3, None, None);
        let (xps, gram, mbp) = (addr(1), addr(2), addr(3));
        let members = &[(xps, "xps"), (gram, "gram"), (mbp, "mbp")];
        let saved = fleet_with(5, 6, members);
        d.restore_saved_fleet(saved.clone(), None);

        // Confirming only one surviving peer leaves mbp suspended.
        let (ch1, _) = d.membership.ensure_broadcast_challenge(at(100).mono, true).unwrap();
        let (cid1, nonce1) = (ch1.id, ch1.nonce);
        d.step(
            Input::Advertisement(proof_beacon(
                &saved,
                gram,
                mbp,
                cid1,
                &nonce1,
                [2; 16],
                1,
                at(200).unix,
            )),
            at(200),
        );
        assert!(!d.fleet_active(), "single peer in a 3-member roster must not activate");
        assert!(d.fleet_keys().is_none());
        assert_eq!(d.status_value(at(200))["fleet"]["enrolled"], false);
        assert_eq!(d.status_value(at(200))["fleet"]["revalidating"], true);

        // If gram's confirmation expires before xps confirms, confirming xps alone still stays suspended.
        let after_window = at(200 + crate::fleet::members::CONFIRMATION_LEASE_MS + 1);
        d.expire_fleet(after_window.mono);
        let (ch2, _) = d.membership.ensure_broadcast_challenge(after_window.mono, true).unwrap();
        let (cid2, nonce2) = (ch2.id, ch2.nonce);
        let t_xps = at(after_window.mono.0 - T0_MONO + 100);
        d.step(
            Input::Advertisement(proof_beacon(
                &saved, xps, mbp, cid2, &nonce2, [1; 16], 1, t_xps.unix,
            )),
            t_xps,
        );
        assert!(!d.fleet_active(), "expired first peer confirmation must not combine with second");

        // Confirming gram freshly while xps's confirmation is still inside the window activates mbp.
        let t_gram2 = at(after_window.mono.0 - T0_MONO + 200);
        d.step(
            Input::Advertisement(proof_beacon(
                &saved,
                gram,
                mbp,
                cid2,
                &nonce2,
                [2; 16],
                2,
                t_gram2.unix,
            )),
            t_gram2,
        );
        assert!(d.fleet_active());
        assert!(d.fleet_keys().is_some());
    }

    #[test]
    fn confirmation_deadline_is_measured_from_request_even_with_a_late_reply() {
        let mut d = make_daemon("xps", 1, None, Some(addr(9)));
        let saved = fleet(5, 6);
        d.restore_saved_fleet(saved.clone(), None);
        let peer = addr(2);
        let (ch, _) = d.membership.ensure_broadcast_challenge(at(0).mono, true).unwrap();
        let (cid, nonce) = (ch.id, ch.nonce);
        d.step(
            Input::Advertisement(proof_beacon(
                &saved,
                peer,
                addr(1),
                cid,
                &nonce,
                [2; 16],
                1,
                at(5_900).unix,
            )),
            at(5_900),
        );
        assert!(d.is_fleet_peer(peer));
        assert!(d.admin_unlock_target(at(5_900)).is_ok());
        connect_ready(&mut d, Model::AirPodsMax2, at(28_000));
        assert!(d.ready());
        d.step(Input::Tick, at(29_999));
        assert!(d.fleet_keys().is_some());
        let out = d.step(Input::Command(Command::Status), at(30_000));
        assert!(d.fleet_keys().is_none() && !d.is_fleet_peer(peer));
        assert!(d.admin_unlock_target(at(30_000)).is_err());
        assert_eq!(d.status_value(at(30_000))["fleet"]["revalidating"], true);
        assert!(d.ready());
        assert!(!out
            .effects
            .iter()
            .any(|e| matches!(e, Effect::Disconnect { .. } | Effect::PausePlayers(_))));
        assert!(d.saved_fleet().is_some());
    }

    #[test]
    fn suspend_discards_membership_confirmations_and_outstanding_challenges() {
        let mut d = make_daemon("xps", 1, Some((5, 6)), None);
        let peer = addr(2);
        let (ch, _) = d.membership.ensure_broadcast_challenge(at(15_000).mono, true).unwrap();
        let cid = ch.id;
        d.step(Input::Suspend, at(15_010));
        d.step(Input::Resume, at(15_020));
        assert!(!d.fleet_active());
        assert!(d.membership.confirm_peer_broadcast(peer, cid, at(15_030).mono).is_none());
        d.confirm_roster(at(15_040).mono);
        assert!(d.fleet_active());
    }

    #[test]
    fn startup_successor_requires_commit_and_its_own_confirmation() {
        let mut d = make_daemon("gram", 2, None, None);
        let saved = fleet(5, 6);
        d.restore_saved_fleet(saved.clone(), None);
        d.apply_fleet(saved).unwrap();
        assert!(d.fleet_keys().is_none(), "reapplying the same roster must stay suspended");
        let members = &[(addr(1), "xps"), (addr(2), "gram")];
        let same_epoch = fleet_with_epoch(5, 6, 1, 500, &admin_for(5), vec![], members);
        assert!(!d.apply_roster_sync(addr(1), same_epoch.raw_envelope, at(500)));
        let next = fleet_with_epoch(5, 7, 2, 900, &admin_for(5), vec![], members);
        for ok in [false, true] {
            assert!(d.apply_roster_sync(addr(1), next.raw_envelope.clone(), at(1_000)));
            let id = d.pending_write.as_ref().unwrap().write_id().unwrap();
            assert!(d.fleet_keys().is_none());
            d.finish_keyring_write(id, ok, false, false, at(1_000).mono);
            assert!(!d.fleet_active());
            assert!(d.fleet_keys().is_none());
            assert_eq!(d.saved_fleet().unwrap().epoch, if ok { 2 } else { 1 });
        }
        d.confirm_roster(at(1_500).mono);
        assert!(d.fleet_active());
    }

    #[test]
    fn same_epoch_roster_swap_rebuilds_confirmations_and_retires_old_traffic() {
        let mut d = make_daemon("xps", 1, None, None);
        let (xps, gram, mbp) = (addr(1), addr(2), addr(3));
        let admin = admin_for(5);
        let pair = &[(xps, "xps"), (gram, "gram")];
        let trio = &[(xps, "xps"), (gram, "gram"), (mbp, "mbp")];
        let initial = fleet_with_epoch(5, 6, 2, 1_000, &admin, vec![], pair);
        let winning = fleet_with_epoch(5, 6, 2, 2_000, &admin, vec![], trio);
        assert_eq!(initial.epoch, winning.epoch);
        assert_eq!(initial.key, winning.key);
        assert_ne!(initial.envelope_hash(), winning.envelope_hash());

        // Start active on the initial epoch-2 roster with unlocked admin, active lease, and queued air slot.
        d.apply_fleet_with_admin(
            initial.clone(),
            Some(UnlockedAdmin::session(
                AdminSession {
                    keypair: admin.clone(),
                    wrap_key: crate::fleet::envelope::AdminWrapKey::from_parts(
                        [215; 32],
                        [5; 16],
                        crate::fleet::envelope::KDF_PROFILE_TEST_FAST,
                    ),
                },
                at(1_000).mono,
            )),
        )
        .unwrap();
        d.confirm_roster(at(1_000).mono);
        d.peer_current_epoch_seen.insert(gram, at(1_000).mono);
        d.outbound.push(gram, b"stale".to_vec(), crate::fleet::radio::RepeatKind::Terminal);
        d.outbound.note_source(xps, || Some([7; 8]));
        assert!(matches!(d.outbound.due(at(1_000).mono), crate::fleet::radio::Duty::Publish(_)));
        assert!(d.fleet_active() && d.admin_unlocked());

        // Accept and commit the winning same-epoch roster with the same group key but a new hash.
        assert!(d.apply_roster_sync(gram, winning.raw_envelope.clone(), at(2_000)));
        let id = d.pending_write.as_ref().unwrap().write_id().unwrap();
        d.effects.queued.clear();
        d.finish_keyring_write(id, true, false, false, at(2_000).mono);

        assert_eq!(d.saved_fleet().unwrap().envelope_hash(), winning.envelope_hash());
        assert!(!d.fleet_active(), "same-epoch swap must rebuild confirmations");
        assert!(d.fleet_keys().is_none());
        assert!(!d.admin_unlocked(), "admin actions must pause until new roster confirms");
        assert!(d.peer_current_epoch_seen.is_empty());
        assert!(d.effects.queued.iter().any(|e| matches!(e, Effect::ReleaseAir)));
        assert_eq!(d.status_value(at(2_000))["fleet"]["enrolled"], false);
        assert_eq!(d.status_value(at(2_000))["fleet"]["revalidating"], true);

        // Confirming only gram on the new roster hash must leave xps suspended (mbp missing).
        let (ch, _) = d.membership.ensure_broadcast_challenge(at(2_100).mono, true).unwrap();
        let (cid, nonce) = (ch.id, ch.nonce);
        d.step(
            Input::Advertisement(proof_beacon(
                &winning,
                gram,
                xps,
                cid,
                &nonce,
                [2; 16],
                1,
                at(2_200).unix,
            )),
            at(2_200),
        );
        assert!(!d.fleet_active() && d.fleet_keys().is_none() && !d.admin_unlocked());

        // Confirming mbp on the new roster hash too activates fleet and admin.
        d.step(
            Input::Advertisement(proof_beacon(
                &winning,
                mbp,
                xps,
                cid,
                &nonce,
                [3; 16],
                1,
                at(2_400).unix,
            )),
            at(2_400),
        );
        assert!(d.fleet_active() && d.fleet_keys().is_some() && d.admin_unlocked());
    }

    #[test]
    fn shared_key_presence_cannot_populate_peer_current_epoch_seen_or_prune_chain() {
        let (xps, gram, mbp) = (addr(1), addr(2), addr(3));
        let admin1 = admin_for(5);
        let admin2 = admin_for(6);
        let link = crate::fleet::envelope::AdminRotationLink::sign(
            FleetId::new([5; 16]),
            &admin1,
            admin2.public(),
        );
        let trio = &[(xps, "xps"), (gram, "gram"), (mbp, "mbp")];
        let epoch2 = fleet_with_epoch(5, 7, 2, 2_000, &admin2, vec![link], trio);

        let mut d = make_daemon("xps", 1, None, None);
        d.restore_saved_fleet(epoch2.clone(), None);
        d.confirm_roster(at(2_000).mono);
        d.on_admin_unlocked(
            AdminSession {
                keypair: admin2.clone(),
                wrap_key: crate::fleet::envelope::AdminWrapKey::from_parts(
                    [206; 32],
                    [6; 16],
                    crate::fleet::envelope::KDF_PROFILE_TEST_FAST,
                ),
            },
            false,
            at(2_000),
        );
        // Clear pairwise confirmation tracking to simulate gram being offline while mbp spoofs
        // gram's address using the shared group key.
        d.peer_current_epoch_seen.clear();
        let keys = d.fleet_keys().unwrap();
        let spoofed_gram_presence = beacon_ad(gram, [9; 16], 1, at(2_100).unix, &keys);
        d.step(Input::Advertisement(spoofed_gram_presence), at(2_100));
        assert!(
            !d.peer_current_epoch_seen.contains_key(&gram),
            "shared-key presence must never mark a peer as caught up at the current epoch"
        );
        let target = d.rotation_target(Some(mbp), false, None, at(2_200)).unwrap();
        assert!(
            !target.prune_chain,
            "admin_key_chain must not be pruned when gram only appeared via shared-key presence"
        );
    }

    #[test]
    fn keyring_lock_while_revalidating_retires_traffic_and_missing_load_never_resurrects_fleet() {
        let (xps, gram) = (addr(1), addr(2));
        let mut d = make_daemon("xps", 1, None, None);
        let saved = fleet(5, 6);
        d.restore_saved_fleet(saved.clone(), None);
        assert!(!d.fleet_active() && d.membership.needs_revalidation());
        // Queue outbound traffic while revalidating and start an enrollment.
        d.outbound.push(gram, b"sync".to_vec(), crate::fleet::radio::RepeatKind::RosterSync);
        d.outbound.note_source(xps, || Some([7; 8]));
        assert!(matches!(d.outbound.due(at(100).mono), crate::fleet::radio::Duty::Publish(_)));

        let out = d.step(Input::KeyringLocked(true), at(200));
        assert!(out.effects.iter().any(|e| matches!(e, Effect::ReleaseAir)));
        assert!(d.membership.is_unavailable());

        // Authoritative Load::Missing must NOT resurrect the cached fleet.
        d.step(
            Input::KeyringLoaded {
                load: crate::linux::keyring::Load::Missing { device_key: dev_key_for(xps) },
                keys: None,
                revocations: vec![],
            },
            at(300),
        );
        assert!(!d.membership.is_unavailable());
        assert!(d.saved_fleet().is_none());
    }

    #[test]
    fn session_only_admin_expires_on_ttl_suspend_and_keyring_lock() {
        let mut d = make_daemon("xps", 1, Some((5, 6)), None);
        let session = AdminSession {
            keypair: admin_for(5),
            wrap_key: crate::fleet::envelope::AdminWrapKey::from_parts(
                [215; 32],
                [5; 16],
                crate::fleet::envelope::KDF_PROFILE_TEST_FAST,
            ),
        };
        assert!(d.on_admin_unlocked(session.clone(), false, at(1_000)));
        assert!(d.admin_unlocked());
        // Keep confirmation alive past admin TTL to verify independent monotonic bound.
        let expiry_t = 1_000 + crate::fleet::members::ADMIN_SESSION_TTL_MS;
        d.confirm_roster(at(expiry_t - 1_000).mono);
        d.step(Input::Tick, at(expiry_t - 1));
        assert!(d.admin_unlocked());
        d.step(Input::Tick, at(expiry_t));
        assert!(!d.admin_unlocked(), "session-only admin must fail closed at TTL");

        // Suspend must clear session-only admin even after confirmation resumes.
        assert!(d.on_admin_unlocked(session.clone(), false, at(expiry_t + 100)));
        d.step(Input::Suspend, at(expiry_t + 200));
        d.step(Input::Resume, at(expiry_t + 300));
        d.confirm_roster(at(expiry_t + 400).mono);
        assert!(!d.admin_unlocked(), "session-only admin must not survive suspend");

        // Keyring lock must clear session-only admin even after unlock + confirmation.
        assert!(d.on_admin_unlocked(session, false, at(expiry_t + 500)));
        d.step(Input::KeyringLocked(true), at(expiry_t + 600));
        d.step(Input::KeyringLocked(false), at(expiry_t + 700));
        d.confirm_roster(at(expiry_t + 800).mono);
        assert!(!d.admin_unlocked(), "session-only admin must not survive keyring lock");
    }

    #[test]
    fn roster_sync_rejects_revoked_and_unbound_rosters_before_keyring_write() {
        let (xps, gram, mbp) = (addr(1), addr(2), addr(3));
        let admin = admin_for(5);
        let pair = &[(xps, "xps"), (gram, "gram")];
        let epoch1 = fleet_with_epoch(5, 6, 1, 100, &admin, vec![], pair);
        let epoch2 = fleet_with_epoch(5, 7, 2, 200, &admin, vec![], pair);

        let mut d = make_daemon("xps", 1, None, None);
        d.restore_saved_fleet(epoch1, None);
        d.confirm_roster(at(100).mono);
        // Install a local revocation for epoch 3 so epoch 2 is revoked.
        let notice = crate::fleet::envelope::RevocationNotice::sign(
            FleetId::new([5; 16]),
            3,
            xps,
            dev_key_for(xps).public(),
            &admin,
            vec![],
        );
        d.restore_revocations(vec![crate::linux::keyring::StoredRevocation {
            fleet_id: FleetId::new([5; 16]),
            device_pk: dev_key_for(xps).public(),
            address: xps,
            notice,
        }]);
        assert!(!d.apply_roster_sync(gram, epoch2.raw_envelope.clone(), at(300)));
        assert!(d.pending_write.is_none(), "revoked RosterSync must not queue keyring write");

        // Local address mismatch in incoming roster must also be rejected before keyring write.
        let mut d2 = make_daemon("xps", 1, None, None);
        let e1 = fleet_with_epoch(5, 6, 1, 100, &admin, vec![], pair);
        d2.restore_saved_fleet(e1, None);
        d2.confirm_roster(at(100).mono);
        // Roster lists xps's x25519_pk under mbp's address instead of local xps address.
        let mismatched_body = crate::fleet::envelope::RosterBody {
            fleet_id: FleetId::new([5; 16]),
            epoch: 2,
            prev_hash: [0; 32],
            issued_at: at(200).unix,
            admin_pk: admin.public(),
            admin_keybox: AdminKeybox::wrap(
                "secret",
                FleetId::new([5; 16]),
                &admin,
                crate::fleet::envelope::KDF_PROFILE_TEST_FAST,
            )
            .unwrap(),
            admin_key_chain: vec![],
            members: vec![
                crate::fleet::envelope::RosterMember {
                    x25519_pk: dev_key_for(xps).public(),
                    address: mbp,
                    label: "xps".into(),
                },
                crate::fleet::envelope::RosterMember {
                    x25519_pk: dev_key_for(gram).public(),
                    address: gram,
                    label: "gram".into(),
                },
            ],
        };
        let raw = crate::fleet::envelope::seal_envelope(
            &mismatched_body,
            &GroupKey::new([7; 32]),
            &admin,
        )
        .unwrap();
        assert!(!d2.apply_roster_sync(gram, raw, at(300)));
        assert!(d2.pending_write.is_none());
    }

    #[test]
    fn revocation_pending_hides_all_authority_in_status_and_rejects_late_rotation_and_unlock() {
        let (xps, gram, pods) = (addr(1), addr(2), addr(9));
        let admin = admin_for(5);
        let mut d = make_daemon("xps", 1, Some((5, 6)), Some(pods));
        let session = AdminSession {
            keypair: admin.clone(),
            wrap_key: crate::fleet::envelope::AdminWrapKey::from_parts(
                [215; 32],
                [5; 16],
                crate::fleet::envelope::KDF_PROFILE_TEST_FAST,
            ),
        };
        assert!(d.on_admin_unlocked(session.clone(), true, at(100)));
        d.remember_activity(at(100));
        assert_eq!(d.status_value(at(100))["fleet"]["admin_persisted"], true);
        assert_eq!(d.status_value(at(100))["fleet"]["epoch"], 1);
        assert!(d.status_value(at(100))["fleet_preference"].is_object());

        // Enter revocation_pending via a valid RevocationNotice.
        let notice = crate::fleet::envelope::RevocationNotice::sign(
            FleetId::new([5; 16]),
            2,
            xps,
            dev_key_for(xps).public(),
            &admin,
            vec![],
        )
        .seal_for(dev_key_for(xps).public())
        .unwrap();
        assert!(d.apply_revoked(notice, at(200).mono));
        assert!(d.revocation_pending());
        assert!(d.membership.active_fleet().is_none());
        assert!(d.check_rejoin(gram).is_err());
        assert!(d.is_fleet_revoked(&d.saved_fleet().unwrap()));
        let st = d.status_value(at(200));
        assert_eq!(st["fleet"]["enrolled"], false);
        assert_eq!(st["fleet"]["admin_unlocked"], false);
        assert_eq!(st["fleet"]["admin_persisted"], false);
        assert_eq!(st["fleet"]["epoch"], 0);
        assert!(st["fleet_preference"].is_null());
        assert!(!d.on_admin_unlocked(session.clone(), true, at(200)));

        // Locking keyring during revocation_pending must not expose revoked members in devices.
        d.step(Input::KeyringLocked(true), at(250));
        let locked_st = d.status_value(at(250));
        let devs = locked_st["devices"].as_array().unwrap_or(&Vec::new()).clone();
        assert!(devs.iter().all(|row| row["address"] != gram.display()));
        assert!(locked_st["devices"].get(gram.display()).is_none());

        // Late apply_rotated_fleet must not wipe PendingWrite::Revocation or send letters.
        let next = fleet_with_epoch(5, 8, 2, 300, &admin, vec![], &[(xps, "xps"), (gram, "gram")]);
        assert!(!d.apply_rotated_fleet(
            next,
            Some(session),
            true,
            false,
            None,
            crate::linux::keyring::KeyringStoredFleet::for_test(),
            at(300),
        ));
        assert!(d.revocation_pending());
        assert!(d.outbox.is_empty());
    }

    #[test]
    fn radio_quiet_and_retire_leave_zero_stale_challenges_or_route_replies() {
        let (_xps, gram, pods) = (addr(1), addr(2), addr(9));
        let mut d = make_daemon("xps", 1, Some((5, 6)), Some(pods));
        d.route_air.reply = Some((gram, [1; 16], 1, (at(100).unix, vec![1, 2, 3])));

        // Suspend retires route_air.reply and suppresses beacon emission while radio_quiet.
        d.step(Input::Suspend, at(200));
        assert!(d.route_air.reply.is_none());
        let quiet = d.step(Input::Tick, at(20_000));
        assert!(quiet.effects.iter().all(|e| !matches!(e, Effect::Advertise(_))));

        // After resume, tick immediately emits a fresh paused beacon with a broadcast challenge.
        let resumed = d.step(Input::Resume, at(20_100));
        assert!(resumed.effects.iter().any(|e| matches!(e, Effect::Advertise(_))));
    }

    #[test]
    fn expired_peer_lease_rotates_broadcast_challenge_and_preserves_peer_proofs() {
        let (xps, gram, mbp) = (addr(1), addr(2), addr(3));
        let mut d = make_daemon("xps", 1, None, Some(addr(9)));
        let saved = fleet_with(5, 6, &[(xps, "xps"), (gram, "gram"), (mbp, "mbp")]);
        let keys = FleetKeys { id: saved.id.bytes(), key: *saved.key.as_bytes() };
        d.restore_saved_fleet(saved.clone(), None);

        // Emit initial challenge at t=1s and confirm both gram and mbp.
        let out0 = d.step(Input::Tick, at(1_000));
        let ch0 = FleetBeacon::decode(advertised(&out0.effects), &keys, Some(gram), at(1_000).unix)
            .unwrap()
            .challenge
            .unwrap();
        for (peer, ses) in [(gram, [2; 16]), (mbp, [3; 16])] {
            d.step(
                Input::Advertisement(proof_beacon(
                    &saved,
                    peer,
                    xps,
                    ch0.id,
                    &ch0.nonce,
                    ses,
                    1,
                    at(1_100).unix,
                )),
                at(1_100),
            );
        }
        assert!(d.fleet_active());

        // Rotate challenge at t=20s; mbp renews and sends its own challenge; gram does not renew.
        let out1 = d.step(Input::Tick, at(20_000));
        let ch1 = FleetBeacon::decode(advertised(&out1.effects), &keys, Some(mbp), at(20_000).unix)
            .unwrap()
            .challenge
            .unwrap();
        let mbp_nonce = [42; 16];
        let mbp_tag = RosterChannel::new(&saved, &dev_key_for(mbp), mbp, xps)
            .unwrap()
            .proof(&ch1.nonce)
            .unwrap();
        d.step(
            Input::Advertisement(
                FleetBeacon {
                    sent: at(20_100).unix,
                    reporter: mbp,
                    session: [3; 16],
                    seq: 2,
                    roster: None,
                    activity: None,
                    pod_state: None,
                    challenge: Some(ChallengeSection {
                        id: 7,
                        nonce: mbp_nonce,
                        confirmed_mask: 0,
                    }),
                    proofs: vec![ProofEntry { target_idx: 0, challenge_id: ch1.id, tag: mbp_tag }],
                }
                .encode(&keys)
                .unwrap(),
            ),
            at(20_100),
        );

        // At t=31.1s gram's lease expires and pauses xps, but xps still emits a paused beacon
        // carrying its broadcast challenge AND its proof for mbp's challenge!
        let expiry = at(1_000 + crate::fleet::members::CONFIRMATION_LEASE_MS + 100);
        let out = d.step(Input::Tick, expiry);
        assert!(d.membership.needs_revalidation());
        let dec =
            FleetBeacon::decode(advertised(&out.effects), &keys, Some(mbp), expiry.unix).unwrap();
        assert!(dec.challenge.is_some());
        assert!(dec.proofs.iter().any(|p| p.challenge_id == 7));
    }

    #[test]
    fn duplicate_route_request_during_pending_drop_link_never_replies_unavailable() {
        let (xps, gram, mbp, pods) = (addr(1), addr(2), addr(3), addr(9));
        let mut d = make_daemon("gram", 2, None, Some(pods));
        let saved = fleet_with(5, 6, &[(xps, "xps"), (gram, "gram"), (mbp, "mbp")]);
        let keys = FleetKeys { id: saved.id.bytes(), key: *saved.key.as_bytes() };
        d.restore_saved_fleet(saved, None);
        d.confirm_roster(at(1_000).mono);
        let xps_ses = [0x44; 16];
        let xps_pres = beacon_ad(xps, xps_ses, 1, at(1_000).unix, &keys);
        d.step(Input::Advertisement(xps_pres), at(1_000));
        connect_ready(&mut d, Model::AirPodsMax2, at(1_100));
        seat_peers(&mut d, vec![gram, mbp], Some(mbp), at(1_200));
        d.step(
            Input::Observation(Observation::PeerPlaying { address: mbp, playing: true }),
            at(1_200),
        );

        let gram_ses = d.routing_session(d.active_fleet().map(|f| f.id));
        let req = RouteMessage {
            kind: RouteKind::Request,
            result: Answer::Ok,
            source: xps,
            target: gram,
            source_session: xps_ses,
            target_session: gram_ses,
            sequence: 1,
            transaction: 1u64.to_be_bytes(),
            sent: at(2_000).unix,
            accessory: pods,
            retain: None,
        };
        d.hear_route(req.clone(), at(2_000));
        assert!(d.routing_busy());
        assert!(d.route_air.pending_admission.is_some());
        assert!(d.outbound.route.is_none());

        // Retried Route::Request arriving while DropLink is in flight must NOT reply Unavailable.
        d.hear_route(req, at(2_500));
        assert!(d.routing_busy());
        assert!(d.outbound.route.is_none());
    }

    #[test]
    fn airpods_max2_removal_hides_mic_and_rewear_restores_output_and_mic() {
        const MIC_STOP: [u8; 12] =
            [0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x00, 0x00, 0x02, 0x00, 0x03, 0x01];
        let pods = addr(9);
        let spk = "omarchy_speaker_tuning";
        let pods_sink = "bluez_output.09_02_03_04_05_06.1";
        let sinks = || vec![sink(spk, None, None), sink(pods_sink, Some(pods), Some("a2dp-sink"))];
        let mut d = make_daemon("xps", 1, None, Some(pods));
        d.accessory.sku = "A3454".into();
        connect_ready(&mut d, Model::AirPodsMax2, at(0));
        d.step(
            Input::Observation(Observation::HeadWear {
                primary: Some(true),
                secondary: Some(true),
            }),
            at(100),
        );
        let out = d.step(Input::Observation(Observation::Ownership(true)), at(200));
        assert!(out.effects.iter().any(|e| matches!(e, Effect::ShowMicrophone { .. })));

        // Active Google Meet output + mic capture on the AirPods Max 2.
        d.step(
            Input::Audio(graph(pods_sink, sinks(), vec![stream(10, pods_sink, "Brave", "brave")])),
            at(300),
        );
        d.step(
            Input::AudibleStreams(vec![AudibleStream {
                target: StreamTarget { id: 10, generation: 10 },
                initial: false,
            }]),
            at(400),
        );
        d.step(
            Input::Audio(graph(pods_sink, sinks(), vec![stream(10, pods_sink, "Brave", "brave")])),
            at(500),
        );
        d.step(Input::Microphone { streaming: true, muted: false }, at(500));
        assert!(d.output.wants_output() && d.microphone.capturing());

        // Lifting one cup keeps both output and microphone active.
        let out = d.step(
            Input::Observation(Observation::HeadWear {
                primary: Some(false),
                secondary: Some(true),
            }),
            at(1_000),
        );
        assert!(!out.effects.iter().any(|e| matches!(e, Effect::HideMicrophone)));
        let out = d.step(Input::Tick, at(2_500));
        assert!(d.output.wants_output() && d.microphone.capturing());
        assert!(!out.effects.iter().any(|e| matches!(e, Effect::HideMicrophone)));

        // Taking both cups off settles after 1s: output moves to PC speakers and mic hides + stops.
        let out = d.step(
            Input::Observation(Observation::HeadWear {
                primary: Some(false),
                secondary: Some(false),
            }),
            at(3_000),
        );
        assert!(!out.effects.iter().any(|e| matches!(e, Effect::HideMicrophone)));
        let out = d.step(Input::Tick, at(3_500));
        assert!(d.output.wants_output() && d.microphone.capturing());
        assert!(!out.effects.iter().any(|e| matches!(e, Effect::HideMicrophone)));

        let out = d.step(Input::Tick, at(4_000));
        assert!(!d.output.wants_output());
        assert!(!d.microphone.capturing());
        assert!(out.effects.iter().any(|e| matches!(e, Effect::HideMicrophone)));
        assert!(out.effects.iter().any(
            |e| matches!(e, Effect::WriteControl { bytes, .. } if bytes.as_slice() == MIC_STOP)
        ));
        assert!(out
            .effects
            .iter()
            .any(|e| matches!(e, Effect::SetDefaultSink { name } if name == spk)));
        assert!(out.effects.iter().any(|e| matches!(e, Effect::MoveStreams(m) if m.sink == spk)));

        // Even after audio stops on PC speakers, putting AirPods Max 2 back on restores both output and mic.
        d.step(Input::AudibleStreams(Vec::new()), at(4_500));
        d.step(Input::Audio(graph(spk, sinks(), Vec::new())), at(4_500));
        let out = d.step(
            Input::Observation(Observation::HeadWear {
                primary: Some(true),
                secondary: Some(true),
            }),
            at(6_000),
        );
        assert!(d.output.wants_output());
        assert!(out.effects.iter().any(|e| matches!(e, Effect::ShowMicrophone { .. })));
        assert!(out
            .effects
            .iter()
            .any(|e| matches!(e, Effect::SetDefaultSink { name } if name == pods_sink)));
    }

    #[test]
    fn manual_speaker_choice_survives_wear_but_rewear_overrides_even_across_link_drop() {
        let pods = addr(9);
        let spk = "omarchy_speaker_tuning";
        let pods_sink = "bluez_output.09_02_03_04_05_06.1";
        let sinks = || vec![sink(spk, None, None), sink(pods_sink, Some(pods), Some("a2dp-sink"))];
        let mut d = make_daemon("xps", 1, None, Some(pods));
        d.accessory.sku = "A3454".into();
        connect_ready(&mut d, Model::AirPodsMax2, at(0));
        d.step(
            Input::Observation(Observation::HeadWear {
                primary: Some(true),
                secondary: Some(true),
            }),
            at(100),
        );
        d.step(Input::Observation(Observation::Ownership(true)), at(200));
        d.step(
            Input::Audio(graph(pods_sink, sinks(), vec![stream(1, pods_sink, "Brave", "brave")])),
            at(300),
        );
        d.step(brave(true), at(350));
        d.step(
            Input::Audio(graph(pods_sink, sinks(), vec![stream(1, pods_sink, "Brave", "brave")])),
            at(400),
        );
        assert!(d.output.wants_output() && d.audio.routed);

        // User manually selects PC speakers in audio panel: releases route and hides AirPods mic.
        let out = d.step(
            Input::Audio(graph(spk, sinks(), vec![stream(1, spk, "Brave", "brave")])),
            at(1_000),
        );
        assert!(d.session.speaker_return.is_manual());
        assert!(!d.output.wants_output());
        assert!(out.effects.iter().any(|e| matches!(e, Effect::HideMicrophone)));

        // One-cup lift and new playback while still wearing keep the manual speaker choice.
        d.step(
            Input::Observation(Observation::HeadWear {
                primary: Some(false),
                secondary: Some(true),
            }),
            at(2_000),
        );
        d.step(
            Input::Observation(Observation::HeadWear {
                primary: Some(true),
                secondary: Some(true),
            }),
            at(3_500),
        );
        d.step(brave(false), at(4_000));
        d.step(brave(true), at(4_500));
        assert!(d.session.speaker_return.is_manual());
        assert!(!d.output.wants_output());

        // Taking them fully off alone keeps Manual; link bounce + putting them back on overrides it!
        d.step(brave(false), at(5_000));
        d.step(Input::Audio(graph(spk, sinks(), Vec::new())), at(5_100));
        d.step(
            Input::Observation(Observation::HeadWear {
                primary: Some(false),
                secondary: Some(false),
            }),
            at(6_000),
        );
        d.step(Input::Tick, at(7_500));
        assert!(d.session.speaker_return.is_manual());
        assert!(!d.output.wants_output());

        // Control link drops before the user puts the AirPods Max back on.
        let gen = d.connection.generation;
        d.step(Input::ControlSocket { up: false, generation: gen }, at(8_000));
        d.accessory.note_head_worn(true, at(9_000).mono);
        d.note_ears(at(9_000).mono);
        assert!(!d.session.speaker_return.is_manual());

        // Link reconnects within 15s and confirms local ownership: output + mic return to AirPods Max.
        connect_ready(&mut d, Model::AirPodsMax2, at(11_000));
        let out = d.step(Input::Observation(Observation::Ownership(true)), at(11_200));
        assert!(d.output.wants_output());
        assert!(out.effects.iter().any(|e| matches!(e, Effect::ShowMicrophone { .. })));
        assert!(out
            .effects
            .iter()
            .any(|e| matches!(e, Effect::SetDefaultSink { name } if name == pods_sink)));
    }

    #[test]
    fn manual_airpods_selection_in_audio_panel_claims_output_without_reverting_to_speakers() {
        let pods = addr(9);
        let spk = "omarchy_speaker_tuning";
        let pods_sink = "bluez_output.09_02_03_04_05_06.1";
        let sinks = || vec![sink(spk, None, None), sink(pods_sink, Some(pods), Some("a2dp-sink"))];
        let mut d = make_daemon("xps", 1, None, Some(pods));
        d.accessory.sku = "A3454".into();
        connect_ready(&mut d, Model::AirPodsMax2, at(0));
        d.step(
            Input::Observation(Observation::HeadWear {
                primary: Some(true),
                secondary: Some(true),
            }),
            at(100),
        );
        d.step(Input::Observation(Observation::Ownership(true)), at(200));
        // Simulate yielded/released idle state with speaker_return == None (e.g. after link bounce).
        d.step_back(at(300));
        assert!(
            !d.output.wants_output() && d.audio.yielded && !d.session.speaker_return.is_manual()
        );

        // Initial graph: both sinks exist, default is PC speakers.
        d.step(Input::Audio(graph(spk, sinks(), Vec::new())), at(400));

        // User manually clicks AirPods Max in Omarchy audio panel -> must stay claimed, NOT revert!
        let out = d.step(Input::Audio(graph(pods_sink, sinks(), Vec::new())), at(1_000));
        assert!(d.output.wants_output());
        assert!(!d.audio.yielded);
        assert!(!out
            .effects
            .iter()
            .any(|e| matches!(e, Effect::SetDefaultSink { name } if name == spk)));
        let tick = d.step(Input::Tick, at(2_000));
        assert!(d.output.wants_output());
        assert!(!tick
            .effects
            .iter()
            .any(|e| matches!(e, Effect::SetDefaultSink { name } if name == spk)));

        // Contrast: a newly appearing AirPods sink (WirePlumber auto-switch, !sink_existed) while idle
        // and unowned is still evicted back to speakers.
        let mut d2 = make_daemon("xps", 1, None, Some(pods));
        d2.step(Input::Audio(graph(spk, vec![sink(spk, None, None)], Vec::new())), at(0));
        let out = d2.step(Input::Audio(graph(pods_sink, sinks(), Vec::new())), at(1_000));
        assert!(!d2.output.wants_output());
        assert!(out
            .effects
            .iter()
            .any(|e| matches!(e, Effect::SetDefaultSink { name } if name == spk)));
    }

    #[test]
    fn stayer_observes_peer_route_handover_and_clears_on_join_or_expiry() {
        let (xps, mbp, gram, pods) = (addr(1), addr(2), addr(3), addr(9));
        let mut d = make_daemon("mbp", 2, None, Some(pods));
        d.restore_fleet(fleet_with(3, 0x11, &[(xps, "xps"), (mbp, "mbp"), (gram, "gram")]));
        connect_ready(&mut d, Model::AirPodsMax2, at(0));
        seat_peers(&mut d, vec![mbp, xps], Some(mbp), at(100));

        let req = RouteMessage {
            kind: RouteKind::Request,
            result: Answer::Ok,
            source: gram,
            target: xps,
            source_session: [7; 16],
            target_session: [8; 16],
            sequence: 1,
            transaction: 42u64.to_be_bytes(),
            sent: at(1_000).unix,
            accessory: pods,
            retain: None,
        };
        d.hear_route(req.clone(), at(1_000));
        assert_eq!(
            d.route_air.observed_handover.map(|h| (h.outgoing, h.incoming)),
            Some((xps, gram))
        );
        let st = crate::panel::status::project(&d, at(1_000));
        assert_eq!(st["fleet"]["routing"]["handover"]["outgoing"], xps.display());
        assert_eq!(st["fleet"]["routing"]["handover"]["incoming"], gram.display());

        // Admission failure clears the observed handover immediately.
        d.hear_route(
            RouteMessage {
                kind: RouteKind::Admission,
                result: Answer::Busy,
                source: xps,
                target: gram,
                ..req.clone()
            },
            at(1_500),
        );
        assert!(d.route_air.observed_handover.is_none());

        // Admission Ok with retain=mbp records handover; Gram joining clears it immediately.
        d.hear_route(
            RouteMessage {
                kind: RouteKind::Admission,
                result: Answer::Ok,
                source: xps,
                target: gram,
                retain: Some(mbp),
                ..req.clone()
            },
            at(2_000),
        );
        assert_eq!(
            d.route_air.observed_handover.map(|h| (h.outgoing, h.incoming)),
            Some((xps, gram))
        );
        seat_peers(&mut d, vec![mbp, gram], Some(mbp), at(2_500));
        assert!(d.route_air.observed_handover.is_none());

        // If incoming peer never joins, observed handover expires after OBSERVED_HANDOVER_MS.
        seat_peers(&mut d, vec![mbp, xps], Some(mbp), at(3_000));
        d.hear_route(RouteMessage { sent: at(3_000).unix, ..req.clone() }, at(3_000));
        assert!(d.route_air.observed_handover.is_some());
        d.step(Input::Tick, at(3_000 + OBSERVED_HANDOVER_MS));
        assert!(d.route_air.observed_handover.is_none());

        // Seated stayer catching only Route::Connection (e.g. missed Request/Admission under A2DP)
        // still records handover until incoming joins.
        d.hear_route(
            RouteMessage {
                kind: RouteKind::Connection,
                retain: Some(mbp),
                sent: at(20_000).unix,
                ..req.clone()
            },
            at(20_000),
        );
        assert_eq!(
            d.route_air.observed_handover.map(|h| (h.outgoing, h.incoming)),
            Some((xps, gram))
        );
        seat_peers(&mut d, vec![mbp, gram], Some(mbp), at(20_500));
        assert!(d.route_air.observed_handover.is_none());

        // Unseated 4th observer records handover via fresh_active_roster and clears on hear_roster.
        let dev4 = addr(4);
        let mut obs = make_daemon("dev4", 4, None, Some(pods));
        let keys = FleetKeys { id: [3; 16], key: [0x11; 32] };
        obs.restore_fleet(fleet_with(
            3,
            0x11,
            &[(xps, "xps"), (mbp, "mbp"), (gram, "gram"), (dev4, "dev4")],
        ));
        obs.step(
            Input::Advertisement(roster_ad(
                mbp,
                [5; 16],
                1,
                at(1_000).unix,
                pods,
                vec![mbp, xps],
                Some(mbp),
                RosterFlag::AudioIdle,
                &keys,
            )),
            at(1_000),
        );
        obs.hear_route(RouteMessage { sent: at(1_500).unix, ..req }, at(1_500));
        assert_eq!(
            obs.route_air.observed_handover.map(|h| (h.outgoing, h.incoming)),
            Some((xps, gram))
        );
        obs.step(
            Input::Advertisement(roster_ad(
                mbp,
                [5; 16],
                2,
                at(2_000).unix,
                pods,
                vec![mbp, gram],
                Some(mbp),
                RosterFlag::AudioIdle,
                &keys,
            )),
            at(2_000),
        );
        assert!(obs.route_air.observed_handover.is_none());
    }

    #[test]
    fn initial_solo_or_transient_pod_peers_never_ejects_retained_playing_peer() {
        let (xps, mbp, gram, pods) = (addr(1), addr(2), addr(3), addr(9));
        let mut d = make_daemon("xps", 1, None, Some(pods));
        let keys = FleetKeys { id: [3; 16], key: [0x11; 32] };
        d.restore_fleet(fleet_with(3, 0x11, &[(xps, "xps"), (mbp, "mbp"), (gram, "gram")]));
        // MBP broadcasts [gram, mbp] with MBP playing audio; Gram admits XPS retaining MBP.
        d.step(
            Input::Advertisement(roster_ad(
                mbp,
                [5; 16],
                1,
                at(1_000).unix,
                pods,
                vec![gram, mbp],
                Some(mbp),
                RosterFlag::Plain,
                &keys,
            )),
            at(1_000),
        );
        d.step(Input::Bluez(false), at(1_100));
        d.step(Input::Bluez(true), at(1_200));
        connect_ready(&mut d, Model::AirPodsMax2, at(1_500));
        let crate::fleet::route::Start::Sent { tx } = d.routing.start(gram) else {
            panic!("expected route start");
        };
        assert!(d.routing.admit(tx, Some(mbp)));

        // 1. Transient pod_peers missing local (or >2 peers) must not emit peer_list_updated_ms > 0
        //    with an empty connected_peers list.
        seat_peers(&mut d, vec![mbp], Some(mbp), at(1_600));
        let st = crate::panel::status::project(&d, at(1_600));
        assert_eq!(st["peer_list_updated_ms"], 0);
        assert_eq!(st["connected_peers"], serde_json::json!([mbp.display()]));

        // 2. Initial solo PodPeers([xps]) right after connect while MBP's BLE roster still lists
        //    [gram, mbp] must preserve MBP via solo_list_companion instead of dropping MBP.
        seat_peers(&mut d, vec![xps], None, at(1_700));
        let st = crate::panel::status::project(&d, at(1_700));
        assert!(st["peer_list_updated_ms"].as_u64().unwrap_or(0) > 0);
        assert_eq!(st["connected_peers"], serde_json::json!([mbp.display(), xps.display()]));

        // 3. Once the real 2-peer list [mbp, xps] arrives, a later genuine disconnect of MBP
        //    (PodPeers([xps])) drops MBP immediately.
        seat_peers(&mut d, vec![mbp, xps], Some(mbp), at(1_900));
        assert!(d.selected.pod_pair_seen);
        seat_peers(&mut d, vec![xps], None, at(2_200));
        let st = crate::panel::status::project(&d, at(2_200));
        assert_eq!(st["connected_peers"], serde_json::json!([xps.display()]));
    }

    #[test]
    fn paused_beacon_is_fail_closed_and_lazy_proof_removal_avoids_extra_tx() {
        let (xps, gram, mbp, pods) = (addr(1), addr(2), addr(3), addr(9));
        let fleet = fleet_with(3, 0x11, &[(xps, "xps"), (gram, "gram"), (mbp, "mbp")]);
        let keys = FleetKeys { id: fleet.id.bytes(), key: *fleet.key.as_bytes() };

        // Start xps paused (needs revalidation from gram AND mbp) with pods connected locally.
        let mut d = make_daemon("xps", 1, None, Some(pods));
        d.set_air_channels(3);
        connect_ready(&mut d, Model::AirPodsMax2, at(1_000));
        seat_peers(&mut d, vec![xps], Some(xps), at(1_100));
        d.restore_saved_fleet(fleet.clone(), None);
        assert!(d.membership.needs_revalidation());

        // 1. Paused TX must emit ONLY Challenge (NO Roster, Activity, or PodState).
        let out = d.step(Input::Tick, at(1_200));
        let tx = advertised(&out.effects);
        let decoded = FleetBeacon::decode(tx, &keys, Some(gram), at(1_200).unix).unwrap();
        assert!(decoded.challenge.is_some());
        assert!(decoded.roster.is_none());
        assert!(decoded.activity.is_none());
        assert!(decoded.pod_state.is_none());
        let xps_ch = decoded.challenge.unwrap();

        // 2. Paused RX: gram sends an active beacon with Roster + Activity + Challenge + Proof(gram->xps).
        //    Because mbp has NOT confirmed yet, xps must remain paused and REJECT gram's operational
        //    Roster and Activity sections (fail-closed!), while answering gram's challenge.
        let gram_ch = RosterChannel::new(&fleet, &dev_key_for(gram), gram, xps).unwrap();
        let gram_proof = gram_ch.proof(&xps_ch.nonce).unwrap();
        let gram_nonce = [0x44; 16];
        let gram_beacon = FleetBeacon {
            sent: at(1_300).unix,
            reporter: gram,
            session: [0x22; 16],
            seq: 1,
            roster: Some(RosterSection {
                accessory: pods,
                peers: vec![gram],
                audio_source: Some(gram),
                last_use: at(1_300).unix,
                flag: RosterFlag::Plain,
            }),
            activity: Some(ActivitySection { accessory: pods, owner: gram, at: at(1_300).unix }),
            pod_state: None,
            challenge: Some(ChallengeSection { id: 1, nonce: gram_nonce, confirmed_mask: 0 }),
            proofs: vec![ProofEntry { target_idx: 0, challenge_id: xps_ch.id, tag: gram_proof }],
        }
        .encode(&keys)
        .unwrap();
        let out2 = d.step(Input::Advertisement(gram_beacon), at(1_300));
        assert!(d.membership.needs_revalidation(), "still waiting on mbp");
        assert!(d.peers.fresh(at(1_300), pods).is_none(), "paused host must reject Roster");
        assert!(
            d.activity_preference.record(keys.id, pods).is_none(),
            "paused host must reject Activity"
        );
        // xps emits a paused beacon carrying ONLY Challenge + Proof(xps->gram).
        let tx2 = advertised(&out2.effects);
        let dec2 = FleetBeacon::decode(tx2, &keys, Some(gram), at(1_300).unix).unwrap();
        assert!(dec2.roster.is_none() && dec2.activity.is_none() && dec2.pod_state.is_none());
        assert_eq!(dec2.proofs.len(), 1);
        assert_eq!(dec2.proofs[0].target_idx, 1);

        // 3. Lazy proof removal: gram ACKs xps (bit 0 = 1) in confirmed_mask -> xps marks acked=true
        //    and MUST NOT emit a dedicated D-Bus beacon update just to drop the 18B proof!
        let gram_ack_beacon = FleetBeacon {
            sent: at(1_400).unix,
            reporter: gram,
            session: [0x22; 16],
            seq: 2,
            roster: None,
            activity: None,
            pod_state: None,
            challenge: Some(ChallengeSection { id: 1, nonce: gram_nonce, confirmed_mask: 1 << 0 }),
            proofs: Vec::new(),
        }
        .encode(&keys)
        .unwrap();
        let out3 = d.step(Input::Advertisement(gram_ack_beacon), at(1_400));
        assert!(
            out3.effects.iter().all(|e| !matches!(e, Effect::Advertise(_))),
            "ACK-only confirmed_mask must not trigger an extra D-Bus beacon update"
        );
        assert!(d.beacon_air.peer_challenges[&gram].acked);
    }

    #[test]
    fn early_transport_active_before_paired_reaches_streaming() {
        let pods = addr(9);
        let pods_sink = "bluez_output.09_02_03_04_05_06.1";
        let mut d = Daemon::new("mbp");
        d.set_local_address(Some(addr(1)));

        // BlueZ inventory emits Transport before Paired sets config.accessory.
        d.step(Input::Transport { accessory: pods, active: true }, at(0));
        d.step(Input::Paired { address: pods, name: "AirPods Max 2".into() }, at(10));
        assert!(
            d.selected.transport_active,
            "transport_active observed before Paired must hydrate on select_accessory"
        );

        d.step(Input::Bluez(true), at(20));
        d.step(Input::ControlSocket { up: true, generation: d.connection.generation }, at(30));
        d.step(Input::Observation(Observation::Ready), at(40));
        d.step(Input::Observation(Observation::Ownership(true)), at(50));
        d.step(
            Input::Outputs(vec![Output {
                name: pods_sink.into(),
                index: 1,
                address: Some(pods),
                profile: Some("a2dp-sink-sbc_xq".into()),
                state: SinkState::Running,
                muted: false,
                volume_percent: 80.0,
            }]),
            at(60),
        );
        d.step(
            Input::Audio(graph(
                pods_sink,
                vec![sink(pods_sink, Some(pods), Some("a2dp-sink-sbc_xq"))],
                vec![stream(1, pods_sink, "Spotify", "")],
            )),
            at(70),
        );
        d.step(
            Input::Player { service: "org.mpris.MediaPlayer2.spotify".into(), playing: Some(true) },
            at(80),
        );
        let progress = d.lifecycle.progress();
        assert_eq!(progress.state, crate::pods::lifecycle::State::Streaming);
        assert_eq!(progress.waiting_for, "");
    }

    #[test]
    fn activity_hands_over_seated_fleet_peer_while_iphone_plays_but_blocks_unseated_direct_open() {
        let (xps, gram, iphone, pods) = (addr(1), addr(2), addr(7), addr(9));
        let keys = FleetKeys { id: [3; 16], key: [0x11; 32] };
        let t0 = clock();

        let mut d = make_daemon("gram", 2, None, Some(pods));
        d.restore_fleet(fleet_with(3, 0x11, &[(xps, "xps"), (gram, "gram")]));

        // 1. iPhone playing with XPS confirmed in the second seat -> activity on Gram hands over XPS.
        let with_xps = roster_ad(
            xps,
            [8; 16],
            1,
            t0.unix,
            pods,
            vec![iphone, xps],
            Some(iphone),
            RosterFlag::Plain,
            &keys,
        );
        d.step(Input::Advertisement(with_xps), t0);
        let t1 = Clock::new(t0.mono.0 + 100, t0.unix.0 + 100);
        let r = d.step(Input::Command(Command::Activity), t1);
        assert_eq!(r.reply.as_deref(), Some("accepted\n"));
        assert_eq!(d.routing.phase, Phase::WaitingAdmission);
        assert_eq!(d.routing.peer, Some(xps));
        assert!(d.session.pending_join.is_background());

        // 2. iPhone playing with NO fleet peer seated -> activity on Gram stays ignored (no direct open).
        let mut d2 = make_daemon("gram", 2, None, Some(pods));
        d2.restore_fleet(fleet_with(3, 0x11, &[(xps, "xps"), (gram, "gram")]));
        d2.step(Input::Advertisement(beacon_ad(xps, [8; 16], 1, t0.unix, &keys)), t0);
        d2.accessory.ownership = Evidence::fresh(false, t0.mono);
        d2.accessory.source = Evidence::fresh(
            crate::pods::reports::SourceReport { local: false, kind: SourceKind::Media },
            t0.mono,
        );
        d2.accessory.remote_address = Evidence::fresh(iphone, t0.mono);
        let r2 = d2.step(Input::Command(Command::Activity), t1);
        assert_eq!(r2.reply.as_deref(), Some("ignored\n"));
        assert_eq!(d2.routing.phase, Phase::Idle);
        assert!(!d2.connection.stage().is_attempting());
    }
}
