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
    pub use super::{
        can_supersede_waiting, select_activity_fallback, ActivityTarget, ReopenHold,
        OUTSIDE_PLAYING_HOLD_MS,
    };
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
        if self.owner == OwnerHold::Pending {
            self.owner = OwnerHold::Grace(now + REOPEN_HOLD_MS);
        }
        if matches!(self.owner, OwnerHold::Grace(u) if now >= u) {
            self.owner = OwnerHold::Idle;
        }
        self.owner != OwnerHold::Idle
    }
    pub fn is_block_input_forever(&self) -> bool {
        self.displaced == Displacement::BlockInputForever
    }
    pub fn outside_playing_blocks_input(&self, now: MonoMs) -> bool {
        matches!(self.displaced, Displacement::BlockInputForever)
            || matches!(self.displaced, Displacement::BlockInputUntil(u) if now.0 < u.0)
    }
    pub fn passive_blocked(&mut self, now: MonoMs) -> bool {
        self.is_displaced() || self.slot_held(now) || self.owner_blocked(now)
    }
}
#[derive(Default)]
pub(crate) struct PendingEffects {
    pub queued: Vec<Effect>,
    pub control_out: Vec<Vec<u8>>,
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
        self.at.map_or(&[], |_| &self.order)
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
        let next = self
            .water
            .get(&source)
            .filter(|&&(s, _)| s == session)
            .map_or(seq, |&(_, q)| q.max(seq));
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ActivityTarget {
    None,
    One(Address),
    Several,
}
pub fn can_supersede_waiting(
    phase: Phase,
    pending_admission: bool,
    ready: bool,
    waiting_peer: Option<Address>,
    candidate: Address,
    preferred_owner: Option<Address>,
) -> bool {
    phase == Phase::WaitingConnection
        && !pending_admission
        && !ready
        && waiting_peer != Some(candidate)
        && preferred_owner == Some(candidate)
}
pub fn select_activity_fallback(
    peers: impl IntoIterator<Item = (Address, Option<bool>)>,
    local_avail: bool,
) -> ActivityTarget {
    let (mut seated, mut unknown, mut unknown_count) = (None, None, 0usize);
    for (addr, peer_seated) in peers {
        match peer_seated {
            Some(true) => {
                ret!(seated.is_some(), ActivityTarget::Several);
                seated = Some(addr);
            }
            None if local_avail => {
                unknown = Some(addr);
                unknown_count += 1;
            }
            _ => {}
        }
    }
    seated
        .or_else(|| (unknown_count == 1).then_some(unknown).flatten())
        .map_or(ActivityTarget::None, ActivityTarget::One)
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
    pub(crate) fn peer_label(&self, peer: Address) -> &str {
        self.membership.fleet().and_then(|f| f.member(peer)).map_or("peer", |m| m.label.as_str())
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
        let prev = std::mem::take(&mut self.beacon_air.control);
        let had = std::mem::take(&mut self.beacon_air.setup_on_air);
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
            Default::default();
        self.peers.invalidate();
        self.pod_state.scope(None);
        self.session.handoff = session::HandoffGuard::None;
        (self.beacon_air.last_snapshot, self.beacon_air.last_sent, self.beacon_air.setup_aired) =
            Default::default();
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
        self.effects.control_out.push(bytes);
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
        let old = self.membership.fleet().map(|f| {
            (
                f.envelope_hash(),
                f.key.clone(),
                f.members.iter().map(|m| m.address).collect::<Vec<_>>(),
            )
        });
        let addrs: Vec<_> = fleet.members.iter().map(|m| m.address).collect();
        let changed =
            old.as_ref().is_none_or(|(h, k, _)| *h != fleet.envelope_hash() || *k != fleet.key);
        let clear_admin = self.membership.apply(fleet, admin)?;
        self.membership.identify_local(self.local_address, self.device_key.public());
        if changed {
            if old.is_some() {
                self.retire_fleet_traffic(false);
            }
            self.beacon_air.peer_challenges.clear();
            (self.beacon_air.last_snapshot, self.beacon_air.last_sent) = (None, None);
            self.roster_sync_sent.clear();
        }
        if clear_admin {
            self.schedule_cleanup(KeyringCleanup::AdminKey);
        }
        if let Some((_, _, old_addrs)) = old {
            for a in old_addrs {
                if Some(a) != self.local_address && !addrs.contains(&a) {
                    self.forget_removed_peer(a);
                }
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
    fn fleet_write_ready(&self) -> bool {
        !self.membership.is_unavailable() && self.pending_write.is_none()
    }
    fn roster_channel(&self, peer: Address) -> Option<RosterChannel<'_>> {
        ret!(!self.fleet_write_ready(), None);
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
        ret!(!self.fleet_write_ready() || self.enrollment.phase().active(), false);
        let (Some(local), Some(current)) =
            (self.local_address.filter(|&l| l != from), self.membership.fleet())
        else {
            return false;
        };
        let Ok(opened) = open_envelope(raw.as_bytes(), &self.device_key) else { return false };
        let local_pk = self.device_key.public();
        let mems = &opened.body.members;
        ret!(!mems.iter().any(|m| m.x25519_pk == local_pk && m.address == local), false);
        let Some(sender_pk) = mems.iter().find(|m| m.address == from).map(|m| m.x25519_pk) else {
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
        let setting = match command {
            Command::Noise(mode) if ok(m.allows(mode)) => Some(setup::noise_mode(mode)),
            Command::Adaptive(v) if ok(m.supports_adaptive()) => Some(setup::adaptive_level(v)),
            Command::Conversation(v) if ok(m.supports_conversation_awareness()) => {
                Some(setup::conversation(v))
            }
            Command::OneBud(v) if ok(m.supports_one_bud_anc()) => Some(setup::one_bud(v)),
            Command::Noise(_)
            | Command::Adaptive(_)
            | Command::Conversation(_)
            | Command::OneBud(_)
            | Command::Unknown => return None,
            Command::Ear(b) => {
                self.config.prefs.ear = b;
                return None;
            }
            Command::PanelOpen | Command::PanelClosed => {
                self.panel_open_until =
                    matches!(command, Command::PanelOpen).then_some(now.mono + PANEL_OPEN_TTL_MS);
                return None;
            }
            Command::Status => return reply_line(self.status_line(now)),
            _ => None,
        };
        if let Some(bytes) = setting {
            self.queue_setting(bytes);
            return None;
        }
        let msg = match command {
            Command::FleetReset => "error: fleet reset requires the keyring worker",
            Command::Activity => self.activity(None, now),
            Command::ActivityAt(at) => self.activity(Some(at), now),
            Command::DeskIdle { idle, at } => match session::recent_input(at, now) {
                Some(t) => {
                    if self.session.desk.observe(idle, t) && !idle {
                        self.promote_idle_remote_play(now);
                    }
                    "ok"
                }
                None => "ignored",
            },
            Command::Connect => self.connect(now),
            Command::AudioReset => self.reset_audio_output(),
            Command::ReconnectPeer => self.reconnect_peer(now),
            Command::HandoffRelease => self.release(now),
            Command::Fleet(Ok(cmd)) => self.fleet(cmd, now),
            Command::Fleet(Err(())) => "error: invalid fleet JSON",
            Command::ScanPause | Command::ScanResume => "error: discovery control is not available",
            Command::Disconnect => {
                self.effects.drop_link = true;
                self.interrupt(InterruptReason::Disconnect, now);
                "ok"
            }
            Command::Forget => match self.config.accessory {
                Some(accessory) => {
                    self.effects.queued.push(Effect::RemoveDevice { accessory });
                    self.unpaired(accessory, now);
                    "ok"
                }
                None => "error: no accessory",
            },
            Command::Select(a) if self.config.accessory == Some(a) => "ok",
            Command::Select(a)
                if self.tracked.contains_key(&a)
                    || self.membership.accessory_keys.contains_key(&a) =>
            {
                self.activate_accessory(a, now);
                "ok"
            }
            Command::Select(_) => "error: unknown accessory",
            _ => unreachable!(),
        };
        reply_line(msg)
    }
    pub(crate) fn pod_pair_other(&self) -> Option<Address> {
        let local = self.local_address?;
        let from = |peers: &[Address]| {
            (peers.len() == 2 && peers.contains(&local))
                .then(|| peers.iter().copied().find(|p| *p != local))
                .flatten()
        };
        from(self.pod_peers()).or_else(|| self.direct_audio_peers().and_then(|(p, _)| from(&p)))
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
        ret!(!self.fleet_write_ready() || !fresh_within(sent, now.unix, 5_000, 30_000, true), None);
        let secret = self.membership.legacy_v1().filter(|l| l.has_member(from))?.upgrade_secret();
        verify_upgrade_hello_mac(&secret, id, from, self.local_address?, name, sent, mac)
            .then_some(secret)
    }
    pub(crate) fn accepts_unsolicited_invite(&self, now: MonoMs) -> bool {
        self.fleet_write_ready()
            && !self.membership.needs_revalidation()
            && (self.membership.fleet().is_none() || self.panel_open(now))
    }
    pub(crate) fn accepts_join_request(&self, now: MonoMs) -> bool {
        self.fleet_write_ready()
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
    pub(crate) fn direct_audio_peers(&self) -> Option<(Vec<Address>, MonoMs)> {
        let (local, acc) = (self.local_address?, self.config.accessory?);
        let src = self.accessory.source.as_fresh()?;
        let own = self.accessory.ownership.as_fresh();
        let active = !src.local
            && (src.kind.is_playing()
                || (own != Some(&true)
                    && (own == Some(&false) || self.accessory.ble_connected_elsewhere())));
        let (remote, at) =
            (*self.accessory.remote_address.as_fresh()?, self.accessory.source.at()?);
        (self.link_up() && active && remote != local && remote != acc)
            .then(|| (vec![remote, local], at))
    }
    fn build_roster_section(&mut self, reporter: Address, now: Clock) -> Option<RosterSection> {
        let accessory = self.config.accessory?;
        let peers = if !self.ready() {
            Vec::new()
        } else if self.pod_peers_known() {
            self.pod_broadcast(now)
        } else if let Some((peers, _)) = self.direct_audio_peers() {
            peers
        } else if self.selected.pod_peers.ever_seen {
            Vec::new()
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
        let roster = active.then(|| self.build_roster_section(reporter, now)).flatten();
        let activity = active
            .then(|| self.preferred_connector())
            .flatten()
            .map(|r| ActivitySection { accessory: r.accessory, owner: r.owner, at: r.at });
        let mut pod_state = (active
            && !self.membership.is_unavailable()
            && self.ready()
            && self.roster_audio(now).0 == Some(reporter))
        .then(|| {
            let state = pod_state::State::capture(&self.accessory, now);
            (state != pod_state::State::default())
                .then_some(PodStateSection { accessory: self.config.accessory?, state })
        })
        .flatten();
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
        let prev = ba.last_snapshot.as_ref();
        let core_chg = prev.is_none_or(|p| p.core != core);
        let pod_chg = !pod_deferred
            && prev.map_or(pod_mark.is_some(), |p| {
                p.pod_state.map(|x| x.0) != pod_mark.map(|x| x.0)
                    || p.pod_state.zip(pod_mark).is_some_and(|(a, b)| !a.1.same_values(&b.1))
            });
        let new_proof =
            unacked_ids.iter().any(|id| prev.is_none_or(|p| !p.unacked_proofs.contains(id)));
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
    fn update_setup(
        &mut self,
        want: bool,
        enrolled: bool,
        active: bool,
        now: Clock,
        slot: u8,
        effects: &mut Vec<Effect>,
    ) -> Option<bool> {
        let frame = if want {
            Some(self.due_setup_frame(now, enrolled, active)?)
        } else if active {
            self.beacon_air.setup_aired = None;
            None
        } else {
            return None;
        };
        let on = frame.is_some();
        effects.push(match (slot, frame) {
            (0, Some(f)) => Effect::Advertise(f),
            (1, Some(f)) => Effect::AdvertiseControl(f),
            (_, Some(f)) => Effect::AdvertiseSetup(f),
            (0, None) => Effect::ReleaseAir,
            (1, None) => Effect::ReleaseControl,
            (_, None) => Effect::ReleaseSetup,
        });
        Some(on)
    }
    pub(crate) fn collect_air(&mut self, now: Clock, effects: &mut Vec<Effect>) {
        let since = |at: Option<MonoMs>, ms| at.is_none_or(|t| now.mono.saturating_since(t) >= ms);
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
                    if self.update_setup(can_setup, false, false, now, 0, effects).is_some() {
                        self.beacon_air.primary = PrimaryAir::Setup;
                    } else {
                        effects.push(Effect::ReleaseAir);
                    }
                }
                Duty::Hold if !self.outbound.has_control_work() => {
                    let act = self.beacon_air.primary == PrimaryAir::Setup;
                    if let Some(on) = self.update_setup(can_setup, false, act, now, 0, effects) {
                        self.beacon_air.primary =
                            if on { PrimaryAir::Setup } else { PrimaryAir::Off };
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
                if let Some(on) = self.update_setup(
                    want_setup,
                    true,
                    self.beacon_air.setup_on_air,
                    now,
                    2,
                    effects,
                ) {
                    self.beacon_air.setup_on_air = on;
                }
            } else {
                if std::mem::take(&mut self.beacon_air.setup_on_air) {
                    effects.push(Effect::ReleaseSetup);
                }
                if !self.outbound.has_control_work()
                    && self.beacon_air.control != ControlAir::Control
                {
                    let act = self.beacon_air.control == ControlAir::Setup;
                    if let Some(on) = self.update_setup(want_setup, true, act, now, 1, effects) {
                        self.beacon_air.control =
                            if on { ControlAir::Setup } else { ControlAir::Off };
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
                    && since(self.beacon_air.last_sent, 2_000)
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
        } else if want_setup && since(self.beacon_air.setup_aired, SETUP_REFRESH_MS) {
            if self.update_setup(true, true, false, now, 0, effects).is_some() {
                self.beacon_air.primary = PrimaryAir::Interrupted;
            }
        } else {
            let force = self.beacon_air.primary == PrimaryAir::Off
                || (self.beacon_air.primary == PrimaryAir::Interrupted
                    && since(self.beacon_air.setup_aired, 500));
            self.publish_beacon(now, force, effects);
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
        if let Some(my_idx) = local_idx {
            if let Some(ch) = b.challenge {
                let acked =
                    (ch.confirmed_mask & 1u32.checked_shl(u32::from(my_idx)).unwrap_or(0)) != 0;
                if let Some(pc) = self
                    .beacon_air
                    .peer_challenges
                    .get_mut(&b.reporter)
                    .filter(|pc| pc.challenge_id == ch.id && pc.nonce == ch.nonce)
                {
                    (pc.seen_at, pc.acked) = (now.mono, pc.acked | acked);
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
            for e in b.proofs.iter().filter(|e| e.target_idx == my_idx) {
                let Some(nonce) = self
                    .membership
                    .find_broadcast_challenge(e.challenge_id, now.mono)
                    .map(|c| c.nonce)
                else {
                    continue;
                };
                if self.roster_channel(b.reporter).is_some_and(|rc| rc.verify_proof(&nonce, &e.tag))
                {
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
                if can_supersede_waiting(
                    self.routing.phase,
                    self.route_air.pending_admission.is_some(),
                    self.ready(),
                    self.routing.peer,
                    rep,
                    self.preferred_connector().map(|r| r.owner),
                ) && rem.contains(&rep)
                {
                    self.routing.peer = Some(rep);
                    let tx = self.routing.tx;
                    let _ = self.routing.complete(tx, false, now.unix);
                }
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
            let tses = self.discovery.hosts().iter().find_map(|h| {
                (h.address == target && h.authenticated).then_some(h.session).flatten()
            })?;
            let frame = self.seal_route(
                (kind, Answer::Ok, retain),
                (source, target, accessory),
                (tses, tx.to_be_bytes(), now.unix),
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
        if list.as_slice() == [local] && !self.selected.pod_peers.pair_seen {
            let still = |p: Address| {
                self.config
                    .accessory
                    .and_then(|a| self.peers.fresh_from(now, a, p))
                    .is_none_or(|r| r.peers.contains(&p))
            };
            let from_src = self.accessory.source.known().is_none_or(|s| !s.local)
                && self.accessory.ownership.known() != Some(&true);
            let from_route = matches!(
                self.routing.phase,
                Phase::Connecting | Phase::WaitingCompletion | Phase::Success
            ) && self
                .selected
                .acl_up_at
                .is_none_or(|at| now.unix.0.saturating_sub(at.0) <= SOLO_RETAIN_GRACE_MS);
            let comp = (from_src)
                .then(|| self.accessory.remote_address.as_fresh().copied())
                .flatten()
                .filter(|&r| r != local && self.is_fleet_peer(r) && still(r))
                .or_else(|| {
                    from_route
                        .then_some(self.routing.retain)
                        .flatten()
                        .filter(|&k| k != local && self.routing.peer != Some(k) && still(k))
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
                None => self.effects.control_out.extend(setup::introduction(
                    local,
                    peer,
                    &self.local_name,
                    playing,
                )),
                Some(sent) if sent != Some(playing) => self
                    .effects
                    .control_out
                    .push(setup::media_information(local, peer, &self.local_name, playing)),
                Some(_) => continue,
            }
            self.selected.introduced_peers.1.insert(peer, Some(playing));
        }
    }
    fn seal_route(
        &mut self,
        (kind, result, retain): (RouteKind, Answer, Option<Address>),
        (source, target, accessory): (Address, Address, Address),
        (target_session, transaction, sent): ([u8; 16], [u8; 8], UnixMs),
    ) -> Option<Vec<u8>> {
        let (fleet, keys) = (self.active_fleet()?.id, self.fleet_keys()?);
        let source_session = self.routing_session(Some(fleet));
        self.route_air.seq = self.route_air.seq.checked_add(1)?;
        ret!(source_session == [0; 16] || sent.0 == 0, None);
        route_air::advertise(
            &RouteMessage {
                kind,
                result,
                source,
                target,
                source_session,
                target_session,
                sequence: self.route_air.seq,
                transaction,
                sent,
                accessory,
                retain,
            },
            &keys,
        )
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
                if other == Answer::Unavailable
                    && (self.output.wants_output() || self.session.pending_join.is_background())
                {
                    let next_seated = match self.activity_target(now) {
                        ActivityTarget::One(p)
                            if p != msg.source
                                && self
                                    .fresh_active_roster(now)
                                    .is_some_and(|r| r.peers.contains(&p)) =>
                        {
                            Some(p)
                        }
                        _ => None,
                    };
                    if let Some(peer) = next_seated {
                        if self.start_route(peer) {
                            return;
                        }
                    }
                    if self.output.wants_output() {
                        self.session.pending_join.clear_background();
                        self.begin_direct_open(now);
                    } else {
                        let allow_outside = self.accessory.ble_streaming()
                            && self.fresh_active_roster(now).is_none_or(|r| {
                                !r.peers.iter().any(|&p| p != msg.source && self.is_fleet_peer(p))
                            });
                        self.open_background_connection_with(now, allow_outside);
                    }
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
        let ho = match msg.kind {
            RouteKind::Request
                if seated.len() >= 2
                    && seated.contains(&msg.target)
                    && !seated.contains(&msg.source)
                    && other_owns =>
            {
                Some((msg.target, msg.source))
            }
            RouteKind::Admission
                if matches!(msg.result, Answer::Ok | Answer::VerifyConnection)
                    && keeps(msg.source)
                    && !seated.contains(&msg.target) =>
            {
                Some((msg.source, msg.target))
            }
            RouteKind::Connection if keeps(msg.target) && !seated.contains(&msg.source) => {
                Some((msg.target, msg.source))
            }
            RouteKind::Admission | RouteKind::Complete => {
                self.route_air.observed_handover.take_if(|h| h.tx == tx);
                None
            }
            _ => None,
        };
        if let Some((outgoing, incoming)) = ho {
            self.route_air.observed_handover = Some(ObservedHandover {
                outgoing,
                incoming,
                tx,
                until: now.mono + OBSERVED_HANDOVER_MS,
            });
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
        if let Holder::Remote { address, playing } = self.resolved(now).holder {
            if playing || seated.len() == 2 {
                let peer = address.or_else(|| self.pod_pair_other()).or_else(|| {
                    (seated.len() == 2)
                        .then(|| seated.iter().copied().find(|&p| Some(p) != self.local_address))
                        .flatten()
                });
                return peer.filter(|&p| {
                    (self.pod_peers().contains(&p)
                        || seated.contains(&p)
                        || self.direct_audio_peers().is_some_and(|(l, _)| l.contains(&p)))
                        && Some(p) != self.local_address
                        && p != requester
                });
            }
        }
        ret!(seated.len() == 1, Some(seated[0]));
        self.local_address.filter(|l| seated.len() == 2 && seated.contains(l))
    }
    fn hear_request(&mut self, msg: RouteMessage, now: Clock) {
        if let Some(&(ses, seq)) = self.route_air.water.get(&msg.source) {
            if ses == msg.source_session && msg.sequence <= seq {
                if !self.replay_saved_route(&msg, now)
                    && !self.routing_busy()
                    && self.route_air.pending_admission.is_none()
                    && msg.sequence == seq
                    && (!self.ready() || self.config.accessory != Some(msg.accessory))
                {
                    self.reply_route(&msg, RouteKind::Admission, Answer::Unavailable, None, now);
                }
                return;
            }
        }
        let superseded_waiting = self.config.accessory == Some(msg.accessory)
            && can_supersede_waiting(
                self.routing.phase,
                self.route_air.pending_admission.is_some(),
                self.ready(),
                self.routing.peer,
                msg.source,
                self.preferred_connector().map(|r| r.owner),
            );
        let (mut answer, mut retain, already_vacated) = if superseded_waiting {
            let keep =
                self.routing.retain.filter(|&r| r != msg.source && Some(r) != self.local_address);
            self.abort_routing();
            if let Some(stay) = keep {
                (Answer::Ok, Some(stay), true)
            } else {
                (Answer::Unavailable, None, false)
            }
        } else if self.routing_busy() {
            (Answer::Busy, None, false)
        } else if !self.ready() || self.config.accessory != Some(msg.accessory) {
            (Answer::Unavailable, None, false)
        } else if let Some(keep) = self.admission_retain(msg.source, now) {
            (Answer::Ok, Some(keep), false)
        } else {
            (Answer::RosterChanged, None, false)
        };
        if let Some(stay) = retain {
            let tx = u64::from_be_bytes(msg.transaction);
            if !self.routing.accept_request(msg.source, tx) || !self.routing.grant(tx, retain) {
                (answer, retain) = (Answer::Busy, None);
            } else if !already_vacated {
                let prereq = if Some(stay) != self.local_address {
                    self.step_back(now);
                    self.effects.drop_link = true;
                    Some((8_000, AdmissionPrereq::DropLink(self.connection.generation)))
                } else if self.pod_peers().len() == 2 && !self.pod_peers().contains(&msg.source) {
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
        if self.reply_route(&msg, RouteKind::Admission, answer, retain, now)
            && answer != Answer::Busy
        {
            self.route_air.record_water(msg.source, msg.source_session, msg.sequence);
        }
    }
    pub(crate) fn finish_admission(&mut self, result: Answer, now: Clock) {
        let Some(pending) = self.route_air.pending_admission.take() else { return };
        let req = pending.request;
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
        let Some(pkt) = self.seal_route(
            (kind, res, retain),
            (inc.target, inc.source, inc.accessory),
            (inc.source_session, inc.transaction, now.unix),
        ) else {
            return false;
        };
        if res != Answer::Busy {
            self.route_air.reply =
                Some((inc.source, inc.source_session, inc.sequence, (now.unix, pkt.clone())));
        }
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
    fn check_admin_cooldown(&self, now: Clock) -> Result<(), &'static str> {
        ret!(
            self.admin_fail_until.is_some_and(|u| now.mono < u),
            Err("wait a moment before trying the fleet passphrase again")
        );
        Ok(())
    }
    pub(crate) fn admin_unlock_target(
        &self,
        now: Clock,
    ) -> Result<(FleetId, [u8; 32], AdminKeybox), &'static str> {
        self.check_admin_cooldown(now)?;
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
        if self.enrollment.phase() == EnrollPhase::AwaitingAdmin
            && Code::from_os()
                .ok()
                .and_then(|c| self.enrollment.approve_join_after_admin(c))
                .is_some()
        {
            self.send_offer();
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
        self.check_admin_cooldown(now)?;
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
        let any_bud = |a: &Accessory, f: fn(&Placement) -> bool| {
            [&a.left_placement, &a.right_placement].into_iter().any(|p| p.known().is_some_and(f))
        };
        if !open {
            self.selected.case_opened_at = None;
        } else if self.accessory.lid.known() != Some(&LidState::Open)
            && !any_bud(&self.accessory, |p| p.in_ear == Some(true) || p.in_case == Some(false))
        {
            self.selected.case_opened_at = Some(now);
        }
        self.accessory.lid =
            Evidence::fresh(if open { LidState::Open } else { LidState::Closed }, now);
        self.enforce_connection_admission(now);
        if !open
            && self.hold.is_displaced()
            && self.accessory.wearing() != Some(true)
            && !any_bud(&self.accessory, |p| p.in_ear == Some(true))
        {
            self.hold.clear_displacement();
        }
    }
    pub(crate) fn hear_proximity(&mut self, address: Address, payload: &[u8], now: Clock) {
        let Some(selected) = self.config.accessory else {
            if self.nearby_pods.hear(address, payload, now.mono) {
                self.refresh_nearby_accessory(now.mono);
            }
            return;
        };
        let owner = (selected == address)
            .then_some(address)
            .or_else(|| self.membership.accessory_for_advertiser(address, air::resolves))
            .or_else(|| self.tracked.contains_key(&address).then_some(address));
        let keys = owner.and_then(|o| self.membership.accessory_keys.get(&o).cloned());
        let irk_match = keys.as_ref().is_some_and(|k| air::resolves(&k.irk, address));
        if air::pairing_model(payload).is_some() {
            match owner.filter(|&a| {
                (a == selected && self.bluetooth_bonded != Some(false))
                    || self.tracked.contains_key(&a)
            }) {
                Some(a) if a == selected && irk_match => {
                    self.accessory.pairing_at = Some(now.mono);
                    self.enforce_connection_admission(now.mono);
                }
                Some(a) if a != selected && (keys.is_none() || irk_match) => {
                    self.tracked.entry(a).or_default().pairing_at = Some(now.mono);
                }
                Some(_) => {}
                None => self.effects.queued.push(Effect::PauseForPairing),
            }
            return;
        }
        let (Some(sight), Some(owner)) = (air::parse(payload), owner) else { return };
        if owner != selected {
            let was_worn = self.tracked.get(&owner).is_some_and(|r| r.wearing() == Some(true));
            let report = self.tracked.entry(owner).or_default();
            ret!(apply_proximity_frame(report, &sight, keys.as_ref(), irk_match, false, now.mono)
                .is_none());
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
            return;
        }
        ret!(!irk_match && selected != address);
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
            let (has_keys, tracked) = (
                self.membership.accessory_keys.contains_key(&candidate),
                self.tracked.get(&candidate),
            );
            let allowed = match reason {
                Promotion::NewlyPaired => !has_keys && tracked.is_some_and(|r| r.bluez_connected),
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
            self.queue_control(vec![0x04, 0, 0x04, 0, 0x58, 0, 0, 0, 2, 0, 3, 1]);
        }
    }
    pub(crate) fn hear_microphone(&mut self, packet: &[u8], now: MonoMs) -> bool {
        let Some(res) = mic::audio_units(packet) else { return false };
        ret!(!self.microphone.capturing(), true);
        let Ok(units) = res else {
            self.microphone.malformed = self.microphone.malformed.saturating_add(1);
            return true;
        };
        self.microphone.note_frames(units.len() as u32, now);
        for unit in units {
            let Some(mut pcm) =
                self.mic_capture.as_mut().and_then(|d| d.as_mut()).and_then(|d| d.decode(unit))
            else {
                self.mic_path.decode_errors.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            if self.mic_path.format_ok.load(Ordering::Relaxed) {
                mic::amplify(&mut pcm);
                if !self.mic_ring.producer.push(&pcm) {
                    self.mic_path.dropped.fetch_add(1, Ordering::Relaxed);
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
        let next = self
            .microphone_available(now)
            .then(|| {
                let (fmt, address) =
                    (mic::format_for_sku(&self.accessory.sku)?, self.config.accessory?);
                let name = self.accessory.name.trim();
                Some((
                    address,
                    fmt.delivery_hz,
                    if name.is_empty() { "AirPods" } else { name }.into(),
                ))
            })
            .flatten();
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
        let Holder::Remote { address, playing } = self.resolved(now).holder else {
            if matches!(self.resolved(now).holder, Holder::Local { .. }) {
                self.idle_claim.pending = None;
            }
            return false;
        };
        ret!(self.audio.local_playing || playing, false);
        let peer = address.or_else(|| {
            let (local, r) = (self.local_address?, self.fresh_active_roster(now)?);
            let p = r.reporter_address;
            let pair = [local, p];
            (self.is_fleet_peer(p)
                && r.audio_source == Some(p)
                && r.flag == RosterFlag::AudioIdle
                && self.pod_peers().len() == 2
                && pair.iter().all(|a| self.pod_peers().contains(a) && r.peers.contains(a)))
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
                || self.idle_claim.cooldown.is_some_and(|(prev, req)| {
                    prev == peer && now.mono.saturating_since(req) < 2_000
                }),
            false
        );
        eprintln!(
            "fleetpodsd: desktop activity claiming idle ownership from {}",
            self.peer_label(peer)
        );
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
                let target = (seated.len() >= 2)
                    .then(|| {
                        roster
                            .audio_source
                            .and_then(|owner| seated.iter().copied().find(|&p| p != owner))
                            .or_else(|| {
                                seated.iter().copied().find(|&p| p == roster.reporter_address)
                            })
                    })
                    .flatten()
                    .unwrap_or(seated[0]);
                return ActivityTarget::One(target);
            }
            ret!(!roster.peers.is_empty(), ActivityTarget::None);
        }
        let candidates =
            self.discovery.hosts().iter().filter(|h| reachable(h.address)).map(|host| {
                let peer_seated = self
                    .config
                    .accessory
                    .and_then(|a| {
                        self.peers.fresh_from(now, a, host.address).filter(|r| {
                            Some(r.air_session) == host.session && r.flag != RosterFlag::Pending
                        })
                    })
                    .map(|r| r.peers.contains(&host.address));
                (host.address, peer_seated)
            });
        select_activity_fallback(candidates, local_avail)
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
                ret!(
                    !self.fleet_active(),
                    if self.membership.needs_revalidation() {
                        "error: waiting for all other fleet computers to confirm membership"
                    } else {
                        "error: start a fleet with a passphrase first"
                    }
                );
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
                let info = self.enrollment.peer().map(|(a, _)| {
                    (a, self.enrollment.current.as_ref().and_then(Exchange::seal_cancel))
                });
                let ok = self.enrollment.cancel(id);
                if let Some((peer, sealed)) = info.filter(|_| ok) {
                    self.send(peer, Letter::Cancel { id, sealed });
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
        ret!(
            !self.fleet_write_ready()
                || self.membership.fleet().is_some()
                || self.enrollment.phase().active(),
            false
        );
        let (Some(local), Some(id)) =
            (self.local_address, os::random_array().map(InvitationId::new))
        else {
            return false;
        };
        ret!(!self.enrollment.receive_incoming(local, peer, name, None, id, now.mono), false);
        self.enrollment.mark_requested_join();
        self.send(peer, Letter::JoinRequest { id, name: self.local_name.clone() });
        true
    }
    pub(crate) fn invite_os(&mut self, peer: Address, name: &str, now: Clock) -> bool {
        ret!(!self.fleet_write_ready(), false);
        let (Ok(code), Some(id)) = (Code::from_os(), os::random_array().map(InvitationId::new))
        else {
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
    let cell_bat = |c: Option<air::Cell>| c.and_then(|c| Battery::new(c.level, c.charging));
    if let Some(keys) = keys.filter(|_| !linked && decision.encrypted) {
        let levels = air::levels(
            &air::open_block(&keys.encryption, &s.encrypted),
            s.primary_left,
            s.this_in_case,
            headset,
        );
        if headset {
            if let Some(b) = cell_bat(levels.headset) {
                r.headset = Evidence::fresh(b, now);
            }
        } else {
            for (right, cell) in [(false, levels.left), (true, levels.right)] {
                let (in_ear, in_case) = placements[usize::from(right)];
                let prior = if right { r.right.as_fresh() } else { r.left.as_fresh() };
                if let Some(b) = cell_bat(cell).or_else(|| prior.copied()) {
                    r.note_battery(right, b, now);
                    if in_case.is_none() && cell.is_some_and(|c| c.charging && in_ear != Some(true))
                    {
                        r.note_ble_placement(right, in_ear, Some(true), now);
                    }
                }
            }
            if let Some(b) = cell_bat(levels.case) {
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
        seal_envelope, AdminKeypair, AdminRotationLink as RotLink, AdminWrapKey,
        RevocationNotice as Rev, RosterBody, RosterMember, KDF_PROFILE_TEST_FAST as KDF_FAST,
    };
    use crate::fleet::members::{GroupKey, ADMIN_SESSION_TTL_MS};
    use crate::fleet::roster::RosterFlag::{self as RF, AudioIdle, Intent as RfIntent, Plain};
    use crate::fleet::route::{Answer as Ans, Intent, Kind as RK, Start};
    use crate::linux::keyring as kr;
    use crate::pods::reports::{SourceKind, SourceReport, BLE_LINK_TTL_MS};
    use crate::pods::setup::Observation as Obs;
    use crate::step::{Effect as Ef, Input as In, KeyringCleanup as KClean};
    use serde_json::json;
    use std::ops::{Deref, DerefMut};
    use Command as Cmd;
    use Model::{AirPodsMax2 as Max2, AirPodsPro as Pro, AirPodsPro3 as Pro3};
    type A = Address;
    type SRev = SealedRevocation;
    const BRAVE: &str = "org.mpris.MediaPlayer2.brave";
    const SPK: &str = "omarchy_speaker_tuning";
    const PODS_SINK: &str = "bluez_output.09_02_03_04_05_06.1";
    const T0_MONO: u64 = 10_000;
    const T0_UNIX: u64 = 1_700_000_010_000;
    const MIC_STOP: [u8; 12] = [4, 0, 4, 0, 0x58, 0, 0, 0, 2, 0, 3, 1];
    macro_rules! has {
        ($fx:expr, $($pat:tt)+) => { $fx.iter().any(|e| matches!(e, $($pat)+)) };
    }
    macro_rules! find_fx {
        ($fx:expr, $pat:pat $(if $g:expr)? => $v:expr) => {
            $fx.iter().find_map(|e| match e { $pat $(if $g)? => Some($v), _ => None })
        };
    }
    macro_rules! bcn {
        ($k:expr, $r:expr, $s:expr, $q:expr, $t:expr $(, $f:ident : $v:expr)*) => {
            FleetBeacon { $($f: $v,)* ..bare_beacon($r, $s, $q, at($t).unix) }.encode($k).unwrap()
        };
    }
    macro_rules! fleet_flags {
        ($d:expr, $ms:expr, $en:expr, $rv:expr) => {{
            let f = &$d.status_value(at($ms))["fleet"];
            assert_eq!((&f["enrolled"], &f["revalidating"]), (&$en.into(), &$rv.into()));
        }};
    }
    macro_rules! fns {
        ($($n:ident($($p:ident: $t:ty),*) -> $r:ty = $e:expr;)*) => {
            $(fn $n($($p: $t),*) -> $r { $e })*
        };
    }
    macro_rules! rig_get {
        ($($n:ident($s:ident $(, $p:ident: $t:ty)*) -> $r:ty = $e:expr;)*) => {
            $(fn $n(&$s $(, $p: $t)*) -> $r { $e })*
        };
    }
    macro_rules! rig_step {
        ($($n:ident($s:ident $(, $p:ident: $t:ty)*) = $e:expr;)*) => {
            $(fn $n(&mut $s $(, $p: $t)*) -> &mut Self { $e })*
        };
    }
    fns! {
        at(ms: u64) -> Clock = Clock::new(T0_MONO + ms, T0_UNIX + ms);
        addr(n: u8) -> A = A::new([n, 2, 3, 4, 5, 6]).unwrap();
        pair() -> [(A, &'static str); 2] = [(addr(1), "xps"), (addr(2), "gram")];
        trio() -> [(A, &'static str); 3] = [(addr(1), "xps"), (addr(2), "gram"), (addr(3), "mbp")];
        pro_a() -> A = A::parse("CC:22:FE:54:DF:C7").unwrap();
        max_a() -> A = A::parse("70:F9:4A:BA:19:81").unwrap();
        dev_key(a: A) -> DeviceKeypair = { let mut s = [0x5a; 32]; s[4..10].copy_from_slice(&a.bytes()); DeviceKeypair::from_secret(s) };
        admin_for(id: u8) -> AdminKeypair = AdminKeypair::from_secret([id.wrapping_add(100); 32]);
        admin_ses(a: &AdminKeypair, t: u8) -> AdminSession = AdminSession { keypair: a.clone(), wrap_key: AdminWrapKey::from_parts([t; 32], [t; 16], KDF_FAST) };
        rev_n(id: FleetId, ep: u32, to: A, a: &AdminKeypair, ch: Vec<RotLink>) -> Rev = Rev::sign(id, ep, to, dev_key(to).public(), a, ch);
        seal_rev(id: FleetId, ep: u32, to: A, a: &AdminKeypair, ch: Vec<RotLink>) -> SRev = rev_n(id, ep, to, a, ch).seal_for(dev_key(to).public()).unwrap();
        kr_res(id: WriteId, ok: bool, clear_legacy_v1: bool) -> In = In::KeyringWriteResult { id, ok, admin_persisted: false, clear_legacy_v1 };
        fkeys(id: u8, key: u8) -> FleetKeys = FleetKeys { id: [id; 16], key: [key; 32] };
        acc_keys(irk: u8, encryption: u8) -> AccessoryKeys = AccessoryKeys { irk: [irk; 16], encryption: [encryption; 16] };
        fl(id: u8, key: u8) -> Fleet = fl_m(id, key, 1, 100, &pair());
        fl_trio(id: u8, key: u8) -> Fleet = fl_m(id, key, 1, 100, &trio());
        fl_m(id: u8, key: u8, ep: u32, ms: u64, m: &[(A, &str)]) -> Fleet = fleet_at((id, key, ep, ms), &admin_for(id), vec![], m);
        sink(name: &str, a: Option<A>, p: Option<&str>) -> Output = Output::simple(name, a, p.map(str::to_string));
        spk_o(n: &str) -> Output = sink(n, None, None);
        pods_o(n: &str, p: A) -> Output = sink(n, Some(p), Some("a2dp-sink"));
        pair_s(s: &str, p: &str, a: A) -> Vec<Output> = vec![spk_o(s), pods_o(p, a)];
        graph(def: &str, sinks: Vec<Output>, streams: Vec<LiveStream>) -> Graph = Graph { default_sink: def.into(), sinks, streams, cards: vec![] };
        prox_pkt(prefix: &[u8]) -> Vec<u8> = { let mut p = prefix.to_vec(); p.resize(27, 0); p };
        rsec(accessory: A, p: &[A], o: Option<A>, flag: RF, ms: u64) -> RosterSection = RosterSection { accessory, peers: p.to_vec(), audio_source: o, last_use: at(ms).unix, flag };
        bcn_ch(id: u8, nonce: [u8; 16], confirmed_mask: u32) -> Option<ChallengeSection> = Some(ChallengeSection { id, nonce, confirmed_mask });
        proof(target_idx: u8, challenge_id: u8, tag: [u8; 16]) -> ProofEntry = ProofEntry { target_idx, challenge_id, tag };
        mk_proof(f: &Fleet, from: A, to: A, n: &[u8; 16]) -> [u8; 16] = RosterChannel::new(f, &dev_key(from), from, to).unwrap().proof(n).unwrap();
        rmem(address: A, l: &str) -> RosterMember = RosterMember { x25519_pk: dev_key(address).public(), address, label: l.into() };
        enr(id: WriteId, invitation: InvitationId, fleet: Fleet) -> PendingWrite = PendingWrite::Enrollment { id, invitation, fleet, admin: None };
        rig_a(name: &str, a: A) -> Rig = { let mut d = Rig::bare(name); d.set_device_key(dev_key(a)); d.set_local_address(Some(a)); d };
        cold_player() -> Rig = { let mut d = rig("xps", 1, None, Some(addr(9))); d.accessory.model = Pro; d.players(&[], 0); d };
        cold_paused() -> Rig = { let mut d = cold_player(); assert!(d.play(true, 0).paused()); d.play(false, 50); d };
        ready_max2(sku: &str) -> Rig = { let mut d = rig("xps", 1, None, Some(addr(9))); d.accessory.sku = sku.into(); d.connect(Max2, 0).wear(true, true, 100).own(true, 200); d };
        fleet_at(s: (u8, u8, u32, u64), a: &AdminKeypair, ch: Vec<RotLink>, m: &[(A, &str)]) -> Fleet = {
            let fid = FleetId::new([s.0; 16]);
            let b = RosterBody { id: fid, epoch: s.2, prev_hash: [0; 32], issued_at: UnixMs(s.3), admin_pk: a.public(), admin_keybox: AdminKeybox::wrap("secret", fid, a, KDF_FAST).unwrap(), admin_key_chain: ch, members: m.iter().map(|&(a, l)| rmem(a, l)).collect() };
            let raw = seal_envelope(&b, &GroupKey::new([s.1; 32]), a).unwrap();
            Fleet::from_opened(open_envelope(raw.as_bytes(), &dev_key(b.members[0].address)).unwrap(), VecDeque::new())
        };
        stream(id: u32, sink: &str, node: &str, bin: &str) -> LiveStream = LiveStream { id, generation: u64::from(id), sink: sink.into(), role: if bin.is_empty() { String::new() } else { "Music".into() }, node: node.into(), binary: bin.into(), mute: false, temporarily_muted: false, volume: 1.0, corked: false, pinned: false };
        bare_beacon(reporter: A, ses: u8, seq: u64, sent: UnixMs) -> FleetBeacon = FleetBeacon { sent, reporter, session: [ses; 16], seq, roster: None, activity: None, pod_state: None, challenge: None, proofs: Vec::new() };
        route_req(a: (A, A, A), sd: (u8, [u8; 16]), tx: u64, ms: u64) -> RouteMessage = RouteMessage { kind: RK::Request, result: Ans::Ok, source: a.0, target: a.1, source_session: [sd.0; 16], target_session: sd.1, sequence: 1, transaction: tx.to_be_bytes(), sent: at(ms).unix, accessory: a.2, retain: None };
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
        fn restore_fleet(&mut self, f: Fleet) {
            self.apply_fleet_with_admin(f, None).unwrap();
            self.confirm_roster(MonoMs(T0_MONO));
        }
    }
    struct Rig {
        d: Daemon,
        fx: Vec<Ef>,
        rep: Option<String>,
    }
    impl Deref for Rig {
        type Target = Daemon;
        fn deref(&self) -> &Daemon {
            &self.d
        }
    }
    impl DerefMut for Rig {
        fn deref_mut(&mut self) -> &mut Daemon {
            &mut self.d
        }
    }
    impl Rig {
        fn bare(name: &str) -> Self {
            Self { d: Daemon::new(name), fx: Vec::new(), rep: None }
        }
        rig_get! {
            wants(self) -> bool = self.d.output.wants_output();
            has_keys(self) -> bool = self.d.fleet_keys().is_some();
            reval(self) -> bool = self.d.membership.needs_revalidation();
            is_manual(self) -> bool = self.d.session.speaker_return == session::SpeakerReturn::Manual;
            reply(self) -> Option<&str> = self.rep.as_deref();
            ad_bytes(self) -> &[u8] = find_fx!(self.fx, Ef::Advertise(b) => b.as_slice()).expect("ad");
            claims(self) -> bool = has!(self.fx, Ef::WriteControl { bytes, .. } if *bytes == setup::ownership(true));
            paused(self) -> bool = has!(self.fx, Ef::PausePlayers(p) if p == &[BRAVE]);
            resumed(self) -> bool = has!(self.fx, Ef::ResumePlayers(p) if p == &[BRAVE]);
            sink_set(self, s: &str) -> bool = has!(self.fx, Ef::SetDefaultSink { name } if name == s);
            rev_id(self, ep: u32) -> WriteId = find_fx!(self.fx, Ef::PersistRevocation { id, entry } if entry.notice.epoch == ep => *id).unwrap();
            dec(self, v: A, ms: u64) -> FleetBeacon = FleetBeacon::decode(self.ad_bytes(), &self.d.saved_fleet().unwrap().keys(), Some(v), at(ms).unix).unwrap();
            dec_ch(self, v: A, ms: u64) -> (u8, [u8; 16]) = { let c = self.dec(v, ms).challenge.unwrap(); (c.id, c.nonce) };
        }
        rig_step! {
            ev(self, i: In, ms: u64) = { let r = self.d.step(i, at(ms)); (self.fx, self.rep) = (r.effects, r.reply); self };
            tick(self, ms: u64) = self.ev(In::Tick, ms);
            obs(self, o: Obs, ms: u64) = self.ev(In::Observation(o), ms);
            own(self, l: bool, ms: u64) = self.obs(Obs::Ownership(l), ms);
            wear(self, p: bool, s: bool, ms: u64) = self.obs(Obs::HeadWear { primary: Some(p), secondary: Some(s) }, ms);
            pp(self, a: A, playing: bool, ms: u64) = self.obs(Obs::PeerPlaying { address: a, playing }, ms);
            seat(self, p: &[A], owner: Option<A>, ms: u64) = self.obs(Obs::PodPeers { peers: p.to_vec(), owner }, ms);
            ad(self, b: Vec<u8>, ms: u64) = self.ev(In::Advertisement(b), ms);
            audible(self, id: u32, ms: u64) = self.ev(In::AudibleStreams(vec![AudibleStream { target: StreamTarget { id, generation: u64::from(id) }, initial: false }]), ms);
            mic(self, streaming: bool, ms: u64) = self.ev(In::Microphone { streaming, muted: false }, ms);
            play(self, p: bool, ms: u64) = self.ev(In::Player { service: BRAVE.into(), playing: Some(p) }, ms);
            players(self, l: &[(&str, bool)], ms: u64) = self.ev(In::Players(l.iter().map(|&(s, playing)| PlayerSeen { service: s.into(), playing }).collect()), ms);
            cmd(self, c: Cmd, ms: u64) = self.ev(In::Command(c), ms);
            desk_idle(self, idle: bool, ms: u64) = self.cmd(Cmd::DeskIdle { idle, at: at(ms).unix }, ms);
            audio(self, d: &str, sk: Vec<Output>, st: Vec<LiveStream>, ms: u64) = self.ev(In::Audio(graph(d, sk, st)), ms);
            sinks(self, d: &str, sk: Vec<Output>, ms: u64) = self.audio(d, sk, vec![], ms);
            spk_audio(self, s: &str, id: u32, n: &str, b: &str, ms: u64) = self.audio(s, vec![spk_o(s)], vec![stream(id, s, n, b)], ms);
            prox(self, address: A, p: &[u8], ms: u64) = self.ev(In::Proximity { address, payload: prox_pkt(p) }, ms);
            tx(self, active: bool, ms: u64) = self.ev(In::Transport { accessory: self.d.config.accessory.unwrap(), active }, ms);
            hb(self, f: A, q: u64, ms: u64) = { let k = self.d.fleet_keys().unwrap(); self.ad(bcn!(&k, f, f.bytes()[0], q, ms), ms) };
            hr_acc(self, acc: A, fq: (A, u64), p: &[A], o: Option<A>, fm: (RF, u64)) = { let k = self.d.fleet_keys().unwrap(); self.ad(bcn!(&k, fq.0, fq.0.bytes()[0], fq.1, fm.1, roster: Some(rsec(acc, p, o, fm.0, fm.1))), fm.1) };
            hr(self, fs: (A, u64), p: &[A], o: Option<A>, f: RF, ms: u64) = self.hr_acc(self.d.config.accessory.unwrap(), fs, p, o, (f, ms));
            prove(self, f: A, cn: (u8, [u8; 16]), q: u64, ms: u64) = { let (fl, to) = (self.d.saved_fleet().unwrap(), self.d.local_address.unwrap()); let p = vec![proof(fl.member_index(to).unwrap(), cn.0, mk_proof(&fl, f, to, &cn.1))]; self.ad(bcn!(&fl.keys(), f, f.bytes()[0], q, ms, proofs: p), ms) };
            connect(self, model: Model, ms: u64) = { self.d.accessory.model = model; self.cmd(Cmd::Connect, ms).setup(ms) };
            route_tx(self, d: &str, sk: Vec<Output>, tr: u64, ta: u64) = self.sinks(d, sk, tr).act_tx(ta);
        }
        fn ch(&mut self, ms: u64) -> (u8, [u8; 16]) {
            let c = self.d.membership.ensure_broadcast_challenge(at(ms).mono, true).unwrap().0;
            (c.id, c.nonce)
        }
        fn setup(&mut self, ms: u64) -> &mut Self {
            let g = self.d.connection.generation;
            self.ev(In::ControlSocket { up: true, generation: g }, ms);
            let bat: &[u8] = if self.d.accessory.model.is_headset() {
                &[4, 0, 4, 0, 4, 0, 1, 1, 1, 80, 2, 1]
            } else {
                &[4, 0, 4, 0, 4, 0, 3, 4, 1, 80, 2, 1, 2, 1, 60, 1, 1, 8, 1, 40, 2, 1]
            };
            let pkts: [&[u8]; 4] =
                [&[1, 0, 4, 0, 1], &[4, 0, 4, 0, 0x2b, 0, 1], bat, &[4, 0, 4, 0, 6, 0, 0, 2]];
            let mut fx = Vec::new();
            for p in pkts {
                fx.extend(
                    self.d
                        .step(In::Accessory { generation: g, packet: p.to_vec() }, at(ms))
                        .effects,
                );
            }
            self.fx = fx;
            assert!(self.d.ready());
            self
        }
        fn act_tx(&mut self, ms: u64) -> &mut Self {
            assert!(!self.resumed());
            let id = find_fx!(self.fx, Ef::StartOutput { id, .. } => *id).expect("StartOutput");
            assert!(!self.ev(In::OutputStarted { id, ok: true }, ms).resumed());
            self.tx(true, ms)
        }
    }
    fn rig(name: &str, address: u8, f: Option<(u8, u8)>, pods: Option<A>) -> Rig {
        let mut d = rig_a(name, addr(address));
        if let Some(p) = pods {
            d.select_accessory(Some(p));
        }
        if let Some((id, key)) = f {
            d.restore_fleet(fl(id, key));
        }
        d
    }
    fn assert_cleanup_retries(d: &mut Rig, item: KClean, first: WriteId, t: u64) {
        d.ev(In::KeyringItemDeleted { id: first, item, ok: false }, t);
        assert!(!has!(d.tick(t + 400).fx, Ef::DeleteKeyringItem { item: k, .. } if *k == item));
        let id = find_fx!(d.tick(t + 1_200).fx, Ef::DeleteKeyringItem { id, item: k } if *k == item => *id).unwrap();
        assert_ne!(id, first);
        d.ev(In::KeyringItemDeleted { id, item, ok: true }, t + 1_300);
        assert!(!has!(d.tick(10_000).fx, Ef::DeleteKeyringItem { item: k, .. } if *k == item));
    }
    fn ready_restarted_max2(with_sink: bool) -> (Rig, A, A) {
        let (pods, xps, local) = (addr(9), addr(1), addr(2));
        let mut mbp = rig("mbp", 2, Some((3, 0x11)), Some(pods));
        mbp.players(&[(BRAVE, true)], 0);
        if with_sink {
            mbp.sinks("bluez_output.airpods", vec![pods_o("bluez_output.airpods", pods)], 0);
        }
        assert!(!mbp.connect(Max2, 0).wants());
        mbp.seat(&[xps, local], Some(local), 100).own(true, 100);
        (mbp, xps, local)
    }
    fn secondary_max_daemon(worn: bool) -> (Rig, A, A) {
        let (pro, max) = (addr(10), addr(11));
        let mut d = rig("mbp", 1, Some((1, 9)), Some(pro));
        d.players(&[], 0);
        d.membership.accessory_keys.insert(max, acc_keys(0x22, 0x33));
        for r in [false, true] {
            d.accessory.note_placement(r, Some(false), Some(true), at(0).mono);
        }
        let mut rep = Accessory::default();
        rep.model = Max2;
        rep.note_advertisement(at(0).mono, air::BleLinkState::from_raw(8));
        rep.note_head_worn(worn, at(0).mono);
        d.tracked.insert(max, rep);
        (d, pro, max)
    }
    #[test]
    fn cold_playback_waits_for_ownership_and_the_actual_output_route() {
        let (mut d, sk) = (cold_player(), pair_s("speakers", "pods", addr(9)));
        assert!(d.play(true, 0).paused() && !d.play(false, 50).resumed());
        assert!(d.setup(1_000).claims() && !d.resumed());
        assert!(!d.sinks("speakers", sk.clone(), 1_100).resumed() && !d.own(true, 1_200).resumed());
        assert!(d.route_tx("pods", sk, 1_300, 1_350).resumed());
        assert!(!d.tick(1_400).resumed() && !d.play(true, 1_500).paused());
        assert!(!d.play(false, 1_600).play(true, 1_700).paused());
    }
    #[test]
    fn cold_playback_waits_for_a_late_speaker_stream_to_move() {
        let (mut d, sk) = (cold_paused(), pair_s("speakers", "pods", addr(9)));
        let mut g = graph("pods", sk, vec![stream(7, "speakers", "video", "video")]);
        d.setup(500).own(true, 600).ev(In::Audio(g.clone()), 700);
        assert!(has!(d.fx, Ef::MoveStreams(_)) && !d.resumed());
        g.streams[0].sink = "pods".into();
        assert!(d.ev(In::Audio(g), 800).act_tx(850).resumed());
    }
    #[test]
    fn cold_players_share_one_deadline_and_only_waiting_players_resume() {
        let (mut d, other) = (cold_player(), "org.mpris.MediaPlayer2.second");
        let rep = |p| In::Player { service: other.into(), playing: p };
        assert!(d.play(true, 0).paused());
        assert!(has!(d.ev(rep(Some(true)), 100).fx, Ef::PausePlayers(p) if p == &[other]));
        d.play(false, 150).ev(rep(Some(false)), 200).ev(rep(None), 300);
        assert!(d.tick(12_000).resumed());
    }
    #[test]
    fn cold_playback_timeout_resumes_once_and_does_not_immediately_pause_again() {
        let mut d = cold_paused();
        assert!(has!(d.spk_audio("speakers", 7, "video", "video", 2_000).fx, Ef::MuteStreams(_)));
        assert!(!d.tick(11_999).resumed());
        assert!(d.tick(12_000).resumed() && has!(d.fx, Ef::Restore(_)) && !d.wants());
        assert!(!d.tick(12_001).resumed());
        assert!(!d.play(true, 12_100).play(false, 12_200).play(true, 12_300).paused());
    }
    #[test]
    fn cold_playback_restores_streams_on_the_pods_before_resuming_the_player() {
        for mpris in [false, true] {
            let (mut d, target) = (cold_player(), StreamTarget { id: 7, generation: 7 });
            let st = vec![stream(7, "speakers", "video", "video")];
            let mut g = graph("speakers", vec![spk_o("speakers")], st);
            d.ev(In::Audio(g.clone()), 0);
            if mpris {
                d.play(true, 100);
            } else {
                d.audible(7, 100);
            }
            assert!(has!(d.fx, Ef::MuteStreams(s) if s == &[target]) && d.paused() == mpris);
            if mpris {
                d.play(false, 150);
            }
            g.streams[0].temporarily_muted = true;
            d.ev(In::Audio(g.clone()), 200).setup(500).own(true, 600);
            g.sinks.push(pods_o("pods", addr(9)));
            g.default_sink = "pods".into();
            d.ev(In::Audio(g.clone()), 700);
            assert!(has!(d.fx, Ef::MoveStreams(m) if m.streams == [target]) && !d.resumed());
            g.streams[0].sink = "pods".into();
            d.ev(In::Audio(g.clone()), 800);
            assert!(has!(d.fx, Ef::Restore(s) if s.len() == 1 && s[0].id == 7) && !d.resumed());
            g.streams[0].temporarily_muted = false;
            d.ev(In::Audio(g), 900);
            assert_eq!(if mpris { d.act_tx(950).resumed() } else { d.resumed() }, mpris);
        }
    }
    #[test]
    fn cold_playback_user_override_exit_or_handoff_cancels_resume() {
        let p = |playing| In::Player { service: BRAVE.into(), playing };
        for input in [p(Some(true)), p(Some(false)), p(None), In::Command(Cmd::HandoffRelease)] {
            let mut d = cold_paused();
            assert!(!d.ev(input, 100).paused() && !d.resumed() && !d.tick(13_000).resumed());
        }
    }
    #[test]
    fn cold_non_mpris_playback_mutes_the_stream_and_restores_it_on_timeout() {
        let mut d = cold_player();
        d.spk_audio("speakers", 7, "video", "video", 0).audible(7, 100);
        assert!(has!(d.fx, Ef::MuteStreams(s) if s == &[StreamTarget { id: 7, generation: 7 }]));
        assert!(!has!(d.fx, Ef::PausePlayers(_)));
        d.tick(12_100);
        assert!(has!(d.fx, Ef::Restore(s) if s.len() == 1 && s[0].id == 7));
        assert!(!has!(d.fx, Ef::ResumePlayers(_)));
    }
    #[test]
    fn enrolled_presence_is_sealed_only_and_reseals_on_new_fleet() {
        let mut sender = rig("xps", 1, Some((3, 0x11)), None);
        let (mut un, mut mem) = (rig("gram", 2, None, None), rig("gram", 2, Some((3, 0x11)), None));
        let frame = sender.tick(0).ad_bytes().to_vec();
        assert_eq!(frame[0], beacon::VERSION);
        un.ad(frame.clone(), 0);
        mem.ad(frame, 0);
        assert!(un.saved_fleet().is_none() && un.discovery.hosts().is_empty());
        assert!(mem.discovery.hosts().iter().any(|h| h.address == addr(1) && h.authenticated));
        sender.membership.clear_to_empty();
        sender.restore_fleet(fl(4, 0x22));
        let f2 = sender.tick(500).ad_bytes();
        assert!(FleetBeacon::decode(f2, &fkeys(4, 0x22), Some(addr(2)), at(0).unix).is_some());
        assert!(FleetBeacon::decode(f2, &fkeys(3, 0x11), Some(addr(2)), at(0).unix).is_none());
    }
    #[test]
    fn roster_watermark_rejects_replays_across_restart() {
        let (pods, keys) = (A::parse("A0:00:00:00:00:03").unwrap(), fkeys(3, 0x11));
        let mut d = rig("gram", 1, Some((3, 0x11)), Some(pods));
        let mut r = rig("other", 1, Some((3, 0x11)), Some(pods));
        let seen = bcn!(&keys, addr(2), 9, 1, 0);
        let rs = Some(rsec(pods, &[addr(2)], Some(addr(2)), AudioIdle, 0));
        let pkt = bcn!(&keys, addr(2), 9, 3, 0, roster: rs);
        let saved = find_fx!(d.ad(seen.clone(), 0).ad(pkt.clone(), 0).fx, Ef::StoreWatermark(b) => b.clone()).unwrap();
        assert!(!has!(d.ad(pkt.clone(), 0).fx, Ef::StoreWatermark(_)));
        r.import_roster_watermark(&saved);
        assert!(!has!(r.ad(seen, 0).ad(pkt.clone(), 0).fx, Ef::StoreWatermark(_)));
        assert!(r.status_value(at(0))["fleet"]["roster"].as_object().unwrap().is_empty());
        for reason in
            [InterruptReason::Disconnect, InterruptReason::Suspend, InterruptReason::Bluez]
        {
            d.interrupt(reason, at(0));
            assert!(!has!(d.ad(pkt.clone(), 0).fx, Ef::StoreWatermark(_)));
            assert!(d.status_value(at(0))["fleet"]["roster"].as_object().unwrap().is_empty());
        }
    }
    #[test]
    fn locked_keyring_suppresses_presence_and_route_watermarks_stay_per_peer() {
        let mut locked = rig("xps", 1, None, None);
        locked.membership.mark_unavailable(false);
        assert!(!has!(locked.tick(0).fx, Ef::Advertise(_)));
        let dk = locked.device_key.clone();
        let ld = Load::Open { device_key: dk, fleet: Box::new(fl(3, 0x11)), admin_session: None };
        locked.keyring_loaded(ld, None, vec![]);
        assert_eq!(locked.tick(100).ad_bytes()[0], beacon::VERSION);
        let mut w = RouteAirState::default();
        w.record_water(addr(2), [2; 16], 5);
        for seq in 1..=140 {
            w.record_water(addr(3), [3; 16], seq);
        }
        assert_eq!(w.water.get(&addr(2)), Some(&([2; 16], 5)));
        assert_eq!(w.water.get(&addr(3)), Some(&([3; 16], 140)));
    }
    #[test]
    fn plaintext_letter_cannot_confirm_or_grant_and_expiry_clears_pake() {
        let (id, mut d) = (InvitationId::new([7; 16]), rig("gram", 1, None, None));
        assert!(d.enrollment.receive_incoming(addr(1), addr(2), "xps", None, id, at(0).mono));
        d.outbox.clear();
        let hex = id.hex();
        let grant = format!("{{\"type\":\"grant\",\"invitation_id\":\"{hex}\",\"confirm\":\"{}\",\"proposal\":{{\"id\":\"{}\",\"key\":\"{}\",\"members\":[{{\"address\":\"{}\",\"label\":\"xps\"}}]}}}}", "11".repeat(32), "22".repeat(16), "33".repeat(32), addr(2).display());
        let done = format!("{{\"type\":\"done\",\"invitation_id\":\"{hex}\"}}");
        let commit = format!("{{\"type\":\"commit\",\"invitation_id\":\"{hex}\"}}");
        for (i, body) in [grant, done, commit].into_iter().enumerate() {
            let frags =
                crate::fleet::radio::fragments(body.as_bytes(), addr(2), addr(1), [i as u8 + 1; 8]);
            for p in frags {
                assert_eq!(d.ad(p, 0).enrollment.phase(), EnrollPhase::WaitingOffer);
                assert!(d.saved_fleet().is_none() && !has!(d.fx, Ef::WriteKeyring { .. }));
            }
        }
        let (_, offer) = Pake::start(true, b"123456", b"ctx");
        assert!(d.enrollment.offer(id, 0, offer).is_some());
        d.cmd(Cmd::Fleet(Ok(FleetCommand::Submit { id, code: Code::parse("123456").unwrap() })), 0);
        let e = d.enrollment.current.as_ref().unwrap();
        assert!(e.pake.is_some() && e.offer_bytes().is_some());
        let e = d.tick(600_000).enrollment.current.as_ref().unwrap();
        assert!(e.pake.is_none() && e.offer_bytes().is_none());
    }
    #[test]
    fn secondary_accessory_removal_does_not_flicker_across_bud_advertisements() {
        let (mut d, pro) = (rig("xps", 1, None, Some(addr(9))), addr(8));
        d.tracked.insert(pro, Accessory::default());
        let lo = [7, 0x19, 1, 0x27, 0x20, 0x20, 0, 0x0a, 0, 0, 0];
        let ri = [7, 0x19, 1, 0x27, 0x20, 0x40, 0, 0x0a, 0, 0, 0];
        for (ms, pkt) in [(0, &lo), (200, &ri), (400, &lo), (600, &ri), (2_600, &ri)] {
            let acc = &d.prox(pro, pkt, ms).tracked[&pro];
            assert_eq!(acc.left_placement.as_fresh().and_then(|p| p.in_case), Some(false));
            if ms >= 200 {
                assert_eq!(acc.right_placement.as_fresh().and_then(|p| p.in_case), Some(true));
            }
        }
    }
    #[test]
    fn dismiss_clears_finished_enrollment_and_persist_clears_unjoined_discovery() {
        let (peer, id, mut d) = (addr(2), InvitationId::new([9; 16]), rig("xps", 1, None, None));
        d.discovery.record(peer, "gram", at(0).unix, false, None, Some(false));
        let auth = AuthKind::Code(Code::parse("123456").unwrap());
        assert!(d.enrollment.begin_outgoing(addr(1), peer, "gram", auth, id, at(0).mono));
        assert!(d.enrollment.mark_delivered(id));
        d.send_offer();
        let active = Cmd::Fleet(Ok(FleetCommand::Dismiss { id }));
        assert_eq!(d.cmd(active.clone(), 0).enrollment.phase(), EnrollPhase::Inviting);
        assert!(d.enrollment.begin_persisting(id, Some([5; 16])));
        let wid = d.next_write_id();
        d.queue_keyring_write(enr(wid, id, fl(3, 4)));
        d.ev(kr_res(wid, true, false), 0);
        assert!(d.discovery.hosts().iter().all(|h| h.address != peer));
        assert!(d.enrollment.note_confirmed(id) && d.enrollment.phase() == EnrollPhase::Success);
        assert_eq!(d.cmd(active, 0).enrollment.phase(), EnrollPhase::Idle);
    }
    #[test]
    fn idle_non_mpris_stream_does_not_steal_from_playing_remote_device() {
        let mut d = rig("xps", 1, None, Some(addr(9)));
        let src =
            Obs::Source { local: false, kind: SourceKind::Media.wire(), remote: Some(addr(7)) };
        d.connect(Pro, 0).cmd(Cmd::HandoffRelease, 40_000).own(false, 40_000);
        d.obs(src, 40_000).desk_idle(true, 40_000);
        assert_ne!(d.session.intent, Intent::Claim);
        assert!(!d.audible(42, 45_000).audio.local_playing && d.session.intent != Intent::Claim);
        d.desk_idle(false, 46_000).audible(43, 46_000);
        assert!(!d.seat.stepped_aside() && d.audio.local_playing);
        assert_eq!(d.session.intent, Intent::Claim);
    }
    #[test]
    fn unowned_airpods_default_sink_is_evicted_to_speakers_on_xps_and_gram() {
        let (pods, ana) = (addr(9), "alsa_output.pci-0000_00_1f.3.analog-stereo");
        let ps = || sink(PODS_SINK, Some(pods), Some("a2dp-sink-sbc_xq"));
        let xsk =
            || vec![spk_o(SPK), spk_o("alsa_output.pci-0000_00_1f.3.HiFi__Speaker__sink"), ps()];
        let mut xps = rig("xps", 1, None, Some(pods));
        xps.tx(true, 0).audio(PODS_SINK, xsk(), vec![stream(55, PODS_SINK, "Telegram", "")], 0);
        assert!(xps.sink_set(SPK));
        assert!(has!(xps.fx, Ef::MoveStreams(m) if m.sink == SPK && m.streams[0].id == 55));
        xps.audio(SPK, xsk(), vec![stream(55, SPK, "Telegram", "")], 200);
        assert!(has!(xps.fx, Ef::SuspendOutput { name } if name == PODS_SINK));
        let gsk = vec![spk_o("alsa_output.pci-0000_00_1f.3.hdmi-stereo"), spk_o(ana), ps()];
        assert!(rig("gram", 2, None, Some(pods)).sinks(PODS_SINK, gsk, 0).sink_set(ana));
        let mut r = rig("xps", 1, None, Some(pods));
        r.players(&[(BRAVE, true)], 0).sinks(PODS_SINK, vec![spk_o(SPK), ps()], 0);
        assert!(!has!(r.fx, Ef::SetDefaultSink { .. }));
    }
    #[test]
    fn unworn_airpods_max2_activity_does_not_route_or_connect() {
        let mut xps = rig("xps", 1, Some((3, 0x11)), Some(addr(9)));
        xps.accessory.model = Max2;
        xps.hb(addr(2), 1, 0);
        let mut chk = |ms, worn, rep, ph| {
            if let Some(w) = worn {
                xps.accessory.note_head_worn(w, at(ms).mono);
            }
            xps.cmd(Cmd::Activity, ms);
            assert_eq!((xps.reply(), xps.routing.phase), (Some(rep), ph));
            if ph == Phase::Idle {
                assert!(!xps.connection.stage().is_attempting());
            }
        };
        chk(0, None, "ignored\n", Phase::Idle);
        chk(1_000, Some(false), "ignored\n", Phase::Idle);
        chk(2_000, Some(true), "accepted\n", Phase::WaitingAdmission);
    }
    #[test]
    fn desktop_activity_never_claims_outside_device_but_claims_idle_fleet_peer() {
        let (local, gram, iphone) = (addr(1), addr(2), addr(7));
        let mut xps = rig("xps", 1, Some((3, 0x11)), Some(addr(9)));
        xps.connect(Pro, 0).cmd(Cmd::HandoffRelease, 0);
        for (peer, t_s, t_a, rep, cl) in
            [(iphone, 0, 15_000, "ignored\n", false), (gram, 15_000, 16_000, "accepted\n", true)]
        {
            xps.seat(&[peer, local], Some(peer), t_s).pp(peer, false, t_s).cmd(Cmd::Activity, t_a);
            assert_eq!((xps.reply(), xps.claims()), (Some(rep), cl));
        }
    }
    #[test]
    fn peer_takeover_while_local_playing_does_not_reclaim_on_pause_or_stale_activity() {
        let (local, mbp) = (addr(1), addr(2));
        let mut xps = rig("xps", 1, Some((3, 0x11)), Some(addr(9)));
        xps.connect(Pro3, 0).seat(&[local, mbp], Some(local), 100).own(true, 100);
        xps.pp(mbp, false, 100).play(true, 200).cmd(Cmd::Activity, 500);
        assert!(!xps.play(false, 1_000).claims() && !xps.own(false, 1_100).claims());
        assert!(!xps.tick(2_000).claims() && xps.play(true, 3_000).paused());
        xps.play(false, 3_020).own(true, 3_050);
        assert!(xps.route_tx("pods", vec![pods_o("pods", addr(9))], 3_100, 3_120).resumed());
        assert!(!xps.play(true, 3_150).play(false, 4_000).claims() && !xps.tick(4_500).claims());
        assert!(xps.tick(4_900).claims());
    }
    #[test]
    fn ready_link_without_aap_ear_report_seeds_placement_from_ble_without_overwriting_battery() {
        let (pods, mut xps) = (addr(9), rig("xps", 1, None, Some(addr(9))));
        xps.accessory.model = Pro3;
        let g = xps.cmd(Cmd::Connect, 0).connection.generation;
        xps.ev(In::ControlSocket { up: true, generation: g }, 0);
        let mut r = vec![4, 0, 4, 0, 0x2e, 0, 0, 0, 1];
        r.extend_from_slice(&addr(2).bytes());
        r.extend_from_slice(&[2, 0]);
        let bp = vec![4, 0, 4, 0, 4, 0, 2, 4, 1, 25, 2, 1, 2, 1, 24, 2, 1];
        for packet in [vec![1, 0, 4, 0, 1], vec![4, 0, 4, 0, 0x2b, 0, 1], bp, r] {
            xps.ev(In::Accessory { generation: g, packet }, 0);
        }
        let lvl = |e: &Evidence<Battery>| e.as_fresh().map(|b| b.level());
        assert!(xps.ready() && !xps.accessory.ear_reported());
        assert_eq!((lvl(&xps.accessory.left), lvl(&xps.accessory.right)), (Some(25), Some(24)));
        xps.prox(pods, &[7, 0x19, 1, 0x27, 0x20, 0x2a, 0x80, 8, 0, 0, 9], 500);
        assert!(xps.accessory.ear_reported());
        assert_eq!((lvl(&xps.accessory.left), lvl(&xps.accessory.right)), (Some(25), Some(24)));
        for pl in [&xps.accessory.left_placement, &xps.accessory.right_placement] {
            let p = pl.as_fresh().unwrap();
            assert_eq!((p.in_ear, p.in_case), (Some(true), Some(false)));
        }
    }
    #[test]
    fn hires_microphone_stays_hidden_and_stopped_unless_local_owns_airpods() {
        let mut xps = rig("xps", 1, None, Some(addr(9)));
        xps.accessory.sku = "A3063".into();
        assert!(!has!(xps.connect(Pro3, 0).fx, Ef::ShowMicrophone { .. }));
        assert!(!has!(xps.own(false, 0).fx, Ef::ShowMicrophone { .. }));
        assert!(!xps.mic(true, 0).microphone.capturing());
        assert!(!has!(xps.fx, Ef::WriteControl { bytes, .. } if *bytes == mic::start_command()));
        assert!(has!(xps.own(true, 1_000).fx, Ef::ShowMicrophone { .. }));
        assert!(xps.mic(true, 1_000).microphone.capturing());
        assert!(has!(xps.fx, Ef::WriteControl { bytes, .. } if *bytes == mic::start_command()));
        assert!(!xps.own(false, 2_000).microphone.capturing() && has!(xps.fx, Ef::HideMicrophone));
        assert!(has!(xps.fx, Ef::WriteControl { bytes, .. } if bytes.as_slice() == MIC_STOP));
    }
    #[test]
    fn closed_case_airpods_pro_activity_ignores_unseated_peer_but_routes_to_seated_peer() {
        let (pods, gram) = (addr(9), addr(2));
        let mut xps = rig("xps", 1, Some((3, 0x11)), Some(pods));
        xps.accessory.model = Pro3;
        xps.ev(In::Lid { open: false }, 0).tick(300_000).confirm_roster(at(300_000).mono);
        assert_eq!(xps.accessory.lid.known(), Some(&LidState::Closed));
        assert!(!xps.accessory.connection_available(at(300_000).mono));
        xps.hb(gram, 1, 300_000).cmd(Cmd::Activity, 300_000);
        assert_eq!((xps.reply(), xps.routing.phase), (Some("ignored\n"), Phase::Idle));
        assert!(!xps.connection.stage().is_attempting());
        xps.hr((gram, 2), &[gram], Some(gram), AudioIdle, 301_000).cmd(Cmd::Activity, 301_000);
        assert_eq!((xps.reply(), xps.routing.phase), (Some("accepted\n"), Phase::WaitingAdmission));
    }
    #[test]
    fn pairing_ad_pauses_radio_for_unpaired_second_pair_but_not_already_bonded_pair() {
        let max = A::parse("02:00:00:00:00:10").unwrap();
        let mut d = rig("mbp", 1, None, Some(max));
        d.ev(In::Bonded { address: max, saved: true }, 0);
        d.membership.accessory_keys.insert(max, acc_keys(1, 2));
        let pkt = &[7, 0x19, 7, 0x27, 0x20, 0x55, 0x87, 0xb1, 0x31, 0, 4];
        let other = A::parse("40:11:22:33:44:55").unwrap();
        assert!(has!(d.prox(other, pkt, 0).fx, Ef::PauseForPairing));
        assert!(!has!(d.prox(max, pkt, 0).fx, Ef::PauseForPairing));
        assert!(d.accessory.pairing_at.is_none());
        let max_rpa = air::rpa_for_irk(&[1; 16], [0x41, 0x22, 0x33]);
        assert!(air::resolves(&[1; 16], max_rpa));
        assert!(!has!(d.prox(max_rpa, pkt, 0).fx, Ef::PauseForPairing));
        assert_eq!(d.accessory.pairing_at, Some(at(0).mono));
    }
    #[test]
    fn tracked_sink_switch_promotes_and_only_claims_when_playing_or_explicit() {
        let (max, pro, spk) = (max_a(), pro_a(), spk_o("alsa_output.speakers"));
        let ms = pods_o("bluez_output.70_F9_4A_BA_19_81.1", max);
        let ps = pods_o("bluez_output.CC_22_FE_54_DF_C7.1", pro);
        let mut d = rig("mbp", 1, None, Some(max));
        d.tracked.insert(pro, Accessory::default());
        d.output.claim();
        d.output.routed = true;
        let both = || vec![ms.clone(), ps.clone()];
        d.sinks(&ms.name, both(), 0);
        d.audio(&ps.name, both(), vec![stream(1, &ps.name, "Brave", "")], 1_000);
        assert_eq!(d.config.accessory, Some(pro));
        assert!(d.wants() && has!(d.fx, Ef::SelectAccessory { accessory: Some(a) } if *a == pro));
        let mut d = rig("omarchy-mbp", 1, Some((5, 6)), Some(max));
        d.tracked.insert(pro, Accessory::default());
        d.sinks(&spk.name, vec![spk.clone()], 0);
        d.sinks(&ps.name, vec![spk.clone(), ps.clone()], 1_000);
        assert_eq!((d.config.accessory, d.wants()), (Some(pro), false));
        let all = vec![spk, ps.clone(), ms.clone()];
        d.sinks(&ps.name, all.clone(), 2_000).sinks(&ms.name, all, 3_000);
        assert_eq!((d.config.accessory, d.wants()), (Some(max), true));
    }
    #[test]
    fn unworn_known_accessory_passive_connect_does_not_hijack_selection() {
        let (pro, max, name) = (pro_a(), max_a(), "Dan’s AirPods Max".into());
        let mut d = rig("mbp", 1, None, Some(pro));
        d.membership.accessory_keys.insert(max, acc_keys(3, 4));
        d.effects.queued.clear();
        d.ev(In::KnownAccessory { address: max, name, connected: true }, 0);
        assert_eq!(d.config.accessory, Some(pro));
        assert!(!has!(d.fx, Ef::SelectAccessory { .. }) && d.tracked[&max].bluez_connected);
    }
    #[test]
    fn fleet_roster_for_tracked_pair_syncs_selection_without_ping_pong() {
        let (pro, max, xps, iphone) = (pro_a(), max_a(), addr(1), addr(9));
        let mut d = rig("mbp", 2, Some((5, 6)), Some(max));
        d.membership.accessory_keys.insert(pro, acc_keys(1, 2));
        d.tracked.insert(pro, Accessory::default());
        d.hb(xps, 1, 0).effects.queued.clear();
        d.hr_acc(pro, (xps, 2), &[iphone, xps], Some(xps), (AudioIdle, 0));
        assert_eq!(d.config.accessory, Some(pro));
        assert!(has!(d.fx, Ef::SelectAccessory { accessory: Some(a) } if *a == pro));
        assert_eq!(d.selected.held_roster.as_ref().map(|r| &r.1[..]), Some(&[iphone, xps][..]));
        d.accessory.note_battery(false, Battery::new(80, false).unwrap(), at(10_000).mono);
        d.accessory.note_placement(false, Some(true), Some(false), at(10_000).mono);
        d.hr_acc(max, (xps, 2), &[iphone, xps], Some(xps), (AudioIdle, 10_000));
        assert_eq!(d.config.accessory, Some(pro));
    }
    #[test]
    fn idle_unworn_host_follows_fleet_to_keyless_paired_pods_and_claims_playback() {
        let (pro, max, gram) = (pro_a(), max_a(), addr(1));
        let mut d = rig("xps", 2, Some((5, 6)), Some(max));
        d.connect(Max2, 0).own(true, 50).wear(false, false, 100).step_back(at(100));
        d.tracked.insert(pro, Accessory::default());
        d.hb(gram, 1, 200).confirm_roster(at(200).mono);
        d.effects.queued.clear();
        d.hr_acc(pro, (gram, 2), &[gram], Some(gram), (AudioIdle, 300));
        assert_eq!(d.config.accessory, Some(pro));
        assert!(has!(d.fx, Ef::Disconnect { accessory } if *accessory == max));
        d.players(&[(BRAVE, false)], 400).play(true, 500);
        assert!(d.wants() && d.connection.stage().is_opening());
    }
    #[test]
    fn presence_never_adopts_unknown_member_while_signed_roster_sync_and_revocation_work() {
        let mbp = A::parse("70:13:84:E6:89:84").unwrap();
        let iphone = A::parse("28:02:2E:BF:7F:7D").unwrap();
        let mut g = rig("gram", 2, Some((5, 6)), None);
        g.apple_labels.extend([(mbp, "MacBook Pro".into()), (iphone, "iPhone".into())]);
        let keys = g.fleet_keys().unwrap();
        g.effects.queued.clear();
        let unauth = presence::advertise_setup(mbp, "omarchy-mbp", at(0).unix, Some(true)).unwrap();
        for (pkt, ms) in [(unauth, 0), (bcn!(&keys, mbp, 8, 1, 1_000), 1_000)] {
            assert!(!has!(g.ad(pkt, ms).fx, Ef::WriteKeyring { .. }));
            assert!(!g.membership.contains(mbp));
        }
        let admin1 = admin_for(5);
        let e2 = fl_m(5, 7, 2, 2_000, &[(addr(1), "xps"), (addr(2), "gram"), (mbp, "omarchy-mbp")]);
        let deliver = |d: &mut Rig, ms| {
            let l = Letter::RosterSync { envelope: e2.raw_envelope.clone() };
            d.deliver_wire(addr(1), l, None, at(ms));
            find_fx!(d.tick(ms).fx, Ef::WriteKeyring { id, fleet, .. } if fleet.epoch == 2 && fleet.member(mbp).is_some() => *id).unwrap()
        };
        let fail_id = deliver(&mut g, 2_000);
        assert!(!g.membership.contains(mbp));
        assert!(!g.ev(kr_res(fail_id, false, false), 2_000).membership.contains(mbp));
        let ok_id = deliver(&mut g, 2_500);
        g.ev(kr_res(ok_id, true, false), 2_500);
        assert!(g.membership.contains(mbp) && !g.apple_labels.contains_key(&mbp));
        assert_eq!(g.apple_labels.get(&iphone).map(String::as_str), Some("iPhone"));
        assert!(has!(g.fx, Ef::StoreDevices(_)));
        let admin2 = AdminKeypair::from_secret([202; 32]);
        let link = RotLink::sign(FleetId::new([5; 16]), &admin1, admin2.public());
        let e3 = fleet_at((5, 8, 3, 3_000), &admin2, vec![link.clone()], &pair());
        assert!(open_envelope(e3.raw_envelope.as_bytes(), &dev_key(mbp)).is_err());
        let mbp_rev = rev_n(e2.id, 3, mbp, &admin1, vec![]);
        let sealed = mbp_rev.seal_for(dev_key(mbp).public()).unwrap();
        let rw =
            crate::fleet::cppmsg::encode("xps", &Letter::Revoked(sealed.clone()), None).unwrap();
        assert!(!rw.windows(16).any(|w| w == e2.id.bytes()));
        assert!(!rw.windows(32).any(|w| w == admin1.public()));
        let per = kr::decode(&kr::encode(&e3), &dev_key(addr(2))).unwrap();
        let mut xps = rig("xps", 1, None, None);
        xps.restore_fleet(e2.clone());
        xps.set_admin_session(Some(admin_ses(&admin1, 211)), true);
        let drp = Some((mbp, Some(sealed.clone())));
        xps.apply_rotated(per, Some(admin_ses(&admin2, 212)), true, false, false, drp, at(3_000));
        assert!(!xps.admin_unlocked());
        xps.confirm_roster(at(3_000).mono);
        assert!(xps.admin_unlocked() && !xps.membership.contains(mbp));
        assert_eq!(xps.saved_fleet().unwrap().epoch, 3);
        assert!(!has!(xps.effects.queued, Ef::DeleteKeyringItem { item: KClean::AdminKey, .. }));
        xps.outbox.clear();
        let f3 = xps.saved_fleet().unwrap();
        let dh = dev_key(addr(2)).diffie_hellman(dev_key(addr(1)).public()).unwrap();
        let vp = RosterAckProof::sign(&f3.keys(), 3, &f3.envelope_hash(), addr(2), addr(1), &dh);
        let forged = RosterAckProof { mac: [0; 16], ..vp }.seal_wire(&f3.keys()).unwrap();
        assert!(!xps.on_roster_ack(addr(2), forged) && xps.roster_sync_sent.contains_key(&addr(2)));
        let vs = vp.seal_wire(&f3.keys()).unwrap();
        assert!(!xps.on_roster_ack(mbp, vs.clone()) && xps.on_roster_ack(addr(2), vs));
        assert!(!xps.roster_sync_sent.contains_key(&addr(2)));
        assert!(xps.membership.peer_epoch_confirmed(addr(2)));
        let old = fkeys(5, 7);
        for (seq, ms) in [(1, 10_000), (2, 45_000)] {
            xps.ad(bcn!(&old, addr(2), 4, seq, ms), ms);
            assert!(!xps.roster_sync_sent.contains_key(&addr(2)));
        }
        xps.membership.clear_peer_epoch_confirmed(Some(addr(2)));
        xps.ad(bcn!(&old, addr(2), 4, 3, 50_000), 50_000);
        assert!(xps.roster_sync_sent.contains_key(&addr(2)));
        xps.ad(bcn!(&old, mbp, 4, 1, 10_000), 10_000);
        assert!(has!(xps.fx, Ef::Send { to, .. } if *to == mbp));
        let mut md = rig_a("mbp", mbp);
        md.restore_fleet(e2.clone());
        md.membership.set_locked(true);
        assert!(!md.apply_revoked(sealed.clone(), at(10_000).mono));
        md.membership.set_locked(false);
        let seal = |r: Rev| r.seal_for(dev_key(mbp).public()).unwrap();
        for bad in [
            seal(Rev { epoch: 2, ..mbp_rev.clone() }),
            seal(Rev { signature: [0; 64], ..mbp_rev }),
            seal_rev(e2.id, 4, mbp, &admin2, vec![]),
        ] {
            assert!(!md.apply_revoked(bad, at(10_000).mono));
        }
        assert!(!g.apply_revoked(sealed, at(10_000).mono) && g.membership.fleet().is_some());
        assert!(md.apply_revoked(seal_rev(e2.id, 4, mbp, &admin2, vec![link]), at(10_000).mono));
        assert!(md.membership.fleet().is_some() && !md.has_keys());
        let fid1 = md.tick(10_000).rev_id(4);
        md.ev(In::RevocationPersisted { id: fid1, ok: false }, 10_100);
        assert!(md.membership.fleet().is_some() && !md.has_keys() && md.revocation_pending());
        assert!(!has!(md.tick(10_500).fx, Ef::PersistRevocation { .. }) && !md.has_keys());
        let fid2 = md.tick(11_200).rev_id(4);
        assert!(fid2 != fid1 && !md.has_keys());
        md.ev(In::RevocationPersisted { id: fid2, ok: true }, 11_300);
        assert!(md.membership.fleet().is_none() && !md.revocation_pending());
        assert!(md.apply_fleet_with_admin(e2, None).is_err());
        let mut ren = rig("omarchy-mbp", 1, None, None);
        let m = [(addr(1), "dmac-apple-macbookpro"), (mbp, "omarchy-mbp")];
        ren.restore_fleet(fl_m(5, 6, 1, 100, &m));
        let val: Value = serde_json::from_str(&ren.status_line(at(2_000))).unwrap();
        let row =
            val["devices"].as_array().unwrap().iter().find(|d| d["address"] == addr(1).display());
        assert_eq!(row.unwrap()["label"], "omarchy-mbp");
    }
    #[test]
    fn replayed_sealed_presence_cannot_roll_back_member_label_and_mismatched_route_is_unavailable()
    {
        let (local, peer, pods_a, pods_b) = (addr(1), addr(2), addr(10), addr(11));
        let mut d = rig("xps", 1, None, Some(pods_a));
        d.restore_fleet(fl_m(1, 9, 1, 100, &[(local, "xps"), (peer, "gram-new")]));
        let keys = d.fleet_keys().unwrap();
        d.ad(bcn!(&keys, peer, 5, 2, 1_000), 1_000);
        assert!(!has!(d.ad(bcn!(&keys, peer, 5, 1, 0), 1_000).fx, Ef::WriteKeyring { .. }));
        let ts = d.routing_session(Some(FleetId::new([1; 16])));
        let g = d.connection.generation;
        d.connection.mark_ready(g);
        let msg = route_req((peer, local, pods_b), (5, ts), 42, 2_000);
        assert!(!d.ad(route_air::advertise(&msg, &keys).unwrap(), 2_000).effects.drop_link);
        let rep = find_fx!(d.fx, Ef::Advertise(b) => route_air::read(b, &keys)).flatten();
        assert_eq!(rep.map(|m| (m.kind, m.result)), Some((RK::Admission, Ans::Unavailable)));
    }
    #[test]
    fn playback_promoting_worn_secondary_airpods_claims_preference_for_promoted_pair() {
        let (mut d, _pro, max) = secondary_max_daemon(true);
        assert_eq!(d.play(true, 1_000).tick(1_500).config.accessory, Some(max));
        assert!(d.preferred_connection_allowed() && d.wants());
        assert!(d.connection.stage().is_attempting());
    }
    #[test]
    fn putting_on_secondary_airpods_while_playing_on_speakers_promotes_and_connects() {
        let (mut d, pro, max) = secondary_max_daemon(false);
        d.spk_audio("audio_effect.j316-convolver", 1, "brave", "brave", 0);
        assert_eq!(d.play(true, 0).tick(35_000).config.accessory, Some(pro));
        let rpa = air::rpa_for_irk(&[0x22; 16], [0x51, 0x22, 0x33]);
        d.prox(rpa, &[7, 0x19, 1, 0x2D, 0x20, 0x23, 0xFF, 0xFF, 0xFF, 0, 8], 36_000).tick(36_200);
        assert_eq!(d.config.accessory, Some(max));
        assert!(d.preferred_connection_allowed() && d.wants());
        assert!(d.connection.stage().is_attempting());
    }
    #[test]
    fn putting_on_disconnected_airpods_while_playing_on_speakers_routes_unless_outside_playing() {
        let (xps, iphone, max) = (addr(2), addr(3), addr(11));
        let mut d = rig("mbp", 1, Some((1, 9)), Some(max));
        let keys = d.fleet_keys().unwrap();
        d.players(&[], 0).accessory.model = Max2;
        d.accessory.note_advertisement(at(0).mono, air::BleLinkState::from_raw(8));
        d.accessory.note_head_worn(false, at(0).mono);
        d.note_ears(at(0).mono);
        d.activity_preference.note_local(keys.id, max, xps, at(0).unix);
        d.hb(xps, 1, 0).spk_audio("audio_effect.j316-convolver", 1, "brave", "brave", 0);
        d.play(true, 0).tick(35_000).confirm_roster(at(35_000).mono);
        d.hb(xps, 2, 35_000).hr((xps, 3), &[iphone, xps], Some(iphone), Plain, 35_000);
        d.accessory.note_head_worn(true, at(35_000).mono);
        d.note_ears(at(35_000).mono);
        assert_eq!(d.tick(35_200).routing.phase, Phase::Idle);
        d.accessory.note_advertisement(at(37_000).mono, air::BleLinkState::from_raw(8));
        d.hr((xps, 4), &[iphone, xps], Some(iphone), AudioIdle, 37_000).tick(37_200);
        assert!(d.preferred_connection_allowed() && d.wants());
        assert_eq!((d.routing.phase, d.routing.peer), (Phase::WaitingAdmission, Some(xps)));
    }
    #[test]
    fn activity_while_peer_plays_or_briefly_paused_does_not_steal_ownership_or_preference() {
        let (pods, local, mbp) = (addr(9), addr(1), addr(2));
        let mut xps = rig("xps", 1, Some((3, 0x11)), Some(pods));
        xps.connect(Max2, 0).cmd(Cmd::HandoffRelease, 0);
        xps.activity_preference.note_local([3; 16], pods, mbp, at(100).unix);
        xps.seat(&[local, mbp], Some(mbp), 100).own(false, 100).pp(mbp, true, 100);
        let check = |d: &mut Rig, ms, rep, cl, pref| {
            d.cmd(Cmd::Activity, ms);
            assert_eq!((d.reply(), d.claims()), (Some(rep), cl));
            assert_eq!(d.preferred_connector().map(|r| r.owner), Some(pref));
        };
        check(&mut xps, 1_000, "ignored\n", false, mbp);
        assert!(!xps.pp(mbp, false, 3_000).claims() && !xps.tick(3_500).claims());
        check(&mut xps, 6_000, "ignored\n", false, mbp);
        check(&mut xps, 19_000, "accepted\n", true, local);
    }
    #[test]
    fn idle_non_owner_crown_play_repauses_without_stealing_while_local_play_claims() {
        let (local, mbp) = (addr(1), addr(2));
        let mut xps = rig("xps", 1, Some((3, 0x11)), Some(addr(9)));
        xps.connect(Max2, 0).players(&[(BRAVE, false)], 0).seat(&[local, mbp], Some(mbp), 100);
        xps.own(false, 100).pp(mbp, false, 100).desk_idle(true, 200).play(true, 1_000);
        assert!(!xps.claims() && !xps.wants() && !xps.paused());
        xps.spk_audio(SPK, 7, "Chromium", "brave", 1_020);
        assert!(has!(xps.fx, Ef::MuteStreams(t) if t == &[StreamTarget { id: 7, generation: 7 }]));
        assert!(!xps.audible(7, 1_050).claims() && !xps.wants());
        assert!(xps.tick(1_150).paused() && !xps.claims());
        assert!(!xps.wants() && !xps.audio.local_playing);
        assert!(has!(xps.tick(1_700).fx, Ef::Restore(s) if s.iter().any(|s| s.id == 7)));
        assert!(!xps.play(false, 1_750).play(true, 2_000).claims());
        assert!(xps.desk_idle(false, 2_020).wants() && xps.claims() && xps.paused());
        xps.play(false, 2_040).sinks("pods", vec![pods_o("pods", addr(9))], 2_100);
        assert!(!xps.resumed() && xps.own(true, 3_200).act_tx(3_250).resumed());
    }
    #[test]
    fn stem_pause_reasserts_resumes_and_expires_after_pause_hold() {
        let (mut mbp, xps, _) = ready_restarted_max2(false);
        assert!(!mbp.play(false, 1_000).claims() && mbp.tick(1_850).claims());
        assert!(mbp.pp(xps, true, 2_000).pp(xps, false, 2_150).tick(2_650).resumed());
        let (mut mbp, xps, _) = ready_restarted_max2(false);
        let h = 1_000 + PAUSE_OWNERSHIP_HOLD_MS;
        mbp.play(false, 1_000).tick(1_850).tick(h + 100);
        mbp.pp(xps, true, h + 500).pp(xps, false, h + 650);
        assert!(!has!(mbp.tick(h + 1_500).fx, Ef::ResumePlayers(_)));
        assert!(ready_restarted_max2(true).0.tick(150).wants());
    }
    #[test]
    fn ble_streaming_expires_and_nearby_hear_keeps_ble_placement_mutable() {
        let mut acc = Accessory::default();
        acc.note_advertisement(MonoMs(1_000), air::BleLinkState::from_raw(5));
        assert!(acc.ble_streaming());
        acc.expire(MonoMs(1_000 + BLE_LINK_TTL_MS), false);
        assert!(acc.ble_streaming());
        acc.expire(MonoMs(1_000 + BLE_LINK_TTL_MS + 1), false);
        assert!(!acc.ble_streaming() && acc.ble.as_fresh().is_none());
        let mut nearby = Nearby::default();
        let pkt = prox_pkt(&[7, 0x19, 1, 0x14, 0x20, 0x75, 0xaa, 0xb8, 0x31]);
        assert!(nearby.hear(addr(9), &pkt, MonoMs(1_000)));
        let mut rep = nearby.selected_report(MonoMs(1_000)).unwrap();
        assert!(!rep.left_placement.as_fresh().is_some_and(|p| p.from_control));
        for (in_ear, in_case, ms) in [(true, false, 2_000), (false, true, 3_000)] {
            rep.note_ble_placement(false, Some(in_ear), Some(in_case), MonoMs(ms));
            assert_eq!(rep.left_placement.as_fresh().and_then(|p| p.in_ear), Some(in_ear));
        }
    }
    #[test]
    fn secret_debug_redacts_keys_and_passphrases_and_session_admin_avoids_spurious_clear() {
        let sb = SecretBytes::new(b"SUPER_SECRET_IRK_BYTES".to_vec());
        let es = format!("{:?}", Ef::WriteSecret { name: "accessory-keys".into(), bytes: sb });
        let pw = SecretText::new("my-top-secret-pw".into());
        let cs =
            format!("{:?}", FleetCommand::AdminUnlock { passphrase: pw, stay_signed_in: false });
        assert!(!es.contains("SUPER_SECRET") && es.contains("redacted"));
        assert!(!cs.contains("my-top-secret-pw") && cs.contains("redacted"));
        let (a1, a2) = (admin_for(5), admin_for(6));
        let (f1, lk) =
            (fl_m(5, 1, 1, 1_000, &pair()), RotLink::sign(FleetId::new([5; 16]), &a1, a2.public()));
        let f2 = fleet_at((5, 2, 2, 2_000), &a2, vec![lk], &pair());
        for persist in [false, true] {
            let mut d = rig("xps", 1, None, None);
            d.restore_fleet(f1.clone());
            d.set_admin_session(Some(admin_ses(&a1, 1)), persist);
            d.effects.queued.clear();
            d.restore_fleet(f2.clone());
            assert!(!d.admin_unlocked());
            let first = find_fx!(d.effects.queued, Ef::DeleteKeyringItem { id, item: KClean::AdminKey } => *id);
            if persist {
                d.effects.queued.clear();
                assert_cleanup_retries(&mut d, KClean::AdminKey, first.unwrap(), 1_000);
            } else {
                assert!(first.is_none());
            }
        }
    }
    #[test]
    fn higher_epoch_revocation_during_in_flight_persist_is_persisted_before_clearing() {
        let (mbp, admin, mut d) = (addr(3), admin_for(5), rig("mbp", 3, None, None));
        let e2 = fl_m(5, 7, 2, 2_000, &[(addr(1), "xps"), (mbp, "omarchy-mbp")]);
        d.restore_fleet(e2.clone());
        assert!(d.apply_revoked(seal_rev(e2.id, 3, mbp, &admin, vec![]), at(1_000).mono));
        let id3 = d.tick(1_000).rev_id(3);
        assert!(d.apply_revoked(seal_rev(e2.id, 5, mbp, &admin, vec![]), at(1_100).mono));
        let id5 = d.ev(In::RevocationPersisted { id: id3, ok: true }, 1_200).rev_id(5);
        assert!(d.revocation_pending() && d.membership.fleet().is_some() && id5 != id3);
        d.ev(In::RevocationPersisted { id: id5, ok: true }, 1_300);
        assert!(!d.revocation_pending() && d.membership.fleet().is_none());
    }
    #[test]
    fn keyring_loaded_merges_accessory_keys_and_ignores_late_invalid_when_unlocked() {
        let (mut d, a1, a2, k1, k2) =
            (Rig::bare("xps"), addr(10), addr(11), acc_keys(1, 2), acc_keys(3, 4));
        d.membership.accessory_keys.insert(a2, k2.clone());
        d.keyring_loaded(Load::Invalid("stale corrupt".into()), None, vec![]);
        assert!(!d.membership.is_unavailable());
        d.membership.mark_unavailable(false);
        d.effects.queued.clear();
        let load = Load::Missing { device_key: dev_key(addr(1)) };
        d.keyring_loaded(load, Some(BTreeMap::from([(a1, k1.clone())])), vec![]);
        assert_eq!(d.membership.accessory_keys.get(&a1), Some(&k1));
        assert_eq!(d.membership.accessory_keys.get(&a2), Some(&k2));
        assert!(has!(d.effects.queued, Ef::WriteSecret { name, .. } if name == KEYS_ITEM));
    }
    #[test]
    fn suspended_member_retires_all_queued_letters_and_emits_no_advertisements() {
        let (mbp, admin, mut d) = (addr(3), admin_for(5), rig("mbp", 3, None, None));
        let e2 = fl_m(5, 7, 2, 2_000, &[(addr(1), "xps"), (mbp, "omarchy-mbp")]);
        d.restore_fleet(e2.clone());
        d.send(addr(1), Letter::RosterSync { envelope: e2.raw_envelope.clone() });
        assert!(has!(d.tick(2_000).fx, Ef::Advertise(_)));
        assert!(d.apply_revoked(seal_rev(e2.id, 3, mbp, &admin, vec![]), at(2_100).mono));
        assert!(has!(d.tick(2_200).fx, Ef::ReleaseAir) && !has!(d.fx, Ef::Advertise(_)));
        for ms in [2_500, 3_000, 5_000, 10_000] {
            assert!(!has!(d.tick(ms).fx, Ef::Advertise(_)), "suspended advertised at {ms}ms");
        }
    }
    #[test]
    fn roster_commit_succeeds_independently_of_legacy_v1_cleanup_and_retries_cleanup() {
        let mut d = rig("xps", 1, None, None);
        let id = d.next_write_id();
        d.queue_keyring_write(enr(id, InvitationId::new([0x44; 16]), fl(5, 6)));
        d.effects.queued.clear();
        assert!(d.ev(kr_res(id, true, true), 1_000).membership.fleet().is_some());
        let cid =
            find_fx!(d.fx, Ef::DeleteKeyringItem { id, item: KClean::LegacyV1 } => *id).unwrap();
        assert_cleanup_retries(&mut d, KClean::LegacyV1, cid, 1_100);
    }
    #[test]
    fn forget_and_unpaired_remove_stored_accessory_keys_and_tracked_state() {
        let (p1, p2) = (addr(20), addr(21));
        let mut d = rig("xps", 1, None, Some(p1));
        d.membership.accessory_keys.extend([(p1, acc_keys(1, 2)), (p2, acc_keys(3, 4))]);
        d.tracked.insert(p2, Accessory::default());
        d.ev(In::Unpaired { address: p2 }, 1_000);
        assert!(!d.membership.accessory_keys.contains_key(&p2) && !d.tracked.contains_key(&p2));
        assert!(d.membership.accessory_keys.contains_key(&p1));
        assert!(has!(d.fx, Ef::WriteSecret { name, .. } if name == KEYS_ITEM));
        d.cmd(Cmd::Forget, 2_000);
        assert!(d.membership.accessory_keys.is_empty() && d.config.accessory.is_none());
        let empty = Some(BTreeMap::new());
        assert!(
            has!(d.fx, Ef::WriteSecret { name, bytes } if name == KEYS_ITEM && kr::decode_keys(bytes) == empty)
        );
    }
    #[test]
    fn sole_member_waits_for_its_own_controller_and_device_key() {
        let (local, solo, mut d) =
            (addr(1), fl_m(5, 6, 1, 100, &[(addr(1), "xps")]), Rig::bare("xps"));
        d.set_device_key(dev_key(local));
        d.restore_saved_fleet(solo.clone(), None);
        assert!(!d.has_keys() && !d.ev(In::Controller(addr(2)), 100).has_keys());
        assert!(d.ev(In::Controller(local), 200).has_keys() && !d.reval());
        let mut other = rig("other", 1, None, None);
        other.set_device_key(dev_key(addr(2)));
        other.restore_saved_fleet(solo, None);
        assert!(!other.has_keys());
    }
    #[test]
    fn suspended_member_relays_only_its_saved_envelope_to_a_lagging_member() {
        let (peer, now) = (addr(2), at(1_000));
        let mut saved = fl_m(5, 7, 2, 200, &pair());
        saved.old_keys.push_back(GroupKey::new([6; 32]));
        let (old, mut d) = (fkeys(5, 6), rig("xps", 1, None, None));
        let pres = |a| bcn!(&old, a, 4, 1, 1_000);
        d.restore_saved_fleet(saved.clone(), None);
        assert!(!d.check_stale_epoch_presence(&pres(addr(3)), now) && d.outbox.is_empty());
        let stale = pres(peer);
        assert!(d.check_stale_epoch_presence(&stale, now));
        assert!(d.check_stale_epoch_presence(&stale, now));
        let env = &saved.raw_envelope;
        assert!(
            matches!(d.outbox.as_slice(), [(to, Letter::RosterSync { envelope })] if *to == peer && envelope == env)
        );
        assert!(!d.has_keys());
        let mut locked = rig("xps", 1, None, None);
        locked.restore_saved_fleet(saved, None);
        locked.membership.mark_unavailable(false);
        assert!(!locked.check_stale_epoch_presence(&stale, now) && locked.outbox.is_empty());
    }
    #[test]
    fn startup_restored_fleet_requires_fresh_membership_confirmation_before_activating() {
        let (xps, mbp, mut d) = (addr(1), addr(3), rig("mbp", 3, None, None));
        let f = fl_m(5, 6, 1, 100, &[(xps, "xps"), (mbp, "mbp")]);
        let (keys, env) = (f.keys(), f.raw_envelope.clone());
        d.restore_saved_fleet(f, None);
        assert!(d.reval() && !d.fleet_active() && !d.has_keys());
        fleet_flags!(d, 1_000, false, true);
        assert!(d.outbox.is_empty() && d.apply_roster_sync(xps, env, at(1_200)));
        assert!(d.outbox.is_empty());
        d.ad(bcn!(&keys, xps, 9, 1, 1_500), 1_500);
        assert!(d.reval() && !d.has_keys() && !d.membership.peer_epoch_confirmed(xps));
        let (cid, out_b) = (d.dec_ch(xps, 1_500).0, d.ad_bytes().to_vec());
        let (mut peer, saved) = (rig("xps", 1, None, None), d.saved_fleet().unwrap());
        peer.restore_saved_fleet(saved.clone(), None);
        let receipt = peer.sign_sealed_roster_ack(&saved, mbp, d.device_key.public()).unwrap();
        assert!(!d.on_roster_ack(xps, receipt) && !d.has_keys());
        assert!(!peer.ad(out_b, 1_600).has_keys());
        let reply = peer.ad_bytes().to_vec();
        assert!(d.ad(reply.clone(), 1_700).has_keys());
        assert_eq!(d.status_value(at(1_700))["fleet"]["enrolled"], true);
        d.restore_saved_fleet(saved, None);
        d.tick(1_800);
        let tag =
            FleetBeacon::decode(&reply, &keys, Some(mbp), at(1_600).unix).unwrap().proofs[0].tag;
        let b = bcn!(&keys, xps, 9, 99, 1_900, proofs: vec![proof(1, cid, tag)]);
        assert!(!d.ad(b, 1_900).has_keys());
    }
    #[test]
    fn startup_confirmation_requires_the_challenged_peer_exact_roster_and_live_request() {
        let (peer, local, other, mut d) = (addr(1), addr(2), addr(3), rig("gram", 2, None, None));
        let (saved, diff) = (fl_trio(5, 6), fl_trio(5, 6));
        assert_ne!(diff.envelope_hash(), saved.envelope_hash());
        let keys = saved.keys();
        d.restore_saved_fleet(saved.clone(), None);
        let ((cid, nonce), idx) = (d.ch(0), saved.member_index(local).unwrap());
        let cases = [
            (1, 200, mk_proof(&saved, other, local, &nonce)),
            (2, 300, mk_proof(&diff, peer, local, &nonce)),
        ];
        for (seq, ms, tag) in cases {
            let p = vec![proof(idx, cid, tag)];
            assert!(!d.ad(bcn!(&keys, peer, 4, seq, ms, proofs: p), ms).has_keys());
        }
        assert!(!d.prove(peer, (cid, nonce), 3, 60_000).has_keys());
    }
    #[test]
    fn startup_trio_requires_fresh_confirmation_from_every_other_member() {
        let (xps, gram, mut d) = (addr(1), addr(2), rig("mbp", 3, None, None));
        d.restore_saved_fleet(fl_trio(5, 6), None);
        let ch1 = d.ch(100);
        assert!(!d.prove(gram, ch1, 1, 200).fleet_active() && !d.has_keys());
        fleet_flags!(d, 200, false, true);
        let after = 200 + CONFIRMATION_LEASE_MS + 1;
        d.expire_fleet(at(after).mono);
        let ch2 = d.ch(after);
        assert!(!d.prove(xps, ch2, 1, after + 100).fleet_active());
        assert!(d.prove(gram, ch2, 2, after + 200).fleet_active() && d.has_keys());
    }
    #[test]
    fn confirmation_deadline_is_measured_from_request_even_with_a_late_reply() {
        let (peer, mut d) = (addr(2), rig("xps", 1, None, Some(addr(9))));
        d.restore_saved_fleet(fl(5, 6), None);
        let ch = d.ch(0);
        d.prove(peer, ch, 1, 5_900);
        assert!(d.is_fleet_peer(peer) && d.admin_unlock_target(at(5_900)).is_ok());
        assert!(d.connect(Max2, 28_000).tick(29_999).ready() && d.has_keys());
        assert!(!d.cmd(Cmd::Status, 30_000).has_keys() && !d.is_fleet_peer(peer));
        assert!(d.admin_unlock_target(at(30_000)).is_err());
        assert_eq!(d.status_value(at(30_000))["fleet"]["revalidating"], true);
        assert!(d.ready() && d.saved_fleet().is_some());
        assert!(!has!(d.fx, Ef::Disconnect { .. } | Ef::PausePlayers(_)));
    }
    #[test]
    fn suspend_discards_membership_confirmations_and_outstanding_challenges() {
        let mut d = rig("xps", 1, Some((5, 6)), None);
        let cid = d.ch(15_000).0;
        assert!(!d.ev(In::Suspend, 15_010).ev(In::Resume, 15_020).fleet_active());
        assert!(d.membership.confirm_peer_broadcast(addr(2), cid, at(15_030).mono).is_none());
        d.confirm_roster(at(15_040).mono);
        assert!(d.fleet_active());
    }
    #[test]
    fn startup_successor_requires_commit_and_its_own_confirmation() {
        let (mut d, saved) = (rig("gram", 2, None, None), fl(5, 6));
        d.restore_saved_fleet(saved.clone(), None);
        d.apply_fleet_with_admin(saved, None).unwrap();
        assert!(!d.has_keys());
        assert!(!d.apply_roster_sync(addr(1), fl_m(5, 6, 1, 500, &pair()).raw_envelope, at(500)));
        let next = fl_m(5, 7, 2, 900, &pair());
        for ok in [false, true] {
            assert!(d.apply_roster_sync(addr(1), next.raw_envelope.clone(), at(1_000)));
            let id = d.pending_write.as_ref().unwrap().write_id().unwrap();
            assert!(!d.has_keys());
            d.finish_keyring_write(id, ok, false, false, at(1_000).mono);
            assert!(!d.fleet_active() && !d.has_keys());
            assert_eq!(d.saved_fleet().unwrap().epoch, if ok { 2 } else { 1 });
        }
        d.confirm_roster(at(1_500).mono);
        assert!(d.fleet_active());
    }
    #[test]
    fn same_epoch_roster_swap_rebuilds_confirmations_and_retires_old_traffic() {
        let (xps, gram, mbp, mut d) = (addr(1), addr(2), addr(3), rig("xps", 1, None, None));
        let (initial, winning) = (fl_m(5, 6, 2, 1_000, &pair()), fl_m(5, 6, 2, 2_000, &trio()));
        assert_eq!((initial.epoch, &initial.key), (winning.epoch, &winning.key));
        assert_ne!(initial.envelope_hash(), winning.envelope_hash());
        let adm = Some(UnlockedAdmin::session(admin_ses(&admin_for(5), 215), at(1_000).mono));
        d.apply_fleet_with_admin(initial, adm).unwrap();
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
        assert!(!d.fleet_active() && !d.has_keys() && !d.admin_unlocked());
        assert!(!d.membership.peer_epoch_confirmed(gram) && has!(d.effects.queued, Ef::ReleaseAir));
        fleet_flags!(d, 2_000, false, true);
        let ch = d.ch(2_100);
        assert!(!d.prove(gram, ch, 1, 2_200).fleet_active());
        assert!(!d.has_keys() && !d.admin_unlocked());
        assert!(d.prove(mbp, ch, 1, 2_400).fleet_active() && d.has_keys() && d.admin_unlocked());
    }
    #[test]
    fn shared_key_presence_cannot_populate_peer_current_epoch_seen_or_prune_chain() {
        let (gram, mbp, a1, a2) = (addr(2), addr(3), admin_for(5), admin_for(6));
        let lk = RotLink::sign(FleetId::new([5; 16]), &a1, a2.public());
        let mut d = rig("xps", 1, None, None);
        d.restore_saved_fleet(fleet_at((5, 7, 2, 2_000), &a2, vec![lk], &trio()), None);
        d.confirm_roster(at(2_000).mono);
        d.on_admin_unlocked(admin_ses(&a2, 206), false, at(2_000));
        d.membership.clear_peer_epoch_confirmed(None);
        assert!(!d.hb(gram, 1, 2_100).membership.peer_epoch_confirmed(gram));
        assert!(!d.rotation_target(Some(mbp), false, None, at(2_200)).unwrap().prune_chain);
    }
    #[test]
    fn keyring_lock_while_revalidating_retires_traffic_and_missing_load_never_resurrects_fleet() {
        let (xps, gram, mut d) = (addr(1), addr(2), rig("xps", 1, None, None));
        d.restore_saved_fleet(fl(5, 6), None);
        assert!(!d.fleet_active() && d.reval());
        d.outbound.push(gram, b"sync".to_vec(), RepeatKind::RosterSync);
        d.outbound.note_source(xps, || Some([7; 8]));
        assert!(matches!(d.outbound.due(at(100).mono), Duty::Publish(_)));
        assert!(has!(d.ev(In::KeyringLocked(true), 200).fx, Ef::ReleaseAir));
        assert!(d.membership.is_unavailable());
        let load = Load::Missing { device_key: dev_key(xps) };
        d.ev(In::KeyringLoaded { load, keys: None, revocations: vec![] }, 300);
        assert!(!d.membership.is_unavailable() && d.saved_fleet().is_none());
    }
    #[test]
    fn session_only_admin_expires_on_ttl_suspend_and_keyring_lock() {
        let mut d = rig("xps", 1, Some((5, 6)), None);
        let (ses, exp) = (admin_ses(&admin_for(5), 215), 1_000 + ADMIN_SESSION_TTL_MS);
        assert!(d.on_admin_unlocked(ses.clone(), false, at(1_000)) && d.admin_unlocked());
        d.confirm_roster(at(exp - 1_000).mono);
        assert!(d.tick(exp - 1).admin_unlocked() && !d.tick(exp).admin_unlocked());
        let cases = [
            (100, In::Suspend, In::Resume),
            (500, In::KeyringLocked(true), In::KeyringLocked(false)),
        ];
        for (off, down, up) in cases {
            assert!(d.on_admin_unlocked(ses.clone(), false, at(exp + off)));
            d.ev(down, exp + off + 100).ev(up, exp + off + 200);
            d.confirm_roster(at(exp + off + 300).mono);
            assert!(!d.admin_unlocked());
        }
    }
    #[test]
    fn roster_sync_rejects_revoked_and_unbound_rosters_before_keyring_write() {
        let (xps, gram, mbp, admin, fid) =
            (addr(1), addr(2), addr(3), admin_for(5), FleetId::new([5; 16]));
        let mut d = rig("xps", 1, Some((5, 6)), None);
        let (device_pk, notice) = (dev_key(xps).public(), rev_n(fid, 3, xps, &admin, vec![]));
        let rev = StoredRevocation { fleet_id: fid, device_pk, address: xps, notice };
        d.restore_revocations(vec![rev]);
        assert!(!d.apply_roster_sync(gram, fl_m(5, 7, 2, 200, &pair()).raw_envelope, at(300)));
        assert!(d.pending_write.is_none());
        let mut d2 = rig("xps", 1, Some((5, 6)), None);
        let mut body = fl_m(5, 7, 2, 200, &pair()).body;
        body.members[0].address = mbp;
        let raw = seal_envelope(&body, &GroupKey::new([7; 32]), &admin).unwrap();
        assert!(!d2.apply_roster_sync(gram, raw, at(300)) && d2.pending_write.is_none());
    }
    #[test]
    fn revocation_pending_hides_all_authority_in_status_and_rejects_late_rotation_and_unlock() {
        let (xps, gram, admin) = (addr(1), addr(2), admin_for(5));
        let (mut d, ses) = (rig("xps", 1, Some((5, 6)), Some(addr(9))), admin_ses(&admin, 215));
        assert!(d.on_admin_unlocked(ses.clone(), true, at(100)));
        d.remember_activity(at(100));
        let st = d.status_value(at(100));
        let f = &st["fleet"];
        assert_eq!((&f["admin_persisted"], &f["epoch"]), (&json!(true), &json!(1)));
        assert!(st["fleet_preference"].is_object());
        let rev = seal_rev(FleetId::new([5; 16]), 2, xps, &admin, vec![]);
        assert!(d.apply_revoked(rev, at(200).mono) && d.revocation_pending());
        assert!(d.membership.active_fleet().is_none() && d.check_rejoin(gram).is_err());
        assert!(d.is_fleet_revoked(&d.saved_fleet().unwrap()));
        let st = d.status_value(at(200));
        let f = &st["fleet"];
        assert_eq!((&f["enrolled"], &f["admin_unlocked"]), (&json!(false), &json!(false)));
        assert_eq!((&f["admin_persisted"], &f["epoch"]), (&json!(false), &json!(0)));
        assert!(st["fleet_preference"].is_null());
        assert!(!d.on_admin_unlocked(ses.clone(), true, at(200)));
        let lst = d.ev(In::KeyringLocked(true), 250).status_value(at(250));
        let devs = lst["devices"].as_array().cloned().unwrap_or_default();
        assert!(devs.iter().all(|r| r["address"] != gram.display()));
        assert!(lst["devices"].get(gram.display()).is_none());
        let next = fl_m(5, 8, 2, 300, &pair());
        assert!(!d.apply_rotated(next, Some(ses), true, false, false, None, at(300)));
        assert!(d.revocation_pending() && d.outbox.is_empty());
    }
    #[test]
    fn radio_quiet_and_retire_leave_zero_stale_challenges_or_route_replies() {
        let mut d = rig("xps", 1, Some((5, 6)), Some(addr(9)));
        d.route_air.reply = Some((addr(2), [1; 16], 1, (at(100).unix, vec![1, 2, 3])));
        assert!(d.ev(In::Suspend, 200).route_air.reply.is_none());
        assert!(!has!(d.tick(20_000).fx, Ef::Advertise(_)));
        assert!(has!(d.ev(In::Resume, 20_100).fx, Ef::Advertise(_)));
    }
    #[test]
    fn expired_peer_lease_rotates_broadcast_challenge_and_preserves_peer_proofs() {
        let (xps, gram, mbp, mut d) =
            (addr(1), addr(2), addr(3), rig("xps", 1, None, Some(addr(9))));
        let saved = fl_trio(5, 6);
        let keys = saved.keys();
        d.restore_saved_fleet(saved.clone(), None);
        let ch0 = d.tick(1_000).dec_ch(gram, 1_000);
        assert!(d.prove(gram, ch0, 1, 1_100).prove(mbp, ch0, 1, 1_100).fleet_active());
        let (cid1, n1) = d.tick(20_000).dec_ch(mbp, 20_000);
        let p = vec![proof(0, cid1, mk_proof(&saved, mbp, xps, &n1))];
        d.ad(bcn!(&keys, mbp, 3, 2, 20_100, challenge: bcn_ch(7, [42; 16], 0), proofs: p), 20_100);
        let exp = 1_000 + CONFIRMATION_LEASE_MS + 100;
        assert!(d.tick(exp).reval());
        let dec = d.dec(mbp, exp);
        assert!(dec.challenge.is_some() && dec.proofs.iter().any(|p| p.challenge_id == 7));
    }
    #[test]
    fn duplicate_route_request_during_pending_drop_link_never_replies_unavailable() {
        let (xps, gram, mbp, pods) = (addr(1), addr(2), addr(3), addr(9));
        let mut d = rig("gram", 2, None, Some(pods));
        d.restore_fleet(fl_trio(5, 6));
        d.hb(xps, 1, 1_000).connect(Max2, 1_100).seat(&[gram, mbp], Some(mbp), 1_200);
        d.pp(mbp, true, 1_200);
        let fid = d.active_fleet().map(|f| f.id);
        let gs = d.routing_session(fid);
        let req = route_req((xps, gram, pods), (xps.bytes()[0], gs), 1, 2_000);
        d.hear_route(req.clone(), at(2_000));
        assert!(d.routing_busy() && d.route_air.pending_admission.is_some());
        assert!(d.outbound.route.is_none());
        d.hear_route(req, at(2_500));
        assert!(d.routing_busy() && d.outbound.route.is_none());
    }
    #[test]
    fn airpods_max2_removal_hides_mic_and_rewear_restores_output_and_mic() {
        let sk = || pair_s(SPK, PODS_SINK, addr(9));
        let st = || vec![stream(10, PODS_SINK, "Brave", "brave")];
        let mut d = ready_max2("A3454");
        assert!(has!(d.fx, Ef::ShowMicrophone { .. }));
        d.audio(PODS_SINK, sk(), st(), 300).audible(10, 400).audio(PODS_SINK, sk(), st(), 500);
        assert!(d.mic(true, 500).wants() && d.microphone.capturing());
        for (p, s, t1, t2) in [(false, true, 1_000, 2_500), (false, false, 3_000, 3_500)] {
            assert!(!has!(d.wear(p, s, t1).fx, Ef::HideMicrophone));
            assert!(!has!(d.tick(t2).fx, Ef::HideMicrophone));
            assert!(d.wants() && d.microphone.capturing());
        }
        d.tick(4_000);
        assert!(!d.wants() && !d.microphone.capturing() && has!(d.fx, Ef::HideMicrophone));
        assert!(has!(d.fx, Ef::WriteControl { bytes, .. } if bytes.as_slice() == MIC_STOP));
        assert!(d.sink_set(SPK) && has!(d.fx, Ef::MoveStreams(m) if m.sink == SPK));
        d.ev(In::AudibleStreams(vec![]), 4_500).sinks(SPK, sk(), 4_500).wear(true, true, 6_000);
        assert!(d.wants() && d.session.intent == Intent::None && d.sink_set(PODS_SINK));
        assert!(has!(d.fx, Ef::ShowMicrophone { .. }));
    }
    #[test]
    fn manual_speaker_choice_survives_wear_but_rewear_overrides_even_across_link_drop() {
        let sk = || pair_s(SPK, PODS_SINK, addr(9));
        let st = |s| vec![stream(1, s, "Brave", "brave")];
        let mut d = ready_max2("A3454");
        d.audio(PODS_SINK, sk(), st(PODS_SINK), 300).play(true, 350);
        assert!(d.audio(PODS_SINK, sk(), st(PODS_SINK), 400).wants() && d.output.routed);
        assert!(d.audio(SPK, sk(), st(SPK), 1_000).is_manual() && !d.wants());
        assert!(has!(d.fx, Ef::HideMicrophone));
        d.wear(false, true, 2_000).wear(true, true, 3_500).play(false, 4_000).play(true, 4_500);
        assert!(d.is_manual() && !d.wants());
        d.play(false, 5_000).sinks(SPK, sk(), 5_100).wear(false, false, 6_000).tick(7_500);
        assert!(d.is_manual() && !d.wants());
        let g = d.connection.generation;
        d.ev(In::ControlSocket { up: false, generation: g }, 8_000);
        d.accessory.note_head_worn(true, at(9_000).mono);
        d.note_ears(at(9_000).mono);
        assert!(!d.is_manual() && d.connect(Max2, 11_000).own(true, 11_200).wants());
        assert!(has!(d.fx, Ef::ShowMicrophone { .. }) && d.sink_set(PODS_SINK));
    }
    #[test]
    fn manual_airpods_selection_in_audio_panel_claims_output_without_reverting_to_speakers() {
        let sk = || pair_s(SPK, PODS_SINK, addr(9));
        let mut d = ready_max2("A3454");
        d.step_back(at(300));
        assert!(!d.wants() && d.seat.stepped_aside() && !d.is_manual());
        d.sinks(SPK, sk(), 400).sinks(PODS_SINK, sk(), 1_000);
        assert!(d.wants() && !d.seat.stepped_aside() && !d.sink_set(SPK));
        assert!(d.wants() && !d.tick(2_000).sink_set(SPK));
        let mut d2 = rig("xps", 1, None, Some(addr(9)));
        d2.sinks(SPK, vec![spk_o(SPK)], 0).sinks(PODS_SINK, sk(), 1_000);
        assert!(!d2.wants() && d2.sink_set(SPK));
    }
    #[test]
    fn stayer_observes_peer_route_handover_and_clears_on_join_or_expiry() {
        let (xps, mbp, gram, pods) = (addr(1), addr(2), addr(3), addr(9));
        let mut d = rig("mbp", 2, None, Some(pods));
        d.restore_fleet(fl_m(3, 0x11, 1, 100, &[(xps, "xps"), (mbp, "mbp"), (gram, "gram")]));
        d.connect(Max2, 0).seat(&[mbp, xps], Some(mbp), 100);
        let req = route_req((gram, xps, pods), (7, [8; 16]), 42, 1_000);
        let ho = |d: &Rig| d.route_air.observed_handover.map(|h| (h.outgoing, h.incoming));
        let send = |d: &mut Rig, k, res, (s, t), ret, ms| {
            let mut m = req.clone();
            (m.kind, m.result, m.source, m.target, m.retain, m.sent) =
                (k, res, s, t, ret, at(ms).unix);
            d.hear_route(m, at(ms));
            ho(d)
        };
        assert_eq!(send(&mut d, RK::Request, Ans::Ok, (gram, xps), None, 1_000), Some((xps, gram)));
        let h = &status::project(&d, at(1_000))["fleet"]["routing"]["handover"];
        assert_eq!(h["outgoing"], xps.display());
        assert_eq!(h["incoming"], gram.display());
        assert_eq!(send(&mut d, RK::Admission, Ans::Busy, (xps, gram), None, 1_500), None);
        let adm_ok = send(&mut d, RK::Admission, Ans::Ok, (xps, gram), Some(mbp), 2_000);
        assert_eq!((adm_ok, ho(d.seat(&[mbp, gram], Some(mbp), 2_500))), (Some((xps, gram)), None));
        d.seat(&[mbp, xps], Some(mbp), 3_000);
        assert!(send(&mut d, RK::Request, Ans::Ok, (gram, xps), None, 3_000).is_some());
        assert_eq!(ho(d.tick(3_000 + OBSERVED_HANDOVER_MS)), None);
        let r = send(&mut d, RK::Connection, Ans::Ok, (gram, xps), Some(mbp), 20_000);
        assert_eq!((r, ho(d.seat(&[mbp, gram], Some(mbp), 20_500))), (Some((xps, gram)), None));
        let (dev4, mut obs) = (addr(4), rig("dev4", 4, None, Some(pods)));
        let m4 = [(xps, "xps"), (mbp, "mbp"), (gram, "gram"), (dev4, "dev4")];
        obs.restore_fleet(fl_m(3, 0x11, 1, 100, &m4));
        obs.hr((mbp, 1), &[mbp, xps], Some(mbp), AudioIdle, 1_000);
        obs.hear_route(RouteMessage { sent: at(1_500).unix, ..req }, at(1_500));
        assert_eq!(ho(&obs), Some((xps, gram)));
        assert_eq!(ho(obs.hr((mbp, 2), &[mbp, gram], Some(mbp), AudioIdle, 2_000)), None);
    }
    #[test]
    fn initial_solo_or_transient_pod_peers_never_ejects_retained_playing_peer() {
        let (xps, mbp, gram, pods) = (addr(1), addr(2), addr(3), addr(9));
        let mut d = rig("xps", 1, None, Some(pods));
        d.restore_fleet(fl_m(3, 0x11, 1, 100, &[(xps, "xps"), (mbp, "mbp"), (gram, "gram")]));
        d.hr((mbp, 1), &[gram, mbp], Some(mbp), Plain, 1_000);
        d.ev(In::Bluez(false), 1_100).ev(In::Bluez(true), 1_200).connect(Max2, 1_500);
        let Start::Sent { tx } = d.routing.start(gram) else { panic!("expected route start") };
        assert!(d.routing.admit(tx, Some(mbp)));
        let st = status::project(d.seat(&[mbp], Some(mbp), 1_600), at(1_600));
        assert_eq!(st["peer_list_updated_ms"], 0);
        assert_eq!(st["connected_peers"], json!([mbp.display()]));
        let st = status::project(d.seat(&[xps], None, 1_700), at(1_700));
        assert!(st["peer_list_updated_ms"].as_u64().unwrap_or(0) > 0);
        assert_eq!(st["connected_peers"], json!([mbp.display(), xps.display()]));
        assert!(d.seat(&[mbp, xps], Some(mbp), 1_900).selected.pod_peers.pair_seen);
        let st = status::project(d.seat(&[xps], None, 2_200), at(2_200));
        assert_eq!(st["connected_peers"], json!([xps.display()]));
    }
    #[test]
    fn paused_beacon_is_fail_closed_and_lazy_proof_removal_avoids_extra_tx() {
        let (xps, gram, pods) = (addr(1), addr(2), addr(9));
        let (fleet, mut d) = (fl_trio(3, 0x11), rig("xps", 1, None, Some(pods)));
        let keys = fleet.keys();
        d.set_air_channels(3);
        d.connect(Max2, 1_000).seat(&[xps], Some(xps), 1_100);
        d.restore_saved_fleet(fleet.clone(), None);
        assert!(d.reval());
        let dec = d.tick(1_200).dec(gram, 1_200);
        assert!(dec.challenge.is_some() && dec.roster.is_none());
        assert!(dec.activity.is_none() && dec.pod_state.is_none());
        let xch = dec.challenge.unwrap();
        let rs = Some(rsec(pods, &[gram], Some(gram), Plain, 1_300));
        let asec = Some(ActivitySection { accessory: pods, owner: gram, at: at(1_300).unix });
        let prf = vec![proof(0, xch.id, mk_proof(&fleet, gram, xps, &xch.nonce))];
        d.ad(bcn!(&keys, gram, 0x22, 1, 1_300, roster: rs, activity: asec, challenge: bcn_ch(1, [0x44; 16], 0), proofs: prf), 1_300);
        assert!(d.reval() && d.peers.fresh(at(1_300), pods).is_none());
        assert!(d.activity_preference.record(keys.id, pods).is_none());
        let d2 = d.dec(gram, 1_300);
        assert!(d2.roster.is_none() && d2.activity.is_none() && d2.pod_state.is_none());
        assert_eq!((d2.proofs.len(), d2.proofs[0].target_idx), (1, 1));
        let ack = bcn!(&keys, gram, 0x22, 2, 1_400, challenge: bcn_ch(1, [0x44; 16], 1));
        assert!(!has!(d.ad(ack, 1_400).fx, Ef::Advertise(_)));
        assert!(d.beacon_air.peer_challenges[&gram].acked);
    }
    #[test]
    fn early_transport_active_before_paired_reaches_streaming() {
        let (pods, mut d) = (addr(9), Rig::bare("mbp"));
        d.set_local_address(Some(addr(1)));
        d.ev(In::Transport { accessory: pods, active: true }, 0);
        d.ev(In::Paired { address: pods, name: "AirPods Max 2".into() }, 10);
        assert!(d.transport_active());
        let g = d.connection.generation;
        let s = sink(PODS_SINK, Some(pods), Some("a2dp-sink-sbc_xq"));
        let out = Output { state: SinkState::Running, ..s };
        d.ev(In::Bluez(true), 20).ev(In::ControlSocket { up: true, generation: g }, 30);
        d.obs(Obs::Ready, 40).own(true, 50);
        d.audio(PODS_SINK, vec![out], vec![stream(1, PODS_SINK, "Spotify", "")], 70);
        let svc = "org.mpris.MediaPlayer2.spotify".into();
        d.ev(In::Player { service: svc, playing: Some(true) }, 80);
        let p = d.lifecycle.progress();
        assert_eq!((p.state, p.waiting_for), (crate::pods::lifecycle::State::Streaming, ""));
    }
    #[test]
    fn activity_hands_over_seated_fleet_peer_while_iphone_plays_but_blocks_unseated_direct_open() {
        let (xps, iphone, pods) = (addr(1), addr(7), addr(9));
        let mut d = rig("gram", 2, Some((3, 0x11)), Some(pods));
        d.hold.mark_displaced(Displacement::BlockInputUntil(at(0).mono + OUTSIDE_PLAYING_HOLD_MS));
        d.hr((xps, 1), &[iphone, xps], Some(iphone), Plain, 0).cmd(Cmd::Activity, 100);
        assert_eq!((d.reply(), d.routing.phase), (Some("accepted\n"), Phase::WaitingAdmission));
        assert_eq!(d.routing.peer, Some(xps));
        assert!(d.session.pending_join.is_background());
        let mut d2 = rig("gram", 2, Some((3, 0x11)), Some(pods));
        d2.hold.mark_displaced(Displacement::BlockInputUntil(at(0).mono + OUTSIDE_PLAYING_HOLD_MS));
        d2.hb(xps, 1, 0);
        d2.accessory.ownership = Evidence::fresh(false, at(0).mono);
        let sr = SourceReport { local: false, kind: SourceKind::Media };
        d2.accessory.source = Evidence::fresh(sr, at(0).mono);
        d2.accessory.remote_address = Evidence::fresh(iphone, at(0).mono);
        d2.cmd(Cmd::Activity, 100);
        assert_eq!((d2.reply(), d2.routing.phase), (Some("ignored\n"), Phase::Idle));
        assert!(!d2.connection.stage().is_attempting());
    }
    #[test]
    fn transient_a2dp_sink_drop_resumes_owner_once_sink_returns_without_resuming_user_pause() {
        let (pods, spk) = (addr(9), "alsa_output.speakers");
        let ps = |state| vec![spk_o(spk), Output { state, ..pods_o(PODS_SINK, pods) }];
        let setup = || {
            let mut d = ready_max2("");
            let st = vec![stream(1, PODS_SINK, "Brave", "brave")];
            d.players(&[(BRAVE, false)], 150).play(true, 200);
            d.audio(PODS_SINK, ps(SinkState::Running), st, 250);
            assert!(d.wants() && d.output.routed && d.audio.local_playing);
            d
        };
        let mut d = setup();
        assert!(!has!(d.sinks(spk, vec![spk_o(spk)], 1_000).fx, Ef::ResumePlayers(_)));
        assert!(!has!(d.play(false, 1_040).fx, Ef::ResumePlayers(_)) && d.wants());
        d.sinks(spk, ps(SinkState::Idle), 1_200);
        assert!(d.sink_set(PODS_SINK) && !has!(d.fx, Ef::ResumePlayers(_)));
        assert!(d.route_tx(PODS_SINK, ps(SinkState::Idle), 1_230, 1_260).resumed());
        let mut d2 = setup();
        d2.play(false, 1_000).sinks(spk, vec![spk_o(spk)], 1_010);
        assert!(d2.route_tx(PODS_SINK, ps(SinkState::Idle), 1_200, 1_230).resumed());
        let mut d3 = setup();
        assert!(!has!(d3.play(false, 1_000).fx, Ef::ResumePlayers(_)));
        assert!(!has!(d3.sinks(PODS_SINK, ps(SinkState::Idle), 1_200).fx, Ef::ResumePlayers(_)));
        assert!(!has!(d3.tick(2_500).fx, Ef::ResumePlayers(_)));
    }
    #[test]
    fn setup_ownership_bounce_and_stale_pod_peers_do_not_cancel_takeover() {
        let (local, xps, sk) = (addr(1), addr(2), pair_s("speakers", "pods", addr(9)));
        let setup = || {
            let mut d = cold_paused();
            assert!(d.setup(1_000).claims());
            d.own(false, 1_001);
            d
        };
        let mut d = setup();
        d.seat(&[xps, local], Some(xps), 1_044).own(true, 1_056);
        d.seat(&[xps, local], Some(xps), 1_141);
        assert!(d.owns_airpods() && d.wants());
        assert!(d.route_tx("pods", sk.clone(), 1_200, 1_220).resumed());
        let mut d2 = setup();
        assert!(d2.own(true, 1_056).own(false, 1_141).claims() && d2.wants());
        assert!(!d2.own(false, 1_160).claims() && d2.wants());
        assert!(d2.own(true, 1_200).route_tx("pods", sk, 1_250, 1_255).resumed());
        assert!(!d2.play(true, 1_260).own(false, 1_400).claims() && !d2.wants());
    }
    #[test]
    fn repeated_fleet_intent_heartbeats_and_idle_connected_peer_do_not_repause_owner() {
        let (local, xps, pods) = (addr(1), addr(2), addr(9));
        let mut mbp = rig("mbp", 1, Some((3, 0x11)), Some(pods));
        mbp.accessory.model = Pro;
        mbp.players(&[(BRAVE, false)], 0).play(true, 50).play(false, 70).setup(100);
        mbp.hb(xps, 1, 150).seat(&[xps, local], Some(local), 200).own(true, 200);
        assert!(mbp.route_tx("pods", vec![pods_o("pods", pods)], 220, 230).resumed());
        assert!(mbp.play(true, 240).owns_airpods() && mbp.wants() && mbp.audio.local_playing);
        mbp.hr((xps, 2), &[xps, local], Some(local), RfIntent, 500);
        assert!(mbp.paused() && !mbp.wants());
        assert!(mbp.play(false, 520).play(true, 2_000).wants() && mbp.audio.local_playing);
        mbp.hr((xps, 3), &[xps, local], Some(local), RfIntent, 3_000);
        assert!(!mbp.paused() && mbp.wants());
        let mut idle = rig("xps", 2, Some((3, 0x11)), Some(pods));
        idle.connect(Max2, 0).claim_seat(at(100), true);
        idle.own(false, 200);
        assert!(idle.ready() && idle.wants() && !idle.owns_airpods());
        assert!(!idle.roster_intent(at(300)));
    }
    #[test]
    fn owning_host_defers_pod_state_for_proofs_within_180_byte_budget() {
        use crate::pods::setup::{Bud, Place};
        let (xps, gram, mbp, pods) = (addr(1), addr(2), addr(3), addr(9));
        let fleet = fl_m(4, 9, 1, 1_000, &trio());
        let (keys, mut d) = (fleet.keys(), rig("xps", 1, None, Some(pods)));
        d.restore_fleet(fleet);
        d.connect(Pro, 100);
        d.obs(Obs::BudBattery { bud: Bud::Left, level: 80, charging: false }, 120);
        d.obs(Obs::BudPlace { bud: Bud::Left, place: Some(Place::InEar) }, 120);
        d.seat(&[xps, gram], Some(xps), 150).own(true, 150).cmd(Cmd::Activity, 160);
        d.ad(bcn!(&keys, gram, 2, 1, 200, challenge: bcn_ch(1, [0x21; 16], 0)), 200);
        d.ad(bcn!(&keys, mbp, 3, 1, 210, challenge: bcn_ch(1, [0x31; 16], 0)), 210);
        assert!(d.ad_bytes().len() <= crate::fleet::beacon::MAX_BEACON_BYTES);
        let dec = d.dec(gram, 210);
        assert!(dec.proofs.len() == 2 && dec.roster.is_some());
        assert!(dec.activity.is_some() && dec.pod_state.is_none());
        d.obs(Obs::BudBattery { bud: Bud::Left, level: 79, charging: false }, 220);
        for (p, s, n, ms) in [(gram, 2, [0x21; 16], 900), (mbp, 3, [0x31; 16], 910)] {
            d.ad(bcn!(&keys, p, s, 2, ms, challenge: bcn_ch(1, n, 1)), ms);
        }
        assert!(d.tick(2_000).ad_bytes().len() <= crate::fleet::beacon::MAX_BEACON_BYTES);
        let d2 = d.dec(gram, 2_000);
        assert!(d2.proofs.is_empty() && d2.pod_state.is_some() && d2.roster.is_some());
    }
    #[test]
    fn mpris_play_waits_for_active_transport_and_falls_back_after_deadline() {
        let mut d = cold_paused();
        d.setup(500).own(true, 600).sinks("pods", pair_s("speakers", "pods", addr(9)), 700);
        assert!(!d.resumed());
        let id = find_fx!(d.fx, Ef::StartOutput { id, .. } => *id).expect("StartOutput");
        assert!(!d.ev(In::OutputStarted { id, ok: true }, 720).resumed());
        assert_eq!(d.lifecycle.progress().waiting_for, "transport_active");
        assert!(!d.tick(2_719).resumed() && d.tick(2_720).resumed());
    }
    #[test]
    fn idle_transport_suspend_after_streaming_stays_output_running() {
        let (mut d, spk) = (cold_player(), spk_o("speakers"));
        let run =
            || vec![spk.clone(), Output { state: SinkState::Running, ..pods_o("pods", addr(9)) }];
        d.play(true, 0).setup(500).own(true, 600).tx(true, 650).sinks("pods", run(), 700);
        assert_eq!(d.lifecycle.progress().state, crate::pods::lifecycle::State::Streaming);
        // Video stops: PipeWire sink goes idle first, then suspends BlueZ A2DP transport 5s later.
        d.play(false, 2_000).sinks("pods", pair_s("speakers", "pods", addr(9)), 2_050);
        assert_eq!(d.lifecycle.progress().waiting_for, "output_running");
        d.tx(false, 7_050).tick(7_100);
        assert_eq!(d.lifecycle.progress().waiting_for, "output_running");
        // A silent stream waking the already-routed sink before A2DP activates must not flip to transport_active.
        d.sinks("pods", run(), 8_000);
        assert_eq!(d.lifecycle.progress().waiting_for, "output_running");
    }
    #[test]
    fn remote_audio_source_surfaces_connected_apple_peer_before_roster_packet() {
        let (xps, gram, iphone, pods) = (addr(1), addr(2), addr(7), addr(9));
        let mut d = rig("xps", 1, Some((3, 0x11)), Some(pods));
        d.connect(Max2, 0).obs(
            Obs::Source { local: false, kind: SourceKind::Media.wire(), remote: Some(iphone) },
            100,
        );
        let st = status::project(&d, at(200));
        assert_eq!(st["connected_peers"], json!([iphone.display(), xps.display()]));
        assert_eq!(st["peer_list_updated_ms"], at(100).unix.0);
        assert_eq!(st["roster_audio_owner"], iphone.display());
        let b = d.dec(gram, 100).roster.unwrap();
        assert_eq!((b.peers, b.audio_source), (vec![iphone, xps], Some(iphone)));
        assert_eq!(d.admission_retain(gram, at(200)), Some(iphone));
    }
    #[test]
    fn airpods_max2_cup_drop_and_reattach_avoid_phantom_redial_and_zombie_links() {
        let (xps, mbp, iphone, pods) = (addr(1), addr(2), addr(7), addr(9));
        let mut d = rig("xps", 1, Some((3, 0x11)), Some(pods));
        let keys = fkeys(3, 0x11);
        d.connect(Max2, 0).obs(
            Obs::Source { local: false, kind: SourceKind::Media.wire(), remote: Some(iphone) },
            100,
        );
        d.activity_preference.note_local(keys.id, pods, xps, at(100).unix);
        d.wear(true, true, 150);
        let gen = d.connection.generation;
        d.ev(In::ControlSocket { up: false, generation: gen }, 1_000).ev(In::Bluez(false), 1_050);
        assert!(d.hold.outside_playing_blocks_input(at(1_100).mono));
        // Brief ear-cup lift/re-seat past the 5s slot hold must not trigger a phantom wake dial.
        d.accessory.note_head_worn(false, at(7_000).mono);
        d.tick(7_100);
        d.accessory.note_head_worn(true, at(9_000).mono);
        assert!(!has!(d.tick(12_000).fx, Ef::OpenLink { .. }));
        // If AirPods Max 2 itself re-establishes BlueZ ACL, attach the AAP control channel instead of squatting.
        let gen = d.connection.generation;
        d.ev(In::Bluez(true), 12_500).ev(In::AttachAvailable { generation: gen }, 12_550);
        assert!(has!(d.fx, Ef::OpenLink { .. }) && !has!(d.fx, Ef::Disconnect { .. }));
        // When a fleet peer already holds the seat, neither wake nor incoming BlueZ may raw-dial over it.
        let mut d2 = rig("xps", 1, Some((3, 0x11)), Some(pods));
        d2.accessory.model = Max2;
        d2.activity_preference.note_local(keys.id, pods, xps, at(1_000).unix);
        d2.accessory.note_head_worn(true, at(1_000).mono);
        d2.hr((mbp, 1), &[iphone, mbp], Some(iphone), RF::AudioIdle, 2_000);
        assert!(!has!(d2.tick(5_000).fx, Ef::OpenLink { .. }));
        let gen2 = d2.connection.generation;
        d2.ev(In::Bluez(true), 5_100).ev(In::AttachAvailable { generation: gen2 }, 5_150);
        assert!(!has!(d2.fx, Ef::OpenLink { .. }) && has!(d2.fx, Ef::Disconnect { .. }));
    }
    #[test]
    fn three_host_activity_connects_when_all_fleet_peers_are_disconnected() {
        let (xps, gram, mbp, pods) = (addr(1), addr(2), addr(3), addr(9));
        let fleet = fl_m(4, 9, 1, 1_000, &trio());
        let (keys, mut d) = (fleet.keys(), rig("xps", 1, None, Some(pods)));
        d.restore_fleet(fleet);
        d.accessory.model = Max2;
        d.accessory.note_head_worn(true, at(1_000).mono);
        d.accessory.note_advertisement(at(1_000).mono, air::BleLinkState::from_raw(9));
        d.hold.mark_displaced(Displacement::BlockInputUntil(
            at(1_000).mono + OUTSIDE_PLAYING_HOLD_MS,
        ));
        d.ad(bcn!(&keys, gram, 2, 1, 1_000), 1_000);
        d.ad(bcn!(&keys, mbp, 3, 1, 1_000), 1_000);
        assert_eq!(d.cmd(Cmd::Activity, 1_100).reply(), Some("accepted\n"));
        assert!(has!(d.fx, Ef::OpenLink { .. }));
        assert_eq!(d.preferred_connector().map(|r| r.owner), Some(xps));
    }
    #[test]
    fn unworn_bud_with_other_bud_charging_or_unknown_blocks_playback_routing() {
        use crate::pods::setup::{Bud, Place};
        let pods = addr(9);
        let mut d = rig("xps", 1, None, Some(pods));
        d.connect(Pro3, 0)
            .obs(Obs::BudBattery { bud: Bud::Left, level: 73, charging: true }, 100)
            .obs(Obs::BudPlace { bud: Bud::Left, place: None }, 100)
            .obs(Obs::BudPlace { bud: Bud::Right, place: Some(Place::Out) }, 100);
        assert_eq!(d.accessory.wear_state(), (Some(false), Some(false)));
        assert_eq!(d.accessory.wearing(), Some(false));
        assert!(d.accessory.playback_blocked());
        d.players(&[(BRAVE, false)], 150)
            .sinks("speakers", pair_s("speakers", "pods", pods), 150)
            .play(true, 200);
        assert!(!d.wants());
        // Even if the other bud reports neither battery nor placement, one unworn bud is still unworn.
        let mut d2 = rig("xps", 1, None, Some(pods));
        d2.connect(Pro3, 0)
            .obs(Obs::BudPlace { bud: Bud::Left, place: None }, 100)
            .obs(Obs::BudPlace { bud: Bud::Right, place: Some(Place::Out) }, 100);
        assert_eq!(d2.accessory.wearing(), Some(false));
        assert!(d2.accessory.playback_blocked());
    }
    #[test]
    fn active_remote_playback_yields_even_within_user_intent_window() {
        let (iphone, pods) = (addr(5), addr(9));
        let sk = || pair_s(SPK, PODS_SINK, pods);
        let mut d = ready_max2("A3454");
        d.step_back(at(100));
        d.players(&[(BRAVE, true)], 150).sinks(SPK, sk(), 150).sinks(PODS_SINK, sk(), 200);
        d.own(true, 300);
        assert!(d.wants() && d.seat.user_intent_fresh(at(5_000).mono));
        // Even well inside the 30s user intent window, active remote playback must yield.
        d.obs(Obs::Ownership(false), 5_000)
            .obs(Obs::Source { local: false, kind: 2, remote: Some(iphone) }, 5_100);
        assert!(!d.wants() && d.seat.stepped_aside());
    }
    #[test]
    fn background_connect_wireplumber_default_switch_does_not_claim_from_playing_apple() {
        use crate::pods::air::BleLinkState;
        let pods = addr(9);
        let sk = || pair_s(SPK, PODS_SINK, pods);
        let mut d = rig("xps", 1, None, Some(pods));
        d.accessory.note_model(Max2);
        d.accessory.note_head_worn(true, at(0).mono);
        d.accessory.note_advertisement(at(0).mono, BleLinkState::from_raw(9));
        // Activity opens a background connection while Apple device is streaming; WirePlumber
        // exposes the BlueZ sink in one graph and promotes it to default sink in the next.
        assert_eq!(d.cmd(Cmd::Activity, 100).reply(), Some("accepted\n"));
        assert!(!d.ready() && !d.wants());
        d.sinks(SPK, sk(), 200).sinks(PODS_SINK, sk(), 250);
        assert!(!d.wants() && !d.claims());
    }
}
