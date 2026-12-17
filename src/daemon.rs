use crate::audio::mic::{self, Decoder, MicConsumer, MicPath, MicProducer, Microphone};
use crate::audio::seat::{Holder, Inputs as SeatInputs, Resolved, Seat, Source as SeatSource};
use crate::audio::{
    play::{Audio, EarAction},
    route::{Graph, Health, Output, Router},
};
use crate::fleet::activity::{Preference as ActivityPref, Record as ActivityRecord};
use crate::fleet::enroll::{AuthKind, Enrollment, Exchange, Phase as EnrollPhase};
use crate::fleet::members::{
    AccessoryKeys, Fleet, LegacyV1, Membership, Reject, UnlockedAdmin, CONFIRMATION_LEASE_MS,
};
use crate::fleet::radio::{Duty, Inbox, RepeatKind, Schedule};
use crate::fleet::roster::{self as roster_air, Ingest, Peers, RosterFlag, RosterReport};
use crate::fleet::route::{
    self as route_air, Answer, Kind as RouteKind, Message as RouteMessage, Phase, Routing,
};
use crate::fleet::{
    beacon::{self, *},
    cppmsg::Letter,
    crypto::*,
    envelope::*,
    pod_state::{self, Sharing},
    presence::{self, Discovery},
};
use crate::linux::{keyring::*, os};
use crate::panel::{
    ipc::{reply_line, Command, FleetCommand},
    status,
};
use crate::pods::{
    air,
    lifecycle::{Lifecycle, RequestId},
    link::{Connection, InterruptReason, Stage},
    nearby::Nearby,
    reports::{Accessory, Config, PairPrefs, Placement, SourceKind},
    setup,
};
use crate::retry::{Delay, Limit, Policy, Requests, State as RetryState, Task};
use crate::step::{BluetoothConfig, Effect, KeyringCleanup, WriteId};
use crate::types::*;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{atomic::Ordering, Arc};
pub(crate) mod session;
pub const OUTSIDE_PLAYING_HOLD_MS: u64 = 10 * 60_000;
const REOPEN_HOLD_MS: u64 = 15_000;
const ADVERTISED_SELF_MS: u64 = 1_500;
pub(crate) const SLOT_HOLD_MS: u64 = 30_000;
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
    pub fn mark_displaced(&mut self, d: Displacement) {
        self.displaced = d;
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
                let u = now + REOPEN_HOLD_MS;
                self.owner = OwnerHold::Grace(u);
                u
            }
            OwnerHold::Grace(u) => u,
        };
        if now >= until {
            self.owner = OwnerHold::Idle;
            return false;
        }
        true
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
    pub queued: Vec<Effect>,
    pub control_out: Vec<(Generation, Vec<u8>)>,
    pub drop_link: bool,
    pub pause_players: Vec<String>,
}
pub(crate) enum PendingWrite {
    Enrollment { id: WriteId, invitation: InvitationId, fleet: Fleet, admin: Option<UnlockedAdmin> },
    RosterSync { id: WriteId, fleet: Fleet, from: Address, ack: SealedRosterAck },
    Revocation { entry: StoredRevocation, retry: Task, in_flight_epoch: Option<u32> },
}
const REVOCATION_PERSIST_POLICY: Policy = Policy {
    delay: Delay::Staged(&[1_000, 5_000, 15_000, 60_000]),
    limit: Limit::UntilCancelled,
    request_timeout_ms: None,
    confirmation_timeout_ms: None,
};
impl PendingWrite {
    fn write_id(&self) -> Option<WriteId> {
        match self {
            Self::Enrollment { id, .. } | Self::RosterSync { id, .. } => Some(*id),
            Self::Revocation { retry, .. } => match retry.state() {
                RetryState::Running { id, .. } => Some(WriteId(id.serial)),
                _ => None,
            },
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
pub(crate) struct PodPeers {
    order: Vec<Address>,
    pub(crate) at: Option<UnixMs>,
    order_seen: bool,
    pub(crate) pair_seen: bool,
    pub(crate) ever_seen: bool,
}
impl PodPeers {
    pub(crate) fn current(&self) -> &[Address] {
        if self.at.is_some() {
            &self.order
        } else {
            &[]
        }
    }
    pub(crate) fn known(&self) -> bool {
        self.at.is_some()
    }
    pub(crate) fn drop_reports(&mut self) {
        (self.at, self.pair_seen) = (None, false);
    }
    pub(crate) fn clear_acl(&mut self) {
        self.order.clear();
        (self.at, self.order_seen, self.pair_seen) = (None, false, false);
    }
    pub(crate) fn adopt_order(&mut self, rem: &[Address]) -> bool {
        ret!(self.order_seen || !same_set(rem, &self.order) || rem == self.order.as_slice(), false);
        self.order.clone_from_slice(rem);
        self.at.is_some()
    }
    pub(crate) fn update(
        &mut self,
        peers: Vec<Address>,
        local: Option<Address>,
        joined: bool,
        now: UnixMs,
    ) -> bool {
        ret!(self.known() && same_set(&self.order, &peers), false);
        self.order.retain(|p| peers.contains(p));
        if self.order.is_empty() {
            let local = local.filter(|l| joined && peers.contains(l));
            self.order = peers.iter().copied().filter(|p| Some(*p) != local).collect();
            if let Some(l) = local {
                self.order.push(l);
            } else {
                self.order.sort_by_key(|p| p.bytes());
            }
            self.order_seen = local.is_some() || peers.len() < 2;
        } else {
            self.order_seen |= self.order.len() < 2;
            for p in peers {
                if !self.order.contains(&p) {
                    self.order.push(p);
                }
            }
        }
        (self.ever_seen, self.at) = (true, Some(now));
        self.pair_seen |= self.order.len() >= 2;
        true
    }
}
#[derive(Default)]
pub(crate) struct SelectedAccessory {
    pub(crate) staged_controls: Vec<Vec<u8>>,
    pub(crate) priority_until: Option<MonoMs>,
    pub(crate) pods_volume: Option<(u8, Option<UnixMs>)>,
    pub(crate) held_roster: Option<(Address, Vec<Address>)>,
    pub(crate) pod_peers: PodPeers,
    pub(crate) acl_up_at: Option<UnixMs>,
    pub(crate) case_opened_at: Option<MonoMs>,
    pub(crate) introduced_peers: (Generation, HashMap<Address, Option<bool>>),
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
    fn record_water(&mut self, source: Address, session: [u8; 16], seq: u64) {
        let next = match self.water.get(&source) {
            Some(&(ps, pq)) if ps == session => pq.max(seq),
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
    pub(crate) fn clear_for(&mut self, gen: Generation) {
        if let Self::Armed { generation, cooldown, .. } = *self {
            if generation == gen {
                *self = Self::Cooldown(cooldown);
            }
        }
    }
    pub(crate) fn tick_expired(
        &mut self,
        gen: Generation,
        ready: bool,
        now: MonoMs,
    ) -> Option<Generation> {
        let Self::Armed { generation, deadline, cooldown } = *self else { return None };
        let stale = generation != gen || !ready;
        ret!(!stale && now < deadline, None);
        *self = Self::Cooldown(cooldown);
        (!stale).then_some(generation)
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
type RosterMark = (Address, Vec<Address>, Option<Address>, RosterFlag);
type BeaconCore =
    (FleetId, bool, [u8; 16], Option<RosterMark>, Option<ActivitySection>, Option<u8>);
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BeaconSnapshot {
    pub(crate) core: BeaconCore,
    pub(crate) pod_state: Option<(Address, pod_state::State)>,
    pub(crate) unacked_proofs: Vec<(u8, u8)>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PrimaryAir {
    #[default]
    Off,
    Beacon,
    Interrupted,
    Setup,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ControlAir {
    #[default]
    Off,
    Control,
    Setup,
}
#[derive(Default)]
pub(crate) struct BeaconAir {
    pub(crate) seq: u64,
    pub(crate) last_sent: Option<MonoMs>,
    pub(crate) last_pod_state_change: Option<MonoMs>,
    pub(crate) last_snapshot: Option<BeaconSnapshot>,
    pub(crate) primary: PrimaryAir,
    pub(crate) control: ControlAir,
    pub(crate) setup_on_air: bool,
    pub(crate) setup_aired: Option<MonoMs>,
    pub(crate) single_slot_counter: u8,
    pub(crate) proof_cursor: usize,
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
    mic_capture: Option<Option<Decoder>>,
    mic_source: Option<(Address, u32, String)>,
    pub(crate) outbox: Vec<(Address, Letter)>,
    pub(crate) effects: PendingEffects,
    pub(crate) seat: Seat,
    pub(crate) hold: ReopenHold,
    pub(crate) lifecycle: Lifecycle,
    pub(crate) selected: SelectedAccessory,
    pub(crate) active_transports: HashSet<Address>,
    pub(crate) output: Router,
    pub(crate) last_graph: Option<Graph>,
    pub(crate) output_health: Health,
    pub(crate) radio_inbox: Inbox,
    pub(crate) outbound: Schedule,
    pub(crate) listening: bool,
    pub(crate) suspending: bool,
    pub(crate) adapter_down: bool,
    pub(crate) radio_silenced: bool,
    pub(crate) air_channels: u8,
    pub(crate) beacon_air: BeaconAir,
    air_session: [u8; 16],
    session_fleet: Option<FleetId>,
    pub(crate) roster_dirty: bool,
    pub(crate) roster_probe: RosterProbe,
    pub(crate) apple_labels: HashMap<Address, String>,
    pub(crate) apple_labels_dirty: bool,
    pub(crate) bluetooth_config: BluetoothConfig,
    write_requests: Requests,
    pub(crate) pending_write: Option<PendingWrite>,
    keyring_cleanups: [Option<Task>; 2],
    peer_playback: HashMap<Address, PeerPlayback>,
    pub(crate) idle_claim: IdleClaim,
    pub(crate) activity_preference: ActivityPref,
    pub(crate) pod_state: Sharing,
    pub(crate) route_air: RouteAirState,
    pub(crate) panel_open_until: Option<MonoMs>,
    pub(crate) device_key: DeviceKeypair,
    admin_fail_until: Option<MonoMs>,
    roster_sync_sent: BTreeMap<Address, (MonoMs, u8)>,
    stale_presence_seen: BTreeMap<Address, UnixMs>,
    local_revocations: Vec<StoredRevocation>,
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
    pub(crate) fn pending_revocation_entry(&self) -> Option<StoredRevocation> {
        match &self.pending_write {
            Some(PendingWrite::Revocation { entry, .. }) => Some(entry.clone()),
            _ => None,
        }
    }
    pub(crate) fn is_fleet_revoked(&self, fleet: &Fleet) -> bool {
        fleet_is_revoked(fleet, &self.device_key, &self.local_revocations)
    }
    pub fn restore_revocations(&mut self, revocations: Vec<StoredRevocation>) {
        for entry in revocations {
            upsert_revocation(&mut self.local_revocations, entry);
        }
    }
    pub(crate) fn expire_fleet(&mut self, now: MonoMs) {
        let expired = self.membership.expire_confirmations(now);
        if !expired.is_empty() {
            let names: Vec<_> = expired
                .iter()
                .map(|&a| {
                    self.membership
                        .fleet()
                        .and_then(|f| f.member(a))
                        .map_or_else(|| a.display(), |m| m.label.clone())
                })
                .collect();
            eprintln!("fleetpodsd: fleet paused (peer confirmation expired: {})", names.join(", "));
            self.pause_fleet_with(true);
        }
        self.membership.expire_admin(now);
    }
    pub(crate) fn pause_fleet_with(&mut self, keep_checks: bool) {
        if let Some(id) =
            self.enrollment.current.as_ref().filter(|c| c.phase().active()).map(|c| c.id)
        {
            self.enrollment
                .fail(id, "Fleet confirmation expired. Bring the other laptops nearby and retry.");
        }
        self.retire_fleet_traffic(keep_checks);
    }
    pub(crate) fn release_aux_air(&mut self, effects: &mut Vec<Effect>) {
        let (prev, had) = (
            std::mem::take(&mut self.beacon_air.control),
            std::mem::take(&mut self.beacon_air.setup_on_air),
        );
        if prev != ControlAir::Off {
            effects.push(Effect::ReleaseControl);
        }
        if had {
            effects.push(Effect::ReleaseSetup);
        }
        if prev == ControlAir::Setup || had {
            self.beacon_air.setup_aired = None;
        }
    }
    pub(crate) fn release_all_air(&mut self, effects: &mut Vec<Effect>) {
        self.release_aux_air(effects);
        self.beacon_air.primary = PrimaryAir::Off;
        effects.push(Effect::ReleaseAir);
    }
    pub(crate) fn retire_air_slots(&mut self, effects: &mut Vec<Effect>) {
        let had = std::mem::take(&mut self.beacon_air.primary) != PrimaryAir::Off;
        if self.outbound.retire_all() || had {
            effects.push(Effect::ReleaseAir);
        }
        self.release_aux_air(effects);
    }
    fn retire_fleet_traffic(&mut self, keep_checks: bool) {
        self.abort_routing();
        (self.route_air.active, self.route_air.reply, self.selected.held_roster) =
            (None, None, None);
        self.peers.invalidate();
        self.pod_state.scope(None);
        self.session.handoff = session::HandoffGuard::None;
        (self.beacon_air.last_snapshot, self.beacon_air.last_sent, self.beacon_air.setup_aired) =
            (None, None, None);
        self.outbox.clear();
        let mut released = Vec::new();
        if keep_checks {
            self.release_aux_air(&mut released);
            if self.outbound.retire_all()
                && released.is_empty()
                && self.beacon_air.primary != PrimaryAir::Beacon
            {
                released.push(Effect::ReleaseAir);
            }
        } else {
            self.beacon_air.peer_challenges.clear();
            self.retire_air_slots(&mut released);
        }
        self.effects.queued.extend(released);
    }
    pub(crate) fn active_fleet(&self) -> Option<&Fleet> {
        (!self.revocation_pending()).then(|| self.membership.active_fleet()).flatten()
    }
    pub(crate) fn fleet_active(&self) -> bool {
        self.active_fleet().is_some()
    }
    pub(crate) fn active_admin(&self) -> Option<&UnlockedAdmin> {
        (!self.revocation_pending()).then(|| self.membership.admin()).flatten()
    }
    pub(crate) fn admin_persisted(&self) -> bool {
        self.active_admin().is_some_and(|a| a.persisted)
    }
    pub(crate) fn fleet_keys(&self) -> Option<FleetKeys> {
        self.active_fleet().map(Fleet::keys)
    }
    pub(crate) fn revalidation_keys(&self) -> Option<FleetKeys> {
        (!self.membership.is_unavailable() && !self.revocation_pending())
            .then(|| self.membership.fleet().map(Fleet::keys))
            .flatten()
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
    pub(crate) fn transport_active(&self) -> bool {
        self.config.accessory.is_some_and(|a| self.active_transports.contains(&a))
    }
    pub fn select_accessory(&mut self, address: Option<Address>) {
        if self.config.accessory != address {
            self.bluetooth_bonded = None;
            self.activity_preference.select_accessory(address);
            self.pod_state.scope(None);
            self.effects.queued.push(Effect::SelectAccessory { accessory: address });
        }
        self.config.accessory = address;
    }
    pub(crate) fn activate_accessory(&mut self, address: Address, now: Clock) {
        ret!(self.config.accessory == Some(address));
        let switched = self.config.accessory.is_some();
        if let Some(old) = self.config.accessory {
            self.config.saved_prefs.insert(old, self.config.prefs.clone());
            let mut report = std::mem::take(&mut self.accessory);
            report.drop_control_reports();
            let disc = self.connection.stage() != Stage::Idle;
            report.bluez_connected = !disc && self.connection.bluez == Some(true);
            self.tracked.insert(old, report);
            if disc {
                self.effects.queued.push(Effect::Disconnect { accessory: old });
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
        (
            self.route_air.pending_admission,
            self.route_air.reply,
            self.route_air.observed_handover,
        ) = (None, None, None);
        self.outbound.route = None;
    }
    pub(crate) fn queue_control(&mut self, bytes: Vec<u8>) {
        self.effects.control_out.push((self.connection.generation, bytes));
    }
    pub(crate) fn pod_peers(&self) -> &[Address] {
        self.selected.pod_peers.current()
    }
    pub(crate) fn pod_peers_known(&self) -> bool {
        self.selected.pod_peers.known()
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
        self.fresh_roster(now).filter(|r| r.flag != RosterFlag::Pending)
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
        self.connection.reset_idle();
        self.connection.bluez = Some(false);
        self.session.reset_accessory();
        (self.seat, self.lifecycle, self.selected, self.route_air.active, self.mic_capture) =
            Default::default();
        self.output.release();
        self.output.routed = false;
        self.output.fail_acquisition();
        self.abort_routing();
        self.effects.control_out.clear();
        self.hold.clear();
        self.mic_path.delivering.store(false, Ordering::Relaxed);
        self.audio.reset_accessory();
        self.output_health.forget_server();
    }
    pub fn set_device_key(&mut self, key: DeviceKeypair) {
        let changed = self.device_key.public() != key.public();
        if changed {
            self.pause_fleet_with(false);
        }
        self.device_key = key;
        if changed {
            self.membership.identify_local(self.local_address, self.device_key.public());
        }
    }
    pub fn set_admin_session(&mut self, session: Option<AdminSession>, persisted: bool) {
        match session {
            Some(s) => {
                let _ = self.membership.unlock_admin(UnlockedAdmin::new(s, persisted, MonoMs(0)));
            }
            None => self.membership.lock_admin(),
        }
    }
    pub fn admin_unlocked(&self) -> bool {
        self.active_admin().is_some()
    }
    pub fn set_local_address(&mut self, address: Option<Address>) {
        if self.local_address != address {
            self.pause_fleet_with(false);
        }
        self.local_address = address;
        self.membership.identify_local(address, self.device_key.public());
        if let Some(source) = address {
            self.outbound.note_source(source, os::random_array);
        }
    }
    pub fn set_air_channels(&mut self, channels: u8) {
        self.air_channels = channels.max(1);
    }
    pub(crate) fn next_write_id(&mut self) -> WriteId {
        WriteId(self.write_requests.next_serial())
    }
    fn launch_write(&mut self, retry: &mut Task, now: MonoMs) -> Option<WriteId> {
        retry.launch(&mut self.write_requests, Generation(0), now).map(|id| WriteId(id.serial))
    }
    fn reply_write(retry: &mut Task, id: WriteId, ok: bool, now: MonoMs) -> bool {
        retry.reply(RequestId { generation: Generation(0), serial: id.0 }, ok, now)
    }
    pub(crate) fn queue_keyring_write(&mut self, pending: PendingWrite) {
        ret!(self.pending_write.is_some());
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
        self.effects.queued.push(Effect::WriteKeyring {
            id,
            fleet: Box::new(fleet),
            admin: admin.map(Box::new),
        });
    }
    pub(crate) fn schedule_cleanup(&mut self, item: KeyringCleanup) {
        ret!(self.keyring_cleanups[item as usize].is_some());
        let mut retry = Task::new(REVOCATION_PERSIST_POLICY);
        let Some(id) = self.launch_write(&mut retry, MonoMs(0)) else { return };
        self.keyring_cleanups[item as usize] = Some(retry);
        self.effects.queued.push(Effect::DeleteKeyringItem { id, item });
    }
    pub(crate) fn finish_cleanup(
        &mut self,
        item: KeyringCleanup,
        id: WriteId,
        ok: bool,
        now: MonoMs,
    ) {
        let slot = &mut self.keyring_cleanups[item as usize];
        let Some(retry) = slot.as_mut() else { return };
        ret!(!Self::reply_write(retry, id, ok, now));
        if ok {
            *slot = None;
        } else {
            eprintln!("fleetpodsd: could not clear {}; will retry", item.label());
        }
    }
    pub(crate) fn retry_pending_cleanups(&mut self, now: MonoMs) {
        for item in [KeyringCleanup::AdminKey, KeyringCleanup::LegacyV1] {
            if let Some(mut retry) = self.keyring_cleanups[item as usize].take() {
                if let Some(id) = self.launch_write(&mut retry, now) {
                    self.effects.queued.push(Effect::DeleteKeyringItem { id, item });
                }
                self.keyring_cleanups[item as usize] = Some(retry);
            }
        }
    }
    fn apply_fleet_with_admin(
        &mut self,
        fleet: Fleet,
        admin: Option<UnlockedAdmin>,
    ) -> Result<(), Reject> {
        ret!(self.revocation_pending() || self.is_fleet_revoked(&fleet), Err(Reject::StaleEpoch));
        let (old_hash, old_key, old_addrs) = self
            .membership
            .fleet()
            .map(|f| {
                (
                    Some(f.envelope_hash()),
                    Some(f.key.clone()),
                    f.members.iter().map(|m| m.address).collect::<Vec<_>>(),
                )
            })
            .unwrap_or_default();
        let addrs: Vec<_> = fleet.members.iter().map(|m| m.address).collect();
        let changed =
            old_hash != Some(fleet.envelope_hash()) || old_key.as_ref() != Some(&fleet.key);
        let clear_admin = self.membership.apply(fleet, admin)?;
        self.membership.identify_local(self.local_address, self.device_key.public());
        if changed {
            if old_hash.is_some() {
                self.retire_fleet_traffic(false);
            }
            self.beacon_air.peer_challenges.clear();
            (self.beacon_air.last_snapshot, self.beacon_air.last_sent) = (None, None);
            self.roster_sync_sent.clear();
        }
        if clear_admin {
            self.schedule_cleanup(KeyringCleanup::AdminKey);
        }
        for a in old_addrs {
            if Some(a) != self.local_address && !addrs.contains(&a) {
                self.forget_removed_peer(a);
            }
        }
        for a in addrs {
            self.discovery.clear_unjoined(a);
            self.apple_labels_dirty |= self.apple_labels.remove(&a).is_some();
        }
        Ok(())
    }
    pub(crate) fn finish_keyring_write(
        &mut self,
        id: WriteId,
        ok: bool,
        persisted: bool,
        clear_v1: bool,
        now: MonoMs,
    ) {
        ret!(
            self.revocation_pending()
                || self.pending_write.as_ref().and_then(PendingWrite::write_id) != Some(id)
        );
        let Some(pending) = self.pending_write.take() else { return };
        if ok && clear_v1 {
            self.schedule_cleanup(KeyringCleanup::LegacyV1);
        }
        match pending {
            PendingWrite::Enrollment { invitation, fleet, admin, .. } => {
                if !ok {
                    let _ = self.enrollment.fail(invitation, "keyring write failed");
                    return;
                }
                let repl =
                    admin.map(|a| UnlockedAdmin::new(a.session, a.persisted && persisted, now));
                let envelope = fleet.raw_envelope.clone();
                if let Err(reject) = self.apply_fleet_with_admin(fleet, repl) {
                    self.reject_enrollment(invitation, reject);
                    return;
                }
                if let Some((to, init, confirm)) = self.enrollment.note_persisted(invitation) {
                    if let Some(confirm) = confirm.filter(|_| init) {
                        self.send(to, Letter::Grant { id: invitation, confirm, envelope });
                    } else if !init {
                        self.send(to, Letter::Saved { id: invitation });
                    }
                }
            }
            PendingWrite::RosterSync { fleet, from, ack, .. } => {
                if ok && self.apply_fleet_with_admin(fleet, None).is_ok() {
                    self.send(from, Letter::RosterAck(ack));
                }
            }
            PendingWrite::Revocation { .. } => {}
        }
    }
    pub(crate) fn finish_revocation(&mut self, id: WriteId, ok: bool, now: MonoMs) {
        let Some(PendingWrite::Revocation { entry, retry, in_flight_epoch }) =
            &mut self.pending_write
        else {
            return;
        };
        ret!(!Self::reply_write(retry, id, ok, now));
        let Some(persisted_epoch) = in_flight_epoch.take() else { return };
        if !ok {
            eprintln!("fleetpodsd: could not persist fleet revocation at epoch {}; keeping fleet suspended and retrying", entry.notice.epoch);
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
        upsert_revocation(&mut self.local_revocations, entry);
        self.clear_local_fleet_state();
        eprintln!("fleetpodsd: removed from fleet by admin at epoch {epoch}; cleared local fleet");
    }
    pub(crate) fn retry_pending_revocation(&mut self, now: MonoMs) {
        let Some(PendingWrite::Revocation { entry, retry, in_flight_epoch }) =
            &mut self.pending_write
        else {
            return;
        };
        let Some(req) = retry.launch(&mut self.write_requests, Generation(0), now) else { return };
        *in_flight_epoch = Some(entry.notice.epoch);
        self.effects.queued.push(Effect::PersistRevocation {
            id: WriteId(req.serial),
            entry: Box::new(entry.clone()),
        });
    }
    fn roster_channel(&self, peer: Address) -> Option<RosterChannel<'_>> {
        ret!(self.membership.is_unavailable() || self.pending_write.is_some(), None);
        RosterChannel::new(self.membership.fleet()?, &self.device_key, self.local_address?, peer)
    }
    fn sign_sealed_roster_ack(
        &self,
        f: &Fleet,
        to: Address,
        pk: [u8; 32],
    ) -> Option<SealedRosterAck> {
        let (dh, keys) = (self.device_key.diffie_hellman(pk)?, f.keys());
        RosterAckProof::sign(&keys, f.epoch, &f.envelope_hash(), self.local_address?, to, &dh)
            .seal_wire(&keys)
    }
    pub(crate) fn apply_roster_sync(
        &mut self,
        from: Address,
        raw: SealedEnvelope,
        now: Clock,
    ) -> bool {
        ret!(
            self.membership.is_unavailable()
                || self.enrollment.phase().active()
                || self.pending_write.is_some(),
            false
        );
        let (Some(local), Some(current)) =
            (self.local_address.filter(|&l| l != from), self.membership.fleet())
        else {
            return false;
        };
        let Ok(opened) = open_envelope(raw.as_bytes(), &self.device_key) else { return false };
        let local_pk = self.device_key.public();
        ret!(
            !opened.body.members.iter().any(|m| m.x25519_pk == local_pk && m.address == local),
            false
        );
        let Some(sender_pk) =
            opened.body.members.iter().find(|m| m.address == from).map(|m| m.x25519_pk)
        else {
            return false;
        };
        if opened.hash == current.envelope_hash() {
            if self.fleet_active() && self.roster_sync_due(from, now.mono) {
                if let Some(ack) = self.sign_sealed_roster_ack(current, from, sender_pk) {
                    self.note_roster_sync_sent(from, now.mono);
                    self.send(from, Letter::RosterAck(ack));
                }
            }
            return true;
        }
        ret!(self.membership.needs_revalidation() && opened.body.epoch <= current.epoch, false);
        let candidate = Fleet::from_opened(opened, VecDeque::new());
        let Some(ack) = self.sign_sealed_roster_ack(&candidate, from, sender_pk) else {
            return false;
        };
        let Ok(updated) = self.membership.prepare(candidate) else { return false };
        ret!(self.is_fleet_revoked(&updated), false);
        let id = self.next_write_id();
        self.queue_keyring_write(PendingWrite::RosterSync { id, fleet: updated, from, ack });
        true
    }
    pub(crate) fn on_roster_ack(&mut self, from: Address, sealed: SealedRosterAck) -> bool {
        let (Some(local), Some(fleet)) = (self.local_address, self.active_fleet()) else {
            return false;
        };
        let Some(sender_pk) = fleet.member(from).map(|m| m.x25519_pk) else { return false };
        let keys = fleet.keys();
        let (Some(ack), Some(dh)) = (sealed.open(&keys), self.device_key.diffie_hellman(sender_pk))
        else {
            return false;
        };
        ret!(!ack.verify(&keys, fleet.epoch, &fleet.envelope_hash(), from, local, &dh), false);
        self.membership.mark_peer_epoch_confirmed(from);
        self.roster_sync_sent.remove(&from);
        if !self.enrollment.phase().active() {
            self.outbound.stop_repeat_for(from, RepeatKind::RosterSync);
        }
        true
    }
    fn roster_sync_due(&self, peer: Address, now: MonoMs) -> bool {
        const BACKOFF_MS: [u64; 4] = [7_000, 12_000, 20_000, 60_000];
        self.roster_sync_sent
            .get(&peer)
            .is_none_or(|&(at, n)| now.saturating_since(at) >= BACKOFF_MS[usize::from(n.min(3))])
    }
    fn note_roster_sync_sent(&mut self, peer: Address, now: MonoMs) {
        let n = self.roster_sync_sent.get(&peer).map_or(0, |&(_, n)| n.saturating_add(1).min(3));
        self.roster_sync_sent.insert(peer, (now, n));
    }
    pub(crate) fn queue_roster_sync_others(&mut self, exclude: Address, now: Clock) {
        ret!(self.enrollment.phase().active());
        let Some(fleet) = self.membership.fleet() else { return };
        let env = fleet.raw_envelope.clone();
        let targets: Vec<Address> = fleet
            .members
            .iter()
            .map(|m| m.address)
            .filter(|&a| Some(a) != self.local_address && a != exclude)
            .collect();
        for peer in targets {
            self.roster_sync_sent.insert(peer, (now.mono, 0));
            self.send(peer, Letter::RosterSync { envelope: env.clone() });
        }
    }
    pub(crate) fn apply_revoked(&mut self, sealed: SealedRevocation, now: MonoMs) -> bool {
        ret!(self.membership.is_unavailable(), false);
        let (Some(local), Some(fleet)) = (self.local_address, self.membership.fleet()) else {
            return false;
        };
        let Some(notice) = sealed.open(&self.device_key) else { return false };
        ret!(
            !notice.verify(fleet.id, fleet.epoch, fleet.admin_pk, local, self.device_key.public()),
            false
        );
        if let Some(PendingWrite::Revocation { entry, retry, in_flight_epoch }) =
            &mut self.pending_write
        {
            ret!(notice.epoch <= entry.notice.epoch, false);
            entry.notice = notice;
            upsert_revocation(&mut self.local_revocations, entry.clone());
            if in_flight_epoch.is_none() {
                retry.reset();
            }
            return true;
        }
        let epoch = notice.epoch;
        let entry = StoredRevocation {
            fleet_id: fleet.id,
            device_pk: self.device_key.public(),
            address: local,
            notice,
        };
        let mut retry = Task::new(REVOCATION_PERSIST_POLICY);
        let Some(id) = self.launch_write(&mut retry, now) else { return false };
        upsert_revocation(&mut self.local_revocations, entry.clone());
        self.pending_write = Some(PendingWrite::Revocation {
            entry: entry.clone(),
            retry,
            in_flight_epoch: Some(epoch),
        });
        self.membership.reset_confirmations();
        self.membership.lock_session_admin();
        self.enrollment = Default::default();
        self.retire_fleet_traffic(false);
        self.effects.queued.push(Effect::PersistRevocation { id, entry: Box::new(entry) });
        true
    }
    pub(crate) fn check_stale_epoch_presence(&mut self, bytes: &[u8], now: Clock) -> bool {
        ret!(
            self.membership.is_unavailable()
                || self.revocation_pending()
                || bytes.first() != Some(&beacon::VERSION),
            false
        );
        let Some(fleet) = self.membership.fleet().filter(|f| !f.old_keys.is_empty()) else {
            return false;
        };
        let fid = fleet.id.bytes();
        let Some((peer, sent)) = fleet.old_keys.iter().find_map(|ok| {
            let keys = FleetKeys { id: fid, key: *ok.as_bytes() };
            FleetBeacon::decode(bytes, &keys, self.local_address, now.unix)
                .map(|b| (b.reporter, b.sent))
        }) else {
            return false;
        };
        let revoked = fleet.revoked_proofs.get(&peer);
        ret!(revoked.is_none() && !self.membership.contains(peer), false);
        ret!(self.stale_presence_seen.get(&peer).is_some_and(|&prev| sent <= prev), true);
        self.stale_presence_seen.insert(peer, sent);
        ret!(self.enrollment.phase().active() || !self.roster_sync_due(peer, now.mono), true);
        let reply = if let Some(notice) = revoked {
            Letter::Revoked(notice.clone())
        } else {
            ret!(
                self.membership.peer_epoch_confirmed(peer) || self.roster_channel(peer).is_none(),
                true
            );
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
        let m = self.accessory.model;
        let ok = |b: bool| m == Model::Unknown || b;
        let setting = match &command {
            Command::Noise(mode) if ok(m.allows(*mode)) => Some(setup::noise_mode(*mode)),
            Command::Adaptive(v) if ok(m.supports_adaptive()) => Some(setup::adaptive_level(*v)),
            Command::Conversation(v) if ok(m.supports_conversation_awareness()) => {
                Some(setup::conversation(*v))
            }
            Command::OneBud(v) if ok(m.supports_one_bud_anc()) => Some(setup::one_bud(*v)),
            _ => None,
        };
        if let Some(pkt) = setting {
            self.queue_setting(pkt);
            return None;
        }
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
            Command::Noise(_)
            | Command::Adaptive(_)
            | Command::Conversation(_)
            | Command::OneBud(_)
            | Command::Unknown => None,
            Command::Ear(b) => {
                self.config.prefs.ear = b;
                None
            }
            Command::Fleet(Ok(cmd)) => reply_line(self.fleet(cmd, now)),
            Command::Fleet(Err(())) => reply_line("error: invalid fleet JSON"),
            Command::ScanPause | Command::ScanResume => {
                reply_line("error: discovery control is not available")
            }
            Command::PanelOpen | Command::PanelClosed => {
                self.panel_open_until =
                    matches!(command, Command::PanelOpen).then_some(now.mono + PANEL_OPEN_TTL_MS);
                None
            }
            Command::Disconnect => {
                self.effects.drop_link = true;
                self.interrupt(InterruptReason::Disconnect, now);
                reply_line("ok")
            }
            Command::Forget => reply_line(match self.config.accessory {
                Some(accessory) => {
                    self.effects.queued.push(Effect::RemoveDevice { accessory });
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
        }
    }
    pub(crate) fn pod_pair_other(&self) -> Option<Address> {
        let (local, peers) = (self.local_address?, self.pod_peers());
        (peers.len() == 2 && peers.contains(&local))
            .then(|| peers.iter().copied().find(|p| *p != local))
            .flatten()
    }
    pub(crate) fn note_link_returned(&mut self, at: MonoMs) {
        ret!(
            self.radio_quiet()
                || self.connection.interrupt_reason() == Some(InterruptReason::LinkLost)
                || self.connection.arm_resume(at + crate::pods::link::RESUME_GRACE_MS)
        );
        self.effects.queued.push(Effect::FollowLink);
    }
    pub(crate) fn pairing_elsewhere(&self, now: MonoMs) -> bool {
        self.config.accessory.is_some_and(|a| self.membership.accessory_keys.contains_key(&a))
            && self.accessory.pairing(now)
    }
    pub(crate) fn note_letter_peer(&mut self, from: Address, name: Option<String>, now: Clock) {
        ret!(self.local_address == Some(from) || self.membership.contains(from));
        let name = name
            .filter(|n| crate::types::valid_name(n))
            .or_else(|| {
                self.discovery.hosts().iter().find(|h| h.address == from).map(|h| h.name.clone())
            })
            .or_else(|| {
                self.enrollment.peer().filter(|&(p, _)| p == from).map(|(_, n)| n.to_string())
            });
        if let Some(name) = name.filter(|n| !n.is_empty()) {
            self.discovery.observe(from, name, now.unix, false, None);
        }
    }
    pub(crate) fn panel_open(&self, now: MonoMs) -> bool {
        self.panel_open_until.is_some_and(|u| now <= u)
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
        ret!(
            self.membership.is_unavailable()
                || self.pending_write.is_some()
                || !fresh_within(sent, now.unix, 5_000, 30_000, true),
            None
        );
        let secret = self.membership.legacy_v1().filter(|l| l.has_member(from))?.upgrade_secret();
        verify_upgrade_hello_mac(&secret, id, from, self.local_address?, name, sent, mac)
            .then_some(secret)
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
    fn routing_session(&mut self, fleet: Option<FleetId>) -> [u8; 16] {
        if self.session_fleet != fleet {
            self.session_fleet = fleet;
            self.air_session = os::random_array().unwrap_or([0; 16]);
        }
        self.air_session
    }
    fn build_roster_section(&mut self, reporter: Address, now: Clock) -> Option<RosterSection> {
        let accessory = self.config.accessory?;
        let peers = if !self.ready() {
            Vec::new()
        } else if self.selected.pod_peers.ever_seen || self.pod_peers_known() {
            self.pod_broadcast(now)
        } else {
            self.seated_members()
        };
        let peers = if peers.contains(&reporter) { peers } else { Vec::new() };
        let had = self
            .beacon_air
            .last_snapshot
            .as_ref()
            .and_then(|s| s.core.3.as_ref())
            .is_some_and(|(_, p, _, _)| !p.is_empty());
        ret!(peers.is_empty() && !had, None);
        let (audio_source, audio_idle) = self.roster_audio(now);
        let audio_source = audio_source.filter(|owner| peers.contains(owner));
        let flag = if self.roster_intent(now) && audio_source != Some(reporter) {
            RosterFlag::Intent
        } else if audio_idle && audio_source.is_some() {
            RosterFlag::AudioIdle
        } else {
            RosterFlag::Plain
        };
        Some(RosterSection { accessory, peers, audio_source, last_use: UnixMs(0), flag })
    }
    pub(crate) fn build_due_beacon(&mut self, now: Clock, force: bool) -> Option<Vec<u8>> {
        let (reporter, keys) = (self.local_address?, self.revalidation_keys()?);
        let fleet_id = FleetId::new(keys.id);
        let session = self.routing_session(Some(fleet_id));
        ret!(session == [0; 16] || now.unix.0 == 0, None);
        let active = self.fleet_active();
        let scope = self.active_fleet().zip(self.config.accessory).map(|(f, a)| (f.id.bytes(), a));
        self.pod_state.scope(scope);
        let (roster, activity, mut pod_state) = if active {
            let roster = self.build_roster_section(reporter, now);
            let activity = self.preferred_connector().map(|r| ActivitySection {
                accessory: r.accessory,
                owner: r.owner,
                at: r.at,
            });
            let pod_state = (!self.membership.is_unavailable()
                && self.ready()
                && self.roster_audio(now).0 == Some(reporter))
            .then(|| {
                let state = pod_state::State::capture(&self.accessory, now);
                (state != pod_state::State::default())
                    .then_some(PodStateSection { accessory: self.config.accessory?, state })
            })
            .flatten();
            (roster, activity, pod_state)
        } else {
            (None, None, None)
        };
        let fleet = self.membership.fleet()?;
        let has_ch = fleet.members.len() >= 2;
        self.beacon_air.peer_challenges.retain(|p, pc| {
            now.mono.saturating_since(pc.seen_at) < CONFIRMATION_LEASE_MS
                && fleet.member(*p).is_some()
        });
        let mut unacked: Vec<_> = self
            .beacon_air
            .peer_challenges
            .iter()
            .filter(|(_, pc)| !pc.acked)
            .filter_map(|(&p, pc)| {
                Some(ProofEntry {
                    target_idx: fleet.member_index(p)?,
                    challenge_id: pc.challenge_id,
                    tag: pc.proof,
                })
            })
            .collect();
        unacked.sort_by_key(|p| p.target_idx);
        let mut max_fit = beacon::max_proofs_for(
            roster.is_some(),
            activity.is_some(),
            pod_state.is_some(),
            has_ch,
        );
        let pod_deferred = !unacked.is_empty() && pod_state.is_some() && max_fit < unacked.len();
        if pod_deferred {
            pod_state = None;
            max_fit = beacon::max_proofs_for(roster.is_some(), activity.is_some(), false, has_ch);
        }
        let overflow = unacked.len() > max_fit && max_fit > 0;
        let proofs: Vec<_> = if unacked.len() <= max_fit {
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
        let unacked_ids: Vec<_> = proofs.iter().map(|p| (p.target_idx, p.challenge_id)).collect();
        let mut core: BeaconCore = (
            fleet_id,
            active,
            session,
            roster_mark,
            activity,
            self.membership.current_broadcast_challenge().map(|c| c.id),
        );
        let ba = &self.beacon_air;
        let sent_ago = |ms| ba.last_sent.is_none_or(|at| now.mono.saturating_since(at) >= ms);
        let hb = if !active && ba.seq == 1 {
            1_000
        } else if pod_state.is_some() || roster.as_ref().is_some_and(|r| !r.peers.is_empty()) {
            BEACON_ACTIVE_HEARTBEAT_MS
        } else {
            BEACON_IDLE_HEARTBEAT_MS
        };
        let (core_chg, pod_chg, new_proof) = match &ba.last_snapshot {
            None => (true, !pod_deferred && pod_mark.is_some(), !unacked_ids.is_empty()),
            Some(prev) => (
                prev.core != core,
                !pod_deferred
                    && match (prev.pod_state, pod_mark) {
                        (None, None) => false,
                        (Some((a1, s1)), Some((a2, s2))) => a1 != a2 || !s1.same_values(&s2),
                        _ => true,
                    },
                unacked_ids.iter().any(|id| !prev.unacked_proofs.contains(id)),
            ),
        };
        let pod_due = pod_chg
            && ba
                .last_pod_state_change
                .is_none_or(|at| now.mono.saturating_since(at) >= pod_state::CHANGE_MS);
        let piggy = force
            || core_chg
            || pod_due
            || (new_proof && (!active || sent_ago(BEACON_PROOF_COALESCE_MS)))
            || sent_ago(hb)
            || (overflow && sent_ago(BEACON_OVERFLOW_RETRY_MS));
        let ch_due = has_ch && self.membership.broadcast_challenge_due(now.mono, piggy);
        ret!(!(piggy || ch_due), None);
        let challenge = has_ch
            .then(|| self.membership.ensure_broadcast_challenge(now.mono, piggy))
            .flatten()
            .map(|(c, _)| ChallengeSection {
                id: c.id,
                nonce: c.nonce,
                confirmed_mask: c.confirmed,
            });
        let ba = &mut self.beacon_air;
        ba.seq = ba.seq.saturating_add(1);
        let frame = FleetBeacon {
            sent: now.unix,
            reporter,
            session,
            seq: ba.seq,
            roster,
            activity,
            pod_state,
            challenge,
            proofs,
        }
        .encode(&keys)?;
        if overflow {
            ba.proof_cursor = ba.proof_cursor.wrapping_add(max_fit);
        }
        if pod_chg && !pod_deferred {
            ba.last_pod_state_change = Some(now.mono);
        }
        ba.last_sent = Some(now.mono);
        core.5 = challenge.map(|c| c.id);
        let saved_pod = if pod_deferred {
            ba.last_snapshot.as_ref().and_then(|s| s.pod_state)
        } else {
            pod_mark
        };
        ba.last_snapshot =
            Some(BeaconSnapshot { core, pod_state: saved_pod, unacked_proofs: unacked_ids });
        Some(frame)
    }
    fn due_setup_frame(&mut self, now: Clock, enrolled: bool, active: bool) -> Option<Vec<u8>> {
        let period = if enrolled { SETUP_REFRESH_MS } else { presence::REFRESH_MS };
        ret!(
            active
                && self
                    .beacon_air
                    .setup_aired
                    .is_some_and(|at| now.mono.saturating_since(at) < period),
            None
        );
        let frame = presence::advertise_setup(
            self.local_address?,
            &self.local_name,
            now.unix,
            Some(enrolled),
        )?;
        self.beacon_air.setup_aired = Some(now.mono);
        Some(frame)
    }
    fn publish_beacon(&mut self, now: Clock, force: bool, effects: &mut Vec<Effect>) -> bool {
        let Some(bytes) = self.build_due_beacon(now, force) else { return false };
        self.beacon_air.primary = PrimaryAir::Beacon;
        effects.push(Effect::Advertise(bytes));
        true
    }
    pub(crate) fn collect_air(&mut self, now: Clock, effects: &mut Vec<Effect>) {
        if self.revalidation_keys().is_none() || self.local_address.is_none() {
            self.release_aux_air(effects);
            (self.beacon_air.last_snapshot, self.beacon_air.last_sent) = (None, None);
            if self.beacon_air.primary == PrimaryAir::Beacon {
                self.beacon_air.primary = PrimaryAir::Off;
            }
            let conn = self.connection.stage() == Stage::Connecting
                && self.connection.may_open(now.mono)
                && self.connection.bluez != Some(true)
                && self.connection.socket != Some(true);
            let can_setup = self.local_address.is_some()
                && !self.membership.is_unavailable()
                && !self.revocation_pending()
                && !conn;
            match self.outbound.due(now.mono) {
                Duty::Publish(item) => {
                    self.beacon_air.primary = PrimaryAir::Interrupted;
                    effects.push(Effect::Advertise(item.into_bytes()));
                }
                Duty::Release => {
                    (self.beacon_air.primary, self.beacon_air.setup_aired) =
                        (PrimaryAir::Off, None);
                    if let Some(f) =
                        can_setup.then(|| self.due_setup_frame(now, false, false)).flatten()
                    {
                        self.beacon_air.primary = PrimaryAir::Setup;
                        effects.push(Effect::Advertise(f));
                    } else {
                        effects.push(Effect::ReleaseAir);
                    }
                }
                Duty::Hold if !self.outbound.has_control_work() => {
                    let active = self.beacon_air.primary == PrimaryAir::Setup;
                    if !can_setup && active {
                        (self.beacon_air.primary, self.beacon_air.setup_aired) =
                            (PrimaryAir::Off, None);
                        effects.push(Effect::ReleaseAir);
                    } else if can_setup {
                        if let Some(f) = self.due_setup_frame(now, false, active) {
                            self.beacon_air.primary = PrimaryAir::Setup;
                            effects.push(Effect::Advertise(f));
                        }
                    }
                }
                Duty::Hold => {}
            }
            return;
        }
        self.queue_outgoing_route(now);
        let want_setup = self.fleet_active()
            && self.panel_open(now.mono)
            && !self.enrollment.phase().active()
            && self.outbound.route.is_none();
        if self.air_channels >= 2 {
            self.publish_beacon(now, self.beacon_air.primary != PrimaryAir::Beacon, effects);
            match self.outbound.due(now.mono) {
                Duty::Publish(item) => {
                    self.beacon_air.control = ControlAir::Control;
                    effects.push(Effect::AdvertiseControl(item.into_bytes()));
                }
                Duty::Release if self.beacon_air.control == ControlAir::Control => {
                    self.beacon_air.control = ControlAir::Off;
                    effects.push(Effect::ReleaseControl);
                }
                Duty::Release | Duty::Hold => {}
            }
            if self.air_channels >= 3 {
                if want_setup {
                    if let Some(f) = self.due_setup_frame(now, true, self.beacon_air.setup_on_air) {
                        self.beacon_air.setup_on_air = true;
                        effects.push(Effect::AdvertiseSetup(f));
                    }
                } else if std::mem::take(&mut self.beacon_air.setup_on_air) {
                    self.beacon_air.setup_aired = None;
                    effects.push(Effect::ReleaseSetup);
                }
            } else {
                if std::mem::take(&mut self.beacon_air.setup_on_air) {
                    effects.push(Effect::ReleaseSetup);
                }
                if !self.outbound.has_control_work()
                    && self.beacon_air.control != ControlAir::Control
                {
                    let active = self.beacon_air.control == ControlAir::Setup;
                    if want_setup {
                        if let Some(f) = self.due_setup_frame(now, true, active) {
                            self.beacon_air.control = ControlAir::Setup;
                            effects.push(Effect::AdvertiseControl(f));
                        }
                    } else if active {
                        (self.beacon_air.control, self.beacon_air.setup_aired) =
                            (ControlAir::Off, None);
                        effects.push(Effect::ReleaseControl);
                    }
                }
            }
            return;
        }
        self.release_aux_air(effects);
        if self.outbound.has_control_work() {
            let slot = self.beacon_air.single_slot_counter;
            self.beacon_air.single_slot_counter = slot.wrapping_add(1);
            ret!(
                slot.is_multiple_of(4)
                    && self
                        .beacon_air
                        .last_sent
                        .is_none_or(|at| now.mono.saturating_since(at) >= 2_000)
                    && self.publish_beacon(now, false, effects)
            );
            match self.outbound.due(now.mono) {
                Duty::Publish(item) => {
                    self.beacon_air.primary = PrimaryAir::Interrupted;
                    effects.push(Effect::Advertise(item.into_bytes()));
                }
                Duty::Release => {
                    self.beacon_air.primary = PrimaryAir::Interrupted;
                    self.publish_beacon(now, true, effects);
                }
                Duty::Hold => {}
            }
        } else if want_setup
            && self
                .beacon_air
                .setup_aired
                .is_none_or(|at| now.mono.saturating_since(at) >= SETUP_REFRESH_MS)
        {
            if let Some(f) = self.due_setup_frame(now, true, false) {
                self.beacon_air.primary = PrimaryAir::Interrupted;
                effects.push(Effect::Advertise(f));
            }
        } else {
            let restore = self.beacon_air.primary == PrimaryAir::Interrupted
                && self
                    .beacon_air
                    .setup_aired
                    .is_none_or(|at| now.mono.saturating_since(at) >= 500);
            self.publish_beacon(
                now,
                restore || self.beacon_air.primary == PrimaryAir::Off,
                effects,
            );
        }
    }
    pub(crate) fn hear_beacon(&mut self, bytes: &[u8], now: Clock) -> bool {
        let (Some(keys), Some(local)) = (self.revalidation_keys(), self.local_address) else {
            return false;
        };
        let Some(b) = FleetBeacon::decode(bytes, &keys, Some(local), now.unix) else {
            return false;
        };
        let (label, local_idx) = {
            let Some(fleet) = self.membership.fleet() else { return false };
            let Some(m) = fleet.member(b.reporter) else { return false };
            (m.label.clone(), fleet.member_index(local))
        };
        let Some(new_ses) = self.peers.accept_beacon(b.reporter, b.session, b.seq, b.sent) else {
            return true;
        };
        self.roster_dirty = true;
        self.discovery.observe(b.reporter, label, b.sent, true, Some(b.session));
        if new_ses {
            self.beacon_air.last_sent = None;
        }
        if let (Some(ch), Some(my_idx)) = (b.challenge, local_idx) {
            let acked = (ch.confirmed_mask & 1u32.checked_shl(u32::from(my_idx)).unwrap_or(0)) != 0;
            if let Some(pc) = self
                .beacon_air
                .peer_challenges
                .get_mut(&b.reporter)
                .filter(|pc| pc.challenge_id == ch.id && pc.nonce == ch.nonce)
            {
                pc.seen_at = now.mono;
                pc.acked |= acked;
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
            for e in b.proofs.iter().filter(|e| e.target_idx == my_idx) {
                let Some(nonce) = self
                    .membership
                    .find_broadcast_challenge(e.challenge_id, now.mono)
                    .map(|c| c.nonce)
                else {
                    continue;
                };
                if !self
                    .roster_channel(b.reporter)
                    .is_some_and(|rc| rc.verify_proof(&nonce, &e.tag))
                {
                    continue;
                }
                let waiting = self.membership.needs_revalidation();
                if self
                    .membership
                    .confirm_peer_broadcast(b.reporter, e.challenge_id, now.mono)
                    .is_some()
                    && waiting
                    && self.fleet_active()
                {
                    eprintln!("fleetpodsd: fleet active (all peers confirmed)");
                }
            }
        }
        ret!(!self.fleet_active(), true);
        if let Some(r) = b.roster.clone() {
            let worn = b.pod_state.is_some_and(|p| p.accessory == r.accessory && p.state.wearing());
            self.hear_roster(&b, r, worn, now);
        }
        if let (Some(a), Some(fleet)) = (b.activity, self.membership.fleet()) {
            let (sel, trk, acc_keys) =
                (self.config.accessory, &self.tracked, &self.membership.accessory_keys);
            self.activity_preference.hear_beacon(
                b.sent,
                ActivityRecord { fleet: keys.id, accessory: a.accessory, owner: a.owner, at: a.at },
                |p| sel == Some(p) || trk.contains_key(&p) || acc_keys.contains_key(&p),
                now.unix,
                |addr| addr == local || fleet.member(addr).is_some(),
            );
        }
        if let (Some(p), Some(fleet), Some(sel)) =
            (b.pod_state, self.membership.fleet(), self.config.accessory)
        {
            self.pod_state.record(
                keys.id,
                sel,
                b.reporter,
                b.session,
                b.seq,
                b.sent,
                p.accessory,
                p.state,
                now,
                |r| r != local && fleet.member(r).is_some(),
            );
        }
        true
    }
    fn hear_roster(&mut self, b: &FleetBeacon, r: RosterSection, peer_worn: bool, now: Clock) {
        ret!(!roster_air::fresh(b.sent, now.unix));
        let (rep, flag, audio_source, rem) = (b.reporter, r.flag, r.audio_source, r.peers.clone());
        let report = RosterReport {
            reporter_address: rep,
            accessory: r.accessory,
            seq: b.seq,
            at: now.mono,
            sent: b.sent,
            peers: r.peers,
            audio_source,
            flag,
            air_session: b.session,
        };
        let prev_intent = self
            .peers
            .fresh_from(now, r.accessory, rep)
            .is_some_and(|old| old.flag == RosterFlag::Intent && old.air_session == b.session);
        let mut outcome = self.peers.store_matching(report.clone(), self.config.accessory);
        let peer_owns = audio_source == Some(rep);
        let idle_unworn = self.accessory.playback_blocked()
            && !self.output.wants_output()
            && !self.audio.local_playing;
        let peer_active = peer_owns
            || (idle_unworn && (report.peers.len() > self.pod_peers().len() || peer_worn));
        let follow = !self.ready()
            || flag == RosterFlag::Intent
            || (peer_owns && !matches!(flag, RosterFlag::AudioIdle | RosterFlag::Pending))
            || (peer_active
                && (!matches!(self.resolved(now).holder, Holder::Local { .. }) || idle_unworn)
                && !self.output.wants_output());
        if outcome == Ingest::Mismatched
            && self.tracked.contains_key(&report.accessory)
            && report.peers.contains(&rep)
            && follow
            && self.try_promote(report.accessory, Promotion::Active, now)
        {
            self.peers.store_air(report);
            outcome = Ingest::Stored;
        }
        ret!(outcome != Ingest::Stored);
        if !matches!(flag, RosterFlag::Pending | RosterFlag::AudioIdle) {
            if let Some(src) = audio_source {
                self.note_peer_active_playback(src, now.mono);
            }
        }
        if !rem.is_empty() {
            if !self.ready() && flag != RosterFlag::Pending {
                self.route_air.observed_handover.take_if(|h| rem.contains(&h.incoming));
            }
            self.roster_dirty |= self.selected.pod_peers.adopt_order(&rem);
            self.selected.held_roster = Some((rep, rem.clone()));
        } else {
            self.selected.held_roster.take_if(|(r, _)| *r == rep);
        }
        let probe_ok = match self.roster_probe {
            RosterProbe::Idle => true,
            RosterProbe::Cooldown(u) => now.mono >= u,
            RosterProbe::Armed { .. } => false,
        };
        if probe_ok
            && flag != RosterFlag::Pending
            && self.ready()
            && !self.connection.apple_reconnect()
            && rem.len() == 2
            && rem.contains(&rep)
            && self.local_address.is_some_and(|l| {
                let c = self.pod_peers();
                c.len() == 2 && c.contains(&l) && !rem.contains(&l)
            })
        {
            self.roster_probe = RosterProbe::Armed {
                generation: self.connection.generation,
                deadline: now.mono + ROSTER_PROBE_MS,
                cooldown: now.mono + ROSTER_PROBE_INTERVAL_MS,
            };
            self.queue_control(setup::request_keys().to_vec());
        }
        if flag == RosterFlag::Intent && !prev_intent {
            self.note_fleet_intent(rep, now);
        }
    }
    pub fn import_roster_watermark(&mut self, bytes: &[u8]) -> bool {
        self.peers.import_air(bytes)
    }
    pub fn restore_activity_preference(&mut self, bytes: &[u8]) -> bool {
        self.activity_preference.restore(bytes)
    }
    pub(crate) fn queue_outgoing_route(&mut self, now: Clock) {
        if !self.routing.phase.busy() {
            self.route_air.active = None;
            return;
        }
        let tx = self.routing.tx;
        if self.route_air.active.as_ref().is_none_or(|a| a.tx != tx) {
            self.route_air.active = Some(ActiveRouteTx {
                tx,
                wait_from: now.mono,
                air_at: None,
                packet: None,
                connection: None,
            });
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
        let due =
            active.air_at.is_none_or(|at| now.mono.saturating_since(at) >= route_air::RETRY_MS);
        let (kind, retain, note) = match self.routing.phase {
            Phase::WaitingAdmission if due => (RouteKind::Request, None, false),
            Phase::Connecting if ready => (RouteKind::Connection, self.routing.retain, true),
            Phase::WaitingCompletion if due => {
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
            ret!(
                (note && retain.is_none())
                    || (kind == RouteKind::Request && !self.is_fleet_peer(target)),
                None
            );
            let target_session = self.discovery.hosts().iter().find_map(|h| {
                (h.address == target && h.authenticated).then_some(h.session).flatten()
            })?;
            let frame = self.make_route_frame(RouteMessage {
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
            })?;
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
        ret!(!route_air::fresh(sent, now.unix));
        let rem = sent
            .0
            .saturating_add(route_air::LIFETIME_MS)
            .saturating_sub(now.unix.0)
            .min(max_air_ms);
        self.outbound.offer_route(frame, now.mono + rem);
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
        if let Some((_, held)) = &self.selected.held_roster {
            held.iter().for_each(|&p| add(p));
        }
        if let Some(&remote) = self.accessory.remote_address.as_fresh() {
            add(remote);
        }
        peers
    }
    pub(crate) fn pod_broadcast(&self, now: Clock) -> Vec<Address> {
        let Some(local) = self.local_address else { return Vec::new() };
        let cur = self.pod_peers();
        ret!(!self.ready() || !cur.contains(&local) || cur.len() > 2, Vec::new());
        let held = self.selected.held_roster.as_ref().map(|(r, _)| *r);
        let rep =
            self.config.accessory.zip(held).and_then(|(a, r)| {
                self.peers.fresh_from(now, a, r).map(|rep| rep.peers.as_slice())
            });
        let list = crate::fleet::roster::complete_solo_list(cur, local, held, rep.unwrap_or(&[]));
        if list.len() == 1 && list[0] == local && !self.selected.pod_peers.pair_seen {
            let still = |p: Address| {
                self.config
                    .accessory
                    .and_then(|a| self.peers.fresh_from(now, a, p))
                    .is_none_or(|r| r.peers.contains(&p))
            };
            let comp = (self.accessory.source.known().is_none_or(|s| !s.local)
                && self.accessory.ownership.known() != Some(&true))
            .then(|| {
                self.accessory
                    .remote_address
                    .as_fresh()
                    .copied()
                    .filter(|&r| r != local && self.is_fleet_peer(r) && still(r))
            })
            .flatten()
            .or_else(|| {
                (matches!(
                    self.routing.phase,
                    Phase::Connecting | Phase::WaitingCompletion | Phase::Success
                ) && self
                    .selected
                    .acl_up_at
                    .is_none_or(|at| now.unix.0.saturating_sub(at.0) <= SOLO_RETAIN_GRACE_MS))
                .then(|| {
                    self.routing
                        .retain
                        .filter(|&k| k != local && self.routing.peer != Some(k) && still(k))
                })
                .flatten()
            });
            if let Some(peer) = comp {
                return vec![peer, local];
            }
        }
        list
    }
    pub(crate) fn note_pod_peers(&mut self, peers: Vec<Address>, now: UnixMs) {
        let joined =
            self.selected.acl_up_at.is_some_and(|at| now.0.saturating_sub(at.0) <= JOIN_WITNESS_MS);
        ret!(!self.selected.pod_peers.update(peers, self.local_address, joined, now));
        let cur = self.selected.pod_peers.current();
        self.peer_playback.retain(|p, _| cur.contains(p));
        self.route_air.observed_handover.take_if(|h| cur.contains(&h.incoming));
    }
    pub(crate) fn note_peer_active_playback(&mut self, peer: Address, now: MonoMs) {
        ret!(self.local_address == Some(peer) || !self.pod_peers().contains(&peer));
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
        ret!(self.local_address == Some(peer) || !self.pod_peers().contains(&peer));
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
                    *phase = session::StemPhase::Resume { at: now.mono + 600 };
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
                r.flag != RosterFlag::Pending
                    && r.reporter_address == peer
                    && r.audio_source == Some(peer)
            })
            .map(|r| (r.flag != RosterFlag::AudioIdle, r.at));
        [relay, roster]
            .into_iter()
            .flatten()
            .max_by_key(|(_, at)| at.0)
            .filter(|(_, at)| self.accessory.source.at().is_none_or(|src| *at >= src))
    }
    fn roster_audio(&self, now: Clock) -> (Option<Address>, bool) {
        let r = self.resolved(now);
        ret!(r.source != SeatSource::Direct, (None, false));
        match r.holder {
            Holder::Local { playing } => (self.local_address, !playing),
            Holder::Remote { address, playing } => (address, !playing),
            Holder::Unknown => (None, false),
        }
    }
    pub(crate) fn learn_apple_name(&mut self, address: Address, label: &str) {
        ret!(
            self.local_address == Some(address)
                || self.config.accessory == Some(address)
                || self.membership.contains(address)
        );
        if crate::devices::omarchy_label(label) {
            self.apple_labels_dirty |= self.apple_labels.remove(&address).is_some();
            return;
        }
        let Some(label) = crate::devices::valid_label(label) else { return };
        ret!(self.apple_labels.get(&address).is_some_and(|old| {
            old == label
                || (crate::devices::generic_label(label) && !crate::devices::generic_label(old))
        }));
        self.apple_labels.insert(address, label.to_owned());
        self.apple_labels_dirty = true;
    }
    pub(crate) fn introduce_peers(&mut self) {
        ret!(!self.ready() || !self.pod_peers_known());
        let Some(local) = self.local_address.filter(|l| self.pod_peers().contains(l)) else {
            return;
        };
        let gen = self.connection.generation;
        if self.selected.introduced_peers.0 != gen {
            self.selected.introduced_peers = (gen, HashMap::new());
        }
        let cur = self.selected.pod_peers.current();
        self.selected.introduced_peers.1.retain(|p, _| cur.contains(p));
        let playing = self.audio.local_playing && !self.accessory.playback_blocked();
        for &peer in cur {
            if peer == local {
                continue;
            }
            match self.selected.introduced_peers.1.get(&peer).copied() {
                None => {
                    for pkt in setup::introduction(local, peer, &self.local_name, playing) {
                        self.effects.control_out.push((gen, pkt));
                    }
                }
                Some(sent) if sent != Some(playing) => {
                    self.effects.control_out.push((
                        gen,
                        setup::media_information(local, peer, &self.local_name, playing),
                    ));
                }
                Some(_) => continue,
            }
            self.selected.introduced_peers.1.insert(peer, Some(playing));
        }
    }
    fn make_route_frame(&mut self, mut msg: RouteMessage) -> Option<Vec<u8>> {
        let (fleet, keys) = (self.active_fleet()?.id, self.fleet_keys()?);
        msg.source_session = self.routing_session(Some(fleet));
        self.route_air.seq = self.route_air.seq.checked_add(1)?;
        msg.sequence = self.route_air.seq;
        ret!(msg.source_session == [0; 16] || msg.sent.0 == 0, None);
        route_air::advertise(&msg, &keys)
    }
    pub(crate) fn hear_route(&mut self, msg: RouteMessage, now: Clock) {
        let Some(local) = self.local_address else { return };
        ret!(!route_air::fresh(msg.sent, now.unix));
        if msg.target != local {
            self.observe_peer_route(&msg, now);
            return;
        }
        let Some(fleet) = self.active_fleet().map(|f| f.id) else { return };
        ret!(
            msg.target_session != self.routing_session(Some(fleet))
                || !self.is_fleet_peer(msg.source)
                || !self.discovery.refresh_session(msg.source, msg.source_session, msg.sent)
        );
        if msg.kind == RouteKind::Request {
            self.hear_request(msg, now);
            return;
        }
        let tx = u64::from_be_bytes(msg.transaction);
        let seen = (msg.source, msg.source_session, tx, msg.kind, msg.sequence);
        ret!(
            self.config.accessory != Some(msg.accessory)
                || self.routing.tx != tx
                || self.routing.peer != Some(msg.source)
                || self.route_air.seen.contains(&seen)
        );
        self.route_air.seen.push(seen);
        if self.route_air.seen.len() > 128 {
            self.route_air.seen.remove(0);
        }
        match (msg.kind, msg.result) {
            (RouteKind::Admission, Answer::Ok | Answer::VerifyConnection) => {
                ret!(!self.routing.admit(tx, msg.retain));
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
                ret!(self.route_air.pending_admission.is_some());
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
        ret!(
            self.routing_busy()
                || self.config.accessory != Some(msg.accessory)
                || !self.is_fleet_peer(msg.source)
                || !self.is_fleet_peer(msg.target)
                || self.active_fleet().is_none()
        );
        let ready = self.ready();
        let (seated, other_owns): (Vec<Address>, bool) = if ready {
            let h = self.resolved(now).holder;
            let owns = matches!(h, Holder::Local { .. })
                || matches!(h, Holder::Remote { address: Some(a), .. } if a != msg.target);
            (self.pod_peers().to_vec(), owns)
        } else if let Some(roster) = self.fresh_active_roster(now) {
            (roster.peers.clone(), roster.audio_source.is_some_and(|a| a != msg.target))
        } else {
            return;
        };
        let tx = u64::from_be_bytes(msg.transaction);
        let keeps = |out: Address| {
            if ready {
                msg.retain == Some(local)
            } else {
                msg.retain.is_some_and(|r| r != out)
            }
        };
        let mk = |outgoing, incoming| {
            Some(ObservedHandover {
                outgoing,
                incoming,
                tx,
                until: now.mono + OBSERVED_HANDOVER_MS,
            })
        };
        match msg.kind {
            RouteKind::Request
                if seated.len() >= 2
                    && seated.contains(&msg.target)
                    && !seated.contains(&msg.source)
                    && other_owns =>
            {
                self.route_air.observed_handover = mk(msg.target, msg.source);
            }
            RouteKind::Admission
                if matches!(msg.result, Answer::Ok | Answer::VerifyConnection)
                    && keeps(msg.source)
                    && !seated.contains(&msg.target) =>
            {
                self.route_air.observed_handover = mk(msg.source, msg.target);
            }
            RouteKind::Connection if keeps(msg.target) && !seated.contains(&msg.source) => {
                self.route_air.observed_handover = mk(msg.target, msg.source);
            }
            RouteKind::Admission | RouteKind::Complete => {
                self.route_air.observed_handover.take_if(|h| h.tx == tx);
            }
            _ => {}
        }
    }
    fn replay_saved_route(&mut self, msg: &RouteMessage, now: Clock) -> bool {
        let Some((sent, pkt)) = self.route_air.reply.as_ref().and_then(|(src, ses, seq, timed)| {
            (*src == msg.source && *ses == msg.source_session && *seq == msg.sequence)
                .then(|| timed.clone())
        }) else {
            return false;
        };
        let max_air =
            if self.routing.phase.busy() { route_air::LIFETIME_MS } else { ROUTE_REPLY_AIR_MS };
        self.offer_route_frame(sent, pkt, max_air, now);
        true
    }
    fn admission_retain(&self, requester: Address, now: Clock) -> Option<Address> {
        let mut seated = self.seated_members();
        seated.retain(|p| *p != requester);
        let holder = self.resolved(now).holder;
        if matches!(holder, Holder::Remote { playing: true, .. })
            || (seated.len() == 2 && matches!(holder, Holder::Remote { .. }))
        {
            let addr = match holder {
                Holder::Remote { address, .. } => address,
                _ => None,
            };
            let peer = addr.or_else(|| self.pod_pair_other()).or_else(|| {
                (seated.len() == 2)
                    .then(|| seated.iter().copied().find(|&p| Some(p) != self.local_address))
                    .flatten()
            });
            return peer.filter(|&p| {
                (self.pod_peers().contains(&p) || seated.contains(&p))
                    && Some(p) != self.local_address
                    && p != requester
            });
        }
        ret!(seated.len() == 1, Some(seated[0]));
        self.local_address
            .filter(|l| seated.len() == 2 && seated.contains(l) && !seated.contains(&requester))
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
                } else if self.pod_peers().len() == 2 && !self.pod_peers().contains(&msg.source) {
                    self.selected.priority_until = Some(now.mono + 5_000);
                    self.queue_control(setup::priority(stay, Some(msg.source)).unwrap());
                    Some((5_000, AdmissionPrereq::PriorityAck))
                } else {
                    None
                };
                if let Some((timeout_ms, prereq)) = prereq {
                    self.route_air.record_water(msg.source, msg.source_session, msg.sequence);
                    self.route_air.pending_admission = Some(PendingAdmission {
                        until: now.mono + timeout_ms,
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
        ret!(self.routing.tx != tx || self.routing.phase != Phase::WaitingConnection);
        let retain = self.routing.retain;
        if result != Answer::Ok {
            self.routing.fail(tx, result.text(), now.unix);
        }
        self.reply_route(&req, RouteKind::Admission, result, retain, now);
    }
    fn reply_route(
        &mut self,
        inc: &RouteMessage,
        kind: RouteKind,
        res: Answer,
        retain: Option<Address>,
        now: Clock,
    ) -> bool {
        let Some(pkt) = self.make_route_frame(RouteMessage {
            kind,
            result: res,
            source: inc.target,
            target: inc.source,
            source_session: [0; 16],
            target_session: inc.source_session,
            sequence: 0,
            transaction: inc.transaction,
            sent: now.unix,
            accessory: inc.accessory,
            retain,
        }) else {
            return false;
        };
        self.route_air.reply =
            Some((inc.source, inc.source_session, inc.sequence, (now.unix, pkt.clone())));
        let max_air =
            if kind == RouteKind::Admission && res == Answer::Ok && self.routing.phase.busy() {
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
        self.local_address.is_some_and(|l| {
            self.enrollment.begin_outgoing(l, peer, name, AuthKind::Code(code), id, now.mono)
        })
    }
    pub fn saved_fleet(&self) -> Option<Fleet> {
        self.membership.fleet().cloned()
    }
    pub(crate) fn queue_accessory_keys(&mut self) {
        if !self.membership.accessory_keys.is_empty() {
            self.write_accessory_keys();
        }
    }
    fn write_accessory_keys(&mut self) {
        self.effects.queued.push(Effect::WriteSecret {
            name: KEYS_ITEM.into(),
            bytes: encode_keys(&self.membership.accessory_keys),
        });
    }
    pub(crate) fn keyring_loaded(
        &mut self,
        load: Load,
        keys: Option<BTreeMap<Address, AccessoryKeys>>,
        revs: Vec<StoredRevocation>,
    ) {
        self.restore_revocations(revs);
        ret!(matches!(load, Load::Locked) || !self.membership.is_unavailable());
        if let Load::Invalid(err) = load {
            eprintln!("fleetpodsd: {err}; run 'fleetpods fleet-reset' to clear it");
            self.membership.mark_unavailable(true);
            return;
        }
        ret!(self.revocation_pending());
        match load {
            Load::Open { device_key, fleet, admin_session } => {
                self.retire_fleet_traffic(false);
                self.device_key = device_key;
                self.membership.clear_to_empty();
                if self.is_fleet_revoked(&fleet) {
                    self.clear_local_fleet_state();
                    return;
                }
                self.restore_saved_fleet(*fleet, admin_session);
            }
            Load::LegacyV1 { device_key, legacy } => {
                self.clear_local_fleet_state();
                self.device_key = device_key;
                self.membership.set_legacy_v1(legacy);
            }
            Load::Missing { device_key } => {
                self.clear_local_fleet_state();
                self.device_key = device_key;
            }
            Load::Locked | Load::Invalid(_) => unreachable!(),
        }
        if let Some(loaded) = keys {
            for (addr, k) in &loaded {
                self.membership.accessory_keys.entry(*addr).or_insert_with(|| k.clone());
            }
            if self.membership.accessory_keys != loaded {
                self.queue_accessory_keys();
            }
        } else {
            self.queue_accessory_keys();
        }
    }
    fn fleet_op_busy(&self) -> bool {
        self.routing.phase.busy()
            || self.enrollment.phase().active()
            || self.pending_write.is_some()
    }
    fn require_active_fleet(&self) -> Result<&Fleet, &'static str> {
        self.active_fleet().ok_or_else(|| {
            if self.revocation_pending() {
                "fleet revocation is pending persistence"
            } else if self.membership.needs_revalidation() {
                "waiting for all other fleet computers to confirm membership"
            } else {
                "this computer is not in a fleet"
            }
        })
    }
    pub(crate) fn check_create_fleet(
        &self,
        peer: Address,
        name: &str,
        pw: &str,
    ) -> Result<(), &'static str> {
        ret!(self.local_address.is_none(), Err("Bluetooth adapter is not ready"));
        ret!(
            self.local_address == Some(peer) || !valid_name(name),
            Err("invalid peer for fleet creation")
        );
        ret!(self.membership.is_unavailable(), Err("unlock the keyring before starting a fleet"));
        ret!(self.membership.fleet().is_some(), Err("this computer is already in a fleet"));
        ret!(self.fleet_op_busy(), Err("finish or cancel the current fleet operation, then retry"));
        validate_passphrase_for_set(pw).map_err(|e| e.message())
    }
    #[allow(clippy::too_many_arguments)]
    pub fn begin_create_fleet(
        &mut self,
        peer: Address,
        name: &str,
        fid: FleetId,
        admin: AdminSession,
        kb: AdminKeybox,
        stay: bool,
        now: Clock,
    ) -> bool {
        ret!(
            self.membership.is_unavailable()
                || self.membership.fleet().is_some()
                || self.fleet_op_busy(),
            false
        );
        let Some(id) = os::random_array().map(InvitationId::new) else { return false };
        let legacy = self
            .membership
            .legacy_v1()
            .filter(|l| l.has_member(peer))
            .map(LegacyV1::upgrade_secret);
        let letter = if let Some(secret) = legacy {
            let Some(local) = self.local_address else { return false };
            let mac = upgrade_hello_mac(&secret, id, local, peer, &self.local_name, now.unix);
            ret!(
                !self.enrollment.begin_outgoing(
                    local,
                    peer,
                    name,
                    AuthKind::Legacy(secret),
                    id,
                    now.mono
                ),
                false
            );
            Letter::UpgradeHello { id, name: self.local_name.clone(), sent: now.unix, mac }
        } else {
            let Ok(code) = Code::from_os() else { return false };
            ret!(!self.invite(peer, name, code, id, now), false);
            Letter::Hello { id, name: self.local_name.clone() }
        };
        if let Some(e) = self.enrollment.current.as_mut() {
            e.pending_admin = Some((fid, admin, kb, stay));
        }
        self.send(peer, letter);
        true
    }
    pub(crate) fn admin_unlock_target(
        &self,
        now: Clock,
    ) -> Result<(FleetId, [u8; 32], AdminKeybox), &'static str> {
        ret!(
            self.admin_fail_until.is_some_and(|u| now.mono < u),
            Err("wait a moment before trying the fleet passphrase again")
        );
        ret!(
            self.membership.is_unavailable(),
            Err("unlock the keyring before signing in as fleet admin")
        );
        let f = self.require_active_fleet()?;
        Ok((f.id, f.admin_pk, f.admin_keybox.clone()))
    }
    pub(crate) fn note_admin_fail(&mut self, now: Clock) {
        self.admin_fail_until = Some(now.mono + 1_000);
    }
    pub fn on_admin_unlocked(&mut self, admin: AdminSession, persisted: bool, now: Clock) -> bool {
        ret!(
            !self.fleet_active()
                || !self.membership.unlock_admin(UnlockedAdmin::new(admin, persisted, now.mono)),
            false
        );
        (self.keyring_cleanups[KeyringCleanup::AdminKey as usize], self.admin_fail_until) =
            (None, None);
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
        self.keyring_cleanups[KeyringCleanup::AdminKey as usize] = None;
        self.membership.lock_admin();
    }
    pub(crate) fn rotation_target(
        &self,
        rm: Option<Address>,
        has_pw: bool,
        npw: Option<&str>,
        now: Clock,
    ) -> Result<RotationTarget, &'static str> {
        ret!(
            self.admin_fail_until.is_some_and(|u| now.mono < u),
            Err("wait a moment before trying the fleet passphrase again")
        );
        ret!(self.local_address.is_none(), Err("Bluetooth adapter is not ready"));
        ret!(self.membership.is_unavailable(), Err("unlock the keyring before updating the fleet"));
        ret!(self.fleet_op_busy(), Err("finish or cancel the current fleet operation, then retry"));
        if let Some(p) = npw {
            validate_passphrase_for_set(p).map_err(|e| e.message())?;
        }
        let fleet = self.require_active_fleet()?.clone();
        let unlocked = self.active_admin().map(|a| a.session.clone());
        ret!(!has_pw && unlocked.is_none(), Err("sign in as fleet admin first"));
        if let Some(peer) = rm {
            ret!(
                self.local_address == Some(peer),
                Err("use fleet reset to remove this machine from its fleet")
            );
            ret!(!self.is_fleet_peer(peer), Err("device is not a member of this fleet"));
            ret!(
                !fleet.members.iter().any(|m| m.address != peer),
                Err("use fleet reset to clear the last saved fleet member")
            );
        }
        Ok(RotationTarget {
            prune_chain: self.membership.all_peers_epoch_confirmed(rm),
            prune_revocation_chain: rm.is_some_and(|p| self.membership.peer_epoch_confirmed(p)),
            fleet,
            device_key: self.device_key.clone(),
            unlocked_admin: unlocked,
            persist_admin: self.admin_persisted(),
        })
    }
    #[allow(clippy::too_many_arguments)]
    pub fn apply_rotated(
        &mut self,
        mut next: Fleet,
        admin: Option<AdminSession>,
        persisted: bool,
        clear_adm: bool,
        clear_v1: bool,
        removed: Option<(Address, Option<SealedRevocation>)>,
        now: Clock,
    ) -> bool {
        if clear_adm {
            self.schedule_cleanup(KeyringCleanup::AdminKey);
        }
        ret!(self.revocation_pending(), false);
        (self.pending_write, self.admin_fail_until) = (None, None);
        if persisted {
            self.keyring_cleanups[KeyringCleanup::AdminKey as usize] = None;
        }
        if let Some((peer, Some(notice))) = &removed {
            next.record_revoked_proof(*peer, notice.clone());
        }
        let repl = admin.map(|s| UnlockedAdmin::new(s, persisted, now.mono));
        ret!(self.apply_fleet_with_admin(next, repl).is_err(), false);
        if clear_v1 {
            self.schedule_cleanup(KeyringCleanup::LegacyV1);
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
        true
    }
    fn forget_removed_peer(&mut self, peer: Address) {
        self.activity_preference.forget_owner(peer);
        self.discovery.forget(peer);
        self.peers.forget(peer);
        self.route_air.water.remove(&peer);
        self.roster_sync_sent.remove(&peer);
        if let Some((reporter, peers)) = &mut self.selected.held_roster {
            if *reporter == peer {
                self.selected.held_roster = None;
            } else {
                peers.retain(|a| *a != peer);
            }
        }
        self.selected.introduced_peers.1.remove(&peer);
        self.peer_playback.remove(&peer);
        self.beacon_air.peer_challenges.remove(&peer);
        self.roster_dirty = true;
    }
    pub(crate) fn take_invitation(&mut self, id: InvitationId) -> Result<Enrollment, &'static str> {
        ret!(
            !self
                .enrollment
                .current
                .as_ref()
                .is_some_and(|e| e.id == id && e.phase() == EnrollPhase::Incoming),
            Err("error: this invitation is no longer awaiting a code\n")
        );
        Ok(std::mem::take(&mut self.enrollment))
    }
    pub(crate) fn check_rejoin(&self, peer: Address) -> Result<(), &'static str> {
        ret!(
            self.enrollment.phase().active()
                || self.pending_write.is_some()
                || self.local_address.is_none()
                || self.local_address == Some(peer),
            Err("error: finish the current fleet operation and enable Bluetooth before leaving\n")
        );
        Ok(())
    }
    pub(crate) fn reset_fleet(&mut self, _cleared: KeyringCleared) {
        self.clear_local_fleet_state();
    }
    fn clear_local_fleet_state(&mut self) {
        (self.pending_write, self.keyring_cleanups, self.admin_fail_until) =
            (None, [None, None], None);
        self.roster_sync_sent.clear();
        self.stale_presence_seen.clear();
        self.membership.clear_to_empty();
        let mut released = Vec::new();
        self.retire_air_slots(&mut released);
        self.effects.queued.extend(released);
        (
            self.enrollment,
            self.radio_inbox,
            self.outbound,
            self.discovery,
            self.routing,
            self.route_air,
            self.beacon_air,
            self.peers,
            self.selected.held_roster,
            self.session.handoff,
        ) = Default::default();
        self.outbox.clear();
        self.activity_preference.clear();
        self.pod_state.scope(None);
        self.roster_dirty = true;
        self.routing_session(None);
    }
    pub fn restore_saved_fleet(&mut self, fleet: Fleet, admin: Option<AdminSession>) {
        if self.apply_fleet_with_admin(fleet, admin.map(UnlockedAdmin::persisted)).is_ok() {
            self.membership.reset_confirmations();
        }
    }
    pub fn restore_accessory_keys(&mut self, keys: BTreeMap<Address, AccessoryKeys>) {
        self.membership.accessory_keys.extend(keys);
    }
    pub(crate) fn graph_sinks(&self) -> &[Output] {
        self.last_graph.as_ref().map_or(&[], |g| g.sinks.as_slice())
    }
    pub fn note_lid(&mut self, open: bool, now: MonoMs) {
        if open && self.accessory.lid.known() != Some(&LidState::Open) {
            let out = |p: &Evidence<Placement>| {
                p.known().is_some_and(|p| p.in_ear == Some(true) || p.in_case == Some(false))
            };
            if !out(&self.accessory.left_placement) && !out(&self.accessory.right_placement) {
                self.selected.case_opened_at = Some(now);
            }
        } else if !open {
            self.selected.case_opened_at = None;
        }
        self.accessory.lid =
            Evidence::fresh(if open { LidState::Open } else { LidState::Closed }, now);
        self.enforce_connection_admission(now);
        if !open && self.hold.is_displaced() && self.accessory.wearing() != Some(true) {
            let worn = |p: &Evidence<Placement>| p.known().is_some_and(|p| p.in_ear == Some(true));
            if !worn(&self.accessory.left_placement) && !worn(&self.accessory.right_placement) {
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
                let keys = self.membership.accessory_keys.get(&owner);
                if Some(owner) == selected {
                    if keys.is_some_and(|k| air::resolves(&k.irk, address)) {
                        self.accessory.pairing_at = Some(now.mono);
                        self.enforce_connection_admission(now.mono);
                    }
                } else if keys.is_none_or(|k| air::resolves(&k.irk, address)) {
                    self.tracked.entry(owner).or_default().pairing_at = Some(now.mono);
                }
            } else {
                self.effects.queued.push(Effect::PauseForPairing);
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
                    report.lid = Evidence::fresh(state, now.mono);
                }
                let _ = report.observe_wear_edge(now.mono);
                if (!was_worn || self.accessory.playback_blocked())
                    && report.wearing() == Some(true)
                    && self.try_promote(owner, Promotion::Worn, now)
                {
                    self.selected.inserted_at = Some(now.mono);
                }
            }
            return;
        }
        ret!(!irk_match && selected != Some(address));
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
        ret!(self.config.accessory == Some(candidate), false);
        if reason != Promotion::ExplicitSink {
            let has_keys = self.membership.accessory_keys.contains_key(&candidate);
            let tracked = self.tracked.get(&candidate);
            let bond_ok = tracked.is_some_and(|r| r.bluez_connected);
            let allowed = match reason {
                Promotion::NewlyPaired => !has_keys && bond_ok,
                Promotion::Worn => tracked.is_some_and(|r| r.wearing() == Some(true)),
                Promotion::Active => has_keys || tracked.is_some(),
                Promotion::ExplicitSink => true,
            };
            ret!(
                !allowed
                    || self.accessory.wearing() == Some(true)
                    || (self.audio.local_playing && self.transport_active()),
                false
            );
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
            self.output.routed,
            self.seat.stepped_aside(),
            now,
        );
        self.apply_ear_action(action);
        let Some(worn) = self.accessory.wearing() else { return };
        if !worn {
            self.selected.inserted_at = None;
        }
        if self.accessory.observe_wear_edge(now) {
            self.selected.inserted_at = Some(now);
            if self.session.speaker_return == session::SpeakerReturn::Manual {
                self.session.speaker_return = session::SpeakerReturn::None;
            }
        }
    }
    pub(crate) fn apply_ear_action(&mut self, action: EarAction) {
        match action {
            EarAction::Hold => {}
            EarAction::Pause(p) => self.effects.pause_players.extend(p),
            EarAction::Resume(p) => self.queue_resume(p),
        }
    }
    pub(crate) fn begin_capture(&mut self, now: MonoMs) {
        let decoder = mic::format_for_sku(&self.accessory.sku).and_then(|fmt| Decoder::open(&fmt));
        self.mic_path.delivering.store(decoder.is_some(), Ordering::Relaxed);
        self.mic_capture = Some(decoder);
        self.mic_path.discard.store(true, Ordering::Relaxed);
        self.queue_setting(mic::start_command());
        self.microphone.arm(now);
    }
    pub(crate) fn end_capture(&mut self) {
        let capture = self.mic_capture.take();
        self.mic_path.delivering.store(false, Ordering::Relaxed);
        self.mic_path.discard.store(true, Ordering::Relaxed);
        if capture.is_some() && self.link_up() {
            self.queue_control(vec![
                0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x00, 0x00, 0x02, 0x00, 0x03, 0x01,
            ]);
        }
    }
    pub(crate) fn hear_microphone(&mut self, packet: &[u8], now: MonoMs) -> bool {
        let Some(res) = mic::audio_units(packet) else { return false };
        ret!(!self.microphone.capturing(), true);
        match res {
            Err(()) => self.microphone.malformed = self.microphone.malformed.saturating_add(1),
            Ok(units) => {
                self.microphone.note_frames(units.len() as u32, now);
                for unit in units {
                    match self
                        .mic_capture
                        .as_mut()
                        .and_then(|d| d.as_mut())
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
            && self.session.speaker_return == session::SpeakerReturn::None
            && !wear_blocked
            && mic::format_for_sku(&self.accessory.sku).is_some()
    }
    pub(crate) fn pace_microphone(&mut self, now: MonoMs) -> Option<Effect> {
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
        ret!(next == self.mic_source, None);
        if let Some((_, rate, _)) = &next {
            self.mic_path.rate.store(*rate, Ordering::Relaxed);
        }
        self.mic_source = next.clone();
        Some(match next {
            Some((address, rate, description)) => {
                Effect::ShowMicrophone { address, rate, description }
            }
            None => Effect::HideMicrophone,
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
        ret!(self.revocation_pending());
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
    pub(crate) fn fleet_pod_state(&self, now: Clock) -> Option<&pod_state::Entry> {
        let (fleet, accessory) = (self.active_fleet()?, self.config.accessory?);
        let Holder::Remote { address: Some(address), .. } = self.resolved(now).holder else {
            return None;
        };
        let report = self
            .is_fleet_peer(address)
            .then(|| self.peers.fresh_from(now, accessory, address))
            .flatten()
            .filter(|r| {
                r.flag != RosterFlag::Pending
                    && r.audio_source == Some(address)
                    && r.peers.contains(&address)
            })?;
        self.pod_state.current(fleet.id.bytes(), address, accessory, report.air_session, now)
    }
    fn outside_device_playing(&self, now: Clock) -> bool {
        let outside = |a: Address| Some(a) != self.local_address && !self.is_fleet_peer(a);
        matches!(self.resolved(now).holder, Holder::Remote { address: Some(a), playing: true } if outside(a))
            || self.config.accessory.and_then(|a| self.peers.fresh(now, a)).is_some_and(|r| {
                !matches!(r.flag, RosterFlag::Pending | RosterFlag::AudioIdle)
                    && r.audio_source.is_some_and(outside)
            })
    }
    pub(crate) fn claim_idle_on_activity(&mut self, now: Clock) -> bool {
        let Some(at) = self.idle_claim.pending else { return false };
        if now.mono.saturating_since(at) > 5_000 {
            self.idle_claim.pending = None;
            return false;
        }
        ret!(
            self.session.speaker_return == session::SpeakerReturn::Manual
                || !self.ready()
                || self.routing_busy()
                || self.accessory.playback_blocked(),
            false
        );
        let holder = self.resolved(now).holder;
        if matches!(holder, Holder::Local { .. }) {
            self.idle_claim.pending = None;
            return false;
        }
        ret!(self.audio.local_playing, false);
        let Holder::Remote { address, playing: false } = holder else { return false };
        let peer = address.or_else(|| {
            let (local, r) = (self.local_address?, self.fresh_active_roster(now)?);
            let p = r.reporter_address;
            (self.is_fleet_peer(p)
                && r.audio_source == Some(p)
                && r.flag == RosterFlag::AudioIdle
                && self.pod_peers().len() == 2
                && self.pod_peers().contains(&local)
                && self.pod_peers().contains(&p)
                && r.peers.contains(&local)
                && r.peers.contains(&p))
            .then_some(p)
        });
        let Some(peer) = peer else { return false };
        if !self.is_fleet_peer(peer) || self.peer_recently_played(peer, now.mono) {
            self.idle_claim.pending = None;
            return false;
        }
        let Some((false, reported_at)) = self.remote_playback(peer, now) else { return false };
        ret!(
            self.accessory.ownership.at().is_some_and(|own_at| reported_at < own_at)
                || self.idle_claim.cooldown.is_some_and(
                    |(prev, req)| prev == peer && now.mono.saturating_since(req) < 2_000
                ),
            false
        );
        let label = self
            .membership
            .fleet()
            .and_then(|f| f.member(peer))
            .map_or("peer", |m| m.label.as_str());
        eprintln!("fleetpodsd: desktop activity claiming idle ownership from {label}");
        self.idle_claim = IdleClaim { pending: None, cooldown: Some((peer, now.mono)) };
        self.emit_ownership_claim();
        true
    }
    pub(super) fn evictable_seated_peer(&self, now: Clock) -> Option<Address> {
        let (local, roster) = (self.local_address?, self.fresh_active_roster(now)?);
        ret!(roster.peers.len() < 2 || roster.peers.contains(&local), None);
        match self.activity_target(now) {
            ActivityTarget::One(peer) => Some(peer),
            _ => None,
        }
    }
    fn activity_target(&self, now: Clock) -> ActivityTarget {
        let local_avail = self.accessory.connection_available(now.mono);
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
            ret!(!roster.peers.is_empty(), ActivityTarget::None);
        }
        let mut found = None;
        for host in self.discovery.hosts() {
            if !reachable(host.address) {
                continue;
            }
            let roster = self.config.accessory.and_then(|a| {
                self.peers.fresh_from(now, a, host.address).filter(|r| {
                    Some(r.air_session) == host.session && r.flag != RosterFlag::Pending
                })
            });
            if !roster.map_or(local_avail, |r| r.peers.contains(&host.address)) {
                continue;
            }
            ret!(found.is_some(), ActivityTarget::Several);
            found = Some(host.address);
        }
        found.map_or(ActivityTarget::None, ActivityTarget::One)
    }
    fn reconnect_peers(&self) -> Vec<Address> {
        self.pod_peers().iter().copied().filter(|p| self.is_fleet_peer(*p)).collect()
    }
    fn fleet(&mut self, command: FleetCommand, now: Clock) -> &'static str {
        ret!(self.revocation_pending(), "error: fleet revocation is pending persistence");
        ret!(
            self.routing.phase.busy() && matches!(command, FleetCommand::Invite { .. }),
            "error: fleet request could not be completed"
        );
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
                ret!(!self.admin_unlocked(), "error: sign in as fleet admin first");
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
                if let Some((peer, d)) = self.enrollment.dismiss(id) {
                    self.send(
                        peer,
                        Letter::Dismiss { id, proof: d.local_bytes(), sealed_done: d.sealed_done },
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
        ret!(!self.enrollment.receive_incoming(local, peer, name, None, id, now.mono), false);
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
        ret!(!self.invite(peer, name, code, id, now), false);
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
        ret!(self.routing_busy() || self.accessory.playback_blocked());
        let Some(graph) = self.last_graph.as_ref() else { return };
        let on_spk = crate::audio::route::playing_on_speakers(graph, self.output.source_sink());
        let ready = if !self.ready() {
            self.audio.local_playing
                && !self.radio_quiet()
                && !self.disconnected()
                && !self.pairing_elsewhere(now.mono)
                && !matches!(self.session.pending_join, session::PendingJoin::AppleReconnect(..))
                && self.config.accessory.is_some()
                && on_spk
                && !self.remote_is_playing(now)
                && !self.accessory.ble_streaming()
        } else {
            match self.resolved(now).holder {
                Holder::Local { .. } => true,
                Holder::Remote { address: Some(peer), playing: false } => {
                    (self.session.speaker_return != session::SpeakerReturn::None || on_spk)
                        && self.audio.local_playing
                        && matches!(self.remote_playback(peer, now), Some((false, _)))
                }
                _ => false,
            }
        };
        ret!(!ready || self.outside_device_playing(now));
        self.selected.inserted_at = None;
        self.session.speaker_return = session::SpeakerReturn::None;
        if self.audio.local_playing {
            self.claim_playback(now);
        } else {
            self.claim_seat(now, false);
            self.session.intent = crate::fleet::route::Intent::None;
        }
    }
    pub(crate) fn unpaired(&mut self, address: Address, now: Clock) {
        self.tracked.remove(&address);
        self.active_transports.remove(&address);
        self.config.saved_prefs.remove(&address);
        if self.membership.accessory_keys.remove(&address).is_some() {
            self.write_accessory_keys();
        }
        ret!(self.config.accessory != Some(address));
        self.interrupt(InterruptReason::Disconnect, now);
        self.reset_selected_accessory();
        self.select_accessory(None);
        self.effects.drop_link = false;
        self.effects.queued.retain(|e| !matches!(e, Effect::FollowLink));
        self.accessory = self.nearby_pods.selected_report(now.mono).unwrap_or_default();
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
        let media_ended = !self.transport_active()
            && self.accessory.source.known().is_some_and(|s| s.kind == SourceKind::Media);
        crate::audio::seat::resolve(
            SeatInputs {
                ownership: &self.accessory.ownership,
                source_report: &self.accessory.source,
                remote: &self.accessory.remote_address,
                fleet,
                local_address: self.local_address,
                local_playing: self.audio.local_playing,
                routed_here: self.output.routed,
                observed_local: self.audio.observed_playback().or(media_ended.then_some(false)),
                playback_blocked: self.accessory.playback_blocked(),
            },
            &|peer| self.remote_playback(peer, now).map(|(obs, _)| obs),
        )
    }
}
fn same_set(a: &[Address], b: &[Address]) -> bool {
    a.len() == b.len() && a.iter().all(|p| b.contains(p))
}
fn apply_proximity_frame(
    r: &mut Accessory,
    s: &air::Frame,
    keys: Option<&AccessoryKeys>,
    irk: bool,
    linked: bool,
    now: MonoMs,
) -> Option<(bool, bool)> {
    let recognized = s.model != Model::Unknown;
    let headset = if recognized { s.model } else { r.model }.is_headset();
    let decision = air::decide(irk, recognized, headset, keys.is_some())?;
    r.pairing_at.take_if(|_| s.lid == Some(LidState::Closed));
    r.note_advertisement(now, s.connection);
    if decision.adopt_model {
        r.note_model(s.model);
    }
    if let Some(worn) = s.head_worn {
        r.note_head_worn(worn, now);
    }
    let buds = (!linked || !r.control_ear_reported()) && !headset;
    let mut placements = [(None, None); 2];
    if buds {
        let sender_right = !s.primary_left;
        r.advertised_self_at[usize::from(sender_right)] = Some(now);
        for right in [false, true] {
            let slot = if right { &r.right_placement } else { &r.left_placement };
            let prior = slot.as_fresh().copied();
            let spoke = r.advertised_self_at[usize::from(right)]
                .is_some_and(|at| now.saturating_since(at) < ADVERTISED_SELF_MS);
            let p = if let Some(p) = prior.filter(|_| right != sender_right && spoke) {
                (p.in_ear, p.in_case)
            } else if right == sender_right && s.this_in_case {
                (Some(false), Some(true))
            } else if s.both_in_case {
                let worn = prior.is_some_and(|p| p.in_ear == Some(true));
                (Some(worn), Some(!worn))
            } else {
                let in_ear = if right { s.right_in_ear } else { s.left_in_ear };
                (Some(in_ear), (in_ear || right == sender_right || s.this_in_case).then_some(false))
            };
            placements[usize::from(right)] = p;
            r.note_ble_placement(right, p.0, p.1, now);
        }
    }
    let mut encrypted = false;
    if let Some(keys) = keys.filter(|_| !linked && decision.encrypted) {
        let plain = air::open_block(&keys.encryption, &s.encrypted);
        let levels = air::levels(&plain, s.primary_left, s.this_in_case, headset);
        if headset {
            if let Some(b) = levels.headset.and_then(|c| Battery::new(c.level, c.charging)) {
                r.headset = Evidence::fresh(b, now);
            }
        } else {
            for (right, cell) in [(false, levels.left), (true, levels.right)] {
                let (in_ear, in_case) = placements[usize::from(right)];
                let prior = if right { r.right.as_fresh() } else { r.left.as_fresh() };
                if let Some(b) =
                    cell.map_or_else(|| prior.copied(), |c| Battery::new(c.level, c.charging))
                {
                    r.note_battery(right, b, now);
                    if in_case.is_none() && cell.is_some_and(|c| c.charging && in_ear != Some(true))
                    {
                        r.note_ble_placement(right, in_ear, Some(true), now);
                    }
                }
            }
            if let Some(b) = levels.case.and_then(|c| Battery::new(c.level, c.charging)) {
                r.case_battery = Evidence::fresh(b, now);
            }
        }
        encrypted = true;
    }
    if decision.case_battery {
        if let Some(b) = s.case_level.and_then(|l| Battery::new(l, s.case_charging)) {
            r.case_battery = Evidence::fresh(b, now);
        }
    }
    Some((buds, encrypted))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::play::{AudibleStream, PlayerSeen};
    use crate::audio::route::{Graph, LiveStream, Output, SinkState, StreamTarget};
    use crate::fleet::crypto::{Pake, SecretBytes, SecretText};
    use crate::fleet::envelope::{
        seal_envelope, AdminKeypair, AdminRotationLink, AdminWrapKey, RevocationNotice, RosterBody,
        RosterMember, KDF_PROFILE_TEST_FAST,
    };
    use crate::fleet::members::{GroupKey, ADMIN_SESSION_TTL_MS};
    use crate::fleet::route::{Intent, Start};
    use crate::linux::keyring::decode_keys;
    use crate::pods::reports::{SourceKind, SourceReport, BLE_LINK_TTL_MS};
    use crate::pods::setup::Observation;
    use crate::step::Input;
    const BRAVE: &str = "org.mpris.MediaPlayer2.brave";
    const T0_MONO: u64 = 10_000;
    const T0_UNIX: u64 = 1_700_000_010_000;
    const MIC_STOP: [u8; 12] =
        [0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x00, 0x00, 0x02, 0x00, 0x03, 0x01];
    macro_rules! has {
        ($fx:expr, $($pat:tt)+) => { $fx.iter().any(|e| matches!(e, $($pat)+)) };
    }
    macro_rules! find_fx {
        ($fx:expr, $pat:pat $(if $g:expr)? => $v:expr) => {
            $fx.iter().find_map(|e| match e { $pat $(if $g)? => Some($v), _ => None })
        };
    }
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
        let mut seed = [0x5a; 32];
        seed[4..10].copy_from_slice(&a.bytes());
        DeviceKeypair::from_secret(seed)
    }
    fn admin_for(id: u8) -> AdminKeypair {
        AdminKeypair::from_secret([id.wrapping_add(100); 32])
    }
    fn admin_session(admin: &AdminKeypair, tag: u8) -> AdminSession {
        AdminSession {
            keypair: admin.clone(),
            wrap_key: AdminWrapKey::from_parts([tag; 32], [tag; 16], KDF_PROFILE_TEST_FAST),
        }
    }
    fn rev_notice(
        fid: FleetId,
        epoch: u32,
        target: Address,
        admin: &AdminKeypair,
        chain: Vec<AdminRotationLink>,
    ) -> RevocationNotice {
        RevocationNotice::sign(fid, epoch, target, dev_key_for(target).public(), admin, chain)
    }
    fn sealed_rev(
        fid: FleetId,
        epoch: u32,
        target: Address,
        admin: &AdminKeypair,
        chain: Vec<AdminRotationLink>,
    ) -> SealedRevocation {
        rev_notice(fid, epoch, target, admin, chain).seal_for(dev_key_for(target).public()).unwrap()
    }
    fn kr_res(id: WriteId, ok: bool, clear_legacy_v1: bool) -> Input {
        Input::KeyringWriteResult { id, ok, admin_persisted: false, clear_legacy_v1 }
    }
    fn fleet_with_epoch(
        id: u8,
        key: u8,
        epoch: u32,
        issued_at: u64,
        admin: &AdminKeypair,
        chain: Vec<AdminRotationLink>,
        members: &[(Address, &str)],
    ) -> Fleet {
        let fleet_id = FleetId::new([id; 16]);
        let body = RosterBody {
            id: fleet_id,
            epoch,
            prev_hash: [0; 32],
            issued_at: UnixMs(issued_at),
            admin_pk: admin.public(),
            admin_keybox: AdminKeybox::wrap("secret", fleet_id, admin, KDF_PROFILE_TEST_FAST)
                .unwrap(),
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
        Fleet::from_opened(
            open_envelope(raw.as_bytes(), &dev_key_for(members[0].0)).unwrap(),
            VecDeque::new(),
        )
    }
    fn fleet_with(id: u8, key: u8, members: &[(Address, &str)]) -> Fleet {
        fleet_with_epoch(id, key, 1, 100, &admin_for(id), vec![], members)
    }
    fn fleet(id: u8, key: u8) -> Fleet {
        fleet_with(id, key, &[(addr(1), "xps"), (addr(2), "gram")])
    }
    fn advertised(fx: &[Effect]) -> &[u8] {
        find_fx!(fx, Effect::Advertise(b) => b.as_slice()).expect("an advertisement")
    }
    fn claims_ownership(fx: &[Effect]) -> bool {
        has!(fx, Effect::WriteControl { bytes, .. } if *bytes == setup::ownership(true))
    }
    fn brave(playing: bool) -> Input {
        Input::Player { service: BRAVE.into(), playing: Some(playing) }
    }
    fn sink(name: &str, address: Option<Address>, profile: Option<&str>) -> Output {
        Output::simple(name, address, profile.map(str::to_string))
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
    fn graph(default_sink: &str, sinks: Vec<Output>, streams: Vec<LiveStream>) -> Graph {
        Graph { default_sink: default_sink.into(), sinks, streams, cards: Vec::new() }
    }
    fn bare_beacon(reporter: Address, session: [u8; 16], seq: u64, sent: UnixMs) -> FleetBeacon {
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
    }
    fn beacon_ad(
        reporter: Address,
        ses: [u8; 16],
        seq: u64,
        sent: UnixMs,
        keys: &FleetKeys,
    ) -> Vec<u8> {
        bare_beacon(reporter, ses, seq, sent).encode(keys).unwrap()
    }
    #[allow(clippy::too_many_arguments)]
    fn roster_ad(
        reporter: Address,
        ses: [u8; 16],
        seq: u64,
        sent: UnixMs,
        accessory: Address,
        peers: Vec<Address>,
        audio_source: Option<Address>,
        flag: RosterFlag,
        keys: &FleetKeys,
    ) -> Vec<u8> {
        FleetBeacon {
            roster: Some(RosterSection { accessory, peers, audio_source, last_use: sent, flag }),
            ..bare_beacon(reporter, ses, seq, sent)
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
        ses: [u8; 16],
        seq: u64,
        sent: UnixMs,
    ) -> Vec<u8> {
        let tag = RosterChannel::new(fleet, &dev_key_for(reporter), reporter, target)
            .unwrap()
            .proof(nonce)
            .unwrap();
        FleetBeacon {
            proofs: vec![ProofEntry {
                target_idx: fleet.member_index(target).unwrap(),
                challenge_id,
                tag,
            }],
            ..bare_beacon(reporter, ses, seq, sent)
        }
        .encode(&fleet.keys())
        .unwrap()
    }
    fn route_req(
        source: Address,
        target: Address,
        source_session: [u8; 16],
        target_session: [u8; 16],
        tx: u64,
        sent: UnixMs,
        accessory: Address,
    ) -> RouteMessage {
        RouteMessage {
            kind: RouteKind::Request,
            result: Answer::Ok,
            source,
            target,
            source_session,
            target_session,
            sequence: 1,
            transaction: tx.to_be_bytes(),
            sent,
            accessory,
            retain: None,
        }
    }
    impl Daemon {
        pub(crate) fn confirm_roster(&mut self, now: MonoMs) {
            let members = self.saved_fleet().unwrap().body.members;
            if members.iter().any(|m| Some(m.address) != self.local_address) {
                let id = self.membership.ensure_broadcast_challenge(now, true).unwrap().0.id;
                for m in members.into_iter().filter(|m| Some(m.address) != self.local_address) {
                    assert!(self.membership.confirm_peer_broadcast(m.address, id, now).is_some());
                }
            }
            assert!(self.fleet_active());
        }
        fn restore_fleet(&mut self, fleet: Fleet) {
            self.apply_fleet_with_admin(fleet, None).unwrap();
            self.confirm_roster(MonoMs(T0_MONO));
        }
        fn tick(&mut self, t: Clock) -> Vec<Effect> {
            self.step(Input::Tick, t).effects
        }
        fn obs(&mut self, o: Observation, t: Clock) -> Vec<Effect> {
            self.step(Input::Observation(o), t).effects
        }
        fn own(&mut self, local: bool, t: Clock) -> Vec<Effect> {
            self.obs(Observation::Ownership(local), t)
        }
        fn wear(&mut self, p: bool, s: bool, t: Clock) -> Vec<Effect> {
            self.obs(Observation::HeadWear { primary: Some(p), secondary: Some(s) }, t)
        }
        fn ad(&mut self, bytes: Vec<u8>, t: Clock) -> Vec<Effect> {
            self.step(Input::Advertisement(bytes), t).effects
        }
        fn audible(&mut self, id: u32, t: Clock) -> Vec<Effect> {
            let target = StreamTarget { id, generation: u64::from(id) };
            self.step(Input::AudibleStreams(vec![AudibleStream { target, initial: false }]), t)
                .effects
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
    fn paused(fx: &[Effect]) -> bool {
        has!(fx, Effect::PausePlayers(p) if p == &[BRAVE])
    }
    fn resumed(fx: &[Effect]) -> bool {
        has!(fx, Effect::ResumePlayers(p) if p == &[BRAVE])
    }
    fn activate_transport(d: &mut Daemon, fx: &[Effect], now: Clock) -> Vec<Effect> {
        assert!(!resumed(fx));
        let id = find_fx!(fx, Effect::StartOutput { id, .. } => *id).expect("StartOutput");
        let started = d.step(Input::OutputStarted { id, ok: true }, now).effects;
        assert!(!resumed(&started));
        let acc = d.config.accessory.expect("accessory");
        d.step(Input::Transport { accessory: acc, active: true }, now).effects
    }
    fn seat_peers(d: &mut Daemon, peers: Vec<Address>, owner: Option<Address>, t: Clock) {
        d.obs(Observation::PodPeers { peers, owner }, t);
    }
    fn assert_cleanup_retries(d: &mut Daemon, item: KeyringCleanup, first: WriteId, t_fail: u64) {
        d.step(Input::KeyringItemDeleted { id: first, item, ok: false }, at(t_fail));
        assert!(
            !has!(d.tick(at(t_fail + 400)), Effect::DeleteKeyringItem { item: k, .. } if *k == item)
        );
        let retry = d.tick(at(t_fail + 1_200));
        let retry_id =
            find_fx!(retry, Effect::DeleteKeyringItem { id, item: k } if *k == item => *id)
                .expect("cleanup retried after backoff");
        assert_ne!(retry_id, first);
        d.step(Input::KeyringItemDeleted { id: retry_id, item, ok: true }, at(t_fail + 1_300));
        assert!(!has!(d.tick(at(10_000)), Effect::DeleteKeyringItem { item: k, .. } if *k == item));
    }
    fn ready_restarted_max2(with_airpods_sink: bool) -> (Daemon, Address, Address) {
        let (pods, xps, local) = (addr(9), addr(1), addr(2));
        let mut mbp = make_daemon("mbp", 2, Some((3, 0x11)), Some(pods));
        mbp.step(Input::Players(vec![PlayerSeen { service: BRAVE.into(), playing: true }]), at(0));
        if with_airpods_sink {
            let s = vec![sink("bluez_output.airpods", Some(pods), Some("a2dp-sink"))];
            mbp.step(Input::Audio(graph("bluez_output.airpods", s, vec![])), at(0));
        }
        connect_ready(&mut mbp, Model::AirPodsMax2, at(0));
        assert!(!mbp.output.wants_output());
        seat_peers(&mut mbp, vec![xps, local], Some(local), at(100));
        mbp.own(true, at(100));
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
    fn ready_max2(sku: &str) -> (Daemon, Vec<Effect>) {
        let mut d = make_daemon("xps", 1, None, Some(addr(9)));
        d.accessory.sku = sku.into();
        connect_ready(&mut d, Model::AirPodsMax2, at(0));
        d.wear(true, true, at(100));
        let own_fx = d.own(true, at(200));
        (d, own_fx)
    }
    #[test]
    fn cold_playback_waits_for_ownership_and_the_actual_output_route() {
        let mut d = cold_player();
        assert!(paused(&d.step(brave(true), at(0)).effects));
        assert!(!resumed(&d.step(brave(false), at(50)).effects));
        let setup = finish_setup(&mut d, at(1_000));
        assert!(claims_ownership(&setup) && !resumed(&setup));
        let sinks =
            vec![sink("speakers", None, None), sink("pods", Some(addr(9)), Some("a2dp-sink"))];
        let audio = |default| Input::Audio(graph(default, sinks.clone(), vec![]));
        assert!(!resumed(&d.step(audio("speakers"), at(1_100)).effects));
        assert!(!resumed(&d.own(true, at(1_200))));
        let routed = d.step(audio("pods"), at(1_300)).effects;
        assert!(resumed(&activate_transport(&mut d, &routed, at(1_350))));
        assert!(!resumed(&d.tick(at(1_400))));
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
        d.own(true, at(600));
        let mut audio = graph(
            "pods",
            vec![sink("speakers", None, None), sink("pods", Some(addr(9)), Some("a2dp-sink"))],
            vec![stream(7, "speakers", "video", "video")],
        );
        let moving = d.step(Input::Audio(audio.clone()), at(700)).effects;
        assert!(has!(moving, Effect::MoveStreams(_)) && !resumed(&moving));
        audio.streams[0].sink = "pods".into();
        let ready = d.step(Input::Audio(audio), at(800)).effects;
        assert!(resumed(&activate_transport(&mut d, &ready, at(850))));
    }
    #[test]
    fn cold_players_share_one_deadline_and_only_waiting_players_resume() {
        let mut d = cold_player();
        let other = "org.mpris.MediaPlayer2.second";
        let report = |playing| Input::Player { service: other.into(), playing };
        assert!(paused(&d.step(brave(true), at(0)).effects));
        assert!(
            has!(d.step(report(Some(true)), at(100)).effects, Effect::PausePlayers(p) if p == &[other])
        );
        d.step(brave(false), at(150));
        d.step(report(Some(false)), at(200));
        d.step(report(None), at(300));
        assert!(resumed(&d.tick(at(12_000))));
    }
    #[test]
    fn cold_playback_timeout_resumes_once_and_does_not_immediately_pause_again() {
        let mut d = cold_player();
        assert!(paused(&d.step(brave(true), at(0)).effects));
        d.step(brave(false), at(50));
        let speakers = graph(
            "speakers",
            vec![sink("speakers", None, None)],
            vec![stream(7, "speakers", "video", "video")],
        );
        assert!(has!(d.step(Input::Audio(speakers), at(2_000)).effects, Effect::MuteStreams(_)));
        assert!(!resumed(&d.tick(at(11_999))));
        let end = d.tick(at(12_000));
        assert!(resumed(&end) && has!(end, Effect::Restore(_)) && !d.output.wants_output());
        assert!(!resumed(&d.tick(at(12_001))));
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
            let start =
                if mpris { d.step(brave(true), at(100)).effects } else { d.audible(7, at(100)) };
            assert!(has!(start, Effect::MuteStreams(s) if s == &[target]));
            assert_eq!(paused(&start), mpris);
            if mpris {
                d.step(brave(false), at(150));
            }
            audio.streams[0].temporarily_muted = true;
            d.step(Input::Audio(audio.clone()), at(200));
            finish_setup(&mut d, at(500));
            d.own(true, at(600));
            audio.sinks.push(sink("pods", Some(addr(9)), Some("a2dp-sink")));
            audio.default_sink = "pods".into();
            let moving = d.step(Input::Audio(audio.clone()), at(700)).effects;
            assert!(
                has!(moving, Effect::MoveStreams(m) if m.streams == [target]) && !resumed(&moving)
            );
            audio.streams[0].sink = "pods".into();
            let restore = d.step(Input::Audio(audio.clone()), at(800)).effects;
            assert!(
                has!(restore, Effect::Restore(s) if s.len() == 1 && s[0].id == 7)
                    && !resumed(&restore)
            );
            audio.streams[0].temporarily_muted = false;
            let done = d.step(Input::Audio(audio), at(900)).effects;
            if mpris {
                assert!(resumed(&activate_transport(&mut d, &done, at(950))));
            } else {
                assert!(!resumed(&done));
            }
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
            let changed = d.step(input, at(100)).effects;
            assert!(!paused(&changed) && !resumed(&changed));
            assert!(!resumed(&d.tick(at(13_000))));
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
        let start = d.audible(7, at(100));
        assert!(has!(start, Effect::MuteStreams(s) if s == &[target]));
        assert!(!has!(start, Effect::PausePlayers(_)));
        let end = d.tick(at(12_100));
        assert!(has!(end, Effect::Restore(s) if s.len() == 1 && s[0].id == 7));
        assert!(!has!(end, Effect::ResumePlayers(_)));
    }
    #[test]
    fn enrolled_presence_is_sealed_only_and_reseals_on_new_fleet() {
        let now = clock();
        let mut sender = make_daemon("xps", 1, Some((3, 0x11)), None);
        let mut unenrolled = make_daemon("gram", 2, None, None);
        let mut member = make_daemon("gram", 2, Some((3, 0x11)), None);
        let out = sender.tick(now);
        let frame = advertised(&out);
        assert_eq!(frame[0], beacon::VERSION);
        unenrolled.ad(frame.to_vec(), now);
        member.ad(frame.to_vec(), now);
        assert!(unenrolled.saved_fleet().is_none() && unenrolled.discovery.hosts().is_empty());
        assert!(member.discovery.hosts().iter().any(|h| h.address == addr(1) && h.authenticated));
        sender.membership.clear_to_empty();
        sender.restore_fleet(fleet(4, 0x22));
        let next = sender.tick(Clock::new(1_500, 1_700_000_000_500));
        let frame2 = advertised(&next);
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
        daemon.ad(seen.clone(), now);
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
        let saved =
            find_fx!(daemon.ad(packet.clone(), now), Effect::StoreWatermark(b) => b.clone())
                .expect("watermark");
        assert!(!has!(daemon.ad(packet.clone(), now), Effect::StoreWatermark(_)));
        let mut restarted = make_daemon("other", 1, Some((3, 0x11)), Some(pods));
        restarted.import_roster_watermark(&saved);
        restarted.ad(seen, now);
        assert!(!has!(restarted.ad(packet.clone(), now), Effect::StoreWatermark(_)));
        assert!(restarted.status_value(now)["fleet"]["roster"].as_object().unwrap().is_empty());
        for reason in
            [InterruptReason::Disconnect, InterruptReason::Suspend, InterruptReason::Bluez]
        {
            daemon.interrupt(reason, now);
            assert!(!has!(daemon.ad(packet.clone(), now), Effect::StoreWatermark(_)));
            assert!(daemon.status_value(now)["fleet"]["roster"].as_object().unwrap().is_empty());
        }
    }
    #[test]
    fn locked_keyring_suppresses_presence_and_route_watermarks_stay_per_peer() {
        let now = clock();
        let mut locked = make_daemon("xps", 1, None, None);
        locked.membership.mark_unavailable(false);
        assert!(!has!(locked.tick(now), Effect::Advertise(_)));
        locked.keyring_loaded(
            Load::Open {
                device_key: locked.device_key.clone(),
                fleet: Box::new(fleet(3, 0x11)),
                admin_session: None,
            },
            None,
            Vec::new(),
        );
        let unlocked = locked.tick(Clock::new(now.mono.0 + 100, now.unix.0 + 100));
        assert_eq!(advertised(&unlocked)[0], beacon::VERSION);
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
        assert!(daemon.enrollment.receive_incoming(addr(1), addr(2), "xps", None, id, now.mono));
        daemon.outbox.clear();
        for (idx, body) in [
            format!("{{\"type\":\"grant\",\"invitation_id\":\"{}\",\"confirm\":\"{}\",\"proposal\":{{\"id\":\"{}\",\"key\":\"{}\",\"members\":[{{\"address\":\"{}\",\"label\":\"xps\"}}]}}}}", id.hex(), "11".repeat(32), "22".repeat(16), "33".repeat(32), addr(2).display()),
            format!("{{\"type\":\"done\",\"invitation_id\":\"{}\"}}", id.hex()),
            format!("{{\"type\":\"commit\",\"invitation_id\":\"{}\"}}", id.hex()),
        ].into_iter().enumerate() {
            for part in crate::fleet::radio::fragments(body.as_bytes(), addr(2), addr(1), [idx as u8 + 1; 8]) {
                let fx = daemon.ad(part, now);
                assert_eq!(daemon.enrollment.phase(), EnrollPhase::WaitingOffer);
                assert!(daemon.saved_fleet().is_none() && !has!(fx, Effect::WriteKeyring { .. }));
            }
        }
        let (_, offer) = Pake::start(true, b"123456", b"ctx");
        assert!(daemon.enrollment.offer(id, 0, offer).is_some());
        let code = Code::parse("123456").unwrap();
        daemon.step(Input::Command(Command::Fleet(Ok(FleetCommand::Submit { id, code }))), now);
        let e = daemon.enrollment.current.as_ref().unwrap();
        assert!(e.pake.is_some() && e.offer_bytes().is_some());
        daemon.tick(Clock::new(now.mono.0 + 600_000, now.unix.0 + 600_000));
        let e = daemon.enrollment.current.as_ref().unwrap();
        assert!(e.pake.is_none() && e.offer_bytes().is_none());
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
        d.discovery.record(peer, "gram", now.unix, false, None, Some(false));
        let id = InvitationId::new([9; 16]);
        let code = Code::parse("123456").unwrap();
        assert!(d.enrollment.begin_outgoing(
            addr(1),
            peer,
            "gram",
            AuthKind::Code(code),
            id,
            now.mono
        ));
        assert!(d.enrollment.mark_delivered(id));
        d.send_offer();
        let active = Command::Fleet(Ok(FleetCommand::Dismiss { id }));
        d.step(Input::Command(active.clone()), now);
        assert_eq!(d.enrollment.phase(), EnrollPhase::Inviting);
        let proposal = fleet_with(3, 4, &[(addr(1), "xps"), (peer, "gram")]);
        assert!(d.enrollment.begin_persisting(id, Some([5; 16])));
        let write_id = d.next_write_id();
        d.queue_keyring_write(PendingWrite::Enrollment {
            id: write_id,
            invitation: id,
            fleet: proposal,
            admin: None,
        });
        d.step(kr_res(write_id, true, false), now);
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
        d.own(false, at(40_000));
        d.obs(
            Observation::Source {
                local: false,
                kind: SourceKind::Media.wire(),
                remote: Some(addr(7)),
            },
            at(40_000),
        );
        d.step(Input::Command(Command::DeskIdle { idle: true, at: at(40_000).unix }), at(40_000));
        assert_ne!(d.session.intent, Intent::Claim);
        d.audible(42, at(45_000));
        assert!(!d.audio.local_playing && d.session.intent != Intent::Claim);
        d.step(Input::Command(Command::DeskIdle { idle: false, at: at(46_000).unix }), at(46_000));
        d.audible(43, at(46_000));
        assert!(
            !d.seat.stepped_aside() && d.audio.local_playing && d.session.intent == Intent::Claim
        );
    }
    #[test]
    fn unowned_airpods_default_sink_is_evicted_to_speakers_on_xps_and_gram() {
        let pods = addr(9);
        let pods_sink = "bluez_output.09_02_03_04_05_06.1";
        let pods_s = || sink(pods_sink, Some(pods), Some("a2dp-sink-sbc_xq"));
        let mut xps = make_daemon("xps", 1, None, Some(pods));
        xps.step(Input::Transport { accessory: pods, active: true }, at(0));
        let xps_sinks = || {
            vec![
                sink("omarchy_speaker_tuning", None, None),
                sink("alsa_output.pci-0000_00_1f.3.HiFi__Speaker__sink", None, None),
                pods_s(),
            ]
        };
        let fx = xps
            .step(
                Input::Audio(graph(
                    pods_sink,
                    xps_sinks(),
                    vec![stream(55, pods_sink, "Telegram", "")],
                )),
                at(0),
            )
            .effects;
        assert!(has!(fx, Effect::SetDefaultSink { name } if name == "omarchy_speaker_tuning"));
        assert!(
            has!(fx, Effect::MoveStreams(m) if m.sink == "omarchy_speaker_tuning" && m.streams.iter().any(|s| s.id == 55))
        );
        let fx = xps
            .step(
                Input::Audio(graph(
                    "omarchy_speaker_tuning",
                    xps_sinks(),
                    vec![stream(55, "omarchy_speaker_tuning", "Telegram", "")],
                )),
                at(200),
            )
            .effects;
        assert!(has!(fx, Effect::SuspendOutput { name } if name == pods_sink));
        let mut gram = make_daemon("gram", 2, None, Some(pods));
        let fx = gram
            .step(
                Input::Audio(graph(
                    pods_sink,
                    vec![
                        sink("alsa_output.pci-0000_00_1f.3.hdmi-stereo", None, None),
                        sink("alsa_output.pci-0000_00_1f.3.analog-stereo", None, None),
                        pods_s(),
                    ],
                    vec![],
                )),
                at(0),
            )
            .effects;
        assert!(
            has!(fx, Effect::SetDefaultSink { name } if name == "alsa_output.pci-0000_00_1f.3.analog-stereo")
        );
        let mut restarted = make_daemon("xps", 1, None, Some(pods));
        restarted
            .step(Input::Players(vec![PlayerSeen { service: BRAVE.into(), playing: true }]), at(0));
        let fx = restarted
            .step(
                Input::Audio(graph(
                    pods_sink,
                    vec![sink("omarchy_speaker_tuning", None, None), pods_s()],
                    vec![],
                )),
                at(0),
            )
            .effects;
        assert!(!has!(fx, Effect::SetDefaultSink { .. }));
    }
    #[test]
    fn unworn_airpods_max2_activity_does_not_route_or_connect() {
        let now = clock();
        let keys = FleetKeys { id: [3; 16], key: [0x11; 32] };
        let mut xps = make_daemon("xps", 1, Some((3, 0x11)), Some(addr(9)));
        xps.accessory.model = Model::AirPodsMax2;
        xps.ad(beacon_ad(addr(2), [7; 16], 1, now.unix, &keys), now);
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
        xps.obs(Observation::PeerPlaying { address: iphone, playing: false }, at(0));
        let r = xps.step(Input::Command(Command::Activity), at(15_000));
        assert_eq!(r.reply.as_deref(), Some("ignored\n"));
        assert!(!claims_ownership(&r.effects));
        seat_peers(&mut xps, vec![gram, local], Some(gram), at(15_000));
        xps.obs(Observation::PeerPlaying { address: gram, playing: false }, at(15_000));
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
        xps.own(true, at(100));
        xps.obs(Observation::PeerPlaying { address: mbp, playing: false }, at(100));
        xps.step(brave(true), at(200));
        xps.step(Input::Command(Command::Activity), at(500));
        assert!(!claims_ownership(&xps.step(brave(false), at(1_000)).effects));
        assert!(!claims_ownership(&xps.own(false, at(1_100))));
        assert!(!claims_ownership(&xps.tick(at(2_000))));
        assert!(paused(&xps.step(brave(true), at(3_000)).effects));
        xps.step(brave(false), at(3_020));
        xps.own(true, at(3_050));
        let route = graph("pods", vec![sink("pods", Some(addr(9)), Some("a2dp-sink"))], vec![]);
        let fx = xps.step(Input::Audio(route), at(3_100)).effects;
        assert!(resumed(&activate_transport(&mut xps, &fx, at(3_120))));
        xps.step(brave(true), at(3_150));
        assert!(!claims_ownership(&xps.step(brave(false), at(4_000)).effects));
        assert!(!claims_ownership(&xps.tick(at(4_500))));
        assert!(claims_ownership(&xps.tick(at(4_900))));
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
        assert!(xps.ready() && !xps.accessory.ear_reported());
        assert_eq!(xps.accessory.left.as_fresh().map(|b| b.level()), Some(25));
        assert_eq!(xps.accessory.right.as_fresh().map(|b| b.level()), Some(24));
        let mut payload = vec![0x07, 0x19, 0x01, 0x27, 0x20, 0x2a, 0x80, 0x08, 0x00, 0x00, 0x09];
        payload.resize(27, 0);
        xps.step(Input::Proximity { address: pods, payload }, at(500));
        assert!(xps.accessory.ear_reported());
        assert_eq!(
            xps.accessory.left_placement.as_fresh().map(|p| (p.in_ear, p.in_case)),
            Some((Some(true), Some(false)))
        );
        assert_eq!(
            xps.accessory.right_placement.as_fresh().map(|p| (p.in_ear, p.in_case)),
            Some((Some(true), Some(false)))
        );
        assert_eq!(xps.accessory.left.as_fresh().map(|b| b.level()), Some(25));
        assert_eq!(xps.accessory.right.as_fresh().map(|b| b.level()), Some(24));
    }
    #[test]
    fn hires_microphone_stays_hidden_and_stopped_unless_local_owns_airpods() {
        let mut xps = make_daemon("xps", 1, None, Some(addr(9)));
        xps.accessory.sku = "A3063".into();
        assert!(!has!(
            connect_ready(&mut xps, Model::AirPodsPro3, at(0)),
            Effect::ShowMicrophone { .. }
        ));
        assert!(!has!(xps.own(false, at(0)), Effect::ShowMicrophone { .. }));
        let fx = xps.step(Input::Microphone { streaming: true, muted: false }, at(0)).effects;
        assert!(
            !xps.microphone.capturing()
                && !has!(fx, Effect::WriteControl { bytes, .. } if *bytes == mic::start_command())
        );
        assert!(has!(xps.own(true, at(1_000)), Effect::ShowMicrophone { .. }));
        let fx = xps.step(Input::Microphone { streaming: true, muted: false }, at(1_000)).effects;
        assert!(
            xps.microphone.capturing()
                && has!(fx, Effect::WriteControl { bytes, .. } if *bytes == mic::start_command())
        );
        let fx = xps.own(false, at(2_000));
        assert!(!xps.microphone.capturing() && has!(fx, Effect::HideMicrophone));
        assert!(has!(fx, Effect::WriteControl { bytes, .. } if bytes.as_slice() == MIC_STOP));
    }
    #[test]
    fn closed_case_airpods_pro_activity_ignores_unseated_peer_but_routes_to_seated_peer() {
        let (t0, pods, gram) = (clock(), addr(9), addr(2));
        let keys = FleetKeys { id: [3; 16], key: [0x11; 32] };
        let mut xps = make_daemon("xps", 1, Some((3, 0x11)), Some(pods));
        xps.accessory.model = Model::AirPodsPro3;
        xps.step(Input::Lid { open: false }, t0);
        let t1 = Clock::new(t0.mono.0 + 300_000, t0.unix.0 + 300_000);
        xps.tick(t1);
        xps.confirm_roster(t1.mono);
        assert_eq!(xps.accessory.lid.known(), Some(&LidState::Closed));
        assert!(!xps.accessory.connection_available(t1.mono));
        xps.ad(beacon_ad(gram, [7; 16], 1, t1.unix, &keys), t1);
        let r = xps.step(Input::Command(Command::Activity), t1);
        assert_eq!(r.reply.as_deref(), Some("ignored\n"));
        assert_eq!(xps.routing.phase, Phase::Idle);
        assert!(!xps.connection.stage().is_attempting());
        let t2 = Clock::new(t1.mono.0 + 1_000, t1.unix.0 + 1_000);
        xps.ad(
            roster_ad(
                gram,
                [7; 16],
                2,
                t1.unix,
                pods,
                vec![gram],
                Some(gram),
                RosterFlag::AudioIdle,
                &keys,
            ),
            t2,
        );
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
        assert!(has!(
            daemon
                .step(Input::Proximity { address: other_rpa, payload: pro_pairing.clone() }, t0)
                .effects,
            Effect::PauseForPairing
        ));
        assert!(!has!(
            daemon
                .step(Input::Proximity { address: max, payload: pro_pairing.clone() }, t0)
                .effects,
            Effect::PauseForPairing
        ));
        assert_eq!(daemon.accessory.pairing_at, None);
        let max_rpa = air::rpa_for_irk(&[1; 16], [0x41, 0x22, 0x33]);
        assert!(air::resolves(&[1; 16], max_rpa));
        assert!(!has!(
            daemon.step(Input::Proximity { address: max_rpa, payload: pro_pairing }, t0).effects,
            Effect::PauseForPairing
        ));
        assert_eq!(daemon.accessory.pairing_at, Some(t0.mono));
    }
    #[test]
    fn tracked_sink_switch_promotes_and_only_claims_when_playing_or_explicit() {
        let max = Address::parse("70:F9:4A:BA:19:81").unwrap();
        let pro = Address::parse("CC:22:FE:54:DF:C7").unwrap();
        let max_s = sink("bluez_output.70_F9_4A_BA_19_81.1", Some(max), Some("a2dp-sink"));
        let pro_s = sink("bluez_output.CC_22_FE_54_DF_C7.1", Some(pro), Some("a2dp-sink"));
        let spk = sink("alsa_output.speakers", None, None);
        let mut d = make_daemon("mbp", 1, None, Some(max));
        d.tracked.insert(pro, Accessory::default());
        d.output.claim();
        d.output.routed = true;
        d.step(Input::Audio(graph(&max_s.name, vec![max_s.clone(), pro_s.clone()], vec![])), at(0));
        let fx = d
            .step(
                Input::Audio(graph(
                    &pro_s.name,
                    vec![max_s.clone(), pro_s.clone()],
                    vec![stream(1, &pro_s.name, "Brave", "")],
                )),
                at(1_000),
            )
            .effects;
        assert_eq!(d.config.accessory, Some(pro));
        assert!(
            has!(fx, Effect::SelectAccessory { accessory: Some(a) } if *a == pro)
                && d.output.wants_output()
        );
        let mut d = make_daemon("omarchy-mbp", 1, Some((5, 6)), Some(max));
        d.tracked.insert(pro, Accessory::default());
        d.step(Input::Audio(graph(&spk.name, vec![spk.clone()], vec![])), at(0));
        d.step(
            Input::Audio(graph(&pro_s.name, vec![spk.clone(), pro_s.clone()], vec![])),
            at(1_000),
        );
        assert_eq!(d.config.accessory, Some(pro));
        assert!(!d.output.wants_output());
        d.step(
            Input::Audio(graph(
                &pro_s.name,
                vec![spk.clone(), pro_s.clone(), max_s.clone()],
                vec![],
            )),
            at(2_000),
        );
        d.step(
            Input::Audio(graph(&max_s.name, vec![spk, pro_s, max_s.clone()], vec![])),
            at(3_000),
        );
        assert_eq!(d.config.accessory, Some(max));
        assert!(d.output.wants_output());
    }
    #[test]
    fn unworn_known_accessory_passive_connect_does_not_hijack_selection() {
        let pro = Address::parse("CC:22:FE:54:DF:C7").unwrap();
        let max = Address::parse("70:F9:4A:BA:19:81").unwrap();
        let mut d = make_daemon("mbp", 1, None, Some(pro));
        d.membership
            .accessory_keys
            .insert(max, AccessoryKeys { irk: [3; 16], encryption: [4; 16] });
        d.effects.queued.clear();
        let fx = d
            .step(
                Input::KnownAccessory {
                    address: max,
                    name: "Dan’s AirPods Max".into(),
                    connected: true,
                },
                Clock::new(1000, 1000),
            )
            .effects;
        assert_eq!(d.config.accessory, Some(pro));
        assert!(!has!(fx, Effect::SelectAccessory { .. }) && d.tracked[&max].bluez_connected);
    }
    #[test]
    fn fleet_roster_for_tracked_pair_syncs_selection_without_ping_pong() {
        let pro = Address::parse("CC:22:FE:54:DF:C7").unwrap();
        let max = Address::parse("70:F9:4A:BA:19:81").unwrap();
        let (xps, iphone) = (addr(1), addr(9));
        let mut d = make_daemon("mbp", 2, Some((5, 6)), Some(max));
        d.membership
            .accessory_keys
            .insert(pro, AccessoryKeys { irk: [1; 16], encryption: [2; 16] });
        d.tracked.insert(pro, Accessory::default());
        let keys = d.fleet_keys().unwrap();
        d.ad(beacon_ad(xps, [7; 16], 1, at(0).unix, &keys), at(0));
        d.effects.queued.clear();
        let fx = d.ad(
            roster_ad(
                xps,
                [7; 16],
                2,
                at(0).unix,
                pro,
                vec![iphone, xps],
                Some(xps),
                RosterFlag::AudioIdle,
                &keys,
            ),
            at(0),
        );
        assert_eq!(d.config.accessory, Some(pro));
        assert!(has!(fx, Effect::SelectAccessory { accessory: Some(a) } if *a == pro));
        assert_eq!(
            d.selected.held_roster.as_ref().map(|(_, p)| p.as_slice()),
            Some(&[iphone, xps][..])
        );
        d.accessory.note_battery(false, Battery::new(80, false).unwrap(), at(10_000).mono);
        d.accessory.note_placement(false, Some(true), Some(false), at(10_000).mono);
        d.ad(
            roster_ad(
                xps,
                [7; 16],
                2,
                at(10_000).unix,
                max,
                vec![iphone, xps],
                Some(xps),
                RosterFlag::AudioIdle,
                &keys,
            ),
            at(10_000),
        );
        assert_eq!(d.config.accessory, Some(pro));
    }
    #[test]
    fn idle_unworn_host_follows_fleet_to_keyless_paired_pods_and_claims_playback() {
        let pro = Address::parse("CC:22:FE:54:DF:C7").unwrap();
        let max = Address::parse("70:F9:4A:BA:19:81").unwrap();
        let gram = addr(1);
        let mut d = make_daemon("xps", 2, Some((5, 6)), Some(max));
        connect_ready(&mut d, Model::AirPodsMax2, at(0));
        d.own(true, at(50));
        d.step(
            Input::Observation(Observation::HeadWear {
                primary: Some(false),
                secondary: Some(false),
            }),
            at(100),
        );
        d.step_back(at(100));
        d.tracked.insert(pro, Accessory::default());
        let keys = d.fleet_keys().unwrap();
        d.ad(beacon_ad(gram, [7; 16], 1, at(200).unix, &keys), at(200));
        d.confirm_roster(at(200).mono);
        d.effects.queued.clear();
        let fx = d.ad(
            roster_ad(
                gram,
                [7; 16],
                2,
                at(300).unix,
                pro,
                vec![gram],
                Some(gram),
                RosterFlag::AudioIdle,
                &keys,
            ),
            at(300),
        );
        assert_eq!(d.config.accessory, Some(pro));
        assert!(has!(fx, Effect::Disconnect { accessory } if *accessory == max));
        d.step(Input::Players(vec![PlayerSeen { service: BRAVE.into(), playing: false }]), at(400));
        d.step(Input::Player { service: BRAVE.into(), playing: Some(true) }, at(500));
        assert!(d.output.wants_output() && d.connection.stage().is_opening());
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
        let unauth = presence::advertise_setup(mbp, "omarchy-mbp", at(0).unix, Some(true)).unwrap();
        assert!(
            !has!(gram.ad(unauth, at(0)), Effect::WriteKeyring { .. })
                && !gram.membership.contains(mbp)
        );
        let sealed_unknown = beacon_ad(mbp, [8; 16], 1, at(1_000).unix, &keys);
        assert!(
            !has!(gram.ad(sealed_unknown, at(1_000)), Effect::WriteKeyring { .. })
                && !gram.membership.contains(mbp)
        );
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
        let fail_id = find_fx!(
            gram.tick(at(2_000)),
            Effect::WriteKeyring { id, fleet, .. } if fleet.epoch == 2 && fleet.member(mbp).is_some() => *id
        ).expect("WriteKeyring queued for RosterSync");
        assert!(!gram.membership.contains(mbp));
        gram.step(kr_res(fail_id, false, false), at(2_000));
        assert!(!gram.membership.contains(mbp));
        gram.deliver_wire(
            addr(1),
            Letter::RosterSync { envelope: epoch2.raw_envelope.clone() },
            None,
            at(2_500),
        );
        let ok_id = find_fx!(gram.tick(at(2_500)), Effect::WriteKeyring { id, .. } => *id).unwrap();
        let fx = gram.step(kr_res(ok_id, true, false), at(2_500)).effects;
        assert!(gram.membership.contains(mbp) && !gram.apple_labels.contains_key(&mbp));
        assert_eq!(gram.apple_labels.get(&iphone).map(String::as_str), Some("iPhone"));
        assert!(has!(fx, Effect::StoreDevices(_)));
        let admin2 = AdminKeypair::from_secret([202; 32]);
        let link = AdminRotationLink::sign(FleetId::new([5; 16]), &admin1, admin2.public());
        let epoch3 = fleet_with_epoch(
            5,
            8,
            3,
            3_000,
            &admin2,
            vec![link.clone()],
            &[(addr(1), "xps"), (addr(2), "gram")],
        );
        assert!(open_envelope(epoch3.raw_envelope.as_bytes(), &dev_key_for(mbp)).is_err());
        let mbp_rev = rev_notice(epoch2.id, 3, mbp, &admin1, vec![]);
        let sealed_mbp_rev = mbp_rev.seal_for(dev_key_for(mbp).public()).unwrap();
        let rev_wire =
            crate::fleet::cppmsg::encode("xps", &Letter::Revoked(sealed_mbp_rev.clone()), None)
                .unwrap();
        assert!(!rev_wire.windows(16).any(|w| w == epoch2.id.bytes()));
        assert!(!rev_wire.windows(32).any(|w| w == admin1.public()));
        let persisted = crate::linux::keyring::decode(
            &crate::linux::keyring::encode(&epoch3),
            &dev_key_for(addr(2)),
        )
        .unwrap();
        let mut xps = make_daemon("xps", 1, None, None);
        xps.restore_fleet(epoch2.clone());
        xps.set_admin_session(Some(admin_session(&admin1, 211)), true);
        xps.apply_rotated(
            persisted,
            Some(admin_session(&admin2, 212)),
            true,
            false,
            false,
            Some((mbp, Some(sealed_mbp_rev.clone()))),
            at(3_000),
        );
        assert!(!xps.admin_unlocked());
        xps.confirm_roster(at(3_000).mono);
        assert!(xps.admin_unlocked() && !xps.membership.contains(mbp));
        assert!(!has!(
            xps.effects.queued,
            Effect::DeleteKeyringItem { item: KeyringCleanup::AdminKey, .. }
        ));
        assert_eq!(xps.saved_fleet().unwrap().epoch, 3);
        xps.outbox.clear();
        let e3 = xps.saved_fleet().unwrap();
        let dh = dev_key_for(addr(2)).diffie_hellman(dev_key_for(addr(1)).public()).unwrap();
        let valid_proof =
            RosterAckProof::sign(&e3.keys(), 3, &e3.envelope_hash(), addr(2), addr(1), &dh);
        let mut forged = valid_proof;
        forged.mac = [0; 16];
        assert!(!xps.on_roster_ack(addr(2), forged.seal_wire(&e3.keys()).unwrap()));
        assert!(xps.roster_sync_sent.contains_key(&addr(2)));
        let valid_sealed = valid_proof.seal_wire(&e3.keys()).unwrap();
        assert!(!xps.on_roster_ack(mbp, valid_sealed.clone()));
        assert!(xps.on_roster_ack(addr(2), valid_sealed));
        assert!(
            !xps.roster_sync_sent.contains_key(&addr(2))
                && xps.membership.peer_epoch_confirmed(addr(2))
        );
        let old_keys = FleetKeys { id: [5; 16], key: [7; 32] };
        xps.ad(beacon_ad(addr(2), [4; 16], 1, at(10_000).unix, &old_keys), at(10_000));
        assert!(!xps.roster_sync_sent.contains_key(&addr(2)));
        xps.ad(beacon_ad(addr(2), [4; 16], 2, at(45_000).unix, &old_keys), at(45_000));
        assert!(!xps.roster_sync_sent.contains_key(&addr(2)));
        xps.membership.clear_peer_epoch_confirmed(Some(addr(2)));
        xps.ad(beacon_ad(addr(2), [4; 16], 3, at(50_000).unix, &old_keys), at(50_000));
        assert!(xps.roster_sync_sent.contains_key(&addr(2)));
        let wake = xps.ad(beacon_ad(mbp, [4; 16], 1, at(10_000).unix, &old_keys), at(10_000));
        assert!(has!(wake, Effect::Send { to, .. } if *to == mbp));
        let mut mbp_d = Daemon::new("mbp");
        mbp_d.set_device_key(dev_key_for(mbp));
        mbp_d.set_local_address(Some(mbp));
        mbp_d.restore_fleet(epoch2.clone());
        mbp_d.membership.set_locked(true);
        assert!(!mbp_d.apply_revoked(sealed_mbp_rev.clone(), at(10_000).mono));
        mbp_d.membership.set_locked(false);
        let mut stale_rev = mbp_rev.clone();
        stale_rev.epoch = 2;
        assert!(!mbp_d.apply_revoked(
            stale_rev.seal_for(dev_key_for(mbp).public()).unwrap(),
            at(10_000).mono
        ));
        let mut bad_sig = mbp_rev;
        bad_sig.signature = [0; 64];
        assert!(!mbp_d
            .apply_revoked(bad_sig.seal_for(dev_key_for(mbp).public()).unwrap(), at(10_000).mono));
        assert!(
            !gram.apply_revoked(sealed_mbp_rev, at(10_000).mono)
                && gram.membership.fleet().is_some()
        );
        assert!(
            !mbp_d.apply_revoked(sealed_rev(epoch2.id, 4, mbp, &admin2, vec![]), at(10_000).mono)
        );
        assert!(mbp_d
            .apply_revoked(sealed_rev(epoch2.id, 4, mbp, &admin2, vec![link]), at(10_000).mono));
        assert!(mbp_d.membership.fleet().is_some() && mbp_d.fleet_keys().is_none());
        let fail_rev_id = find_fx!(mbp_d.tick(at(10_000)), Effect::PersistRevocation { id, entry } if entry.notice.epoch == 4 => *id).unwrap();
        mbp_d.step(Input::RevocationPersisted { id: fail_rev_id, ok: false }, at(10_100));
        assert!(
            mbp_d.membership.fleet().is_some()
                && mbp_d.fleet_keys().is_none()
                && mbp_d.revocation_pending()
        );
        assert!(
            !has!(mbp_d.tick(at(10_500)), Effect::PersistRevocation { .. })
                && mbp_d.fleet_keys().is_none()
        );
        let ok_rev_id = find_fx!(mbp_d.tick(at(11_200)), Effect::PersistRevocation { id, entry } if entry.notice.epoch == 4 => *id).unwrap();
        assert_ne!(ok_rev_id, fail_rev_id);
        assert!(mbp_d.fleet_keys().is_none());
        mbp_d.step(Input::RevocationPersisted { id: ok_rev_id, ok: true }, at(11_300));
        assert!(mbp_d.membership.fleet().is_none() && !mbp_d.revocation_pending());
        assert!(mbp_d.apply_fleet_with_admin(epoch2, None).is_err());
        let mut renamed = make_daemon("omarchy-mbp", 1, None, None);
        renamed.restore_fleet(fleet_with(
            5,
            6,
            &[(addr(1), "dmac-apple-macbookpro"), (mbp, "omarchy-mbp")],
        ));
        let parsed: Value = serde_json::from_str(&renamed.status_line(at(2_000))).unwrap();
        let row = parsed["devices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["address"] == addr(1).display())
            .unwrap();
        assert_eq!(row["label"], "omarchy-mbp");
    }
    #[test]
    fn replayed_sealed_presence_cannot_roll_back_member_label_and_mismatched_route_is_unavailable()
    {
        let (local, peer, pods_a, pods_b) = (addr(1), addr(2), addr(10), addr(11));
        let mut d = make_daemon("xps", 1, None, Some(pods_a));
        d.restore_fleet(fleet_with(1, 9, &[(local, "xps"), (peer, "gram-new")]));
        let keys = d.fleet_keys().unwrap();
        d.ad(beacon_ad(peer, [5; 16], 2, at(1_000).unix, &keys), at(1_000));
        assert!(!has!(
            d.ad(beacon_ad(peer, [5; 16], 1, at(0).unix, &keys), at(1_000)),
            Effect::WriteKeyring { .. }
        ));
        let target_session = d.routing_session(Some(FleetId::new([1; 16])));
        let gen = d.connection.generation;
        d.connection.mark_ready(gen);
        let req = route_air::advertise(
            &route_req(peer, local, [5; 16], target_session, 42, at(2_000).unix, pods_b),
            &keys,
        )
        .unwrap();
        let fx = d.ad(req, at(2_000));
        assert!(!d.effects.drop_link);
        let reply = fx.iter().find_map(|e| match e {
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
        let (mut d, _pro, max) = secondary_max_daemon(true);
        d.step(brave(true), at(1_000));
        d.tick(at(1_500));
        assert_eq!(d.config.accessory, Some(max));
        assert!(
            d.preferred_connection_allowed()
                && d.output.wants_output()
                && d.connection.stage().is_attempting()
        );
    }
    #[test]
    fn putting_on_secondary_airpods_while_playing_on_speakers_promotes_and_connects() {
        let (mut d, pro, max) = secondary_max_daemon(false);
        let spk = "audio_effect.j316-convolver";
        d.step(
            Input::Audio(graph(
                spk,
                vec![sink(spk, None, None)],
                vec![stream(1, spk, "brave", "brave")],
            )),
            at(0),
        );
        d.step(brave(true), at(0));
        d.tick(at(35_000));
        assert_eq!(d.config.accessory, Some(pro));
        let max_rpa = air::rpa_for_irk(&[0x22; 16], [0x51, 0x22, 0x33]);
        let mut payload = vec![0x07, 0x19, 0x01, 0x2D, 0x20, 0x23, 0xFF, 0xFF, 0xFF, 0x00, 0x08];
        payload.resize(27, 0);
        d.step(Input::Proximity { address: max_rpa, payload }, at(36_000));
        d.tick(at(36_200));
        assert_eq!(d.config.accessory, Some(max));
        assert!(
            d.preferred_connection_allowed()
                && d.output.wants_output()
                && d.connection.stage().is_attempting()
        );
    }
    #[test]
    fn putting_on_disconnected_airpods_while_playing_on_speakers_routes_unless_outside_playing() {
        let (xps, iphone, max) = (addr(2), addr(3), addr(11));
        let mut d = make_daemon("mbp", 1, Some((1, 9)), Some(max));
        let keys = d.fleet_keys().unwrap();
        d.step(Input::Players(vec![]), at(0));
        d.accessory.model = Model::AirPodsMax2;
        d.accessory.note_advertisement(at(0).mono, air::BleLinkState::from_raw(8));
        d.accessory.note_head_worn(false, at(0).mono);
        d.note_ears(at(0).mono);
        d.activity_preference.note_local(keys.id, max, xps, at(0).unix);
        d.ad(beacon_ad(xps, [7; 16], 1, at(0).unix, &keys), at(0));
        let spk = "audio_effect.j316-convolver";
        d.step(
            Input::Audio(graph(
                spk,
                vec![sink(spk, None, None)],
                vec![stream(1, spk, "brave", "brave")],
            )),
            at(0),
        );
        d.step(brave(true), at(0));
        d.tick(at(35_000));
        d.confirm_roster(at(35_000).mono);
        d.ad(beacon_ad(xps, [7; 16], 2, at(35_000).unix, &keys), at(35_000));
        d.ad(
            roster_ad(
                xps,
                [7; 16],
                3,
                at(35_000).unix,
                max,
                vec![iphone, xps],
                Some(iphone),
                RosterFlag::Plain,
                &keys,
            ),
            at(35_000),
        );
        d.accessory.note_head_worn(true, at(35_000).mono);
        d.note_ears(at(35_000).mono);
        d.tick(at(35_200));
        assert_eq!(d.routing.phase, Phase::Idle);
        d.accessory.note_advertisement(at(37_000).mono, air::BleLinkState::from_raw(8));
        d.ad(
            roster_ad(
                xps,
                [7; 16],
                4,
                at(37_000).unix,
                max,
                vec![iphone, xps],
                Some(iphone),
                RosterFlag::AudioIdle,
                &keys,
            ),
            at(37_000),
        );
        d.tick(at(37_200));
        assert!(d.preferred_connection_allowed() && d.output.wants_output());
        assert_eq!((d.routing.phase, d.routing.peer), (Phase::WaitingAdmission, Some(xps)));
    }
    #[test]
    fn activity_while_peer_plays_or_briefly_paused_does_not_steal_ownership_or_preference() {
        let (pods, local, mbp) = (addr(9), addr(1), addr(2));
        let mut xps = make_daemon("xps", 1, Some((3, 0x11)), Some(pods));
        connect_ready(&mut xps, Model::AirPodsMax2, at(0));
        xps.step(Input::Command(Command::HandoffRelease), at(0));
        xps.activity_preference.note_local([3; 16], pods, mbp, at(100).unix);
        seat_peers(&mut xps, vec![local, mbp], Some(mbp), at(100));
        xps.own(false, at(100));
        xps.obs(Observation::PeerPlaying { address: mbp, playing: true }, at(100));
        let r = xps.step(Input::Command(Command::Activity), at(1_000));
        assert_eq!(
            (
                r.reply.as_deref(),
                claims_ownership(&r.effects),
                xps.preferred_connector().map(|r| r.owner)
            ),
            (Some("ignored\n"), false, Some(mbp))
        );
        assert!(!claims_ownership(
            &xps.obs(Observation::PeerPlaying { address: mbp, playing: false }, at(3_000))
        ));
        assert!(!claims_ownership(&xps.tick(at(3_500))));
        let r = xps.step(Input::Command(Command::Activity), at(6_000));
        assert_eq!(
            (
                r.reply.as_deref(),
                claims_ownership(&r.effects),
                xps.preferred_connector().map(|r| r.owner)
            ),
            (Some("ignored\n"), false, Some(mbp))
        );
        let r = xps.step(Input::Command(Command::Activity), at(19_000));
        assert_eq!(
            (
                r.reply.as_deref(),
                claims_ownership(&r.effects),
                xps.preferred_connector().map(|r| r.owner)
            ),
            (Some("accepted\n"), true, Some(local))
        );
    }
    #[test]
    fn idle_non_owner_crown_play_repauses_without_stealing_while_local_play_claims() {
        let (local, mbp) = (addr(1), addr(2));
        let mut xps = make_daemon("xps", 1, Some((3, 0x11)), Some(addr(9)));
        connect_ready(&mut xps, Model::AirPodsMax2, at(0));
        xps.step(Input::Players(vec![PlayerSeen { service: BRAVE.into(), playing: false }]), at(0));
        seat_peers(&mut xps, vec![local, mbp], Some(mbp), at(100));
        xps.own(false, at(100));
        xps.obs(Observation::PeerPlaying { address: mbp, playing: false }, at(100));
        xps.step(Input::Command(Command::DeskIdle { idle: true, at: at(200).unix }), at(200));
        let crown = xps.step(brave(true), at(1_000)).effects;
        assert!(!claims_ownership(&crown) && !xps.output.wants_output() && !paused(&crown));
        let spk = "omarchy_speaker_tuning";
        let g = xps
            .step(
                Input::Audio(graph(
                    spk,
                    vec![sink(spk, None, None)],
                    vec![stream(7, spk, "Chromium", "brave")],
                )),
                at(1_020),
            )
            .effects;
        assert!(has!(g, Effect::MuteStreams(t) if t == &[StreamTarget { id: 7, generation: 7 }]));
        assert!(!claims_ownership(&xps.audible(7, at(1_050))) && !xps.output.wants_output());
        let settled = xps.tick(at(1_150));
        assert!(
            paused(&settled)
                && !claims_ownership(&settled)
                && !xps.output.wants_output()
                && !xps.audio.local_playing
        );
        assert!(has!(xps.tick(at(1_700)), Effect::Restore(s) if s.iter().any(|s| s.id == 7)));
        xps.step(brave(false), at(1_750));
        assert!(!claims_ownership(&xps.step(brave(true), at(2_000)).effects));
        let woke = xps
            .step(Input::Command(Command::DeskIdle { idle: false, at: at(2_020).unix }), at(2_020))
            .effects;
        assert!(xps.output.wants_output() && claims_ownership(&woke) && paused(&woke));
        xps.step(brave(false), at(2_040));
        let route = graph("pods", vec![sink("pods", Some(addr(9)), Some("a2dp-sink"))], vec![]);
        assert!(!resumed(&xps.step(Input::Audio(route), at(2_100)).effects));
        let owned = xps.own(true, at(3_200));
        assert!(resumed(&activate_transport(&mut xps, &owned, at(3_250))));
    }
    #[test]
    fn stem_pause_reasserts_resumes_and_expires_after_pause_hold() {
        let (mut mbp, xps, _) = ready_restarted_max2(false);
        assert!(!claims_ownership(&mbp.step(brave(false), at(1_000)).effects));
        assert!(claims_ownership(&mbp.tick(at(1_850))));
        mbp.obs(Observation::PeerPlaying { address: xps, playing: true }, at(2_000));
        mbp.obs(Observation::PeerPlaying { address: xps, playing: false }, at(2_150));
        assert!(resumed(&mbp.tick(at(2_650))));
        let (mut mbp, xps, _) = ready_restarted_max2(false);
        mbp.step(brave(false), at(1_000));
        mbp.tick(at(1_850));
        mbp.tick(at(1_000 + PAUSE_OWNERSHIP_HOLD_MS + 100));
        mbp.obs(
            Observation::PeerPlaying { address: xps, playing: true },
            at(1_000 + PAUSE_OWNERSHIP_HOLD_MS + 500),
        );
        mbp.obs(
            Observation::PeerPlaying { address: xps, playing: false },
            at(1_000 + PAUSE_OWNERSHIP_HOLD_MS + 650),
        );
        assert!(!has!(
            mbp.tick(at(1_000 + PAUSE_OWNERSHIP_HOLD_MS + 1_500)),
            Effect::ResumePlayers(_)
        ));
        let (mut mbp, _, _) = ready_restarted_max2(true);
        mbp.tick(at(150));
        assert!(mbp.output.wants_output());
    }
    #[test]
    fn ble_streaming_expires_and_nearby_hear_keeps_ble_placement_mutable() {
        let mut acc = Accessory::default();
        acc.note_advertisement(MonoMs(1_000), air::BleLinkState::from_raw(0x05));
        assert!(acc.ble_streaming());
        acc.expire(MonoMs(1_000 + BLE_LINK_TTL_MS), false);
        assert!(acc.ble_streaming());
        acc.expire(MonoMs(1_000 + BLE_LINK_TTL_MS + 1), false);
        assert!(!acc.ble_streaming() && acc.ble.as_fresh().is_none());
        let mut nearby = Nearby::default();
        let mut payload = [0u8; 27];
        payload[..9].copy_from_slice(&[0x07, 0x19, 0x01, 0x14, 0x20, 0x75, 0xaa, 0xb8, 0x31]);
        assert!(nearby.hear(addr(9), &payload, MonoMs(1_000)));
        let mut report = nearby.selected_report(MonoMs(1_000)).unwrap();
        assert!(!report.left_placement.as_fresh().is_some_and(|p| p.from_control));
        report.note_ble_placement(false, Some(true), Some(false), MonoMs(2_000));
        assert_eq!(report.left_placement.as_fresh().and_then(|p| p.in_ear), Some(true));
        report.note_ble_placement(false, Some(false), Some(true), MonoMs(3_000));
        assert_eq!(report.left_placement.as_fresh().and_then(|p| p.in_ear), Some(false));
    }
    #[test]
    fn secret_debug_redacts_keys_and_passphrases_and_session_admin_avoids_spurious_clear() {
        let eff_dbg = format!(
            "{:?}",
            Effect::WriteSecret {
                name: "accessory-keys".into(),
                bytes: SecretBytes::new(b"SUPER_SECRET_IRK_BYTES".to_vec()),
            }
        );
        assert!(!eff_dbg.contains("SUPER_SECRET") && eff_dbg.contains("redacted"));
        let cmd_dbg = format!(
            "{:?}",
            FleetCommand::AdminUnlock {
                passphrase: SecretText::new("my-top-secret-pw".into()),
                stay_signed_in: false,
            }
        );
        assert!(!cmd_dbg.contains("my-top-secret-pw") && cmd_dbg.contains("redacted"));
        let (admin1, admin2) = (admin_for(5), admin_for(6));
        let pair = &[(addr(1), "xps"), (addr(2), "gram")];
        let f1 = fleet_with_epoch(5, 1, 1, 1_000, &admin1, vec![], pair);
        let link = AdminRotationLink::sign(FleetId::new([5; 16]), &admin1, admin2.public());
        let f2 = fleet_with_epoch(5, 2, 2, 2_000, &admin2, vec![link], pair);
        let mut session_only = make_daemon("xps", 1, None, None);
        session_only.restore_fleet(f1.clone());
        session_only.set_admin_session(Some(admin_session(&admin1, 1)), false);
        session_only.effects.queued.clear();
        session_only.restore_fleet(f2.clone());
        assert!(!session_only.admin_unlocked());
        assert!(!has!(
            session_only.effects.queued,
            Effect::DeleteKeyringItem { item: KeyringCleanup::AdminKey, .. }
        ));
        let mut persisted = make_daemon("xps", 1, None, None);
        persisted.restore_fleet(f1);
        persisted.set_admin_session(Some(admin_session(&admin1, 1)), true);
        persisted.effects.queued.clear();
        persisted.restore_fleet(f2);
        assert!(!persisted.admin_unlocked());
        let item = KeyringCleanup::AdminKey;
        let first_id = find_fx!(persisted.effects.queued, Effect::DeleteKeyringItem { id, item: k } if *k == item => *id).unwrap();
        persisted.effects.queued.clear();
        assert_cleanup_retries(&mut persisted, item, first_id, 1_000);
    }
    #[test]
    fn higher_epoch_revocation_during_in_flight_persist_is_persisted_before_clearing() {
        let (mbp, admin) = (addr(3), admin_for(5));
        let epoch2 = fleet_with_epoch(
            5,
            7,
            2,
            2_000,
            &admin,
            vec![],
            &[(addr(1), "xps"), (mbp, "omarchy-mbp")],
        );
        let mut d = make_daemon("mbp", 3, None, None);
        d.restore_fleet(epoch2.clone());
        assert!(d.apply_revoked(sealed_rev(epoch2.id, 3, mbp, &admin, vec![]), at(1_000).mono));
        let id3 = find_fx!(d.tick(at(1_000)), Effect::PersistRevocation { id, entry } if entry.notice.epoch == 3 => *id).unwrap();
        assert!(d.apply_revoked(sealed_rev(epoch2.id, 5, mbp, &admin, vec![]), at(1_100).mono));
        let out2 = d.step(Input::RevocationPersisted { id: id3, ok: true }, at(1_200)).effects;
        assert!(d.revocation_pending() && d.membership.fleet().is_some());
        let id5 = find_fx!(out2, Effect::PersistRevocation { id, entry } if entry.notice.epoch == 5 => *id).unwrap();
        assert_ne!(id5, id3);
        d.step(Input::RevocationPersisted { id: id5, ok: true }, at(1_300));
        assert!(!d.revocation_pending() && d.membership.fleet().is_none());
    }
    #[test]
    fn keyring_loaded_merges_accessory_keys_and_ignores_late_invalid_when_unlocked() {
        let mut d = Daemon::new("xps");
        let (a1, a2) = (addr(10), addr(11));
        let k1 = AccessoryKeys { irk: [1; 16], encryption: [2; 16] };
        let k2 = AccessoryKeys { irk: [3; 16], encryption: [4; 16] };
        d.membership.accessory_keys.insert(a2, k2.clone());
        d.keyring_loaded(Load::Invalid("stale corrupt".into()), None, Vec::new());
        assert!(!d.membership.is_unavailable());
        d.membership.mark_unavailable(false);
        d.effects.queued.clear();
        d.keyring_loaded(
            Load::Missing { device_key: dev_key_for(addr(1)) },
            Some(BTreeMap::from([(a1, k1.clone())])),
            vec![],
        );
        assert_eq!(
            (d.membership.accessory_keys.get(&a1), d.membership.accessory_keys.get(&a2)),
            (Some(&k1), Some(&k2))
        );
        assert!(has!(d.effects.queued, Effect::WriteSecret { name, .. } if name == KEYS_ITEM));
    }
    #[test]
    fn suspended_member_retires_all_queued_letters_and_emits_no_advertisements() {
        let (mbp, admin) = (addr(3), admin_for(5));
        let epoch2 = fleet_with_epoch(
            5,
            7,
            2,
            2_000,
            &admin,
            vec![],
            &[(addr(1), "xps"), (mbp, "omarchy-mbp")],
        );
        let mut d = make_daemon("mbp", 3, None, None);
        d.restore_fleet(epoch2.clone());
        d.send(addr(1), Letter::RosterSync { envelope: epoch2.raw_envelope.clone() });
        assert!(has!(d.tick(at(2_000)), Effect::Advertise(_)));
        assert!(d.apply_revoked(sealed_rev(epoch2.id, 3, mbp, &admin, vec![]), at(2_100).mono));
        let suspended = d.tick(at(2_200));
        assert!(has!(suspended, Effect::ReleaseAir) && !has!(suspended, Effect::Advertise(_)));
        for ms in [2_500, 3_000, 5_000, 10_000] {
            assert!(
                !has!(d.tick(at(ms)), Effect::Advertise(_)),
                "suspended member advertised at {ms}ms"
            );
        }
    }
    #[test]
    fn roster_commit_succeeds_independently_of_legacy_v1_cleanup_and_retries_cleanup() {
        let mut d = make_daemon("xps", 1, None, None);
        let id = d.next_write_id();
        d.queue_keyring_write(PendingWrite::Enrollment {
            id,
            invitation: InvitationId::new([0x44; 16]),
            fleet: fleet(5, 6),
            admin: None,
        });
        d.effects.queued.clear();
        let fx = d.step(kr_res(id, true, true), at(1_000)).effects;
        assert!(d.membership.fleet().is_some());
        let item = KeyringCleanup::LegacyV1;
        let clear_id =
            find_fx!(fx, Effect::DeleteKeyringItem { id, item: k } if *k == item => *id).unwrap();
        assert_cleanup_retries(&mut d, item, clear_id, 1_100);
    }
    #[test]
    fn forget_and_unpaired_remove_stored_accessory_keys_and_tracked_state() {
        let (pods1, pods2) = (addr(20), addr(21));
        let mut d = make_daemon("xps", 1, None, Some(pods1));
        d.membership
            .accessory_keys
            .insert(pods1, AccessoryKeys { irk: [1; 16], encryption: [2; 16] });
        d.membership
            .accessory_keys
            .insert(pods2, AccessoryKeys { irk: [3; 16], encryption: [4; 16] });
        d.tracked.insert(pods2, Accessory::default());
        let fx = d.step(Input::Unpaired { address: pods2 }, at(1_000)).effects;
        assert!(
            !d.membership.accessory_keys.contains_key(&pods2)
                && !d.tracked.contains_key(&pods2)
                && d.membership.accessory_keys.contains_key(&pods1)
        );
        assert!(has!(fx, Effect::WriteSecret { name, .. } if name == KEYS_ITEM));
        let fx = d.step(Input::Command(Command::Forget), at(2_000)).effects;
        assert!(d.membership.accessory_keys.is_empty() && d.config.accessory.is_none());
        assert!(
            has!(fx, Effect::WriteSecret { name, bytes } if name == KEYS_ITEM && decode_keys(bytes) == Some(BTreeMap::new()))
        );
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
        assert!(d.fleet_keys().is_some() && !d.membership.needs_revalidation());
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
        let presence = |a| beacon_ad(a, [4; 16], 1, now.unix, &old);
        let mut d = make_daemon("xps", 1, None, None);
        d.restore_saved_fleet(saved.clone(), None);
        assert!(!d.check_stale_epoch_presence(&presence(addr(3)), now) && d.outbox.is_empty());
        let stale = presence(peer);
        assert!(
            d.check_stale_epoch_presence(&stale, now) && d.check_stale_epoch_presence(&stale, now)
        );
        assert!(
            matches!(d.outbox.as_slice(), [(to, Letter::RosterSync { envelope })] if *to == peer && envelope == &saved.raw_envelope)
        );
        assert!(d.fleet_keys().is_none());
        let mut locked = make_daemon("xps", 1, None, None);
        locked.restore_saved_fleet(saved, None);
        locked.membership.mark_unavailable(false);
        assert!(!locked.check_stale_epoch_presence(&stale, now) && locked.outbox.is_empty());
    }
    #[test]
    fn startup_restored_fleet_requires_fresh_membership_confirmation_before_activating() {
        let (xps, mbp) = (addr(1), addr(3));
        let mut d = make_daemon("mbp", 3, None, None);
        let f = fleet_with(5, 6, &[(xps, "xps"), (mbp, "mbp")]);
        let keys = f.keys();
        let envelope = f.raw_envelope.clone();
        d.restore_saved_fleet(f, None);
        assert!(d.membership.needs_revalidation() && !d.fleet_active() && d.fleet_keys().is_none());
        assert_eq!(d.status_value(at(1_000))["fleet"]["enrolled"], false);
        assert_eq!(d.status_value(at(1_000))["fleet"]["revalidating"], true);
        assert!(
            d.outbox.is_empty()
                && d.apply_roster_sync(xps, envelope, at(1_200))
                && d.outbox.is_empty()
        );
        let out = d.ad(beacon_ad(xps, [9; 16], 1, at(1_500).unix, &keys), at(1_500));
        assert!(
            d.membership.needs_revalidation()
                && d.fleet_keys().is_none()
                && !d.membership.peer_epoch_confirmed(xps)
        );
        let mbp_beacon = advertised(&out).to_vec();
        let ch = FleetBeacon::decode(&mbp_beacon, &keys, Some(xps), at(1_500).unix)
            .unwrap()
            .challenge
            .unwrap();
        let mut peer = make_daemon("xps", 1, None, None);
        let saved = d.saved_fleet().unwrap();
        peer.restore_saved_fleet(saved.clone(), None);
        let receipt = peer.sign_sealed_roster_ack(&saved, mbp, d.device_key.public()).unwrap();
        assert!(!d.on_roster_ack(xps, receipt) && d.fleet_keys().is_none());
        let peer_out = peer.ad(mbp_beacon, at(1_600));
        assert!(peer.fleet_keys().is_none());
        let peer_reply = advertised(&peer_out).to_vec();
        d.ad(peer_reply.clone(), at(1_700));
        assert!(d.fleet_keys().is_some() && d.status_value(at(1_700))["fleet"]["enrolled"] == true);
        d.restore_saved_fleet(saved, None);
        d.tick(at(1_800));
        let tag =
            FleetBeacon::decode(&peer_reply, &keys, Some(mbp), at(1_600).unix).unwrap().proofs[0]
                .tag;
        let replay = FleetBeacon {
            proofs: vec![ProofEntry { target_idx: 1, challenge_id: ch.id, tag }],
            ..bare_beacon(xps, [9; 16], 99, at(1_900).unix)
        }
        .encode(&keys)
        .unwrap();
        d.ad(replay, at(1_900));
        assert!(d.fleet_keys().is_none());
    }
    #[test]
    fn startup_confirmation_requires_the_challenged_peer_exact_roster_and_live_request() {
        let mut d = make_daemon("gram", 2, None, None);
        let (peer, local, other) = (addr(1), addr(2), addr(3));
        let members = &[(peer, "xps"), (local, "gram"), (other, "mbp")];
        let saved = fleet_with(5, 6, members);
        let keys = saved.keys();
        d.restore_saved_fleet(saved.clone(), None);
        let ch = d.membership.ensure_broadcast_challenge(MonoMs(100), true).unwrap().0;
        let (cid, nonce, my_idx) = (ch.id, ch.nonce, saved.member_index(local).unwrap());
        let wrong_tag = RosterChannel::new(&saved, &dev_key_for(other), other, local)
            .unwrap()
            .proof(&nonce)
            .unwrap();
        d.ad(
            FleetBeacon {
                proofs: vec![ProofEntry { target_idx: my_idx, challenge_id: cid, tag: wrong_tag }],
                ..bare_beacon(peer, [4; 16], 1, at(200).unix)
            }
            .encode(&keys)
            .unwrap(),
            at(200),
        );
        assert!(d.fleet_keys().is_none());
        let different = fleet_with(5, 6, members);
        assert_ne!(different.envelope_hash(), saved.envelope_hash());
        let wrong_roster = RosterChannel::new(&different, &dev_key_for(peer), peer, local)
            .unwrap()
            .proof(&nonce)
            .unwrap();
        d.ad(
            FleetBeacon {
                proofs: vec![ProofEntry {
                    target_idx: my_idx,
                    challenge_id: cid,
                    tag: wrong_roster,
                }],
                ..bare_beacon(peer, [4; 16], 2, at(300).unix)
            }
            .encode(&keys)
            .unwrap(),
            at(300),
        );
        assert!(d.fleet_keys().is_none());
        d.ad(
            proof_beacon(&saved, peer, local, cid, &nonce, [4; 16], 3, at(60_000).unix),
            at(60_000),
        );
        assert!(d.fleet_keys().is_none());
    }
    #[test]
    fn startup_trio_requires_fresh_confirmation_from_every_other_member() {
        let mut d = make_daemon("mbp", 3, None, None);
        let (xps, gram, mbp) = (addr(1), addr(2), addr(3));
        let saved = fleet_with(5, 6, &[(xps, "xps"), (gram, "gram"), (mbp, "mbp")]);
        d.restore_saved_fleet(saved.clone(), None);
        let ch1 = d.membership.ensure_broadcast_challenge(at(100).mono, true).unwrap().0;
        d.ad(
            proof_beacon(&saved, gram, mbp, ch1.id, &ch1.nonce, [2; 16], 1, at(200).unix),
            at(200),
        );
        assert!(!d.fleet_active() && d.fleet_keys().is_none());
        assert_eq!(
            (
                &d.status_value(at(200))["fleet"]["enrolled"],
                &d.status_value(at(200))["fleet"]["revalidating"]
            ),
            (&Value::Bool(false), &Value::Bool(true))
        );
        let after_window = at(200 + CONFIRMATION_LEASE_MS + 1);
        d.expire_fleet(after_window.mono);
        let ch2 = d.membership.ensure_broadcast_challenge(after_window.mono, true).unwrap().0;
        let t_xps = at(after_window.mono.0 - T0_MONO + 100);
        d.ad(proof_beacon(&saved, xps, mbp, ch2.id, &ch2.nonce, [1; 16], 1, t_xps.unix), t_xps);
        assert!(!d.fleet_active());
        let t_gram2 = at(after_window.mono.0 - T0_MONO + 200);
        d.ad(
            proof_beacon(&saved, gram, mbp, ch2.id, &ch2.nonce, [2; 16], 2, t_gram2.unix),
            t_gram2,
        );
        assert!(d.fleet_active() && d.fleet_keys().is_some());
    }
    #[test]
    fn confirmation_deadline_is_measured_from_request_even_with_a_late_reply() {
        let mut d = make_daemon("xps", 1, None, Some(addr(9)));
        let saved = fleet(5, 6);
        d.restore_saved_fleet(saved.clone(), None);
        let peer = addr(2);
        let ch = d.membership.ensure_broadcast_challenge(at(0).mono, true).unwrap().0;
        d.ad(
            proof_beacon(&saved, peer, addr(1), ch.id, &ch.nonce, [2; 16], 1, at(5_900).unix),
            at(5_900),
        );
        assert!(d.is_fleet_peer(peer) && d.admin_unlock_target(at(5_900)).is_ok());
        connect_ready(&mut d, Model::AirPodsMax2, at(28_000));
        assert!(d.ready());
        d.tick(at(29_999));
        assert!(d.fleet_keys().is_some());
        let fx = d.step(Input::Command(Command::Status), at(30_000)).effects;
        assert!(
            d.fleet_keys().is_none()
                && !d.is_fleet_peer(peer)
                && d.admin_unlock_target(at(30_000)).is_err()
        );
        assert_eq!(d.status_value(at(30_000))["fleet"]["revalidating"], true);
        assert!(d.ready() && d.saved_fleet().is_some());
        assert!(!has!(fx, Effect::Disconnect { .. } | Effect::PausePlayers(_)));
    }
    #[test]
    fn suspend_discards_membership_confirmations_and_outstanding_challenges() {
        let mut d = make_daemon("xps", 1, Some((5, 6)), None);
        let cid = d.membership.ensure_broadcast_challenge(at(15_000).mono, true).unwrap().0.id;
        d.step(Input::Suspend, at(15_010));
        d.step(Input::Resume, at(15_020));
        assert!(
            !d.fleet_active()
                && d.membership.confirm_peer_broadcast(addr(2), cid, at(15_030).mono).is_none()
        );
        d.confirm_roster(at(15_040).mono);
        assert!(d.fleet_active());
    }
    #[test]
    fn startup_successor_requires_commit_and_its_own_confirmation() {
        let mut d = make_daemon("gram", 2, None, None);
        let saved = fleet(5, 6);
        d.restore_saved_fleet(saved.clone(), None);
        d.apply_fleet_with_admin(saved, None).unwrap();
        assert!(d.fleet_keys().is_none());
        let members = &[(addr(1), "xps"), (addr(2), "gram")];
        let same_epoch = fleet_with_epoch(5, 6, 1, 500, &admin_for(5), vec![], members);
        assert!(!d.apply_roster_sync(addr(1), same_epoch.raw_envelope, at(500)));
        let next = fleet_with_epoch(5, 7, 2, 900, &admin_for(5), vec![], members);
        for ok in [false, true] {
            assert!(d.apply_roster_sync(addr(1), next.raw_envelope.clone(), at(1_000)));
            let id = d.pending_write.as_ref().unwrap().write_id().unwrap();
            assert!(d.fleet_keys().is_none());
            d.finish_keyring_write(id, ok, false, false, at(1_000).mono);
            assert!(!d.fleet_active() && d.fleet_keys().is_none());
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
        let initial =
            fleet_with_epoch(5, 6, 2, 1_000, &admin, vec![], &[(xps, "xps"), (gram, "gram")]);
        let winning = fleet_with_epoch(
            5,
            6,
            2,
            2_000,
            &admin,
            vec![],
            &[(xps, "xps"), (gram, "gram"), (mbp, "mbp")],
        );
        assert_eq!((initial.epoch, &initial.key), (winning.epoch, &winning.key));
        assert_ne!(initial.envelope_hash(), winning.envelope_hash());
        d.apply_fleet_with_admin(
            initial,
            Some(UnlockedAdmin::session(admin_session(&admin, 215), at(1_000).mono)),
        )
        .unwrap();
        d.confirm_roster(at(1_000).mono);
        d.membership.mark_peer_epoch_confirmed(gram);
        d.outbound.push(gram, b"stale".to_vec(), RepeatKind::Terminal);
        d.outbound.note_source(xps, || Some([7; 8]));
        assert!(matches!(d.outbound.due(at(1_000).mono), Duty::Publish(_)));
        assert!(d.fleet_active() && d.admin_unlocked());
        assert!(d.apply_roster_sync(gram, winning.raw_envelope.clone(), at(2_000)));
        let id = d.pending_write.as_ref().unwrap().write_id().unwrap();
        d.effects.queued.clear();
        d.finish_keyring_write(id, true, false, false, at(2_000).mono);
        assert_eq!(d.saved_fleet().unwrap().envelope_hash(), winning.envelope_hash());
        assert!(
            !d.fleet_active()
                && d.fleet_keys().is_none()
                && !d.admin_unlocked()
                && !d.membership.peer_epoch_confirmed(gram)
        );
        assert!(has!(d.effects.queued, Effect::ReleaseAir));
        assert_eq!(
            (
                &d.status_value(at(2_000))["fleet"]["enrolled"],
                &d.status_value(at(2_000))["fleet"]["revalidating"]
            ),
            (&Value::Bool(false), &Value::Bool(true))
        );
        let ch = d.membership.ensure_broadcast_challenge(at(2_100).mono, true).unwrap().0;
        d.ad(
            proof_beacon(&winning, gram, xps, ch.id, &ch.nonce, [2; 16], 1, at(2_200).unix),
            at(2_200),
        );
        assert!(!d.fleet_active() && d.fleet_keys().is_none() && !d.admin_unlocked());
        d.ad(
            proof_beacon(&winning, mbp, xps, ch.id, &ch.nonce, [3; 16], 1, at(2_400).unix),
            at(2_400),
        );
        assert!(d.fleet_active() && d.fleet_keys().is_some() && d.admin_unlocked());
    }
    #[test]
    fn shared_key_presence_cannot_populate_peer_current_epoch_seen_or_prune_chain() {
        let (xps, gram, mbp) = (addr(1), addr(2), addr(3));
        let (admin1, admin2) = (admin_for(5), admin_for(6));
        let link = AdminRotationLink::sign(FleetId::new([5; 16]), &admin1, admin2.public());
        let epoch2 = fleet_with_epoch(
            5,
            7,
            2,
            2_000,
            &admin2,
            vec![link],
            &[(xps, "xps"), (gram, "gram"), (mbp, "mbp")],
        );
        let mut d = make_daemon("xps", 1, None, None);
        d.restore_saved_fleet(epoch2, None);
        d.confirm_roster(at(2_000).mono);
        d.on_admin_unlocked(admin_session(&admin2, 206), false, at(2_000));
        d.membership.clear_peer_epoch_confirmed(None);
        let keys = d.fleet_keys().unwrap();
        d.ad(beacon_ad(gram, [9; 16], 1, at(2_100).unix, &keys), at(2_100));
        assert!(!d.membership.peer_epoch_confirmed(gram));
        assert!(!d.rotation_target(Some(mbp), false, None, at(2_200)).unwrap().prune_chain);
    }
    #[test]
    fn keyring_lock_while_revalidating_retires_traffic_and_missing_load_never_resurrects_fleet() {
        let (xps, gram) = (addr(1), addr(2));
        let mut d = make_daemon("xps", 1, None, None);
        d.restore_saved_fleet(fleet(5, 6), None);
        assert!(!d.fleet_active() && d.membership.needs_revalidation());
        d.outbound.push(gram, b"sync".to_vec(), RepeatKind::RosterSync);
        d.outbound.note_source(xps, || Some([7; 8]));
        assert!(matches!(d.outbound.due(at(100).mono), Duty::Publish(_)));
        assert!(has!(d.step(Input::KeyringLocked(true), at(200)).effects, Effect::ReleaseAir));
        assert!(d.membership.is_unavailable());
        d.step(
            Input::KeyringLoaded {
                load: Load::Missing { device_key: dev_key_for(xps) },
                keys: None,
                revocations: vec![],
            },
            at(300),
        );
        assert!(!d.membership.is_unavailable() && d.saved_fleet().is_none());
    }
    #[test]
    fn session_only_admin_expires_on_ttl_suspend_and_keyring_lock() {
        let mut d = make_daemon("xps", 1, Some((5, 6)), None);
        let session = admin_session(&admin_for(5), 215);
        assert!(d.on_admin_unlocked(session.clone(), false, at(1_000)) && d.admin_unlocked());
        let expiry_t = 1_000 + ADMIN_SESSION_TTL_MS;
        d.confirm_roster(at(expiry_t - 1_000).mono);
        d.tick(at(expiry_t - 1));
        assert!(d.admin_unlocked());
        d.tick(at(expiry_t));
        assert!(!d.admin_unlocked());
        assert!(d.on_admin_unlocked(session.clone(), false, at(expiry_t + 100)));
        d.step(Input::Suspend, at(expiry_t + 200));
        d.step(Input::Resume, at(expiry_t + 300));
        d.confirm_roster(at(expiry_t + 400).mono);
        assert!(!d.admin_unlocked());
        assert!(d.on_admin_unlocked(session, false, at(expiry_t + 500)));
        d.step(Input::KeyringLocked(true), at(expiry_t + 600));
        d.step(Input::KeyringLocked(false), at(expiry_t + 700));
        d.confirm_roster(at(expiry_t + 800).mono);
        assert!(!d.admin_unlocked());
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
        let fid = FleetId::new([5; 16]);
        d.restore_revocations(vec![StoredRevocation {
            fleet_id: fid,
            device_pk: dev_key_for(xps).public(),
            address: xps,
            notice: rev_notice(fid, 3, xps, &admin, vec![]),
        }]);
        assert!(
            !d.apply_roster_sync(gram, epoch2.raw_envelope, at(300)) && d.pending_write.is_none()
        );
        let mut d2 = make_daemon("xps", 1, None, None);
        d2.restore_saved_fleet(fleet_with_epoch(5, 6, 1, 100, &admin, vec![], pair), None);
        d2.confirm_roster(at(100).mono);
        let mismatched = RosterBody {
            id: fid,
            epoch: 2,
            prev_hash: [0; 32],
            issued_at: at(200).unix,
            admin_pk: admin.public(),
            admin_keybox: AdminKeybox::wrap("secret", fid, &admin, KDF_PROFILE_TEST_FAST).unwrap(),
            admin_key_chain: vec![],
            members: vec![
                RosterMember {
                    x25519_pk: dev_key_for(xps).public(),
                    address: mbp,
                    label: "xps".into(),
                },
                RosterMember {
                    x25519_pk: dev_key_for(gram).public(),
                    address: gram,
                    label: "gram".into(),
                },
            ],
        };
        let raw = seal_envelope(&mismatched, &GroupKey::new([7; 32]), &admin).unwrap();
        assert!(!d2.apply_roster_sync(gram, raw, at(300)) && d2.pending_write.is_none());
    }
    #[test]
    fn revocation_pending_hides_all_authority_in_status_and_rejects_late_rotation_and_unlock() {
        let (xps, gram, pods) = (addr(1), addr(2), addr(9));
        let admin = admin_for(5);
        let mut d = make_daemon("xps", 1, Some((5, 6)), Some(pods));
        let session = admin_session(&admin, 215);
        assert!(d.on_admin_unlocked(session.clone(), true, at(100)));
        d.remember_activity(at(100));
        let st = d.status_value(at(100));
        assert_eq!(
            (&st["fleet"]["admin_persisted"], &st["fleet"]["epoch"]),
            (&Value::Bool(true), &Value::from(1))
        );
        assert!(st["fleet_preference"].is_object());
        assert!(d.apply_revoked(
            sealed_rev(FleetId::new([5; 16]), 2, xps, &admin, vec![]),
            at(200).mono
        ));
        assert!(
            d.revocation_pending()
                && d.membership.active_fleet().is_none()
                && d.check_rejoin(gram).is_err()
        );
        assert!(d.is_fleet_revoked(&d.saved_fleet().unwrap()));
        let st = d.status_value(at(200));
        assert_eq!(
            (
                &st["fleet"]["enrolled"],
                &st["fleet"]["admin_unlocked"],
                &st["fleet"]["admin_persisted"],
                &st["fleet"]["epoch"]
            ),
            (&Value::Bool(false), &Value::Bool(false), &Value::Bool(false), &Value::from(0))
        );
        assert!(
            st["fleet_preference"].is_null()
                && !d.on_admin_unlocked(session.clone(), true, at(200))
        );
        d.step(Input::KeyringLocked(true), at(250));
        let locked_st = d.status_value(at(250));
        let devs = locked_st["devices"].as_array().cloned().unwrap_or_default();
        assert!(
            devs.iter().all(|row| row["address"] != gram.display())
                && locked_st["devices"].get(gram.display()).is_none()
        );
        let next = fleet_with_epoch(5, 8, 2, 300, &admin, vec![], &[(xps, "xps"), (gram, "gram")]);
        assert!(!d.apply_rotated(next, Some(session), true, false, false, None, at(300)));
        assert!(d.revocation_pending() && d.outbox.is_empty());
    }
    #[test]
    fn radio_quiet_and_retire_leave_zero_stale_challenges_or_route_replies() {
        let mut d = make_daemon("xps", 1, Some((5, 6)), Some(addr(9)));
        d.route_air.reply = Some((addr(2), [1; 16], 1, (at(100).unix, vec![1, 2, 3])));
        d.step(Input::Suspend, at(200));
        assert!(d.route_air.reply.is_none());
        assert!(!has!(d.tick(at(20_000)), Effect::Advertise(_)));
        assert!(has!(d.step(Input::Resume, at(20_100)).effects, Effect::Advertise(_)));
    }
    #[test]
    fn expired_peer_lease_rotates_broadcast_challenge_and_preserves_peer_proofs() {
        let (xps, gram, mbp) = (addr(1), addr(2), addr(3));
        let mut d = make_daemon("xps", 1, None, Some(addr(9)));
        let saved = fleet_with(5, 6, &[(xps, "xps"), (gram, "gram"), (mbp, "mbp")]);
        let keys = saved.keys();
        d.restore_saved_fleet(saved.clone(), None);
        let out0 = d.tick(at(1_000));
        let ch0 = FleetBeacon::decode(advertised(&out0), &keys, Some(gram), at(1_000).unix)
            .unwrap()
            .challenge
            .unwrap();
        for (peer, ses) in [(gram, [2; 16]), (mbp, [3; 16])] {
            d.ad(
                proof_beacon(&saved, peer, xps, ch0.id, &ch0.nonce, ses, 1, at(1_100).unix),
                at(1_100),
            );
        }
        assert!(d.fleet_active());
        let out1 = d.tick(at(20_000));
        let ch1 = FleetBeacon::decode(advertised(&out1), &keys, Some(mbp), at(20_000).unix)
            .unwrap()
            .challenge
            .unwrap();
        let mbp_tag = RosterChannel::new(&saved, &dev_key_for(mbp), mbp, xps)
            .unwrap()
            .proof(&ch1.nonce)
            .unwrap();
        d.ad(
            FleetBeacon {
                challenge: Some(ChallengeSection { id: 7, nonce: [42; 16], confirmed_mask: 0 }),
                proofs: vec![ProofEntry { target_idx: 0, challenge_id: ch1.id, tag: mbp_tag }],
                ..bare_beacon(mbp, [3; 16], 2, at(20_100).unix)
            }
            .encode(&keys)
            .unwrap(),
            at(20_100),
        );
        let expiry = at(1_000 + CONFIRMATION_LEASE_MS + 100);
        let out = d.tick(expiry);
        assert!(d.membership.needs_revalidation());
        let dec = FleetBeacon::decode(advertised(&out), &keys, Some(mbp), expiry.unix).unwrap();
        assert!(dec.challenge.is_some() && dec.proofs.iter().any(|p| p.challenge_id == 7));
    }
    #[test]
    fn duplicate_route_request_during_pending_drop_link_never_replies_unavailable() {
        let (xps, gram, mbp, pods) = (addr(1), addr(2), addr(3), addr(9));
        let mut d = make_daemon("gram", 2, None, Some(pods));
        let saved = fleet_with(5, 6, &[(xps, "xps"), (gram, "gram"), (mbp, "mbp")]);
        let keys = saved.keys();
        d.restore_saved_fleet(saved, None);
        d.confirm_roster(at(1_000).mono);
        d.ad(beacon_ad(xps, [0x44; 16], 1, at(1_000).unix, &keys), at(1_000));
        connect_ready(&mut d, Model::AirPodsMax2, at(1_100));
        seat_peers(&mut d, vec![gram, mbp], Some(mbp), at(1_200));
        d.obs(Observation::PeerPlaying { address: mbp, playing: true }, at(1_200));
        let gram_ses = d.routing_session(d.active_fleet().map(|f| f.id));
        let req = route_req(xps, gram, [0x44; 16], gram_ses, 1, at(2_000).unix, pods);
        d.hear_route(req.clone(), at(2_000));
        assert!(
            d.routing_busy()
                && d.route_air.pending_admission.is_some()
                && d.outbound.route.is_none()
        );
        d.hear_route(req, at(2_500));
        assert!(d.routing_busy() && d.outbound.route.is_none());
    }
    #[test]
    fn airpods_max2_removal_hides_mic_and_rewear_restores_output_and_mic() {
        let pods = addr(9);
        let (spk, pods_sink) = ("omarchy_speaker_tuning", "bluez_output.09_02_03_04_05_06.1");
        let sinks = || vec![sink(spk, None, None), sink(pods_sink, Some(pods), Some("a2dp-sink"))];
        let (mut d, own_fx) = ready_max2("A3454");
        assert!(has!(own_fx, Effect::ShowMicrophone { .. }));
        d.step(
            Input::Audio(graph(pods_sink, sinks(), vec![stream(10, pods_sink, "Brave", "brave")])),
            at(300),
        );
        d.audible(10, at(400));
        d.step(
            Input::Audio(graph(pods_sink, sinks(), vec![stream(10, pods_sink, "Brave", "brave")])),
            at(500),
        );
        d.step(Input::Microphone { streaming: true, muted: false }, at(500));
        assert!(d.output.wants_output() && d.microphone.capturing());
        assert!(!has!(d.wear(false, true, at(1_000)), Effect::HideMicrophone));
        assert!(
            !has!(d.tick(at(2_500)), Effect::HideMicrophone)
                && d.output.wants_output()
                && d.microphone.capturing()
        );
        assert!(!has!(d.wear(false, false, at(3_000)), Effect::HideMicrophone));
        assert!(
            !has!(d.tick(at(3_500)), Effect::HideMicrophone)
                && d.output.wants_output()
                && d.microphone.capturing()
        );
        let fx = d.tick(at(4_000));
        assert!(
            !d.output.wants_output()
                && !d.microphone.capturing()
                && has!(fx, Effect::HideMicrophone)
        );
        assert!(has!(fx, Effect::WriteControl { bytes, .. } if bytes.as_slice() == MIC_STOP));
        assert!(has!(fx, Effect::SetDefaultSink { name } if name == spk));
        assert!(has!(fx, Effect::MoveStreams(m) if m.sink == spk));
        d.step(Input::AudibleStreams(vec![]), at(4_500));
        d.step(Input::Audio(graph(spk, sinks(), vec![])), at(4_500));
        let fx = d.wear(true, true, at(6_000));
        assert!(
            d.output.wants_output()
                && d.session.intent == Intent::None
                && has!(fx, Effect::ShowMicrophone { .. })
        );
        assert!(has!(fx, Effect::SetDefaultSink { name } if name == pods_sink));
    }
    #[test]
    fn manual_speaker_choice_survives_wear_but_rewear_overrides_even_across_link_drop() {
        let pods = addr(9);
        let (spk, pods_sink) = ("omarchy_speaker_tuning", "bluez_output.09_02_03_04_05_06.1");
        let sinks = || vec![sink(spk, None, None), sink(pods_sink, Some(pods), Some("a2dp-sink"))];
        let (mut d, _) = ready_max2("A3454");
        d.step(
            Input::Audio(graph(pods_sink, sinks(), vec![stream(1, pods_sink, "Brave", "brave")])),
            at(300),
        );
        d.step(brave(true), at(350));
        d.step(
            Input::Audio(graph(pods_sink, sinks(), vec![stream(1, pods_sink, "Brave", "brave")])),
            at(400),
        );
        assert!(d.output.wants_output() && d.output.routed);
        let fx = d
            .step(
                Input::Audio(graph(spk, sinks(), vec![stream(1, spk, "Brave", "brave")])),
                at(1_000),
            )
            .effects;
        assert!(
            d.session.speaker_return == session::SpeakerReturn::Manual
                && !d.output.wants_output()
                && has!(fx, Effect::HideMicrophone)
        );
        d.wear(false, true, at(2_000));
        d.wear(true, true, at(3_500));
        d.step(brave(false), at(4_000));
        d.step(brave(true), at(4_500));
        assert!(
            d.session.speaker_return == session::SpeakerReturn::Manual && !d.output.wants_output()
        );
        d.step(brave(false), at(5_000));
        d.step(Input::Audio(graph(spk, sinks(), vec![])), at(5_100));
        d.wear(false, false, at(6_000));
        d.tick(at(7_500));
        assert!(
            d.session.speaker_return == session::SpeakerReturn::Manual && !d.output.wants_output()
        );
        let gen = d.connection.generation;
        d.step(Input::ControlSocket { up: false, generation: gen }, at(8_000));
        d.accessory.note_head_worn(true, at(9_000).mono);
        d.note_ears(at(9_000).mono);
        assert!(d.session.speaker_return != session::SpeakerReturn::Manual);
        connect_ready(&mut d, Model::AirPodsMax2, at(11_000));
        let fx = d.own(true, at(11_200));
        assert!(d.output.wants_output() && has!(fx, Effect::ShowMicrophone { .. }));
        assert!(has!(fx, Effect::SetDefaultSink { name } if name == pods_sink));
    }
    #[test]
    fn manual_airpods_selection_in_audio_panel_claims_output_without_reverting_to_speakers() {
        let pods = addr(9);
        let (spk, pods_sink) = ("omarchy_speaker_tuning", "bluez_output.09_02_03_04_05_06.1");
        let sinks = || vec![sink(spk, None, None), sink(pods_sink, Some(pods), Some("a2dp-sink"))];
        let (mut d, _) = ready_max2("A3454");
        d.step_back(at(300));
        assert!(
            !d.output.wants_output()
                && d.seat.stepped_aside()
                && d.session.speaker_return != session::SpeakerReturn::Manual
        );
        d.step(Input::Audio(graph(spk, sinks(), vec![])), at(400));
        let fx = d.step(Input::Audio(graph(pods_sink, sinks(), vec![])), at(1_000)).effects;
        assert!(d.output.wants_output() && !d.seat.stepped_aside());
        assert!(!has!(fx, Effect::SetDefaultSink { name } if name == spk));
        assert!(
            d.output.wants_output()
                && !has!(d.tick(at(2_000)), Effect::SetDefaultSink { name } if name == spk)
        );
        let mut d2 = make_daemon("xps", 1, None, Some(pods));
        d2.step(Input::Audio(graph(spk, vec![sink(spk, None, None)], vec![])), at(0));
        let fx = d2.step(Input::Audio(graph(pods_sink, sinks(), vec![])), at(1_000)).effects;
        assert!(
            !d2.output.wants_output() && has!(fx, Effect::SetDefaultSink { name } if name == spk)
        );
    }
    #[test]
    fn stayer_observes_peer_route_handover_and_clears_on_join_or_expiry() {
        let (xps, mbp, gram, pods) = (addr(1), addr(2), addr(3), addr(9));
        let mut d = make_daemon("mbp", 2, None, Some(pods));
        d.restore_fleet(fleet_with(3, 0x11, &[(xps, "xps"), (mbp, "mbp"), (gram, "gram")]));
        connect_ready(&mut d, Model::AirPodsMax2, at(0));
        seat_peers(&mut d, vec![mbp, xps], Some(mbp), at(100));
        let req = route_req(gram, xps, [7; 16], [8; 16], 42, at(1_000).unix, pods);
        d.hear_route(req.clone(), at(1_000));
        assert_eq!(
            d.route_air.observed_handover.map(|h| (h.outgoing, h.incoming)),
            Some((xps, gram))
        );
        let st = status::project(&d, at(1_000));
        assert_eq!(
            (
                &st["fleet"]["routing"]["handover"]["outgoing"],
                &st["fleet"]["routing"]["handover"]["incoming"]
            ),
            (&Value::from(xps.display()), &Value::from(gram.display()))
        );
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
        seat_peers(&mut d, vec![mbp, xps], Some(mbp), at(3_000));
        d.hear_route(RouteMessage { sent: at(3_000).unix, ..req.clone() }, at(3_000));
        assert!(d.route_air.observed_handover.is_some());
        d.tick(at(3_000 + OBSERVED_HANDOVER_MS));
        assert!(d.route_air.observed_handover.is_none());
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
        let dev4 = addr(4);
        let mut obs = make_daemon("dev4", 4, None, Some(pods));
        let keys = FleetKeys { id: [3; 16], key: [0x11; 32] };
        obs.restore_fleet(fleet_with(
            3,
            0x11,
            &[(xps, "xps"), (mbp, "mbp"), (gram, "gram"), (dev4, "dev4")],
        ));
        obs.ad(
            roster_ad(
                mbp,
                [5; 16],
                1,
                at(1_000).unix,
                pods,
                vec![mbp, xps],
                Some(mbp),
                RosterFlag::AudioIdle,
                &keys,
            ),
            at(1_000),
        );
        obs.hear_route(RouteMessage { sent: at(1_500).unix, ..req }, at(1_500));
        assert_eq!(
            obs.route_air.observed_handover.map(|h| (h.outgoing, h.incoming)),
            Some((xps, gram))
        );
        obs.ad(
            roster_ad(
                mbp,
                [5; 16],
                2,
                at(2_000).unix,
                pods,
                vec![mbp, gram],
                Some(mbp),
                RosterFlag::AudioIdle,
                &keys,
            ),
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
        d.ad(
            roster_ad(
                mbp,
                [5; 16],
                1,
                at(1_000).unix,
                pods,
                vec![gram, mbp],
                Some(mbp),
                RosterFlag::Plain,
                &keys,
            ),
            at(1_000),
        );
        d.step(Input::Bluez(false), at(1_100));
        d.step(Input::Bluez(true), at(1_200));
        connect_ready(&mut d, Model::AirPodsMax2, at(1_500));
        let Start::Sent { tx } = d.routing.start(gram) else { panic!("expected route start") };
        assert!(d.routing.admit(tx, Some(mbp)));
        seat_peers(&mut d, vec![mbp], Some(mbp), at(1_600));
        let st = status::project(&d, at(1_600));
        assert_eq!(
            (&st["peer_list_updated_ms"], &st["connected_peers"]),
            (&Value::from(0), &serde_json::json!([mbp.display()]))
        );
        seat_peers(&mut d, vec![xps], None, at(1_700));
        let st = status::project(&d, at(1_700));
        assert!(st["peer_list_updated_ms"].as_u64().unwrap_or(0) > 0);
        assert_eq!(st["connected_peers"], serde_json::json!([mbp.display(), xps.display()]));
        seat_peers(&mut d, vec![mbp, xps], Some(mbp), at(1_900));
        assert!(d.selected.pod_peers.pair_seen);
        seat_peers(&mut d, vec![xps], None, at(2_200));
        assert_eq!(
            status::project(&d, at(2_200))["connected_peers"],
            serde_json::json!([xps.display()])
        );
    }
    #[test]
    fn paused_beacon_is_fail_closed_and_lazy_proof_removal_avoids_extra_tx() {
        let (xps, gram, mbp, pods) = (addr(1), addr(2), addr(3), addr(9));
        let fleet = fleet_with(3, 0x11, &[(xps, "xps"), (gram, "gram"), (mbp, "mbp")]);
        let keys = fleet.keys();
        let mut d = make_daemon("xps", 1, None, Some(pods));
        d.set_air_channels(3);
        connect_ready(&mut d, Model::AirPodsMax2, at(1_000));
        seat_peers(&mut d, vec![xps], Some(xps), at(1_100));
        d.restore_saved_fleet(fleet.clone(), None);
        assert!(d.membership.needs_revalidation());
        let out = d.tick(at(1_200));
        let dec = FleetBeacon::decode(advertised(&out), &keys, Some(gram), at(1_200).unix).unwrap();
        assert!(
            dec.challenge.is_some()
                && dec.roster.is_none()
                && dec.activity.is_none()
                && dec.pod_state.is_none()
        );
        let xps_ch = dec.challenge.unwrap();
        let gram_proof = RosterChannel::new(&fleet, &dev_key_for(gram), gram, xps)
            .unwrap()
            .proof(&xps_ch.nonce)
            .unwrap();
        let gram_nonce = [0x44; 16];
        let gram_beacon = FleetBeacon {
            roster: Some(RosterSection {
                accessory: pods,
                peers: vec![gram],
                audio_source: Some(gram),
                last_use: at(1_300).unix,
                flag: RosterFlag::Plain,
            }),
            activity: Some(ActivitySection { accessory: pods, owner: gram, at: at(1_300).unix }),
            challenge: Some(ChallengeSection { id: 1, nonce: gram_nonce, confirmed_mask: 0 }),
            proofs: vec![ProofEntry { target_idx: 0, challenge_id: xps_ch.id, tag: gram_proof }],
            ..bare_beacon(gram, [0x22; 16], 1, at(1_300).unix)
        }
        .encode(&keys)
        .unwrap();
        let out2 = d.ad(gram_beacon, at(1_300));
        assert!(
            d.membership.needs_revalidation()
                && d.peers.fresh(at(1_300), pods).is_none()
                && d.activity_preference.record(keys.id, pods).is_none()
        );
        let dec2 =
            FleetBeacon::decode(advertised(&out2), &keys, Some(gram), at(1_300).unix).unwrap();
        assert!(dec2.roster.is_none() && dec2.activity.is_none() && dec2.pod_state.is_none());
        assert_eq!(dec2.proofs.len(), 1);
        assert_eq!(dec2.proofs[0].target_idx, 1);
        let gram_ack = FleetBeacon {
            challenge: Some(ChallengeSection { id: 1, nonce: gram_nonce, confirmed_mask: 1 }),
            ..bare_beacon(gram, [0x22; 16], 2, at(1_400).unix)
        }
        .encode(&keys)
        .unwrap();
        assert!(!has!(d.ad(gram_ack, at(1_400)), Effect::Advertise(_)));
        assert!(d.beacon_air.peer_challenges[&gram].acked);
    }
    #[test]
    fn early_transport_active_before_paired_reaches_streaming() {
        let pods = addr(9);
        let pods_sink = "bluez_output.09_02_03_04_05_06.1";
        let mut d = Daemon::new("mbp");
        d.set_local_address(Some(addr(1)));
        d.step(Input::Transport { accessory: pods, active: true }, at(0));
        d.step(Input::Paired { address: pods, name: "AirPods Max 2".into() }, at(10));
        assert!(d.transport_active());
        d.step(Input::Bluez(true), at(20));
        d.step(Input::ControlSocket { up: true, generation: d.connection.generation }, at(30));
        d.obs(Observation::Ready, at(40));
        d.own(true, at(50));
        let out = Output {
            state: SinkState::Running,
            ..sink(pods_sink, Some(pods), Some("a2dp-sink-sbc_xq"))
        };
        d.step(
            Input::Audio(graph(pods_sink, vec![out], vec![stream(1, pods_sink, "Spotify", "")])),
            at(70),
        );
        d.step(
            Input::Player { service: "org.mpris.MediaPlayer2.spotify".into(), playing: Some(true) },
            at(80),
        );
        let p = d.lifecycle.progress();
        assert_eq!((p.state, p.waiting_for), (crate::pods::lifecycle::State::Streaming, ""));
    }
    #[test]
    fn activity_hands_over_seated_fleet_peer_while_iphone_plays_but_blocks_unseated_direct_open() {
        let (xps, iphone, pods) = (addr(1), addr(7), addr(9));
        let keys = FleetKeys { id: [3; 16], key: [0x11; 32] };
        let (t0, t1) = (clock(), Clock::new(1_100, 1_700_000_000_100));
        let mut d = make_daemon("gram", 2, Some((3, 0x11)), Some(pods));
        d.ad(
            roster_ad(
                xps,
                [8; 16],
                1,
                t0.unix,
                pods,
                vec![iphone, xps],
                Some(iphone),
                RosterFlag::Plain,
                &keys,
            ),
            t0,
        );
        let r = d.step(Input::Command(Command::Activity), t1);
        assert_eq!(
            (r.reply.as_deref(), d.routing.phase, d.routing.peer),
            (Some("accepted\n"), Phase::WaitingAdmission, Some(xps))
        );
        assert!(d.session.pending_join.is_background());
        let mut d2 = make_daemon("gram", 2, Some((3, 0x11)), Some(pods));
        d2.ad(beacon_ad(xps, [8; 16], 1, t0.unix, &keys), t0);
        d2.accessory.ownership = Evidence::fresh(false, t0.mono);
        d2.accessory.source =
            Evidence::fresh(SourceReport { local: false, kind: SourceKind::Media }, t0.mono);
        d2.accessory.remote_address = Evidence::fresh(iphone, t0.mono);
        let r2 = d2.step(Input::Command(Command::Activity), t1);
        assert_eq!((r2.reply.as_deref(), d2.routing.phase), (Some("ignored\n"), Phase::Idle));
        assert!(!d2.connection.stage().is_attempting());
    }
    #[test]
    fn transient_a2dp_sink_drop_resumes_owner_once_sink_returns_without_resuming_user_pause() {
        let pods = addr(9);
        let (spk, pods_sink) = ("alsa_output.speakers", "bluez_output.09_02_03_04_05_06.1");
        let spk_o = || sink(spk, None, None);
        let pods_o = |state| Output { state, ..sink(pods_sink, Some(pods), Some("a2dp-sink")) };
        let setup_playing = || {
            let (mut d, _) = ready_max2("");
            d.step(
                Input::Players(vec![PlayerSeen { service: BRAVE.into(), playing: false }]),
                at(150),
            );
            d.step(brave(true), at(200));
            d.step(
                Input::Audio(graph(
                    pods_sink,
                    vec![spk_o(), pods_o(SinkState::Running)],
                    vec![stream(1, pods_sink, "Brave", "brave")],
                )),
                at(250),
            );
            assert!(d.output.wants_output() && d.output.routed && d.audio.local_playing);
            d
        };
        let mut d = setup_playing();
        assert!(!has!(
            d.step(Input::Audio(graph(spk, vec![spk_o()], vec![])), at(1_000)).effects,
            Effect::ResumePlayers(_)
        ));
        assert!(
            !has!(d.step(brave(false), at(1_040)).effects, Effect::ResumePlayers(_))
                && d.output.wants_output()
        );
        let back = d
            .step(
                Input::Audio(graph(spk, vec![spk_o(), pods_o(SinkState::Idle)], vec![])),
                at(1_200),
            )
            .effects;
        assert!(
            has!(back, Effect::SetDefaultSink { name } if name == pods_sink)
                && !has!(back, Effect::ResumePlayers(_))
        );
        let routed = d
            .step(
                Input::Audio(graph(pods_sink, vec![spk_o(), pods_o(SinkState::Idle)], vec![])),
                at(1_230),
            )
            .effects;
        assert!(resumed(&activate_transport(&mut d, &routed, at(1_260))));
        let mut d2 = setup_playing();
        d2.step(brave(false), at(1_000));
        d2.step(Input::Audio(graph(spk, vec![spk_o()], vec![])), at(1_010));
        let routed2 = d2
            .step(
                Input::Audio(graph(pods_sink, vec![spk_o(), pods_o(SinkState::Idle)], vec![])),
                at(1_200),
            )
            .effects;
        assert!(resumed(&activate_transport(&mut d2, &routed2, at(1_230))));
        let mut d3 = setup_playing();
        assert!(!has!(d3.step(brave(false), at(1_000)).effects, Effect::ResumePlayers(_)));
        assert!(!has!(
            d3.step(
                Input::Audio(graph(pods_sink, vec![spk_o(), pods_o(SinkState::Idle)], vec![])),
                at(1_200)
            )
            .effects,
            Effect::ResumePlayers(_)
        ));
        assert!(!has!(d3.tick(at(2_500)), Effect::ResumePlayers(_)));
    }
    #[test]
    fn setup_ownership_bounce_and_stale_pod_peers_do_not_cancel_takeover() {
        let (local, xps, pods) = (addr(1), addr(2), addr(9));
        let sinks = vec![sink("speakers", None, None), sink("pods", Some(pods), Some("a2dp-sink"))];
        let mut d = cold_player();
        assert!(paused(&d.step(brave(true), at(0)).effects));
        d.step(brave(false), at(50));
        assert!(claims_ownership(&finish_setup(&mut d, at(1_000))));
        d.own(false, at(1_001));
        seat_peers(&mut d, vec![xps, local], Some(xps), at(1_044));
        d.own(true, at(1_056));
        seat_peers(&mut d, vec![xps, local], Some(xps), at(1_141));
        assert!(d.owns_airpods() && d.output.wants_output());
        let routed = d.step(Input::Audio(graph("pods", sinks.clone(), vec![])), at(1_200)).effects;
        assert!(resumed(&activate_transport(&mut d, &routed, at(1_220))));
        let mut d2 = cold_player();
        assert!(paused(&d2.step(brave(true), at(0)).effects));
        d2.step(brave(false), at(50));
        assert!(claims_ownership(&finish_setup(&mut d2, at(1_000))));
        d2.own(false, at(1_001));
        d2.own(true, at(1_056));
        let bounce = d2.own(false, at(1_141));
        assert!(claims_ownership(&bounce) && d2.output.wants_output());
        assert!(!claims_ownership(&d2.own(false, at(1_160))) && d2.output.wants_output());
        d2.own(true, at(1_200));
        let routed2 = d2.step(Input::Audio(graph("pods", sinks, vec![])), at(1_250)).effects;
        assert!(resumed(&activate_transport(&mut d2, &routed2, at(1_255))));
        d2.step(brave(true), at(1_260));
        let real_takeover = d2.own(false, at(1_400));
        assert!(!claims_ownership(&real_takeover) && !d2.output.wants_output());
    }
    #[test]
    fn repeated_fleet_intent_heartbeats_and_idle_connected_peer_do_not_repause_owner() {
        let (local, xps, pods) = (addr(1), addr(2), addr(9));
        let keys = FleetKeys { id: [3; 16], key: [0x11; 32] };
        let mut mbp = make_daemon("mbp", 1, Some((3, 0x11)), Some(pods));
        mbp.accessory.model = Model::AirPodsPro;
        mbp.step(Input::Players(vec![PlayerSeen { service: BRAVE.into(), playing: false }]), at(0));
        mbp.step(brave(true), at(50));
        mbp.step(brave(false), at(70));
        finish_setup(&mut mbp, at(100));
        let t0 = at(150);
        mbp.ad(beacon_ad(xps, [7; 16], 1, t0.unix, &keys), t0);
        seat_peers(&mut mbp, vec![xps, local], Some(local), at(200));
        mbp.own(true, at(200));
        let sinks = vec![sink("pods", Some(pods), Some("a2dp-sink"))];
        let routed = mbp.step(Input::Audio(graph("pods", sinks, vec![])), at(220)).effects;
        assert!(resumed(&activate_transport(&mut mbp, &routed, at(230))));
        mbp.step(brave(true), at(240));
        assert!(mbp.owns_airpods() && mbp.output.wants_output() && mbp.audio.local_playing);
        let t1 = at(500);
        let first = mbp.ad(
            roster_ad(
                xps,
                [7; 16],
                2,
                t1.unix,
                pods,
                vec![xps, local],
                Some(local),
                RosterFlag::Intent,
                &keys,
            ),
            t1,
        );
        assert!(paused(&first) && !mbp.output.wants_output());
        mbp.step(brave(false), at(520));
        mbp.step(brave(true), at(2_000));
        assert!(mbp.output.wants_output() && mbp.audio.local_playing);
        let t2 = at(3_000);
        let repeat = mbp.ad(
            roster_ad(
                xps,
                [7; 16],
                3,
                t2.unix,
                pods,
                vec![xps, local],
                Some(local),
                RosterFlag::Intent,
                &keys,
            ),
            t2,
        );
        assert!(!paused(&repeat) && mbp.output.wants_output());
        let mut idle_peer = make_daemon("xps", 2, Some((3, 0x11)), Some(pods));
        connect_ready(&mut idle_peer, Model::AirPodsMax2, at(0));
        idle_peer.claim_seat(at(100), true);
        idle_peer.own(false, at(200));
        assert!(idle_peer.ready() && idle_peer.output.wants_output() && !idle_peer.owns_airpods());
        assert!(!idle_peer.roster_intent(at(300)));
    }
    #[test]
    fn owning_host_defers_pod_state_for_proofs_within_180_byte_budget() {
        use crate::pods::setup::{Bud, Place};
        let (xps, gram, mbp, pods) = (addr(1), addr(2), addr(3), addr(9));
        let admin = AdminKeypair::from_secret([77; 32]);
        let fleet = fleet_with_epoch(
            4,
            9,
            1,
            1_000,
            &admin,
            vec![],
            &[(xps, "xps"), (gram, "gram"), (mbp, "mbp")],
        );
        let keys = fleet.keys();
        let mut d = Daemon::new("xps");
        d.set_local_address(Some(xps));
        d.device_key = dev_key_for(xps);
        d.restore_fleet(fleet);
        d.confirm_roster(at(0).mono);
        d.select_accessory(Some(pods));
        connect_ready(&mut d, Model::AirPodsPro, at(100));
        d.obs(Observation::BudBattery { bud: Bud::Left, level: 80, charging: false }, at(120));
        d.obs(Observation::BudPlace { bud: Bud::Left, place: Some(Place::InEar) }, at(120));
        seat_peers(&mut d, vec![xps, gram], Some(xps), at(150));
        d.own(true, at(150));
        d.step(Input::Command(Command::Activity), at(160));
        let gram_ch = ChallengeSection { id: 1, nonce: [0x21; 16], confirmed_mask: 0 };
        let mbp_ch = ChallengeSection { id: 1, nonce: [0x31; 16], confirmed_mask: 0 };
        d.ad(
            FleetBeacon { challenge: Some(gram_ch), ..bare_beacon(gram, [2; 16], 1, at(200).unix) }
                .encode(&keys)
                .unwrap(),
            at(200),
        );
        let out = d.ad(
            FleetBeacon { challenge: Some(mbp_ch), ..bare_beacon(mbp, [3; 16], 1, at(210).unix) }
                .encode(&keys)
                .unwrap(),
            at(210),
        );
        let wire = advertised(&out);
        assert!(wire.len() <= crate::fleet::beacon::MAX_BEACON_BYTES);
        let dec = FleetBeacon::decode(wire, &keys, Some(gram), at(210).unix).unwrap();
        assert_eq!(dec.proofs.len(), 2);
        assert!(dec.roster.is_some() && dec.activity.is_some() && dec.pod_state.is_none());
        d.obs(Observation::BudBattery { bud: Bud::Left, level: 79, charging: false }, at(220));
        let ack_mask = 1u32;
        d.ad(
            FleetBeacon {
                challenge: Some(ChallengeSection { confirmed_mask: ack_mask, ..gram_ch }),
                ..bare_beacon(gram, [2; 16], 2, at(900).unix)
            }
            .encode(&keys)
            .unwrap(),
            at(900),
        );
        d.ad(
            FleetBeacon {
                challenge: Some(ChallengeSection { confirmed_mask: ack_mask, ..mbp_ch }),
                ..bare_beacon(mbp, [3; 16], 2, at(910).unix)
            }
            .encode(&keys)
            .unwrap(),
            at(910),
        );
        let after = d.tick(at(2_000));
        let wire2 = advertised(&after);
        assert!(wire2.len() <= crate::fleet::beacon::MAX_BEACON_BYTES);
        let dec2 = FleetBeacon::decode(wire2, &keys, Some(gram), at(2_000).unix).unwrap();
        assert!(dec2.proofs.is_empty() && dec2.pod_state.is_some() && dec2.roster.is_some());
    }
    #[test]
    fn mpris_play_waits_for_active_transport_and_falls_back_after_deadline() {
        let mut d = cold_player();
        assert!(paused(&d.step(brave(true), at(0)).effects));
        d.step(brave(false), at(50));
        finish_setup(&mut d, at(500));
        d.own(true, at(600));
        let sinks =
            vec![sink("speakers", None, None), sink("pods", Some(addr(9)), Some("a2dp-sink"))];
        let routed = d.step(Input::Audio(graph("pods", sinks, vec![])), at(700)).effects;
        assert!(!resumed(&routed));
        let id = find_fx!(routed, Effect::StartOutput { id, .. } => *id).expect("StartOutput");
        assert!(!resumed(&d.step(Input::OutputStarted { id, ok: true }, at(720)).effects));
        assert_eq!(d.lifecycle.progress().waiting_for, "transport_active");
        assert!(!resumed(&d.tick(at(2_719))));
        assert!(resumed(&d.tick(at(2_720))));
    }
    #[test]
    fn idle_transport_suspend_after_streaming_stays_output_running() {
        let mut d = cold_player();
        d.step(brave(true), at(0));
        finish_setup(&mut d, at(500));
        d.own(true, at(600));
        let mut pods_sink = sink("pods", Some(addr(9)), Some("a2dp-sink"));
        pods_sink.state = SinkState::Running;
        d.step(Input::Transport { accessory: addr(9), active: true }, at(650));
        d.step(
            Input::Audio(graph("pods", vec![sink("speakers", None, None), pods_sink], vec![])),
            at(700),
        );
        assert_eq!(d.lifecycle.progress().state, crate::pods::lifecycle::State::Streaming);

        // Video stops: PipeWire sink goes idle first, then suspends BlueZ A2DP transport 5s later.
        d.step(brave(false), at(2_000));
        let idle_sinks =
            vec![sink("speakers", None, None), sink("pods", Some(addr(9)), Some("a2dp-sink"))];
        d.step(Input::Audio(graph("pods", idle_sinks.clone(), vec![])), at(2_050));
        assert_eq!(d.lifecycle.progress().waiting_for, "output_running");

        d.step(Input::Transport { accessory: addr(9), active: false }, at(7_050));
        d.tick(at(7_100));
        assert_eq!(d.lifecycle.progress().waiting_for, "output_running");

        // A silent stream waking the already-routed sink before A2DP activates must not flip to transport_active.
        let mut wake_sink = sink("pods", Some(addr(9)), Some("a2dp-sink"));
        wake_sink.state = SinkState::Running;
        d.step(
            Input::Audio(graph("pods", vec![sink("speakers", None, None), wake_sink], vec![])),
            at(8_000),
        );
        assert_eq!(d.lifecycle.progress().waiting_for, "output_running");
    }
}
