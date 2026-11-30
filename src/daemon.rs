use serde_json::Value;

use crate::audio::mic::Microphone;
use crate::audio::play::{Audio, PlayReply, Profile};
use crate::audio::seat::{Holder, Inputs as SeatInputs, Resolved, Seat};
use crate::fleet::crypto::Pake;
use crate::fleet::enroll::Enrollment;
use crate::fleet::letter::{Letter, Outbound};
use crate::fleet::members::{AccessoryKeys, Fleet, Membership, Proposal, Reject};
use crate::fleet::nearby::Discovery;
use crate::fleet::roster::{Ingest, Peers, RosterReport};
use crate::fleet::route::{Phase, Routing, Start};
use crate::linux::os;
use crate::panel::ipc::{Command, FleetCommand, Response};
use crate::panel::status::{self, Snapshot};
use crate::pods::link::{Connection, FailReason, Stage};
use crate::pods::prefs::Config;
use crate::pods::reports::{Accessory, Pod};
use crate::types::{
    code, Address, Clock, Code, FleetId, Generation, HostId, InvitationId, LidState, Model, MonoMs,
    NoiseMode, UnixMs,
};

/// One bud's advertised placement. A docked bud's stale view must not
/// overrule the other bud's fresh worn report.
fn placement(
    sight: &crate::pods::air::Frame,
    right: bool,
    prior: Option<crate::pods::reports::Placement>,
) -> (Option<bool>, Option<bool>) {
    let worn = prior.is_some_and(|prior| prior.in_ear == Some(true));
    let sender = right != sight.primary_left;
    if sender && sight.this_in_case {
        return (Some(false), Some(true));
    }
    if sight.both_in_case {
        if worn {
            return (Some(true), Some(false));
        }
        return (Some(false), Some(true));
    }
    let in_ear = if right { sight.right_in_ear } else { sight.left_in_ear };
    let in_case = if in_ear {
        Some(false)
    } else if sender {
        // The sending pod is not in the case, or this_in_case would say so.
        Some(false)
    } else {
        None
    };
    (Some(in_ear), in_case)
}

/// How long a pod's advertisement about itself outranks the other pod's
/// advertisements about it.
const ADVERTISED_SELF_MS: u64 = 1_500;

/// Effects queued by handlers and drained once per step by the harvest
/// sweep in `step`. Handlers write here and nowhere else for anything
/// that must leave the process; harvest is the only reader, so an
/// effect's cause is always the handler that queued it.
#[derive(Default)]
pub(crate) struct PendingEffects {
    pub control_out: Vec<(Generation, Vec<u8>)>,
    pub secret_out: Vec<(String, Vec<u8>)>,
    pub drop_link: bool,
    pub remove_device: Option<Address>,
    /// Selection changed: the platform must follow (and persist) it.
    pub select_accessory: Option<Option<Address>>,
    /// Disconnect this specific accessory (the outgoing one on a switch),
    /// distinct from `drop_link`, which means the selected accessory.
    pub disconnect_accessory: Option<Address>,
    pub pause_players: Vec<String>,
    /// Players to resume on the speakers, outside the pods' queued resumes.
    pub resume_players: Vec<String>,
    /// Drop cached PipeWire silence holds after the last MPRIS player pauses.
    pub recheck_audio: bool,
    pub keyring_dirty: bool,
    pub follow_link: bool,
    pub announce_dirty: bool,
}

mod reopen;
mod session;

#[cfg(feature = "formal")]
pub mod formal_reopen {
    pub use super::reopen::{ReopenHold, OUTSIDE_PLAYING_HOLD_MS};
    pub const REOPEN_HOLD_MS: u64 = super::REOPEN_HOLD_MS;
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
    pub(crate) adjusted: Option<crate::types::UnixMs>,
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
    pub(crate) acl_up_at: Option<crate::types::UnixMs>,
    pub(crate) case_opened_at: Option<MonoMs>,
    pub(crate) introduced_peers: (Generation, Vec<Address>),
    pub(crate) peer_media_sent: std::collections::HashMap<Address, bool>,
    pub(crate) worn: Option<(bool, MonoMs)>,
    pub(crate) inserted_at: Option<MonoMs>,
}

pub struct Daemon {
    session: session::Session,
    pub(crate) local_name: String,
    pub(crate) local_address: Option<Address>,
    pub(crate) config: Config,
    pub(crate) bluetooth_bonded: Option<bool>,
    pub(crate) connection: Connection,
    pub(crate) accessory: Accessory,
    /// Reports for known accessories that are not the selected one.
    /// They are tracked from advertisements only; connection, lifecycle,
    /// and seat stay with the selected accessory until Phase B/C.
    pub(crate) tracked: std::collections::BTreeMap<Address, Accessory>,
    pub(crate) nearby_pods: crate::pods::nearby::Nearby,
    pub(crate) audio: Audio,
    pub(crate) discovery: Discovery,
    pub(crate) peers: Peers,
    pub(crate) membership: Membership,
    pub(crate) enrollment: Enrollment,
    pub(crate) routing: Routing,
    pub(crate) microphone: Microphone,
    pub(crate) mic_path: std::sync::Arc<crate::audio::queue::MicPath>,
    mic_producer: crate::audio::queue::MicProducer,
    mic_consumer: Option<crate::audio::queue::MicConsumer>,
    mic_decoder: Option<crate::audio::eld::Decoder>,
    mic_started: bool,
    mic_source: Option<(Address, u32, String)>,
    pub(crate) outbox: Vec<Outbound>,
    pub(crate) pake: Option<Pake>,
    pub(crate) offer: Option<Vec<u8>>,
    /// Also holds off enrollment after a failed startup read, until a retry succeeds.
    pub(crate) keyring_locked: bool,
    pub(crate) roster_seq: u64,
    pub(crate) effects: PendingEffects,
    pub(crate) commit: crate::fleet::commit::Commit,
    priority_generation: u64,
    /// The only seat record. Claim and step-back are its writers. Status reads it.
    pub(crate) seat: Seat,
    /// Every reason this laptop is not reopening its link on its own.
    hold: reopen::ReopenHold,
    pub(crate) lifecycle: crate::pods::lifecycle::Lifecycle,
    pub(crate) selected: SelectedAccessory,
    pub(crate) output: crate::audio::route::Router,
    pub(crate) last_graph: Option<crate::audio::route::Graph>,
    pub(crate) output_health: crate::audio::health::Health,
    pub(crate) radio_inbox: crate::fleet::radio::Inbox,
    /// Letter frames waiting to be split. The daemon chooses each fragment.
    pub(crate) outbound: crate::fleet::radio::Schedule,
    pub(crate) presence_air: crate::fleet::airtime::PresenceAir,
    /// Discovery has been asked to stay up.
    pub(crate) listening: bool,
    pub(crate) suspending: bool,
    pub(crate) adapter_down: bool,
    pub(crate) radio_silenced: bool,
    air_session: [u8; 16],
    session_fleet: Option<FleetId>,
    roster_air: crate::fleet::airtime::RosterAir,
    roster_change_queued: Option<MonoMs>,
    roster_dirty: bool,
    /// Unix time of the latest local source report. Sealing a roster does not move it.
    local_use: Option<UnixMs>,
    /// Connected devices from the pods' own list. Known stays set after an empty list.
    pod_peers: Vec<Address>,
    pod_peers_known: bool,
    pod_peers_at: Option<crate::types::UnixMs>,
    /// A conflicting authenticated roster asks us to verify this socket, not
    /// to trust the peer over a working local connection.
    roster_probe: Option<(Generation, MonoMs)>,
    roster_probe_after: Option<MonoMs>,
    apple_labels: std::collections::HashMap<Address, String>,
    apple_labels_dirty: bool,
    peer_playback: std::collections::HashMap<Address, (bool, MonoMs)>,
    idle_claimed: Option<(Address, MonoMs)>,
    activity_at: Option<MonoMs>,
    pub(crate) activity_preference: crate::fleet::activity::Preference,
    pod_state: crate::fleet::pod_state::Sharing,
    route_seq: u64,
    route_air_tx: Option<u64>,
    route_air_at: Option<MonoMs>,
    route_wait_from: Option<MonoMs>,
    route_water: Vec<RouteMark>,
    route_seen: Vec<SeenRoute>,
    route_reply: Option<SavedRoute>,
    /// Admission waits for the pair reservation or confirmed local link release.
    pending_admission: Option<PendingAdmission>,
    /// The request packet for this transaction. A retry sends these same bytes.
    route_packet: Option<Vec<u8>>,
    /// Why the current request has no packet yet. Logged once per reason.
    route_block: Option<&'static str>,
    /// The connection packet. A retry sends these same bytes.
    route_connection: Option<Vec<u8>>,
}

struct PendingAdmission {
    request: crate::fleet::route_air::Message,
    until: MonoMs,
    release: Option<Generation>,
}

struct RouteMark {
    source: Address,
    session: [u8; 16],
    sequence: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SeenRoute {
    source: Address,
    session: [u8; 16],
    tx: u64,
    kind: crate::fleet::route_air::Kind,
    sequence: u64,
}

struct SavedRoute {
    source: Address,
    session: [u8; 16],
    sequence: u64,
    packet: Vec<u8>,
}

struct PlannedRoster {
    fleet: FleetId,
    session: [u8; 16],
    accessory: Address,
    peers: Vec<Address>,
    audio_source: Option<Address>,
    flag: crate::fleet::roster_air::RosterFlag,
    air: crate::fleet::roster_air::Snapshot,
}

#[derive(Clone, Copy)]
enum ActivityTarget {
    None,
    One(Address),
    Several,
}

/// How long a yielded slot stays yielded: long enough for the Apple device
/// to take it, short enough that the laptop rejoins on its own afterwards.
const SLOT_HOLD_MS: u64 = 30_000;

/// An established link disappearing may be another device taking its slot.
/// Desktop activity must give that connection time to settle before reopening.
const DISPLACEMENT_HOLD_MS: u64 = 5_000;
const ROSTER_PROBE_MS: u64 = 5_000;
const ROSTER_PROBE_INTERVAL_MS: u64 = 15_000;

/// How long the non-owner of a dropped laptop pair holds its automatic
/// reconnect so the owner can land first, before it may attach anyway.
const REOPEN_HOLD_MS: u64 = 15_000;

/// An Apple device reconnecting as the buds go back in can reset this
/// laptop's link while it plays (XPS, 2026-10-24 10:03). The pods then hold
/// both, so let that connection settle and rejoin alongside it.
const REJOIN_DELAY_MS: u64 = 2_000;
/// One automatic rejoin per window. A second reset means the other device
/// insists, and the next play is the user's call.
const REJOIN_WINDOW_MS: u64 = 20_000;

/// A first device list this soon after the Bluetooth link came up shows
/// who was on the pods before this laptop joined.
const JOIN_WITNESS_MS: u64 = 30_000;

/// An incoming invitation held aside across a fleet reset (see
/// [`Daemon::take_invitation`]).
pub(crate) struct InvitationSave {
    enrollment: Enrollment,
    offer: Option<Vec<u8>>,
    pake: Option<Pake>,
}

impl Daemon {
    pub fn take_mic_consumer(&mut self) -> Option<crate::audio::queue::MicConsumer> {
        self.mic_consumer.take()
    }

    pub fn load_apple_names(&mut self) {
        self.apple_labels = crate::devices::load();
    }

    pub fn new(local_name: impl Into<String>) -> Self {
        let (mic_producer, mic_consumer) = crate::audio::queue::spsc();
        Self {
            session: session::Session::default(),
            local_name: local_name.into(),
            local_address: None,
            config: Config::new(),
            bluetooth_bonded: None,
            connection: Connection::new(),
            accessory: Accessory::new(),
            tracked: std::collections::BTreeMap::new(),
            nearby_pods: crate::pods::nearby::Nearby::default(),
            audio: Audio::new(),
            discovery: Discovery::new(),
            peers: Peers::new(),
            membership: Membership::new(),
            enrollment: Enrollment::new(),
            routing: Routing::new(),
            microphone: Microphone::new(),
            mic_path: std::sync::Arc::new(crate::audio::queue::MicPath::new()),
            mic_producer,
            mic_consumer: Some(mic_consumer),
            mic_decoder: None,
            mic_started: false,
            mic_source: None,
            outbox: Vec::new(),
            pake: None,
            offer: None,
            keyring_locked: false,
            roster_seq: 0,
            effects: PendingEffects { announce_dirty: true, ..Default::default() },
            commit: crate::fleet::commit::Commit::new(),
            priority_generation: 0,
            seat: Seat::new(),
            hold: reopen::ReopenHold::default(),
            lifecycle: crate::pods::lifecycle::Lifecycle::default(),
            selected: SelectedAccessory::default(),
            output: crate::audio::route::Router::new(),
            last_graph: None,
            output_health: crate::audio::health::Health::default(),
            radio_inbox: crate::fleet::radio::Inbox::new(),
            outbound: crate::fleet::radio::Schedule::new(),
            presence_air: crate::fleet::airtime::PresenceAir::new(),
            listening: false,
            suspending: false,
            adapter_down: false,
            radio_silenced: false,
            air_session: {
                let mut bytes = [0u8; 16];
                let _ = os::random_bytes(&mut bytes);
                bytes
            },
            session_fleet: None,
            roster_air: crate::fleet::airtime::RosterAir::new(),
            roster_change_queued: None,
            roster_dirty: false,
            local_use: None,
            pod_peers: Vec::new(),
            pod_peers_known: false,
            pod_peers_at: None,
            roster_probe: None,
            roster_probe_after: None,
            apple_labels: std::collections::HashMap::new(),
            apple_labels_dirty: false,
            peer_playback: std::collections::HashMap::new(),
            idle_claimed: None,
            activity_at: None,
            activity_preference: crate::fleet::activity::Preference::default(),
            pod_state: crate::fleet::pod_state::Sharing::default(),
            route_seq: 0,
            route_air_tx: None,
            route_air_at: None,
            route_wait_from: None,
            route_water: Vec::new(),
            route_seen: Vec::new(),
            route_reply: None,
            pending_admission: None,
            route_packet: None,
            route_block: None,
            route_connection: None,
        }
    }

    pub fn local_name(&self) -> &str {
        &self.local_name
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

    /// Make another known accessory the selected one: its tracked report
    /// and saved prefs become live, the outgoing pair's report and prefs
    /// are kept, and the platform is told to disconnect the outgoing pair
    /// and follow the new selection.
    pub(crate) fn activate_accessory(&mut self, address: Address, now: Clock) {
        if self.config.accessory == Some(address) {
            return;
        }
        let switched = self.config.accessory.is_some();
        if let Some(old) = self.config.accessory {
            let prefs = self.config.live_prefs();
            self.config.saved_prefs.insert(old, prefs);
            let mut report = std::mem::take(&mut self.accessory);
            report.drop_control_reports();
            report.bluez_connected = false;
            self.tracked.insert(old, report);
            if self.connection.stage() != Stage::Idle && self.connection.stage() != Stage::Waiting {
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
            // Switching between pairs: a pair never configured starts
            // from defaults, not from the outgoing pair's choices.
            // The first-ever selection keeps whatever was set before it.
            None if switched => self.config.apply_prefs(crate::pods::prefs::PairPrefs::new()),
            None => {}
        }
        self.accessory.pairing_at = None;
        // The switch gesture supersedes holds earned against the previous
        // pair and slot: the newly selected pair may pre-connect right
        // away instead of waiting out the old pair's holds.
        self.hold.clear();
        self.select_accessory(Some(address));
    }

    fn reset_selected_accessory(&mut self) {
        self.drop_reports();
        self.connection.interrupt(crate::pods::link::InterruptReason::Switch);
        self.connection.wait_for_request();
        self.connection.note_bluez(false);
        self.session.reset_accessory();
        self.seat = Seat::new();
        self.lifecycle = crate::pods::lifecycle::Lifecycle::default();
        self.output.release();
        self.output.fail_acquisition();
        self.routing.restart();
        self.pending_admission = None;
        self.route_packet = None;
        self.route_connection = None;
        self.route_block = None;
        self.route_air_tx = None;
        self.route_air_at = None;
        self.route_wait_from = None;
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

    /// Split any letter that still has its original bytes. A missing id leaves it whole.
    pub(crate) fn note_radio_source(&mut self) {
        let Some(source) = self.local_address else {
            return;
        };
        self.outbound.note_source(source, || {
            let mut id = [0u8; 8];
            os::random_bytes(&mut id).ok().map(|_| id)
        });
    }

    pub fn local_address(&self) -> Option<Address> {
        self.local_address
    }

    pub fn set_identity(&mut self, name: impl Into<String>, sku: &str) {
        self.accessory.set_identity(name, sku);
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    pub fn enrollment(&self) -> &Enrollment {
        &self.enrollment
    }

    pub fn membership(&self) -> &Membership {
        &self.membership
    }

    pub fn routing(&self) -> &Routing {
        &self.routing
    }

    pub fn accessory(&self) -> &Accessory {
        &self.accessory
    }

    pub fn audio(&self) -> &Audio {
        &self.audio
    }

    pub fn microphone(&self) -> &Microphone {
        &self.microphone
    }

    pub fn status_value(&self, now: Clock) -> Value {
        let resolved = self.resolved(now);
        let telemetry = self.fleet_pod_state(now);
        let projected = telemetry.map(|packet| {
            crate::fleet::pod_state::Sharing::project(
                packet,
                &self.accessory,
                self.connection.stage() == Stage::Ready,
                now,
            )
        });
        let mut snapshot = self.snapshot(now, &resolved);
        if let Some((accessory, _)) = &projected {
            snapshot.accessory = accessory;
        }
        let mut value = status::project(&snapshot);
        value["fleet_pod_state"] = telemetry
            .map(|packet| {
                serde_json::json!({
                    "reporter": packet.identity.reporter.display(),
                    "sequence": packet.sequence,
                    "sent_ms": packet.sent.0,
                    "age_ms": now.unix.0.saturating_sub(packet.sent.0),
                    "used_fields": projected.as_ref().map(|(_, used)| used),
                })
            })
            .unwrap_or(Value::Null);
        value["fleet_preference"] = self
            .preferred_connector()
            .map(|record| {
                serde_json::json!({
                    "device": record.owner.display(), "activity_ms": record.at.0,
                    "local": Some(record.owner) == self.local_address,
                })
            })
            .unwrap_or(Value::Null);
        value["connection_lifecycle"] = status::lifecycle(&self.lifecycle.progress());
        value["audio_transport_active"] = serde_json::json!(self.selected.transport_active);
        value["pods_volume"] = self
            .selected
            .pods_volume
            .map(|volume| {
                serde_json::json!({
                    "percent": volume.level.percent(),
                    "adjusted_ms": volume.adjusted.map_or(0, |at| at.0),
                })
            })
            .unwrap_or(Value::Null);
        value["nearby_airpods"] = self.nearby_pods.status(now.mono);
        value["audio_output_health"] = self.output_health_status();
        value["pairing_candidates"] = serde_json::json!(if self.config.accessory.is_none() {
            self.nearby_pods.pairing_count(now.mono)
        } else {
            0
        });
        // Every known accessory, selected first in spirit: the selected
        // entry carries `selected: true`; the flat fields above remain
        // its legacy projection for existing consumers.
        let mut accessories = Vec::new();
        if let Some(address) = self.config.accessory {
            accessories.push(status::accessory_entry(
                address,
                &self.accessory,
                true,
                self.membership.accessory_keys_ready(address),
                now,
            ));
        }
        for (address, report) in &self.tracked {
            accessories.push(status::accessory_entry(
                *address,
                report,
                false,
                self.membership.accessory_keys_ready(*address),
                now,
            ));
        }
        // Accessories we hold keys for but have not heard from yet are
        // still known: they appear with empty telemetry.
        for address in self.membership.accessory_key_map().keys() {
            let known =
                self.config.accessory == Some(*address) || self.tracked.contains_key(address);
            if !known {
                accessories.push(status::accessory_entry(
                    *address,
                    &Accessory::new(),
                    false,
                    true,
                    now,
                ));
            }
        }
        value["accessories"] = serde_json::json!(accessories);
        value
    }

    pub fn status_line(&self, now: Clock) -> String {
        let mut text = self.status_value(now).to_string();
        text.push('\n');
        text
    }

    pub fn handle(&mut self, command: Command, now: Clock) -> Response {
        match command {
            Command::Status => Response::line(self.status_line(now)),
            // The platform must confirm deletion before clearing the core.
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
                self.request_adaptive(level);
                Response::none()
            }
            Command::Conversation(enabled) => {
                self.request_conversation(enabled);
                Response::none()
            }
            Command::OneBud(enabled) => {
                self.request_one_bud(enabled);
                Response::none()
            }
            Command::Ear(behavior) => {
                self.config.ear = behavior;
                Response::none()
            }
            Command::Fleet(Ok(command)) => self.fleet(command, now),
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
            Command::Solo => self.priority_solo(now),
            Command::Priority(peer) => self.priority_peer(&peer, false, now),
            Command::Incoming(Ok(request)) => self.incoming_route(&request, now),
            Command::Incoming(Err(())) => self.incoming_reply(false, "invalid_json", 0),
            Command::Unknown => Response::none(),
        }
    }

    pub fn note_bluez(&mut self, up: bool) {
        self.connection.note_bluez(up);
    }

    /// Join order lives as long as the Bluetooth link. A link that comes up
    /// while this daemon watches marks the moment this laptop joined.
    pub(crate) fn note_acl(&mut self, up: bool, now: crate::types::UnixMs) {
        if !up {
            self.selected.pod_order.clear();
            self.selected.pod_order_seen = false;
            self.selected.acl_up_at = None;
        } else if self.connection.bluez() == Some(false) {
            self.selected.acl_up_at = Some(now);
        }
    }

    /// Put a device list from the pods in join order. Devices already there
    /// when this laptop joined are older; later arrivals go last.
    fn join_order(&mut self, peers: &[Address], now: crate::types::UnixMs) -> Vec<Address> {
        self.selected.pod_order.retain(|peer| peers.contains(peer));
        if self.selected.pod_order.is_empty() {
            let joined = self
                .selected
                .acl_up_at
                .is_some_and(|at| now.0.saturating_sub(at.0) <= JOIN_WITNESS_MS);
            let local = self.local_address.filter(|local| joined && peers.contains(local));
            self.selected.pod_order =
                peers.iter().copied().filter(|peer| Some(*peer) != local).collect();
            if let Some(local) = local {
                self.selected.pod_order.push(local);
            } else {
                // Restarted onto a live link: an order both laptops compute
                // alike until the other laptop's roster says otherwise.
                self.selected.pod_order.sort_by_key(|peer| peer.bytes());
            }
            self.selected.pod_order_seen = local.is_some() || peers.len() < 2;
        } else {
            if self.selected.pod_order.len() < 2 {
                self.selected.pod_order_seen = true;
            }
            for peer in peers {
                if !self.selected.pod_order.contains(peer) {
                    self.selected.pod_order.push(*peer);
                }
            }
        }
        self.selected.pod_order.clone()
    }

    /// A laptop that did not see the order form takes the other laptop's.
    fn follow_roster_order(&mut self, reported: &[Address]) {
        let same = reported.len() == self.selected.pod_order.len()
            && reported.iter().all(|peer| self.selected.pod_order.contains(peer));
        if self.selected.pod_order_seen || !same || reported == self.selected.pod_order.as_slice() {
            return;
        }
        self.selected.pod_order = reported.to_vec();
        if self.pod_peers.len() == reported.len()
            && reported.iter().all(|peer| self.pod_peers.contains(peer))
        {
            self.pod_peers = reported.to_vec();
            self.roster_dirty = true;
            self.effects.announce_dirty = true;
        }
    }

    pub fn note_profile_pending(&mut self, pending: bool) {
        self.connection.note_profile_pending(pending);
    }

    /// The other device sharing the pods with this laptop, when the pods
    /// named exactly two and this laptop is one of them.
    fn pod_pair_other(&self) -> Option<Address> {
        let local = self.local_address?;
        if !self.pod_peers_known || self.pod_peers.len() != 2 || !self.pod_peers.contains(&local) {
            return None;
        }
        self.pod_peers.iter().copied().find(|peer| *peer != local)
    }

    /// The pods ended the link while this laptop and one Apple device were the pair.
    /// A fleet laptop in that pair is a handoff, not a playback wait.
    fn consider_apple_displacement(&mut self, now: MonoMs) {
        if self.hold.is_displaced() || self.seat.held() || self.routing.phase().busy() {
            return;
        }
        let Some(other) = self.pod_pair_other() else {
            return;
        };
        if !self.membership.contains(other) {
            let playing = self.peer_playback.get(&other).is_some_and(|(playing, _)| *playing);
            self.hold.mark_displaced(
                playing.then(|| now.saturating_add(reopen::OUTSIDE_PLAYING_HOLD_MS)),
            );
        }
    }

    /// The link dropped while this laptop shared the pods with a fleet
    /// laptop that owned the audio. When the pods come back (case opens,
    /// wake), both laptops would race back on; the non-owner holds its
    /// automatic reconnect so the owner lands first.
    fn consider_reopen_order(&mut self) {
        let Some(other) = self.pod_pair_other() else {
            return;
        };
        if self.membership.contains(other) && self.selected.pair_audio_owner == Some(other) {
            self.hold.wait_for_owner();
        }
    }

    /// Start the wake grace when the controller can be used again.
    /// Returns whether a reconnect is waiting. Otherwise the thread may attach now.
    pub(crate) fn wake_link(&mut self, at: MonoMs) -> bool {
        if self.radio_quiet() {
            return false;
        }
        self.connection.arm_resume(at.saturating_add(crate::pods::link::RESUME_GRACE_MS))
    }

    /// A controller or bluetoothd came back. Reconnect when this link was up.
    /// Otherwise let the thread attach a socket that is already connected.
    pub(crate) fn note_link_returned(&mut self, at: MonoMs) {
        if self.radio_quiet()
            || self.connection.interrupt_reason()
                == Some(crate::pods::link::InterruptReason::LinkLost)
            || self.wake_link(at)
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
        // Remember who owned the audio in a two-laptop pair, so a later
        // drop can let that owner reconnect first.
        if let (Some(local_address), Some(other)) = (self.local_address, self.pod_pair_other()) {
            if self.membership.contains(other) {
                self.selected.pair_audio_owner = Some(if local { local_address } else { other });
            }
        }
        if local && self.idle_claimed.is_some_and(|(_, requested)| at >= requested) {
            self.idle_claimed = None;
            self.audio.clear_yield();
            self.seat.mark_local_owned();
        }
    }

    pub fn note_source(&mut self, local: bool, kind: u8, at: MonoMs) {
        self.idle_claimed = None;
        self.accessory.note_source(local, kind, at);
        // Source categories can become active while the desktop remains
        // paused. Refresh our self-report so peers do not mistake that
        // category for a new playback event after an older pause report.
        if local {
            self.selected.peer_media_sent.clear();
        }
    }

    pub fn note_remote(&mut self, address: Address, at: MonoMs) {
        self.accessory.note_remote_address(address, at);
    }

    pub fn note_pod(&mut self, right: bool, pod: Pod, at: MonoMs) {
        let was_docked = self.accessory.both_docked();
        self.accessory.note_pod(right, pod, at);
        if self.accessory.both_docked() != was_docked {
            self.effects.announce_dirty = true;
        }
        self.note_ears(at);
        self.enforce_connection_admission(at);
    }

    /// An insertion is a bud going in after both were out for a second. The
    /// first reading after a restart or a new link is not one, and neither is
    /// a pod briefly misreporting the other (XPS, 2026-10-19: four flips in 0.4 s).
    fn note_wearing(&mut self, at: MonoMs) {
        const OUT_SETTLE_MS: u64 = 1_000;
        let Some(worn) = self.accessory.wearing() else { return };
        if !worn {
            self.selected.inserted_at = None;
        }
        match self.selected.worn {
            Some((previous, _)) if previous == worn => {}
            Some((false, since)) if at.saturating_since(since) >= OUT_SETTLE_MS => {
                self.selected.inserted_at = Some(at);
                self.selected.worn = Some((true, at));
            }
            _ => self.selected.worn = Some((worn, at)),
        }
    }

    pub(crate) fn pairing_elsewhere(&self, now: MonoMs) -> bool {
        self.config.accessory.is_some_and(|address| self.membership.accessory_keys_ready(address))
            && self.accessory.pairing_at.is_some_and(|at| now.saturating_since(at) < 3_000)
    }

    pub fn note_noise_report(&mut self, mode: NoiseMode, at: MonoMs) {
        self.accessory.note_noise(mode, at);
    }

    pub fn note_roster(&mut self, report: RosterReport) -> Ingest {
        self.peers.ingest(report, self.config.accessory)
    }

    pub fn observe_nearby(
        &mut self,
        host: HostId,
        address: Address,
        name: impl Into<String>,
        sent: crate::types::UnixMs,
        authenticated: bool,
        session: Option<[u8; 16]>,
    ) {
        self.discovery.observe(host, address, name, sent, authenticated, session);
    }

    pub(crate) fn read_presence(
        &self,
        bytes: &[u8],
        now: crate::types::UnixMs,
    ) -> Option<crate::fleet::presence::Sight> {
        let fleet = self.membership.fleet().map(|fleet| crate::fleet::presence::FleetKeys {
            id: fleet.id.bytes(),
            key: *fleet.key.as_bytes(),
        });
        crate::fleet::presence::observe(bytes, self.local_address, now, fleet.as_ref())
    }

    /// A fleet letter from an unenrolled peer is also a sighting: the peer is
    /// demonstrably nearby and talking, even when its presence advertisements
    /// are not being heard. Without this, such a peer never reaches the tray.
    pub(crate) fn note_letter_peer(&mut self, from: Address, name: Option<String>, now: Clock) {
        if self.local_address == Some(from) || self.membership.contains(from) {
            return;
        }
        let name = name
            .filter(|name| crate::types::valid_name(name))
            .or_else(|| {
                self.discovery
                    .hosts()
                    .iter()
                    .find(|host| host.address == from)
                    .map(|host| host.name.clone())
            })
            .or_else(|| {
                let (peer, peer_name) = self.enrollment.peer()?;
                (peer == from).then(|| peer_name.to_string())
            });
        let Some(name) = name.filter(|name| !name.is_empty()) else {
            return;
        };
        self.observe_nearby(host_id(Some(from)), from, name, now.unix, false, None);
    }

    /// Keep a letter peer nearby while its fragments keep arriving. The
    /// inbox dedupes the completed letter, so without this the sighting
    /// lapses 30 s after the first assembly even though the peer is still
    /// transmitting the same packet.
    pub(crate) fn refresh_letter_peer(&mut self, from: Address, now: Clock) {
        if self.local_address == Some(from) || self.membership.contains(from) {
            return;
        }
        let Some(name) = self
            .discovery
            .hosts()
            .iter()
            .find(|host| host.address == from)
            .map(|host| host.name.clone())
        else {
            return;
        };
        self.observe_nearby(host_id(Some(from)), from, name, now.unix, false, None);
    }

    /// A saved member may advertise that it has reset its enrollment. Keep
    /// that public UI hint separate from membership; fresh sealed presence
    /// still takes precedence in discovery.
    pub(crate) fn hear_presence(&mut self, sight: crate::fleet::presence::Sight) {
        if !sight.authenticated
            && sight.enrolled != Some(false)
            && self.membership.contains(sight.address)
        {
            return;
        }
        let host = host_id(Some(sight.address));
        self.discovery.observe_presence(sight, host);
    }

    /// Queue one presence frame when the refresh interval has passed.
    /// An enrolled host airs only sealed presence, on the three-second
    /// cadence, handoff or idle. Only a host with no fleet loaded airs the
    /// public setup frame, so fleet members stay invisible to unenrolled
    /// scanners. Completion replies use the same cadence. Losing a presence
    /// packet must not make the peer wait for a later cycle to validate us.
    pub(crate) fn offer_presence(&mut self, now: Clock) {
        let Some(address) = self.local_address else {
            self.outbound.clear_presence();
            return;
        };
        let mark = self.presence_plan(address, now.mono);
        let Some(due) = self.presence_air.due(&mark, now.mono, crate::fleet::presence::REFRESH_MS)
        else {
            return;
        };
        let frame = match (self.membership.fleet(), due) {
            (Some(fleet), crate::fleet::airtime::PresenceDue::Sealed) => {
                let keys = crate::fleet::presence::FleetKeys {
                    id: fleet.id.bytes(),
                    key: *fleet.key.as_bytes(),
                };
                crate::fleet::presence::advertise_sealed(
                    address,
                    &self.local_name,
                    now.unix,
                    &keys,
                    mark.session,
                )
            }
            _ => crate::fleet::presence::advertise_setup(
                address,
                &self.local_name,
                now.unix,
                if self.keyring_locked { None } else { Some(self.membership.fleet().is_some()) },
            ),
        };
        match frame {
            Some(frame) if mark.handoff => self.outbound.offer_handoff_presence(frame),
            Some(frame) => self.outbound.offer(frame),
            None => self.outbound.clear_presence(),
        }
    }

    fn presence_plan(
        &mut self,
        address: Address,
        now: MonoMs,
    ) -> crate::fleet::airtime::PresenceMark {
        let fleet = self.membership.fleet().map(|fleet| fleet.id);
        let session = fleet.map(|id| self.routing_session(Some(id)));
        let handoff = self.routing.phase().busy() || self.outbound.has_live_route(now);
        crate::fleet::airtime::PresenceMark {
            address,
            name: self.local_name.clone(),
            fleet,
            session,
            handoff,
        }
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

    /// Queue one roster when the fleet, the accessory, and the refresh allow it.
    /// Changed rosters get the next non-pairing slot and a short repeat burst.
    pub(crate) fn offer_roster(&mut self, now: Clock) {
        let Some(snapshot) = self.roster_snapshot(now) else {
            self.outbound.clear_roster();
            return;
        };
        let mark = crate::fleet::airtime::RosterMark {
            fleet: snapshot.fleet,
            session: snapshot.session,
            accessory: snapshot.accessory,
            peers: snapshot.peers.clone(),
            audio_source: snapshot.audio_source,
            flag: snapshot.flag,
        };
        let assessment =
            self.roster_air.assess(&mark, now.mono, crate::fleet::presence::REFRESH_MS);
        let peers_changed = assessment.peers_changed;
        let changed = assessment.changed;
        if !changed && (!assessment.aged || self.outbound.has_roster()) {
            return;
        }
        let mut air = snapshot.air;
        air.sequence = self.roster_air.next_seq();
        let Some(fleet) = self.membership.fleet() else {
            self.outbound.clear_roster();
            return;
        };
        let keys =
            crate::fleet::presence::FleetKeys { id: fleet.id.bytes(), key: *fleet.key.as_bytes() };
        match crate::fleet::roster_air::advertise(&air, &keys) {
            Some(frame) => {
                if peers_changed {
                    let names = snapshot
                        .peers
                        .iter()
                        .map(|address| address.display())
                        .collect::<Vec<_>>()
                        .join(" ");
                    eprintln!("fleetpodsd: telling the fleet the roster is {names}");
                }
                if changed && self.roster_air.has_mark() {
                    self.roster_change_queued = Some(now.mono);
                    if snapshot.flag.is_intent() {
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

    fn roster_snapshot(&mut self, now: Clock) -> Option<PlannedRoster> {
        let reporter = self.local_address?;
        let fleet = self.membership.fleet()?.id;
        let accessory = self.config.accessory?;
        let session = self.routing_session(Some(fleet));
        if session == [0; 16] || now.unix.0 == 0 {
            return None;
        }
        let peers = self.roster_peers(now);
        let (audio_source, audio_idle) = self.roster_audio(now);
        let audio_source = audio_source.filter(|owner| peers.contains(owner));
        let audio_idle = audio_idle && audio_source.is_some();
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
            crate::fleet::roster_air::RosterFlag::Intent
        } else if audio_idle {
            crate::fleet::roster_air::RosterFlag::AudioIdle
        } else {
            crate::fleet::roster_air::RosterFlag::Plain
        };
        Some(PlannedRoster {
            fleet,
            session,
            accessory,
            peers: peers.clone(),
            audio_source,
            flag,
            air: crate::fleet::roster_air::Snapshot {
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
        })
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

    pub(crate) fn read_roster(&self, bytes: &[u8]) -> Option<crate::fleet::roster_air::Snapshot> {
        let fleet = self.membership.fleet()?;
        let keys =
            crate::fleet::presence::FleetKeys { id: fleet.id.bytes(), key: *fleet.key.as_bytes() };
        crate::fleet::roster_air::read(bytes, &keys)
    }

    pub(crate) fn hear_roster(&mut self, snapshot: crate::fleet::roster_air::Snapshot, now: Clock) {
        if Some(snapshot.reporter) == self.local_address
            || !crate::fleet::roster_air::fresh(snapshot.sent, now.unix)
            || !self.membership.contains(snapshot.reporter)
        {
            return;
        }
        let seated =
            self.discovery.refresh_session(snapshot.reporter, snapshot.session, snapshot.sent);
        if !seated {
            return;
        }
        let remembered = snapshot.peers.clone();
        let outcome = self.peers.ingest_air(
            RosterReport {
                reporter: host_id(Some(snapshot.reporter)),
                reporter_address: snapshot.reporter,
                accessory: snapshot.accessory,
                session: crate::types::SessionId(0),
                seq: snapshot.sequence,
                at: now.mono,
                sent: snapshot.sent,
                peers: snapshot.peers,
                audio_source: snapshot.audio_source,
                flag: snapshot.flag,
                origin: crate::fleet::roster::ReportOrigin::Air(snapshot.session),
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
            // Empty is an explicit disconnection, not a missing update. Keeping
            // the last nonempty list resurrects its laptop on our next setup.
            // Only accepted reports may update this cache; late/replayed or
            // other-accessory packets must not restore an obsolete seat.
            if !remembered.is_empty() {
                self.follow_roster_order(&remembered);
                self.selected.held_peers = remembered.clone();
                self.selected.held_reporter = Some(snapshot.reporter);
            } else if self.selected.held_reporter == Some(snapshot.reporter) {
                self.selected.held_peers.clear();
                self.selected.held_reporter = None;
            }
            if !remembered.contains(&snapshot.reporter) {
                self.selected.peers_seated.retain(|peer| *peer != snapshot.reporter);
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
        let generation = self.connection.generation();
        self.roster_probe = Some((generation, now.mono.saturating_add(ROSTER_PROBE_MS)));
        self.roster_probe_after = Some(now.mono.saturating_add(ROSTER_PROBE_INTERVAL_MS));
        // This existing read-only setup query elicits a control response without
        // claiming audio, changing settings, or restarting the handshake.
        self.effects.control_out.push((generation, crate::pods::setup::request_keys().to_vec()));
        eprintln!(
            "fleetpodsd: checking control liveness generation={} conflicting_reporter={reporter}",
            generation.0
        );
    }

    pub(crate) fn note_control_response(&mut self, generation: Generation) {
        if self.roster_probe.is_some_and(|(expected, _)| generation == expected) {
            self.roster_probe = None;
            eprintln!("fleetpodsd: control liveness confirmed generation={}", generation.0);
        }
    }

    fn expire_roster_probe(&mut self, now: Clock) {
        let Some((generation, deadline)) = self.roster_probe else { return };
        if generation != self.connection.generation() || self.connection.stage() != Stage::Ready {
            self.roster_probe = None;
            return;
        }
        if now.mono < deadline {
            return;
        }
        eprintln!(
            "fleetpodsd: silent control connection after roster conflict generation={}",
            generation.0
        );
        // Follow the ordinary lost-socket path: retire its generation, clear
        // local reports, and hold background reconnects while the peer settles.
        let was_busy = self.routing.phase().busy();
        self.note_socket(false, generation, now.mono);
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

    /// Keep one clock for the whole handoff, and repeat a request without changing it.
    pub(crate) fn queue_outgoing_route(&mut self, now: Clock) {
        self.expire_route(now);
        match self.routing.phase() {
            crate::fleet::route::Phase::WaitingAdmission => self.queue_request(now),
            crate::fleet::route::Phase::Connecting => self.queue_connection(now),
            crate::fleet::route::Phase::WaitingCompletion => self.resend_connection(now),
            _ => {}
        }
    }

    fn offer_route_frame(&mut self, frame: Vec<u8>, now: Clock) {
        let Some(message) = self.read_route(&frame) else {
            return;
        };
        if !crate::fleet::route_air::fresh(message.sent, now.unix) {
            return;
        }
        let remaining = message
            .sent
            .0
            .saturating_add(crate::fleet::route_air::LIFETIME_MS)
            .saturating_sub(now.unix.0);
        self.outbound.offer_route(frame, now.mono.saturating_add(remaining));
    }

    fn expire_route(&mut self, now: Clock) {
        if !self.routing.phase().busy() {
            self.route_wait_from = None;
            self.route_air_tx = None;
            self.route_air_at = None;
            self.route_packet = None;
            self.route_block = None;
            self.route_connection = None;
            return;
        }
        let tx = self.routing.tx();
        if self.route_air_tx != Some(tx) {
            self.route_air_tx = Some(tx);
            self.route_wait_from = Some(now.mono);
            self.route_air_at = None;
            self.route_packet = None;
            self.route_block = None;
            self.route_connection = None;
        }
        if self
            .route_wait_from
            .is_some_and(|at| now.mono.saturating_since(at) >= crate::fleet::route_air::LIFETIME_MS)
        {
            let _ = self.routing.fail(tx, "timed_out", now.unix);
            self.outbound.clear_route();
        }
    }

    fn queue_request(&mut self, now: Clock) {
        let due = self
            .route_air_at
            .is_none_or(|at| now.mono.saturating_since(at) >= crate::fleet::route_air::RETRY_MS);
        if !due {
            return;
        }
        if self.route_packet.is_none() {
            match self.seal_request(now, self.routing.tx()) {
                Ok(frame) => {
                    let peer =
                        self.routing.peer().map(|address| address.display()).unwrap_or_default();
                    eprintln!("fleetpodsd: asking {peer} for the AirPods");
                    self.route_block = None;
                    self.route_packet = Some(frame);
                }
                Err(reason) => {
                    if self.route_block != Some(reason) {
                        eprintln!("fleetpodsd: AirPods request not sent: {reason}");
                        self.route_block = Some(reason);
                    }
                    return;
                }
            }
        }
        let Some(frame) = self.route_packet.clone() else {
            return;
        };
        self.route_air_at = Some(now.mono);
        self.offer_route_frame(frame, now);
    }

    fn queue_connection(&mut self, now: Clock) {
        if self.connection.stage() != Stage::Ready {
            return;
        }
        if self.route_connection.is_none() {
            self.route_connection = self.seal_followup(
                crate::fleet::route_air::Kind::Connection,
                crate::fleet::route_air::Answer::Ok,
                now,
            );
        }
        let Some(frame) = self.route_connection.clone() else {
            return;
        };
        if self.routing.note_connecting(self.routing.tx()) {
            self.route_air_at = Some(now.mono);
            self.offer_route_frame(frame, now);
        }
    }

    fn resend_connection(&mut self, now: Clock) {
        let due = self
            .route_air_at
            .is_none_or(|at| now.mono.saturating_since(at) >= crate::fleet::route_air::RETRY_MS);
        let Some(frame) = self.route_connection.clone() else {
            return;
        };
        if !due {
            return;
        }
        self.route_air_at = Some(now.mono);
        self.offer_route_frame(frame, now);
    }

    /// Fleet members currently on the configured accessory.
    ///
    /// The audio source is not the whole seat. Another laptop that announced
    /// itself seated stays beside this one when playback starts here.
    fn seated_members(&self) -> Vec<Address> {
        let Some(reporter) = self.local_address else {
            return Vec::new();
        };
        let Some(accessory) = self.config.accessory else {
            return Vec::new();
        };
        let mut peers = Vec::new();
        let add = |peers: &mut Vec<Address>, peer: Address| {
            if peer != accessory
                && self.membership.contains(peer)
                && !peers.contains(&peer)
                && peers.len() < 2
            {
                peers.push(peer);
            }
        };
        if self.connection.stage() == Stage::Ready {
            add(&mut peers, reporter);
        }
        for peer in &self.selected.peers_seated {
            add(&mut peers, *peer);
        }
        for peer in &self.selected.held_peers {
            add(&mut peers, *peer);
        }
        if let Some(remote) = self.accessory.remote_address.as_fresh().copied() {
            add(&mut peers, remote);
        }
        peers
    }

    /// Who this laptop tells the fleet is on the pods.
    ///
    /// Once the pods have sent their device list, that list is the roster.
    /// A laptop we used to hear is not kept on it. Before the first list, the
    /// seated members stand in so a playback roster can still name a neighbor.
    fn roster_peers(&self, now: Clock) -> Vec<Address> {
        // Once the pods' list has been seen, a drop resets the saved
        // roster: the remembered seated members stand in only before the
        // first list, never after one was dropped.
        if self.selected.pod_list_seen {
            return self.pod_broadcast(now);
        }
        if !self.pod_peers_known {
            return self.seated_members();
        }
        self.pod_broadcast(now)
    }

    /// The pods' connected devices, published only while this laptop is one of
    /// at most two. Any other shape is an empty roster, matching the previous daemon.
    fn pod_broadcast(&self, now: Clock) -> Vec<Address> {
        let Some(local) = self.local_address else {
            return Vec::new();
        };
        if self.connection.stage() != Stage::Ready
            || !self.pod_peers.contains(&local)
            || self.pod_peers.len() > 2
        {
            return Vec::new();
        }
        // Two laptops connecting at once can each be told they are alone.
        // The other laptop's fresh roster completes the pair until the
        // pods' own list catches up (or supersedes this).
        let report = self.config.accessory.zip(self.selected.held_reporter).and_then(
            |(accessory, reporter)| {
                self.peers
                    .fresh_from(now, accessory, reporter)
                    .map(|report| report.peers.as_slice())
            },
        );
        crate::fleet::roster::complete_solo_list(
            &self.pod_peers,
            local,
            self.selected.held_reporter,
            report.unwrap_or(&[]),
        )
    }

    pub(crate) fn note_pod_peers(&mut self, peers: Vec<Address>, now: crate::types::UnixMs) {
        let same = self.pod_peers.len() == peers.len()
            && peers.iter().all(|peer| self.pod_peers.contains(peer));
        if self.pod_peers_known && same {
            return;
        }
        let peers = self.join_order(&peers, now);
        self.pod_peers_known = true;
        self.selected.pod_list_seen = true;
        self.peer_playback.retain(|peer, _| peers.contains(peer));
        self.pod_peers = peers;
        self.pod_peers_at = Some(now);
    }

    pub(crate) fn note_peer_playback(&mut self, peer: Address, playing: bool, now: Clock) {
        if self.local_address == Some(peer) {
            return;
        }
        // Accept media only from a device on this control session's peer list.
        if !self.pod_peers.contains(&peer) {
            return;
        }
        if self.peer_playback.get(&peer).is_none_or(|old| old.0 != playing) {
            eprintln!("fleetpodsd: peer {} media playing={playing}", peer.display());
            self.idle_claimed = None;
        }
        self.peer_playback.insert(peer, (playing, now.mono));
        self.contest_started_outside_playback(peer, playing, now);
        self.note_peer_stem_relay(peer, playing, now);
        self.effects.announce_dirty = true;
    }

    /// A peer's own playback state can update an older accessory source report.
    /// Third-party roster summaries cannot turn someone else's playback off.
    fn remote_playback(&self, peer: Address, now: Clock) -> Option<(bool, MonoMs)> {
        // The pods report a peer's playback when it changes, not on a timer, and these reports
        // are cleared when the link drops. On a live link the last one stands until the next.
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
            .filter(|(_, at)| self.accessory.source.at().is_none_or(|source| *at >= source))
    }

    fn roster_audio(&self, now: Clock) -> (Option<Address>, bool) {
        let resolved = self.resolved(now);
        // Publish accessory observations, not an inferred peer report under
        // our own name. Otherwise two laptops can keep a guessed owner alive.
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
        // A laptop on the pods announces `Omarchy - <host>`; that peer is
        // never an Apple device, and a name learned before this rule is dropped.
        if crate::devices::omarchy_label(label) {
            if self.apple_labels.remove(&address).is_some() {
                self.apple_labels_dirty = true;
            }
            return;
        }
        let Some(label) = crate::devices::valid_label(label) else {
            return;
        };
        if self.apple_labels.get(&address).is_some_and(|old| {
            old == label
                || (crate::devices::generic_label(label) && !crate::devices::generic_label(old))
        }) {
            return;
        }
        self.apple_labels.insert(address, label.to_owned());
        self.apple_labels_dirty = true;
    }

    pub(crate) fn take_apple_names(
        &mut self,
    ) -> Option<std::collections::HashMap<Address, String>> {
        std::mem::take(&mut self.apple_labels_dirty).then(|| self.apple_labels.clone())
    }

    pub(crate) fn introduce_peers(&mut self) {
        if self.connection.stage() != Stage::Ready || !self.pod_peers_known {
            return;
        }
        let Some(local) = self.local_address else {
            return;
        };
        if !self.pod_peers.contains(&local) {
            return;
        }
        let generation = self.connection.generation();
        if self.selected.introduced_peers.0 != generation {
            self.selected.introduced_peers = (generation, Vec::new());
            self.selected.peer_media_sent.clear();
        }
        self.selected.peer_media_sent.retain(|peer, _| self.pod_peers.contains(peer));
        self.selected.introduced_peers.1.retain(|peer| self.pod_peers.contains(peer));
        let playing = self.audio.local_playing() && !self.accessory.playback_blocked();
        for peer in &self.pod_peers {
            if *peer == local {
                continue;
            }
            if !self.selected.introduced_peers.1.contains(peer) {
                for packet in
                    crate::pods::peer::introduction(local, *peer, &self.local_name, playing)
                {
                    self.effects.control_out.push((generation, packet));
                }
                self.selected.introduced_peers.1.push(*peer);
            } else if self.selected.peer_media_sent.get(peer) != Some(&playing) {
                let packet =
                    crate::pods::peer::media_information(local, *peer, &self.local_name, playing);
                self.effects.control_out.push((generation, packet));
            }
            self.selected.peer_media_sent.insert(*peer, playing);
        }
    }

    fn seal_request(&mut self, now: Clock, tx: u64) -> Result<Vec<u8>, &'static str> {
        let source = self.local_address.ok_or("no local address")?;
        let target = self.routing.peer().ok_or("no peer")?;
        let fleet = self.membership.fleet().ok_or("no fleet")?;
        let accessory = self.config.accessory.ok_or("no accessory")?;
        if !self.membership.contains(target) {
            return Err("peer is not a fleet member");
        }
        let fleet_id = fleet.id;
        let keys =
            crate::fleet::presence::FleetKeys { id: fleet.id.bytes(), key: *fleet.key.as_bytes() };
        let Some(target_session) = self.discovery.hosts().iter().find_map(|host| {
            (host.address == target && host.authenticated).then_some(host.session).flatten()
        }) else {
            return Err("peer has no routing session");
        };
        let source_session = self.routing_session(Some(fleet_id));
        if source_session == [0; 16] {
            return Err("local routing session is empty");
        }
        if now.unix.0 == 0 {
            return Err("clock is unset");
        }
        self.route_seq = self.route_seq.saturating_add(1);
        if self.route_seq == 0 {
            return Err("route sequence wrapped");
        }
        let message = crate::fleet::route_air::Message {
            kind: crate::fleet::route_air::Kind::Request,
            result: crate::fleet::route_air::Answer::Ok,
            source,
            target,
            source_session,
            target_session,
            sequence: self.route_seq,
            transaction: tx.to_be_bytes(),
            sent: now.unix,
            accessory,
            retain: None,
        };
        crate::fleet::route_air::advertise(&message, &keys).ok_or("route packet did not seal")
    }

    fn seal_followup(
        &mut self,
        kind: crate::fleet::route_air::Kind,
        result: crate::fleet::route_air::Answer,
        now: Clock,
    ) -> Option<Vec<u8>> {
        let source = self.local_address?;
        let target = self.routing.peer()?;
        let fleet = self.membership.fleet()?;
        let accessory = self.config.accessory?;
        let fleet_id = fleet.id;
        let keys =
            crate::fleet::presence::FleetKeys { id: fleet.id.bytes(), key: *fleet.key.as_bytes() };
        let target_session = self.discovery.hosts().iter().find_map(|host| {
            (host.address == target && host.authenticated).then_some(host.session).flatten()
        })?;
        let source_session = self.routing_session(Some(fleet_id));
        let retain = self.routing.retain();
        if source_session == [0; 16] || now.unix.0 == 0 || retain.is_none() {
            return None;
        }
        self.route_seq = self.route_seq.saturating_add(1);
        if self.route_seq == 0 {
            return None;
        }
        let message = crate::fleet::route_air::Message {
            kind,
            result,
            source,
            target,
            source_session,
            target_session,
            sequence: self.route_seq,
            transaction: self.routing.tx().to_be_bytes(),
            sent: now.unix,
            accessory,
            retain,
        };
        crate::fleet::route_air::advertise(&message, &keys)
    }

    pub(crate) fn read_route(&self, bytes: &[u8]) -> Option<crate::fleet::route_air::Message> {
        let fleet = self.membership.fleet()?;
        let keys =
            crate::fleet::presence::FleetKeys { id: fleet.id.bytes(), key: *fleet.key.as_bytes() };
        crate::fleet::route_air::read(bytes, &keys)
    }

    pub(crate) fn hear_route(&mut self, message: crate::fleet::route_air::Message, now: Clock) {
        use crate::fleet::route_air::{Answer, Kind};
        let Some(local) = self.local_address else {
            return;
        };
        if message.target != local || !crate::fleet::route_air::fresh(message.sent, now.unix) {
            return;
        }
        let Some(fleet) = self.membership.fleet().map(|fleet| fleet.id) else {
            return;
        };
        if message.target_session != self.routing_session(Some(fleet)) {
            eprintln!(
                "fleetpodsd: route from {} ignored: session does not match",
                message.source.display()
            );
            return;
        }
        if !self.membership.contains(message.source) {
            eprintln!(
                "fleetpodsd: route from {} ignored: not a fleet member",
                message.source.display()
            );
            return;
        }
        let known =
            self.discovery.refresh_session(message.source, message.source_session, message.sent);
        if !known {
            eprintln!(
                "fleetpodsd: route from {} ignored: sender session is not the one heard",
                message.source.display()
            );
            return;
        }
        if message.kind == Kind::Request {
            self.hear_request(message, now);
            return;
        }
        let tx = u64::from_be_bytes(message.transaction);
        if self.routing.tx() != tx || self.routing.peer() != Some(message.source) {
            return;
        }
        // Admissions, connections, and completions get no replay
        // protection from the request watermark, so remember each one
        // exactly: a captured sealed frame replayed verbatim inside its
        // freshness window must not flip an admitted handoff back to
        // failed. This is exact-frame dedupe, not a sequence watermark —
        // BLE advertisements genuinely reorder, and an older admission
        // can legitimately arrive after a newer busy answer.
        let seen = SeenRoute {
            source: message.source,
            session: message.source_session,
            tx,
            kind: message.kind,
            sequence: message.sequence,
        };
        if self.route_seen.contains(&seen) {
            return;
        }
        self.route_seen.push(seen);
        if self.route_seen.len() > 128 {
            self.route_seen.remove(0);
        }
        match (message.kind, message.result) {
            (Kind::Admission, Answer::Ok | Answer::VerifyConnection) => {
                eprintln!(
                    "fleetpodsd: {} admitted the AirPods request ({})",
                    message.source.display(),
                    message.result.text()
                );
                if self.routing.admit(tx, true, message.retain) == crate::fleet::route::Admit::Stale
                {
                    return;
                }
                // The peer dropped the link. Open ours. An outstanding
                // explicit switch claims on the new link; otherwise audio
                // stays unclaimed.
                if self.seat.user_intent_fresh(now.mono) {
                    self.claim_seat_user(now);
                    eprintln!("fleetpodsd: finishing an explicit user switch after admission");
                }
                self.open_connection(now.mono);
            }
            (Kind::Admission, Answer::Busy) => {
                let _ = self.routing.peer_busy(tx, now.mono);
            }
            (Kind::Admission, other) => {
                let _ = self.routing.fail(tx, other.text(), now.unix);
                self.background_admission_failed(other == Answer::Unavailable, now);
            }
            (Kind::Connection, _) => self.hear_connection(&message, now),
            (Kind::Complete, _) => {
                let alongside = self.routing.retain() == Some(message.source);
                let _ = self.routing.complete(tx, alongside, now.unix);
            }
            (Kind::Request, _) => {}
        }
    }

    /// A full seat can still admit a fleet laptop when this laptop holds
    /// one slot and the other is an idle device: this laptop stays, the
    /// priority pair becomes (this laptop, the requester), and the idle
    /// device gives up its slot. A playing remote device is never the one
    /// displaced, and a requester already seated needs no admission.
    fn full_seat_retain(
        seated: &[Address],
        local: Option<Address>,
        source: Address,
        holder: &Holder,
    ) -> Option<Address> {
        let local = local?;
        if seated.len() != 2 || !seated.contains(&local) || seated.contains(&source) {
            return None;
        }
        if matches!(holder, Holder::Remote { playing: true, .. }) {
            return None;
        }
        Some(local)
    }

    fn hear_request(&mut self, message: crate::fleet::route_air::Message, now: Clock) {
        use crate::fleet::route_air::Answer;
        let key = (message.source, message.source_session);
        if self.route_water.iter().any(|mark| {
            mark.source == key.0 && mark.session == key.1 && message.sequence <= mark.sequence
        }) {
            if let Some(saved) = &self.route_reply {
                if saved.source == key.0
                    && saved.session == key.1
                    && saved.sequence == message.sequence
                {
                    self.offer_route_frame(saved.packet.clone(), now);
                }
            }
            return;
        }
        // A laptop asking for a seat is not on the pods, whatever older
        // evidence (a remote source report, a held peer) still names it.
        let mut seated = self.seated_members();
        seated.retain(|peer| *peer != message.source);
        eprintln!(
            "fleetpodsd: fleet seat request from {} control={}",
            message.source,
            self.connection.stage().wire()
        );
        let (answer, retain, take) = if self.routing.phase().busy()
            || self.selected.priority_until.is_some()
            || self.connection.apple_reconnect()
        {
            (Answer::Busy, None, false)
        } else if self.connection.stage() != Stage::Ready {
            (Answer::Unavailable, None, false)
        } else if let Holder::Remote { address: Some(peer), playing: true } =
            self.resolved(now).holder
        {
            if self.pod_peers_known
                && self.pod_peers.contains(&peer)
                && Some(peer) != self.local_address
                && peer != message.source
            {
                (Answer::Ok, Some(peer), true)
            } else {
                (Answer::RosterChanged, None, false)
            }
        } else if seated.len() == 1 {
            (Answer::Ok, Some(seated[0]), true)
        } else if let Some(local) = Self::full_seat_retain(
            &seated,
            self.local_address,
            message.source,
            &self.resolved(now).holder,
        ) {
            (Answer::Ok, Some(local), true)
        } else {
            (Answer::RosterChanged, None, false)
        };
        if !take {
            eprintln!(
                "fleetpodsd: fleet seat request from {} refused answer={answer:?} holder={:?} seated={seated:?} pod_peers={:?} known={}",
                message.source,
                self.resolved(now).holder,
                self.pod_peers,
                self.pod_peers_known
            );
        }
        if take {
            let tx = u64::from_be_bytes(message.transaction);
            if !self.routing.accept_request(message.source, tx) || !self.routing.grant(tx, retain) {
                if self.reply_admission(&message, Answer::Busy, None, now) {
                    self.remember_route(&message);
                }
                return;
            }
            if let Some(stay) = retain {
                if Some(stay) != self.local_address {
                    self.step_back(now);
                    self.effects.drop_link = true;
                    self.pending_admission = Some(PendingAdmission {
                        request: message.clone(),
                        until: now.mono.saturating_add(8_000),
                        release: Some(self.connection.generation()),
                    });
                    self.remember_route(&message);
                    eprintln!(
                        "fleetpodsd: waiting for Bluetooth release before admitting {}",
                        message.source
                    );
                    return;
                } else if self.pod_peers_known
                    && self.pod_peers.len() == 2
                    && !self.pod_peers.contains(&message.source)
                {
                    let packet = crate::pods::setup::priority(stay, Some(message.source)).unwrap();
                    self.queue_priority(packet, now);
                    self.pending_admission = Some(PendingAdmission {
                        request: message.clone(),
                        until: now.mono.saturating_add(5_000),
                        release: None,
                    });
                    self.remember_route(&message);
                    eprintln!(
                        "fleetpodsd: reserving pair {stay} {} before fleet admission",
                        message.source
                    );
                    return;
                }
            }
        }
        // Admission grants a connection slot. Only the peer's explicit
        // roster playback intent can make the current audio owner step back.
        if self.reply_admission(&message, answer, retain, now) {
            self.remember_route(&message);
        }
    }

    fn remember_route(&mut self, message: &crate::fleet::route_air::Message) {
        self.route_water.push(RouteMark {
            source: message.source,
            session: message.source_session,
            sequence: message.sequence,
        });
        if self.route_water.len() > 128 {
            self.route_water.remove(0);
        }
    }

    pub(crate) fn finish_admission(&mut self, result: crate::fleet::route_air::Answer, now: Clock) {
        let Some(pending) = self.pending_admission.take() else {
            return;
        };
        let request = pending.request;
        self.selected.priority_until = None;
        let tx = u64::from_be_bytes(request.transaction);
        if self.routing.tx() != tx
            || self.routing.phase() != crate::fleet::route::Phase::WaitingConnection
        {
            return;
        }
        let retain = self.routing.retain();
        if result != crate::fleet::route_air::Answer::Ok {
            self.routing.fail(tx, result.text(), now.unix);
        }
        eprintln!(
            "fleetpodsd: fleet admission prerequisite {} for {}",
            result.text(),
            request.source
        );
        self.reply_admission(&request, result, retain, now);
    }

    pub(crate) fn note_link_released(
        &mut self,
        accessory: Address,
        generation: Generation,
        ok: bool,
        now: Clock,
    ) {
        if self.pending_admission.as_ref().is_some_and(|pending| {
            pending.release == Some(generation) && pending.request.accessory == accessory
        }) {
            let result = if ok {
                crate::fleet::route_air::Answer::Ok
            } else {
                crate::fleet::route_air::Answer::ConnectionFailed
            };
            self.finish_admission(result, now);
        }
    }

    pub(crate) fn note_pair_reserved(&mut self, now: Clock) {
        if self.pending_admission.as_ref().is_some_and(|pending| pending.release.is_none()) {
            self.finish_admission(crate::fleet::route_air::Answer::Ok, now);
        }
    }

    fn hear_connection(&mut self, message: &crate::fleet::route_air::Message, now: Clock) {
        if self.pending_admission.is_some() {
            return;
        }
        if self.routing.phase() != crate::fleet::route::Phase::WaitingConnection {
            if let Some(saved) = &self.route_reply {
                if saved.source == message.source
                    && saved.session == message.source_session
                    && saved.sequence == message.sequence
                {
                    self.offer_route_frame(saved.packet.clone(), now);
                }
            }
            return;
        }
        let tx = u64::from_be_bytes(message.transaction);
        if self.routing.tx() != tx || self.routing.peer() != Some(message.source) {
            return;
        }
        self.reply_followup(message, crate::fleet::route_air::Kind::Complete, now);
        // Retaining the Apple player replaces this laptop, not a join alongside it.
        let alongside = self.routing.retain() == Some(message.target);
        let _ = self.routing.complete(tx, alongside, now.unix);
    }

    fn reply_followup(
        &mut self,
        incoming: &crate::fleet::route_air::Message,
        kind: crate::fleet::route_air::Kind,
        now: Clock,
    ) {
        let Some(fleet) = self.membership.fleet() else {
            return;
        };
        let fleet_id = fleet.id;
        let keys =
            crate::fleet::presence::FleetKeys { id: fleet.id.bytes(), key: *fleet.key.as_bytes() };
        let source_session = self.routing_session(Some(fleet_id));
        self.route_seq = self.route_seq.saturating_add(1);
        if self.route_seq == 0 || now.unix.0 == 0 {
            return;
        }
        let message = crate::fleet::route_air::Message {
            kind,
            result: crate::fleet::route_air::Answer::Ok,
            source: incoming.target,
            target: incoming.source,
            source_session,
            target_session: incoming.source_session,
            sequence: self.route_seq,
            transaction: incoming.transaction,
            sent: now.unix,
            accessory: incoming.accessory,
            retain: incoming.retain,
        };
        let Some(packet) = crate::fleet::route_air::advertise(&message, &keys) else {
            return;
        };
        self.route_reply = Some(SavedRoute {
            source: incoming.source,
            session: incoming.source_session,
            sequence: incoming.sequence,
            packet: packet.clone(),
        });
        self.offer_route_frame(packet, now);
    }

    fn reply_admission(
        &mut self,
        request: &crate::fleet::route_air::Message,
        result: crate::fleet::route_air::Answer,
        retain: Option<Address>,
        now: Clock,
    ) -> bool {
        let Some(fleet) = self.membership.fleet() else {
            return false;
        };
        let fleet_id = fleet.id;
        let keys =
            crate::fleet::presence::FleetKeys { id: fleet.id.bytes(), key: *fleet.key.as_bytes() };
        let source_session = self.routing_session(Some(fleet_id));
        self.route_seq = self.route_seq.saturating_add(1);
        if self.route_seq == 0 || now.unix.0 == 0 {
            return false;
        }
        let message = crate::fleet::route_air::Message {
            kind: crate::fleet::route_air::Kind::Admission,
            result,
            source: request.target,
            target: request.source,
            source_session,
            target_session: request.source_session,
            sequence: self.route_seq,
            transaction: request.transaction,
            sent: now.unix,
            accessory: request.accessory,
            retain,
        };
        let Some(packet) = crate::fleet::route_air::advertise(&message, &keys) else {
            return false;
        };
        self.route_reply = Some(SavedRoute {
            source: request.source,
            session: request.source_session,
            sequence: request.sequence,
            packet: packet.clone(),
        });
        self.offer_route_frame(packet, now);
        true
    }

    pub(crate) fn take_roster_watermark(&mut self) -> Option<Vec<u8>> {
        if !self.roster_dirty {
            return None;
        }
        self.roster_dirty = false;
        Some(self.peers.export_air())
    }

    pub(crate) fn note_presence_aired(&mut self, now: MonoMs) {
        let Some(address) = self.local_address else {
            return;
        };
        let mark = self.presence_plan(address, now);
        self.presence_air.note_aired(mark, now);
    }

    pub fn set_profiles(&mut self, profiles: Vec<Profile>) {
        self.audio.set_offers(profiles);
    }

    pub fn activate_profile(&mut self) -> Option<&str> {
        let selected = self.audio.activate();
        selected
    }

    pub fn invite(
        &mut self,
        peer: Address,
        name: &str,
        code: Code,
        id: InvitationId,
        now: Clock,
    ) -> bool {
        let Some(local) = self.local_address else {
            return false;
        };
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
        let Some(local) = self.local_address else {
            return false;
        };
        self.enrollment.receive_invite(local, peer, name, id, now.mono)
    }

    pub fn auth_rejected(&mut self, id: InvitationId, attempt: u8) -> bool {
        self.enrollment.auth_rejected(id, attempt)
    }

    pub fn auth_accepted(&mut self, id: InvitationId, proposal: Proposal) -> bool {
        self.enrollment.auth_accepted(id, proposal)
    }

    /// Call after the keyring write has returned. A `true` return is not a
    /// successful enrollment; the confirmation message still has to arrive.
    pub fn persist_enrollment(&mut self, id: InvitationId) -> Result<(), Reject> {
        let Some(proposal) = self.enrollment.proposal().cloned() else {
            return Err(Reject::Empty);
        };
        self.membership.apply(proposal)?;
        if !self.enrollment.note_persisted(id) {
            return Err(Reject::Empty);
        }
        Ok(())
    }

    pub fn confirm_enrollment(&mut self, id: InvitationId) -> bool {
        self.enrollment.note_confirmed(id)
    }

    pub fn set_accessory_keys(&mut self, address: Address, keys: AccessoryKeys) {
        self.membership.set_accessory_keys(address, keys);
    }

    /// Load the whole stored key map (startup / keyring unlock).
    pub fn set_accessory_key_map(
        &mut self,
        keys: std::collections::BTreeMap<Address, AccessoryKeys>,
    ) {
        for (address, keys) in keys {
            self.membership.set_accessory_keys(address, keys);
        }
    }

    /// The selected accessory's keys, if it has any.
    pub(crate) fn selected_keys(&self) -> Option<&AccessoryKeys> {
        self.config.accessory.and_then(|address| self.membership.accessory_keys(address))
    }

    pub fn mark_secrets_unavailable(&mut self) {
        self.membership.mark_unavailable();
    }

    pub fn start_route(&mut self, peer: Address) -> Start {
        self.routing.start(peer)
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

    /// The keyring opened after a locked start: load what it holds, and save keys learned meanwhile.
    pub(crate) fn keyring_unlocked(
        &mut self,
        fleet: Option<Fleet>,
        keys: Option<std::collections::BTreeMap<Address, AccessoryKeys>>,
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
        fleet.members.retain(|member| member.address != peer);
        if fleet.members.is_empty() {
            return Err("use fleet reset to clear the last saved fleet member");
        }
        Ok(Some(fleet))
    }

    pub(crate) fn remove_fleet_member(
        &mut self,
        peer: Address,
        _stored: crate::linux::keyring::KeyringStoredFleet,
    ) {
        if self.preferred_connector().is_some_and(|r| r.owner == peer) {
            self.activity_preference.clear();
        }
        self.membership.remove(peer);
        self.discovery.forget(peer);
        self.peers.forget(peer);
        self.selected.peers_seated.retain(|address| *address != peer);
        self.selected.held_peers.retain(|address| *address != peer);
        if self.selected.held_reporter == Some(peer) {
            self.selected.held_reporter = None;
            self.selected.held_peers.clear();
        }
        self.peer_playback.remove(&peer);
        self.selected.peer_media_sent.remove(&peer);
        self.selected.introduced_peers.1.retain(|address| *address != peer);
        self.roster_dirty = true;
        self.effects.announce_dirty = true;
    }

    /// An incoming invitation the adapter is holding aside across a local
    /// fleet reset. Which invitation may be held, and putting it back, are
    /// decided here — the adapter only runs the keyring deletion between.
    pub(crate) fn take_invitation(
        &mut self,
        id: InvitationId,
    ) -> Result<InvitationSave, &'static str> {
        if self.enrollment.id() != Some(id)
            || self.enrollment.phase() != crate::fleet::enroll::Phase::Incoming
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

    /// Whether this machine may drop its fleet and immediately invite `peer`.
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

    pub(crate) fn reset_fleet(&mut self, _cleared: crate::linux::keyring::KeyringCleared) {
        self.membership.mark_unlocked();
        self.membership.mark_confirmed_empty();
        self.keyring_locked = false;
        self.effects.keyring_dirty = false;
        self.commit.clear();
        self.enrollment = Enrollment::new();
        self.pake = None;
        self.offer = None;
        self.outbox.clear();
        self.radio_inbox = crate::fleet::radio::Inbox::new();
        self.outbound = crate::fleet::radio::Schedule::new();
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
        self.route_seq = 0;
        self.route_air_tx = None;
        self.route_air_at = None;
        self.route_wait_from = None;
        self.route_water.clear();
        self.route_seen.clear();
        self.route_reply = None;
        self.pending_admission = None;
        self.session.clear_intent();
        self.route_packet = None;
        self.route_block = None;
        self.route_connection = None;
        self.routing_session(None);
        self.roster_seq = 0;
        self.roster_air.reset();
        self.roster_change_queued = None;
        self.presence_air.reset();
        self.effects.announce_dirty = true;
        eprintln!("fleetpodsd: local fleet reset; AirPods pairing preserved");
    }

    pub fn restore_fleet(&mut self, fleet: Fleet) {
        let proposal = Proposal { id: fleet.id, key: fleet.key, members: fleet.members };
        let _ = self.membership.apply(proposal);
    }

    pub fn announcement(&self) -> Announcement {
        Announcement {
            host: host_id(self.local_address),
            address: self.local_address,
            name: self.local_name.clone(),
            seated: self.connection.stage() == Stage::Ready,
        }
    }

    pub fn audio_roster(&mut self, now: Clock) -> Option<RosterReport> {
        self.accessory.source.as_fresh()?;
        let (audio_source, audio_idle) = self.roster_audio(now);
        let reporter = self.local_address?;
        let accessory = self.config.accessory?;
        self.roster_seq = self.roster_seq.saturating_add(1);
        let flag = if self.roster_intent(now) && audio_source != Some(reporter) {
            crate::fleet::roster_air::RosterFlag::Intent
        } else if audio_idle {
            crate::fleet::roster_air::RosterFlag::AudioIdle
        } else {
            crate::fleet::roster_air::RosterFlag::Plain
        };
        Some(RosterReport {
            reporter: host_id(Some(reporter)),
            reporter_address: reporter,
            accessory,
            session: self.routing.session(),
            seq: self.roster_seq,
            at: now.mono,
            sent: now.unix,
            peers: self.roster_peers(now),
            audio_source,
            flag,
            origin: crate::fleet::roster::ReportOrigin::InProcess,
            last_use: UnixMs(0),
        })
    }

    pub fn note_lid(&mut self, open: bool, now: MonoMs) {
        let state = if open { LidState::Open } else { LidState::Closed };
        if open && self.accessory.lid.last_known != Some(LidState::Open) {
            let out = |pod: &crate::types::Evidence<Pod>| {
                pod.known()
                    .is_some_and(|pod| pod.in_ear == Some(true) || pod.in_case == Some(false))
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
            let worn = |pod: &crate::types::Evidence<crate::pods::reports::Pod>| {
                pod.known().is_some_and(|pod| pod.in_ear == Some(true))
            };
            if !worn(&self.accessory.left) && !worn(&self.accessory.right) {
                self.hold.clear_displacement();
            }
        }
        // Availability is evaluated in reconnect_preferred after all evidence
        // for this input arrives. Only the remembered fleet host may react.
    }

    /// A proximity advertisement. The control link keeps bud reports once it is ready.
    /// Case battery and the lid still follow the advertisement.
    pub(crate) fn hear_proximity(&mut self, address: Address, payload: &[u8], now: Clock) {
        // Unpaired advertisements are observations of separate candidates. They
        // cannot drive connection, audio, or overwrite another candidate's state.
        if self.config.accessory.is_none() {
            if self.nearby_pods.hear(address, payload, now.mono) {
                if let Some(report) = self.nearby_pods.selected_report(now.mono) {
                    self.accessory = report;
                }
            }
            return;
        }
        // Which known accessory is speaking? The selected one by its direct
        // address, or any keyed accessory whose IRK resolves the advertiser,
        // or a tracked accessory seen at its identity address.
        let selected = self.config.accessory;
        let owner = if selected == Some(address) {
            selected
        } else if let Some(found) =
            self.membership.accessory_for_advertiser(address, crate::pods::air::resolves)
        {
            Some(found)
        } else if self.tracked.contains_key(&address) {
            Some(address)
        } else {
            None
        };
        if crate::pods::air::pairing_model(payload).is_some() {
            match owner {
                Some(owner) if Some(owner) == selected => {
                    if self.membership.accessory_keys_ready(owner) {
                        if !self.pairing_elsewhere(now.mono) {
                            eprintln!(
                                "fleetpodsd: known AirPods entered pairing mode; holding reconnects"
                            );
                        }
                        self.accessory.pairing_at = Some(now.mono);
                        self.enforce_connection_admission(now.mono);
                    }
                }
                Some(owner) => {
                    self.tracked.entry(owner).or_default().pairing_at = Some(now.mono);
                }
                None => {}
            }
            return;
        }
        let Some(sight) = crate::pods::air::parse(payload) else {
            return;
        };
        let Some(owner) = owner else {
            return;
        };
        if Some(owner) != selected {
            let was_worn =
                self.tracked.get(&owner).is_some_and(|report| report.wearing() == Some(true));
            self.track_other(owner, address, &sight, now);
            let is_worn =
                self.tracked.get(&owner).is_some_and(|report| report.wearing() == Some(true));
            if !was_worn && is_worn {
                self.maybe_promote(owner, now);
            }
            return;
        }
        let keys = self.selected_keys().cloned();
        let irk_known = keys.is_some();
        let irk_match =
            keys.as_ref().is_some_and(|keys| crate::pods::air::resolves(&keys.irk, address));
        // The placement, lid, and case fields are plaintext. Until the
        // stored IRK can resolve the advertiser, only the configured
        // accessory's own address may speak for it — otherwise any nearby
        // radio with a recognized model byte could drive this accessory's
        // lid, placement, and stowed-connection decisions.
        if !irk_match && self.config.accessory != Some(address) {
            return;
        }
        let recognized = sight.model != Model::Unknown;
        let model = if recognized { sight.model } else { self.accessory.model };
        let Some(decision) =
            crate::pods::air::decide(irk_match, recognized, model.is_headset(), irk_known)
        else {
            return;
        };
        // Normal placement reports can interleave with pairing advertisements.
        // They do not cancel a fresh pairing indication; a closed lid does.
        if sight.lid == Some(LidState::Closed) {
            self.accessory.pairing_at = None;
        }
        self.accessory.note_advertisement(now.mono, sight.connection);
        if decision.adopt_model {
            self.accessory.note_model(sight.model);
        }
        if let Some(worn) = sight.head_worn {
            let previous = self.accessory.head_worn();
            self.accessory.note_head_worn(worn, now.mono);
            let changed = previous != self.accessory.head_worn();
            self.note_ears(now.mono);
            if changed {
                eprintln!("fleetpodsd: advertised head wear address={owner} worn={worn}");
            }
        }
        let link_up = self.connection.stage() == Stage::Ready;
        if !link_up && !model.is_headset() {
            let previous = (
                self.accessory.left_placement.known().copied(),
                self.accessory.right_placement.known().copied(),
            );
            // Each pod reports itself first. The other pod's view of it lags
            // (XPS, 2026-10-19: the left pod said "out" while the docked right
            // pod still said "worn", four flips in 0.4 s), so a pod that spoke
            // for itself recently is not overruled by the other pod.
            let sender_right = !sight.primary_left;
            self.selected.advertised_self_at[usize::from(sender_right)] = Some(now.mono);
            let decode = |daemon: &Self, right: bool| {
                let prior = if right {
                    daemon.accessory.right_placement.as_fresh().copied()
                } else {
                    daemon.accessory.left_placement.as_fresh().copied()
                };
                let spoke = daemon.selected.advertised_self_at[usize::from(right)]
                    .is_some_and(|at| now.mono.saturating_since(at) < ADVERTISED_SELF_MS);
                match prior {
                    Some(prior) if right != sender_right && spoke => (prior.in_ear, prior.in_case),
                    _ => placement(&sight, right, prior),
                }
            };
            let (left_ear, left_case) = decode(self, false);
            let (right_ear, right_case) = decode(self, true);
            self.accessory.note_placement(false, left_ear, left_case, now.mono);
            self.accessory.note_placement(true, right_ear, right_case, now.mono);
            self.note_ears(now.mono);
            if decision.encrypted {
                if let Some(keys) = &keys {
                    let plain = crate::pods::air::open_block(&keys.encryption, &sight.encrypted);
                    let levels = crate::pods::air::levels(
                        &plain,
                        sight.primary_left,
                        sight.this_in_case,
                        false,
                    );
                    self.paint_bud(false, levels.left, left_ear, left_case, now.mono);
                    self.paint_bud(true, levels.right, right_ear, right_case, now.mono);
                    if let Some(cell) = levels.case {
                        self.note_case_battery(cell.level, cell.charging, now.mono);
                    }
                }
            }
            let placement = (
                self.accessory.left_placement.as_fresh().copied(),
                self.accessory.right_placement.as_fresh().copied(),
            );
            if placement != previous {
                eprintln!(
                    "fleetpodsd: advertised placement without control stage={:?} left={:?} right={:?} frame(primary_left={} this_in_case={} both_in_case={} left_in_ear={} right_in_ear={})",
                    self.connection.stage(), placement.0, placement.1, sight.primary_left,
                    sight.this_in_case, sight.both_in_case, sight.left_in_ear, sight.right_in_ear
                );
            }
        } else if !link_up && decision.encrypted {
            if let Some(keys) = &keys {
                let plain = crate::pods::air::open_block(&keys.encryption, &sight.encrypted);
                if let Some(cell) =
                    crate::pods::air::levels(&plain, sight.primary_left, sight.this_in_case, true)
                        .headset
                {
                    if let Some(battery) = crate::types::Battery::new(cell.level, cell.charging) {
                        self.accessory.note_headset(battery, now.mono);
                    }
                }
            }
        }
        if decision.case_battery {
            if let Some(level) = sight.case_level {
                self.note_case_battery(level, sight.case_charging, now.mono);
            }
        }
        if let Some(state) = sight.lid {
            self.note_lid(state == LidState::Open, now.mono);
        }
    }

    /// Wear promotion: a tracked pair that just went into an ear becomes
    /// the selected pair, unless the selected pair is in use. Putting a
    /// pair in is the user's switch gesture; a pair that is playing (or
    /// being worn) is never taken over.
    fn maybe_promote(&mut self, candidate: Address, now: Clock) {
        if self.config.accessory == Some(candidate) {
            return;
        }
        // Advertisement paths need pairing keys to trust the candidate's
        // identity; a platform-reported connected headset is already
        // bond-verified, and selecting it is how its keys get learned.
        let bond_verified =
            self.tracked.get(&candidate).is_some_and(|report| report.bluez_connected);
        if !self.membership.accessory_keys_ready(candidate) && !bond_verified {
            return;
        }
        if self.accessory.wearing() == Some(true) {
            return;
        }
        if self.audio.local_playing() && self.selected.transport_active {
            return;
        }
        eprintln!("fleetpodsd: tracked accessory {candidate} worn; making it the selected pair");
        self.activate_accessory(candidate, now);
    }

    /// Track a non-selected known accessory from its advertisements.
    /// Telemetry only: it must not drive connection, seat, ears policy,
    /// or fleet state, which stay with the selected accessory.
    fn track_other(
        &mut self,
        owner: Address,
        advertiser: Address,
        sight: &crate::pods::air::Frame,
        now: Clock,
    ) {
        let keys = self.membership.accessory_keys(owner).cloned();
        let irk_match =
            keys.as_ref().is_some_and(|keys| crate::pods::air::resolves(&keys.irk, advertiser));
        let report = self.tracked.entry(owner).or_default();
        let recognized = sight.model != Model::Unknown;
        let model = if recognized { sight.model } else { report.model };
        let Some(decision) =
            crate::pods::air::decide(irk_match, recognized, model.is_headset(), keys.is_some())
        else {
            return;
        };
        if sight.lid == Some(LidState::Closed) {
            report.pairing_at = None;
        }
        report.note_advertisement(now.mono, sight.connection);
        if decision.adopt_model {
            report.note_model(sight.model);
        }
        if let Some(worn) = sight.head_worn {
            report.note_head_worn(worn, now.mono);
        }
        if !model.is_headset() {
            let mut placements = [(None, None); 2];
            for right in [false, true] {
                let prior = if right {
                    report.right_placement.known().copied()
                } else {
                    report.left_placement.known().copied()
                };
                placements[usize::from(right)] = placement(sight, right, prior);
                let (in_ear, in_case) = placements[usize::from(right)];
                report.note_placement(right, in_ear, in_case, now.mono);
            }
            if decision.encrypted {
                if let Some(keys) = &keys {
                    let plain = crate::pods::air::open_block(&keys.encryption, &sight.encrypted);
                    let levels = crate::pods::air::levels(
                        &plain,
                        sight.primary_left,
                        sight.this_in_case,
                        false,
                    );
                    for (right, cell) in [(false, levels.left), (true, levels.right)] {
                        let (in_ear, in_case) = placements[usize::from(right)];
                        let prior = if right {
                            report.right.as_fresh().copied()
                        } else {
                            report.left.as_fresh().copied()
                        };
                        let battery = match cell {
                            Some(cell) => crate::types::Battery::new(cell.level, cell.charging),
                            None => prior.map(|pod| pod.battery),
                        };
                        if let Some(battery) = battery {
                            report.note_pod(
                                right,
                                Pod {
                                    battery,
                                    in_ear,
                                    in_case: in_case.or_else(|| {
                                        cell.filter(|cell| cell.charging && in_ear != Some(true))
                                            .map(|_| true)
                                    }),
                                },
                                now.mono,
                            );
                        }
                    }
                    if let Some(cell) = levels.case {
                        if let Some(battery) = crate::types::Battery::new(cell.level, cell.charging)
                        {
                            report.note_case(battery, now.mono);
                        }
                    }
                }
            }
        } else if decision.encrypted {
            if let Some(keys) = &keys {
                let plain = crate::pods::air::open_block(&keys.encryption, &sight.encrypted);
                if let Some(cell) =
                    crate::pods::air::levels(&plain, sight.primary_left, sight.this_in_case, true)
                        .headset
                {
                    if let Some(battery) = crate::types::Battery::new(cell.level, cell.charging) {
                        report.note_headset(battery, now.mono);
                    }
                }
            }
        }
        if decision.case_battery {
            if let Some(level) = sight.case_level {
                if let Some(battery) = crate::types::Battery::new(level, sight.case_charging) {
                    report.note_case(battery, now.mono);
                }
            }
        }
        if let Some(state) = sight.lid {
            report.note_lid(state, now.mono);
        }
    }

    fn paint_bud(
        &mut self,
        right: bool,
        cell: Option<crate::pods::air::Cell>,
        in_ear: Option<bool>,
        in_case: Option<bool>,
        now: MonoMs,
    ) {
        let prior = if right {
            self.accessory.right.as_fresh().copied()
        } else {
            self.accessory.left.as_fresh().copied()
        };
        let battery = match cell {
            Some(cell) => crate::types::Battery::new(cell.level, cell.charging),
            None => prior.map(|pod| pod.battery),
        };
        let Some(battery) = battery else {
            return;
        };
        self.note_pod(
            right,
            Pod {
                battery,
                in_ear,
                // An advertisement replaces control-link placement. Reusing
                // the old case flag here could keep a returned bud "out" (or
                // a removed bud "docked") indefinitely. Fresh charging proves
                // docking; a cached battery or not charging proves neither.
                in_case: in_case.or_else(|| {
                    cell.filter(|cell| cell.charging && in_ear != Some(true)).map(|_| true)
                }),
            },
            now,
        );
    }

    pub fn note_case_battery(&mut self, level: u8, charging: bool, now: MonoMs) {
        if let Some(battery) = crate::types::Battery::new(level, charging) {
            self.accessory.note_case(battery, now);
        }
    }

    pub fn note_ears(&mut self, now: MonoMs) {
        let (left, right) = self.accessory.wear_state();
        let action =
            self.audio.ears(left, right, self.config.ear, self.accessory.model.is_headset(), now);
        self.apply_ear_action(action);
        self.note_wearing(now);
    }

    /// Settle a removal or reinsertion that has waited out its debounce
    /// without a newer report.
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

    pub fn note_remote_player(&mut self, address: Address, now: MonoMs) {
        self.note_ownership(false, now);
        self.note_source(false, 2, now);
        self.note_remote(address, now);
    }

    pub fn request_route(&mut self, peer: Address) {
        if !self.routing.phase().busy() {
            let _ = self.routing.start(peer);
        }
    }

    pub fn note_alongside(&mut self, peer: Address, at: crate::types::UnixMs) {
        self.routing.note_alongside(peer, at);
    }

    pub fn set_microphone(&mut self, streaming: bool, muted: bool, now: Clock) {
        if self.connection.stage() == Stage::Ready {
            self.microphone.set_control_ready(true);
        }
        let available = self.connection.stage() == Stage::Ready
            && self.connection.socket_up() == Some(true)
            && crate::audio::mic::format_for_sku(&self.accessory.sku).is_some();
        let live = available && streaming && !muted;
        match self.microphone.note_live(live) {
            crate::audio::mic::Motion::Start => self.begin_capture(now.mono),
            crate::audio::mic::Motion::Stop => self.end_capture(),
            crate::audio::mic::Motion::None => {}
        }
    }

    fn begin_capture(&mut self, now: MonoMs) {
        let on = self.accessory.conversation.as_fresh() == Some(&true);
        self.audio.suspend_conversation(on);
        if on {
            self.queue_setting(crate::pods::setup::conversation(false));
        }
        self.mic_decoder = crate::audio::mic::format_for_sku(&self.accessory.sku)
            .and_then(|format| crate::audio::eld::Decoder::open(&format));
        if self.mic_decoder.is_none() {
            eprintln!("fleetpodsd: microphone decoder did not open");
        }
        self.mic_started = true;
        self.mic_path
            .delivering
            .store(self.mic_decoder.is_some(), std::sync::atomic::Ordering::Relaxed);
        self.mic_path.discard.store(true, std::sync::atomic::Ordering::Relaxed);
        self.queue_setting(crate::audio::mic::start_command());
        self.microphone.arm(now);
    }

    fn end_capture(&mut self) {
        let started = self.mic_started;
        self.mic_started = false;
        self.mic_path.delivering.store(false, std::sync::atomic::Ordering::Relaxed);
        self.mic_decoder = None;
        self.mic_path.discard.store(true, std::sync::atomic::Ordering::Relaxed);
        if started
            && self.connection.socket_up() == Some(true)
            && self.connection.stage() == Stage::Ready
        {
            self.effects
                .control_out
                .push((self.connection.generation(), crate::audio::mic::stop_command()));
        }
        if self.audio.resume_conversation() == Some(true) {
            self.queue_setting(crate::pods::setup::conversation(true));
        }
    }

    fn consider_capture_stall(&mut self, now: MonoMs) {
        if !self.microphone.capturing() {
            return;
        }
        let Some(quiet) = self.microphone.quiet_for(now) else {
            return;
        };
        if quiet < crate::audio::mic::STALL_MS {
            return;
        }
        let phase = self.microphone.stalled();
        if phase == crate::audio::mic::Phase::Capturing {
            self.end_capture();
            self.begin_capture(now);
        } else if phase == crate::audio::mic::Phase::NeedsReopen {
            self.end_capture();
        }
    }

    pub(crate) fn hear_microphone(&mut self, packet: &[u8], now: MonoMs) -> bool {
        use std::sync::atomic::Ordering;
        match crate::audio::mic::audio_units(packet) {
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
                        match self.mic_decoder.as_mut().and_then(|decoder| decoder.decode(unit)) {
                            Some(mut pcm) => {
                                if !self.mic_path.format_ok.load(Ordering::Relaxed) {
                                    continue;
                                }
                                crate::audio::mic::amplify(&mut pcm);
                                if !self.mic_producer.push(&pcm) {
                                    self.mic_path.dropped.fetch_add(1, Ordering::Relaxed);
                                }
                            }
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

    /// The name shown for the microphone. A blank accessory name uses AirPods.
    fn microphone_label(name: &str) -> String {
        let name = name.trim();
        if name.is_empty() {
            "AirPods".to_string()
        } else {
            name.to_string()
        }
    }

    pub(crate) fn pace_microphone(&mut self) -> Option<crate::step::Effect> {
        let format = crate::audio::mic::format_for_sku(&self.accessory.sku);
        let ready =
            self.connection.stage() == Stage::Ready && self.connection.socket_up() == Some(true);
        let next = match (ready, format, self.config.accessory) {
            (true, Some(format), Some(address)) => {
                Some((address, format.delivery_hz, Self::microphone_label(&self.accessory.name)))
            }
            _ => None,
        };
        if next == self.mic_source {
            return None;
        }
        if let Some((_, rate, _)) = &next {
            self.mic_path.rate.store(*rate, std::sync::atomic::Ordering::Relaxed);
        }
        let effect = match next {
            Some((address, rate, description)) => {
                self.mic_source = Some((address, rate, description.clone()));
                crate::step::Effect::ShowMicrophone { address, rate, description }
            }
            None => {
                self.mic_source = None;
                crate::step::Effect::HideMicrophone
            }
        };
        Some(effect)
    }

    /// Bytes that are not a `pf1` postcard are ignored.
    /// A replay or a malformed fragment must not change membership.
    pub fn observe_radio(&mut self, _bytes: &[u8]) {}

    /// A physical input or new Play records activity even while stowed. A
    /// notification, idle tick, radio packet or reconnection never counts.
    pub(crate) fn remember_activity(&mut self, now: Clock) {
        let (Some(fleet), Some(accessory), Some(local)) =
            (self.membership.fleet(), self.config.accessory, self.local_address)
        else {
            return;
        };
        self.activity_preference.note_local(fleet.id.bytes(), accessory, local, now.unix);
        if self.connection.interrupt_reason()
            == Some(crate::pods::link::InterruptReason::Disconnect)
        {
            self.connection.prepare();
        }
    }

    pub(crate) fn preferred_connector(&self) -> Option<crate::fleet::activity::Record> {
        let fleet = self.membership.fleet()?;
        let record = self.activity_preference.record(fleet.id.bytes(), self.config.accessory?)?;
        (Some(record.owner) == self.local_address || self.membership.contains(record.owner))
            .then_some(record)
    }

    pub(crate) fn preferred_connection_allowed(&self) -> bool {
        // A standalone installation has no fleet election. An enrolled fleet
        // without a remembered owner waits for genuine input instead of racing.
        !self.keyring_locked
            && (self.membership.fleet().is_none()
                || self.preferred_connector().is_some_and(|r| Some(r.owner) == self.local_address))
    }

    pub(crate) fn hear_activity(&mut self, bytes: &[u8], now: Clock) {
        let (Some(fleet), Some(accessory)) = (self.membership.fleet(), self.config.accessory)
        else {
            return;
        };
        let keys =
            crate::fleet::presence::FleetKeys { id: fleet.id.bytes(), key: *fleet.key.as_bytes() };
        let local = self.local_address;
        let members = &fleet.members;
        if self.activity_preference.hear(bytes, &keys, accessory, now.unix, |address| {
            Some(address) == local || members.iter().any(|m| m.address == address)
        }) {
            if let Some(record) = self.preferred_connector() {
                eprintln!("fleetpodsd: remembered active fleet device {}", record.owner);
            }
        }
    }

    pub(crate) fn offer_activity(&mut self, now: Clock) {
        let (Some(record), Some(local), Some(fleet)) =
            (self.preferred_connector(), self.local_address, self.membership.fleet())
        else {
            self.outbound.clear_activity();
            return;
        };
        let keys =
            crate::fleet::presence::FleetKeys { id: fleet.id.bytes(), key: *fleet.key.as_bytes() };
        if let Some(offer) = self.activity_preference.offer(record, local, now, &keys) {
            self.outbound.offer_activity(offer);
        }
    }

    /// Telemetry follows the live seat, not the remembered reconnect preference.
    /// A ready link alone does not entitle a second connected laptop to publish.
    pub(crate) fn offer_pod_state(&mut self, now: Clock) {
        let scope = self
            .membership
            .fleet()
            .zip(self.config.accessory)
            .map(|(fleet, accessory)| (fleet.id.bytes(), accessory));
        self.pod_state.scope(scope);
        let eligible = !self.keyring_locked
            && self.connection.stage() == Stage::Ready
            && self.local_address.is_some()
            && self.roster_audio(now).0 == self.local_address;
        let (Some((_, accessory)), Some(local)) = (scope, self.local_address) else {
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
        let fleet = self.membership.fleet().unwrap();
        let keys =
            crate::fleet::presence::FleetKeys { id: fleet.id.bytes(), key: *fleet.key.as_bytes() };
        let identity = crate::fleet::pod_state::Identity { reporter: local, accessory, session };
        if let Some(frame) = self.pod_state.offer(identity, &self.accessory, now, &keys) {
            self.outbound.offer_pod_state(frame);
        }
    }

    pub(crate) fn hear_pod_state(&mut self, bytes: &[u8], now: Clock) {
        if self.keyring_locked {
            return;
        }
        let (Some(fleet), Some(accessory)) = (self.membership.fleet(), self.config.accessory)
        else {
            return;
        };
        let keys =
            crate::fleet::presence::FleetKeys { id: fleet.id.bytes(), key: *fleet.key.as_bytes() };
        let local = self.local_address;
        self.pod_state.hear(bytes, &keys, accessory, now, |reporter| {
            Some(reporter) != local && fleet.members.iter().any(|m| m.address == reporter)
        });
    }

    fn fleet_pod_state(&self, now: Clock) -> Option<&crate::fleet::pod_state::Packet> {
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
            crate::fleet::pod_state::Identity {
                reporter: address,
                accessory,
                session: report.origin.air_session()?,
            },
            now,
        )
    }

    fn outside_device_playing(&self, now: Clock) -> bool {
        let outside = |address: Address| {
            Some(address) != self.local_address && !self.membership.contains(address)
        };
        if let Holder::Remote { address: Some(address), playing: true } = self.resolved(now).holder
        {
            if outside(address) {
                return true;
            }
        }
        self.config.accessory.and_then(|accessory| self.peers.fresh(now, accessory)).is_some_and(
            |report| {
                !report.flag.is_pending()
                    && !report.flag.is_audio_idle()
                    && report.audio_source.is_some_and(outside)
            },
        )
    }

    /// Keep fresh input through the peer's pause debounce, never through a later session.
    pub(crate) fn claim_idle_on_activity(&mut self, now: Clock) -> bool {
        const ACTIVITY_GRACE_MS: u64 = 5_000;
        if !self.automatic_playback_allowed() {
            return false;
        }
        let Some(at) = self.activity_at else {
            return false;
        };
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
            // Input while we already own audio is satisfied, not a claim to
            // replay if another laptop takes ownership a moment later.
            self.activity_at = None;
            return false;
        }
        if let Holder::Remote { address, playing: false } = holder {
            // An ownership-loss notification need not name the new owner.
            // With both fleet laptops still connected, the other laptop's
            // authenticated self-report can supply that missing identity.
            let peer = address.or_else(|| {
                let local = self.local_address?;
                let report = self.peers.fresh(now, self.config.accessory?)?;
                let peer = report.reporter_address;
                (peer != local
                    && self.membership.contains(peer)
                    && !report.flag.is_pending()
                    && report.audio_source == Some(peer)
                    && report.flag.is_audio_idle()
                    && self.pod_peers.len() == 2
                    && self.pod_peers.contains(&local)
                    && self.pod_peers.contains(&peer)
                    && report.peers.contains(&local)
                    && report.peers.contains(&peer))
                .then_some(peer)
            });
            let Some(peer) = peer else { return false };
            if let Some((false, reported_at)) = self.remote_playback(peer, now) {
                // A device outside the fleet that only just reported not
                // playing is still joining, not idle: desktop activity is
                // permission to be connected, not to interrupt its join.
                // Fleet members report deliberately and stay on the fast path.
                const OUTSIDE_JOIN_IDLE_MS: u64 = 10_000;
                if !self.membership.contains(peer)
                    && now.mono.saturating_since(reported_at) < OUTSIDE_JOIN_IDLE_MS
                {
                    return false;
                }
                if self.idle_claimed.is_none_or(|(previous, requested)| {
                    previous != peer || now.mono.saturating_since(requested) >= 2_000
                }) {
                    self.activity_at = None;
                    self.idle_claimed = Some((peer, now.mono));
                    self.emit_ownership_claim(session::ClaimReason::IdleActivity);
                    return true;
                }
            }
        }
        false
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
            if self.config.accessory.is_some_and(|accessory| {
                self.peers.fresh_from(now, accessory, host.address).is_some_and(|report| {
                    let air = report.origin.air_session();
                    (air.is_none() || air == host.session)
                        && !report.flag.is_pending()
                        && !report.peers.contains(&host.address)
                })
            }) {
                continue;
            }
            if found.is_some() {
                return ActivityTarget::Several;
            }
            found = Some(host.address);
        }
        match found {
            Some(peer) => ActivityTarget::One(peer),
            None => ActivityTarget::None,
        }
    }

    pub(crate) fn seat_audio_failure(&mut self, reason: &'static str, now: Clock) {
        self.seat.note_failure(reason, now);
    }

    fn reconnect_peers(&self) -> Vec<Address> {
        let peers =
            if self.pod_peers_known { &self.pod_peers } else { &self.selected.peers_seated };
        peers
            .iter()
            .copied()
            .filter(|peer| Some(*peer) != self.local_address && self.membership.contains(*peer))
            .collect()
    }

    fn send_reconnect_requests(&mut self) {
        let Some(local) = self.local_address else {
            return;
        };
        for peer in self.reconnect_peers() {
            if let Some(packet) = crate::pods::setup::reconnect_request(peer, local) {
                eprintln!(
                    "fleetpodsd: asking seated fleet peer {peer} to disconnect for Apple reconnect"
                );
                self.queue_setting(packet);
            }
        }
    }

    /// The accessory's card and its active A2DP playback profile.
    pub(crate) fn playback_card(&self) -> Option<(String, String)> {
        let address = self.config.accessory?;
        let card =
            self.last_graph.as_ref()?.cards.iter().find(|card| card.address == Some(address))?;
        let profile = card.active.as_deref().filter(|profile| profile.starts_with("a2dp-sink"))?;
        Some((card.name.clone(), profile.to_string()))
    }

    fn fleet(&mut self, command: FleetCommand, now: Clock) -> Response {
        if self.routing.phase().busy() && matches!(command, FleetCommand::Invite { .. }) {
            return Response::line("error: fleet request could not be completed");
        }
        let ok = match command {
            FleetCommand::LeaveInvitation { .. } => {
                return Response::line("error: leaving a fleet requires the keyring worker")
            }
            FleetCommand::Remove { .. } => {
                return Response::line("error: removing a fleet member requires the keyring worker")
            }
            FleetCommand::Invite { address, name } => self.invite_os(address, &name, now),
            FleetCommand::Join { address, name, leave: false } => self.join_os(address, &name, now),
            FleetCommand::Join { leave: true, .. } => {
                return Response::line("error: leaving a fleet requires the keyring worker")
            }
            FleetCommand::Submit { id, code } => {
                let accepted = self.enrollment.submit_code(id, code);
                if accepted {
                    self.answer_submit();
                }
                accepted
            }
            FleetCommand::Cancel { id } => {
                let peer = self.enrollment.peer().map(|(address, _)| address);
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
        if ok {
            Response::line("ok")
        } else {
            Response::line("error: fleet request could not be completed")
        }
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
        let Ok(code) = code::from_os() else {
            return false;
        };
        let mut bytes = [0u8; 16];
        if os::random_bytes(&mut bytes).is_err() {
            return false;
        }
        let id = InvitationId::new(bytes);
        let previous = self.enrollment.id().zip(self.enrollment.peer().map(|(address, _)| address));
        let previous_active = self.enrollment.phase().active();
        let started = self.invite(peer, name, code, id, now);
        if started {
            if previous_active {
                if let Some((old_id, old_peer)) = previous {
                    self.send(old_peer, Letter::Cancel { id: old_id });
                }
            }
            self.pake = None;
            self.offer = None;
            self.send(peer, Letter::Hello { id, name: self.local_name.clone() });
        }
        started
    }

    /// Putting the pods in while the speakers play is play intent for that
    /// playback. Wait for the link and an ownership report; never take the
    /// pods from a device playing on them, or from one whose state is unknown.
    /// Putting them on also outranks a manual output choice, and undoes a
    /// move made when they came off: either way the pods take the output back
    /// even with nothing playing on the speakers.
    pub(crate) fn follow_insertion(&mut self, now: Clock) {
        const INSERTION_GRACE_MS: u64 = 15_000;
        let Some(at) = self.selected.inserted_at else {
            return;
        };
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
        let Some(graph) = self.last_graph.as_ref() else {
            return;
        };
        let manual = self.session.manual_output;
        let returning = manual || self.session.moved_off_ear;
        if !returning && !crate::audio::route::playing_on_speakers(graph, self.output.source_sink())
        {
            return;
        }
        // Taking the pods from an idle device needs a player to confirm the
        // claim; a stream-only player would hold the speakers muted for nothing.
        let free = match self.resolved(now).holder {
            Holder::Local { .. } => true,
            Holder::Remote { address: Some(peer), playing: false } => {
                self.audio.local_playing()
                    && matches!(self.remote_playback(peer, now), Some((false, _)))
            }
            Holder::Remote { .. } | Holder::Unknown => false,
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
            // Do not include the observer token or arbitrary player identifier.
            eprintln!("fleetpodsd: media event source=observer application={:?} kind={:?} playing={} result={reply:?} mono_ms={}", event.application, event.kind, event.playing, now.mono.0);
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
        let start = order.iter().position(|mode| *mode == current).unwrap_or(0);
        for step in 1..order.len() {
            let next = order[(start + step) % order.len()];
            if self.accessory.model == Model::Unknown || self.accessory.model.allows(next) {
                self.request_noise(next);
                return;
            }
        }
    }

    fn forget(&mut self, now: Clock) -> Response {
        let Some(address) = self.config.accessory else {
            return Response::line("error: no accessory");
        };
        self.effects.remove_device = Some(address);
        self.unpaired(address, now);
        Response::line("ok")
    }

    /// A paired AirPods the platform knows about but that is not
    /// selected. Tracking it (even before its keys are harvested) makes
    /// it visible in status and selectable in the panel.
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
        let was_connected = self.tracked.get(&address).is_some_and(|report| report.bluez_connected);
        let report = self.tracked.entry(address).or_default();
        if !name.is_empty() && report.name != name {
            report.name = name.to_string();
        }
        report.bluez_connected = connected;
        // BlueZ connecting is a ready signal with a bond-verified
        // identity, so unlike an advertisement-resolved pair it needs no
        // keys to promote; selecting it is how its keys get learned. The
        // shared gates still protect a worn or playing selected pair.
        if connected && !was_connected {
            self.maybe_promote(address, now);
        }
    }

    pub(crate) fn unpaired(&mut self, address: Address, now: Clock) {
        if self.config.accessory != Some(address) {
            return;
        }
        self.interrupt(crate::pods::link::InterruptReason::Disconnect, now);
        self.reset_selected_accessory();
        self.select_accessory(None);
        self.effects.follow_link = false;
        self.effects.drop_link = false;
        self.accessory = self.nearby_pods.selected_report(now.mono).unwrap_or_default();
        eprintln!("fleetpodsd: Bluetooth pairing removed; waiting for manual pairing");
    }

    fn priority_solo(&mut self, now: Clock) -> Response {
        let Some(local) = self.local_address else {
            return Response::line("control_unavailable");
        };
        if let Some(reason) = self.priority_blocked() {
            return Response::line(reason);
        }
        let Some(packet) = crate::pods::setup::priority(local, None) else {
            return Response::line("invalid_priority_pair");
        };
        self.queue_priority(packet, now);
        Response::line("written_waiting_for_ack")
    }

    fn priority_peer(&mut self, text: &str, incoming: bool, now: Clock) -> Response {
        let Some(peer) = Address::parse(text.trim()) else {
            return Response::line("invalid_address");
        };
        let Some(local) = self.local_address else {
            return Response::line("control_unavailable");
        };
        if peer == local {
            return Response::line("invalid_priority_pair");
        }
        if let Some(reason) = self.priority_blocked() {
            return Response::line(reason);
        }
        let packet = if incoming {
            crate::pods::setup::priority(local, Some(peer))
        } else {
            crate::pods::setup::priority(peer, Some(local))
        };
        let Some(packet) = packet else {
            return Response::line("invalid_priority_pair");
        };
        self.queue_priority(packet, now);
        Response::line("written_waiting_for_ack")
    }

    fn incoming_route(&mut self, request: &serde_json::Value, now: Clock) -> Response {
        let Some(peer) =
            request.get("peer").and_then(|value| value.as_str()).and_then(Address::parse)
        else {
            return self.incoming_reply(false, "invalid_peer", 0);
        };
        if self.local_address == Some(peer) {
            return self.incoming_reply(false, "invalid_peer", 0);
        }
        let yield_seat = request.get("yield").and_then(|value| value.as_bool()).unwrap_or(true);
        if let Some(reason) = self.priority_blocked() {
            return self.incoming_reply(false, reason, 0);
        }
        let Some(local) = self.local_address else {
            return self.incoming_reply(false, "control_unavailable", 0);
        };
        let packet = if yield_seat {
            crate::pods::setup::priority(peer, Some(local))
        } else {
            crate::pods::setup::priority(local, Some(peer))
        };
        let Some(packet) = packet else {
            return self.incoming_reply(false, "invalid_priority_pair", 0);
        };
        if yield_seat {
            self.step_back(now);
        }
        let id = self.queue_priority(packet, now);
        self.incoming_reply(true, "written_waiting_for_ack", id)
    }

    fn incoming_reply(&self, ok: bool, reason: &str, id: u64) -> Response {
        Response::line(format!("{{\"ok\":{ok},\"reason\":\"{reason}\",\"request_id\":{id}}}"))
    }

    fn priority_blocked(&self) -> Option<&'static str> {
        if self.routing.phase().busy() {
            return Some("fleet_routing_busy");
        }
        if self.connection.stage() != Stage::Ready || self.connection.socket_up() != Some(true) {
            return Some("control_unavailable");
        }
        if self.selected.priority_until.is_some() {
            return Some("request_pending");
        }
        None
    }

    fn queue_priority(&mut self, packet: Vec<u8>, now: Clock) -> u64 {
        self.priority_generation = self.priority_generation.saturating_add(1);
        self.selected.priority_until = Some(now.mono.saturating_add(5_000));
        self.effects.control_out.push((self.connection.generation(), packet));
        self.priority_generation
    }

    pub(crate) fn note_priority_ack(&mut self) {
        self.selected.priority_until = None;
    }

    fn request_noise(&mut self, mode: NoiseMode) {
        if self.accessory.model != Model::Unknown && !self.accessory.model.allows(mode) {
            return;
        }
        self.config.noise = Some(mode);
        self.queue_setting(crate::pods::setup::noise_mode(mode));
    }

    fn request_adaptive(&mut self, level: u8) {
        if self.accessory.model != Model::Unknown && !self.accessory.model.supports_adaptive() {
            return;
        }
        self.config.adaptive = Some(level);
        self.queue_setting(crate::pods::setup::adaptive_level(level));
    }

    fn request_conversation(&mut self, enabled: bool) {
        if self.accessory.model != Model::Unknown
            && !self.accessory.model.supports_conversation_awareness()
        {
            return;
        }
        self.config.conversation = Some(enabled);
        self.queue_setting(crate::pods::setup::conversation(enabled));
    }

    fn request_one_bud(&mut self, enabled: bool) {
        if self.accessory.model != Model::Unknown && !self.accessory.model.supports_one_bud_anc() {
            return;
        }
        self.config.one_bud = Some(enabled);
        self.queue_setting(crate::pods::setup::one_bud(enabled));
    }

    fn queue_setting(&mut self, bytes: Vec<u8>) {
        if self.connection.socket_up() == Some(true) && self.connection.stage() == Stage::Ready {
            self.effects.control_out.push((self.connection.generation(), bytes));
        } else {
            self.selected.staged_controls.push(bytes);
        }
    }

    pub(crate) fn flush_settings(&mut self) {
        let generation = self.connection.generation();
        for bytes in std::mem::take(&mut self.selected.staged_controls) {
            self.effects.control_out.push((generation, bytes));
        }
    }

    /// The pods name a media source when it starts and never report that it
    /// stopped. Without a desktop player to ask, this laptop's idle media
    /// transport says a chime or clip has ended. Calls do not use it.
    fn media_ended_here(&self) -> bool {
        !self.selected.transport_active
            && self
                .accessory
                .source
                .known()
                .is_some_and(|source| source.kind == crate::pods::reports::SourceKind::Media)
    }

    fn resolved(&self, now: Clock) -> Resolved {
        let fleet = self.config.accessory.and_then(|address| self.peers.fresh(now, address));
        self.seat.resolve(
            SeatInputs {
                ownership: &self.accessory.ownership,
                source_report: &self.accessory.source,
                remote: &self.accessory.remote_address,
                fleet,
                local_address: self.local_address,
                local_playing: self.audio.local_playing(),
                routed_here: self.audio.routed(),
                observed_local: self
                    .audio
                    .observed_playback()
                    .or(self.media_ended_here().then_some(false)),
                playback_blocked: self.accessory.playback_blocked(),
            },
            &|peer| self.remote_playback(peer, now).map(|(observed, _)| observed),
        )
    }

    fn snapshot<'a>(&'a self, now: Clock, resolved: &'a Resolved) -> Snapshot<'a> {
        Snapshot {
            clock: now,
            local_name: &self.local_name,
            local_address: self.local_address,
            config: &self.config,
            bluetooth_bonded: self.bluetooth_bonded,
            connection: &self.connection,
            accessory: &self.accessory,
            discovery: &self.discovery,
            peers: &self.peers,
            membership: &self.membership,
            enrollment: &self.enrollment,
            routing: &self.routing,
            microphone: &self.microphone,
            mic_path: &self.mic_path,
            handoff_yielded: self.seat.yielded(),
            handoff_failure: self.seat.failure(),
            handoff_updated: self.seat.updated(),
            audio_seen: self.last_graph.is_some(),
            playing: self.audio.local_playing(),
            routed: self.audio.routed(),
            resolved,
            seated: &self.selected.peers_seated,
            held_peers: &self.selected.held_peers,
            held_reporter: self.selected.held_reporter,
            pod_peers: &self.pod_peers,
            pod_peers_known: self.pod_peers_known,
            pod_peers_at: self.pod_peers_at,
            displaced: self.hold.is_displaced(),
            apple_labels: &self.apple_labels,
        }
    }
}

pub struct Announcement {
    pub host: HostId,
    pub address: Option<Address>,
    pub name: String,
    pub seated: bool,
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
    use crate::fleet::members::{GroupKey, Member, Store};
    use crate::types::{FleetId, UnixMs};

    pub(super) fn clock() -> Clock {
        Clock::new(1_000, 1_700_000_000_000)
    }

    pub(super) fn addr(n: u8) -> Address {
        Address::new([n, 2, 3, 4, 5, 6]).unwrap()
    }

    #[test]
    fn fleet_reset_cancels_enrollment_and_allows_a_different_fleet_without_unpairing() {
        use crate::step::{Effect, Input};
        let mut daemon = Daemon::new("xps");
        let now = clock();
        daemon.set_local_address(Some(addr(1)));
        ready_link(&mut daemon, now);
        let stage = daemon.connection.stage();
        let generation = daemon.connection.generation();
        let keys = AccessoryKeys { irk: [1; 16], encryption: [2; 16] };
        daemon.set_accessory_keys(addr(3), keys.clone());
        daemon.config.noise = Some(NoiseMode::Anc);
        daemon.output.claim();
        daemon.apple_labels.insert(addr(4), "Phone".into());
        daemon.restore_fleet(Fleet {
            id: FleetId::new([3; 16]),
            key: GroupKey::new([4; 32]),
            members: vec![Member { address: addr(2), label: "gram".into() }],
        });
        let id = InvitationId::new([5; 16]);
        assert!(daemon.enrollment.begin_invite(
            addr(1),
            addr(2),
            "gram",
            Code::parse("123456").unwrap(),
            id,
            now.mono
        ));
        daemon.commit.stage_saved(
            addr(2),
            id,
            Proposal {
                id: FleetId::new([3; 16]),
                key: GroupKey::new([4; 32]),
                members: vec![Member { address: addr(2), label: "gram".into() }],
            },
        );
        daemon.effects.keyring_dirty = true;
        daemon.routing.start(addr(2));
        daemon.selected.held_peers.push(addr(2));
        daemon.selected.held_reporter = Some(addr(2));
        daemon.offer_presence(now);
        daemon.reset_fleet(crate::linux::keyring::KeyringCleared::for_test());
        daemon.reset_fleet(crate::linux::keyring::KeyringCleared::for_test());
        let outcome = daemon.step(Input::KeyringStored, now);
        assert!(daemon.saved_fleet().is_none());
        let status = daemon.status_value(now);
        assert_eq!(status["fleet"]["enrolled"], false);
        assert_eq!(status["fleet"]["phase"], "idle");
        assert_eq!(status["fleet"]["error"], "");
        assert_eq!(status["pairing_keys_ready"], true);
        assert_eq!(daemon.membership.accessory_keys(addr(3)), Some(&keys));
        assert_eq!(daemon.connection.stage(), stage);
        assert_eq!(daemon.connection.generation(), generation);
        assert_eq!(daemon.config.accessory, Some(addr(3)));
        assert_eq!(daemon.config.noise, Some(NoiseMode::Anc));
        assert_eq!(daemon.apple_labels[&addr(4)], "Phone");
        assert!(!daemon.routing.phase().busy());
        assert!(daemon.output.wants_output());
        assert!(daemon.selected.held_peers.is_empty());
        assert!(!daemon.commit.is_staged());
        assert!(!outcome.effects.iter().any(|effect| matches!(
            effect,
            Effect::WriteKeyring(_)
                | Effect::WriteSecret { .. }
                | Effect::RemoveDevice { .. }
                | Effect::Disconnect { .. }
        )));
        daemon.restore_fleet(Fleet {
            id: FleetId::new([6; 16]),
            key: GroupKey::new([7; 32]),
            members: vec![Member { address: addr(2), label: "gram".into() }],
        });
        assert_eq!(daemon.saved_fleet().unwrap().id, FleetId::new([6; 16]));
    }

    fn two_pair_daemon() -> (Daemon, Address, Address, [u8; 16]) {
        let mut daemon = Daemon::new("xps");
        let first = addr(3);
        let second = addr(9);
        daemon.select_accessory(Some(first));
        daemon.set_accessory_keys(
            first,
            AccessoryKeys {
                irk: (0u8..16).collect::<Vec<_>>().try_into().unwrap(),
                encryption: [0x22; 16],
            },
        );
        let second_irk: [u8; 16] = (16u8..32).collect::<Vec<_>>().try_into().unwrap();
        daemon
            .set_accessory_keys(second, AccessoryKeys { irk: second_irk, encryption: [0x33; 16] });
        (daemon, first, second, second_irk)
    }

    fn key_packet(irk: u8, encryption: u8) -> Vec<u8> {
        let mut keys = vec![0x04, 0x00, 0x04, 0x00, 0x31, 0x00, 0x02, 0x01, 0x00, 0x10, 0x00];
        keys.extend_from_slice(&[irk; 16]);
        keys.extend_from_slice(&[0x04, 0x00, 0x10, 0x00]);
        keys.extend_from_slice(&[encryption; 16]);
        keys
    }

    fn secret_writes(effects: &[crate::step::Effect]) -> usize {
        effects.iter().filter(|e| matches!(e, crate::step::Effect::WriteSecret { .. })).count()
    }

    #[test]
    fn unchanged_accessory_keys_are_not_written_again() {
        use crate::step::Input;
        let mut daemon = Daemon::new("xps");
        let now = clock();
        ready_link(&mut daemon, now);
        let generation = daemon.connection().generation();
        let first =
            daemon.step(Input::Accessory { generation, packet: key_packet(0x11, 0x22) }, now);
        assert_eq!(secret_writes(&first.effects), 1, "one key-map item holds every accessory");
        // Every connection reports the keys; the keyring is not asked to replace the same items.
        let again =
            daemon.step(Input::Accessory { generation, packet: key_packet(0x11, 0x22) }, now);
        assert_eq!(secret_writes(&again.effects), 0);
        let changed =
            daemon.step(Input::Accessory { generation, packet: key_packet(0x33, 0x22) }, now);
        assert_eq!(secret_writes(&changed.effects), 1);
    }

    #[test]
    fn a_keyring_unlocked_after_a_locked_start_restores_the_fleet() {
        use crate::fleet::members::Fleet;
        use crate::step::Input;
        let mut daemon = Daemon::new("xps");
        let now = clock();
        daemon.set_local_address(Some(addr(1)));
        daemon.set_keyring_locked(true);
        daemon.mark_secrets_unavailable();
        let fleet = Fleet {
            id: FleetId::new([3; 16]),
            key: GroupKey::new([0x11; 32]),
            members: vec![
                Member { address: addr(1), label: "xps".into() },
                Member { address: addr(2), label: "gram".into() },
            ],
        };
        daemon.restore_fleet(fleet.clone());
        assert!(daemon.saved_fleet().is_none(), "a locked keyring holds the fleet back");
        // Keys learned from the pods while locked could not be saved then.
        ready_link(&mut daemon, now);
        let generation = daemon.connection().generation();
        daemon.step(Input::Accessory { generation, packet: key_packet(0x11, 0x22) }, now);

        let opened =
            daemon.step(Input::KeyringUnlocked { fleet: Some(fleet.clone()), keys: None }, now);
        assert!(!daemon.keyring_locked());
        assert_eq!(daemon.saved_fleet(), Some(fleet.clone()));
        assert_eq!(secret_writes(&opened.effects), 1, "keys learned while locked are saved");
        // A late duplicate does nothing.
        let late = daemon.step(Input::KeyringUnlocked { fleet: Some(fleet), keys: None }, now);
        assert_eq!(secret_writes(&late.effects), 0);
    }

    pub(super) fn ready_link(daemon: &mut Daemon, now: Clock) {
        use crate::step::Input;
        daemon.select_accessory(Some(addr(3)));
        daemon.step(Input::Command(Command::Connect), now);
        let generation = daemon.connection().generation();
        set_up_link(daemon, generation, now);
    }

    fn set_up_link(
        daemon: &mut Daemon,
        generation: Generation,
        now: Clock,
    ) -> Vec<crate::step::Effect> {
        use crate::step::Input;
        let mut battery = vec![0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03];
        battery.extend_from_slice(&[0x04, 0x01, 80, 0x02, 0x01]);
        battery.extend_from_slice(&[0x02, 0x01, 60, 0x01, 0x01]);
        battery.extend_from_slice(&[0x08, 0x01, 40, 0x02, 0x01]);
        if daemon.accessory.model.is_headset() {
            battery = vec![4, 0, 4, 0, 4, 0, 1, 1, 1, 80, 2, 1];
        }
        let mut effects = daemon.step(Input::ControlSocket { up: true, generation }, now).effects;
        for packet in [
            vec![0x01, 0x00, 0x04, 0x00, 0x01],
            vec![0x04, 0x00, 0x04, 0x00, 0x2b, 0x00, 0x01],
            battery,
            vec![
                0x04,
                0x00,
                0x04,
                0x00,
                0x06,
                0x00,
                0x00,
                if daemon.accessory.model.is_headset() { 0 } else { 2 },
            ],
        ] {
            effects.extend(daemon.step(Input::Accessory { generation, packet }, now).effects);
        }
        effects
    }

    #[test]
    fn an_existing_fleet_can_invite_an_unknown_peer_without_enrolling_it_yet() {
        let mut daemon = Daemon::new("xps");
        daemon.set_local_address(Some(addr(1)));
        let original = Fleet {
            id: FleetId::new([3; 16]),
            key: GroupKey::new([4; 32]),
            members: vec![Member { address: addr(1), label: "xps".into() }],
        };
        daemon.restore_fleet(original.clone());
        let reply = daemon.handle(
            Command::Fleet(Ok(FleetCommand::Invite { address: addr(2), name: "gram".into() })),
            clock(),
        );
        assert_eq!(reply.body.as_deref(), Some("ok\n"));
        assert_eq!(daemon.saved_fleet(), Some(original));
        assert!(!daemon.membership.contains(addr(2)));
        assert_eq!(daemon.take_letters().len(), 1);
    }

    #[test]
    fn enrollment_persists_both_members_only_after_the_commit_point() {
        let mut daemon = Daemon::new("gram");
        daemon.set_local_address(Some(addr(1)));
        let id = InvitationId::new([7; 16]);
        assert!(daemon.invite(addr(2), "xps", Code::parse("012345").unwrap(), id, clock()));
        assert!(daemon.deliver_invite(id));
        let status = daemon.status_value(clock());
        assert_eq!(status["fleet"]["phase"], "inviting");
        assert_eq!(status["fleet"]["code"], "012345");
        assert!(daemon.auth_accepted(
            id,
            Proposal {
                id: FleetId::new([3; 16]),
                key: GroupKey::new([0x11; 32]),
                members: vec![
                    Member { address: addr(1), label: "gram".into() },
                    Member { address: addr(2), label: "xps".into() },
                ],
            },
        ));
        assert!(!daemon.confirm_enrollment(id));
        assert!(matches!(daemon.membership().store(), Store::Unloaded));
        daemon.persist_enrollment(id).unwrap();
        match daemon.membership().store() {
            Store::Open(fleet) => assert_eq!(fleet.members.len(), 2),
            other => panic!("{other:?}"),
        }
        assert_ne!(daemon.enrollment().phase(), crate::fleet::enroll::Phase::Success);
        assert!(daemon.confirm_enrollment(id));
        let listed = daemon.status_value(clock())["devices"].as_array().unwrap().len();
        assert_eq!(listed, 2);
        assert!(!daemon.status_line(clock()).contains("11111111"));
    }

    #[test]
    fn cancel_then_the_other_direction_does_not_keep_an_empty_fleet() {
        let mut daemon = Daemon::new("gram");
        daemon.set_local_address(Some(addr(1)));
        let id = InvitationId::new([1; 16]);
        assert!(daemon.invite(addr(2), "xps", Code::parse("000111").unwrap(), id, clock()));
        assert!(
            daemon
                .handle(Command::Fleet(Ok(FleetCommand::Cancel { id })), clock(),)
                .body
                .as_deref()
                == Some("ok\n")
        );
        assert!(matches!(daemon.membership().store(), Store::Unloaded));
        assert!(daemon.receive_invite(addr(2), "xps", InvitationId::new([2; 16]), clock()));
        assert_eq!(daemon.enrollment().phase(), crate::fleet::enroll::Phase::WaitingOffer);
    }

    #[test]
    fn a_public_presence_is_a_nearby_host_and_a_member_replay_is_not() {
        use crate::fleet::members::{Fleet, GroupKey, Member};
        use crate::fleet::presence;
        use crate::step::Input;
        use crate::types::{FleetId, UnixMs};

        let now = clock();
        let frame = presence::advertise(addr(2), "xps", now.unix).unwrap();
        let mut daemon = Daemon::new("gram");
        daemon.set_local_address(Some(addr(1)));
        daemon.step(Input::Advertisement(frame.clone()), now);
        let devices = daemon.status_value(now)["devices"].clone();
        assert!(devices.as_array().unwrap().iter().any(|row| {
            row["address"] == "02:02:03:04:05:06"
                && row["label"] == "xps"
                && row["discovered"] == true
        }));
        daemon.step(Input::Advertisement(frame.clone()), now);
        assert_eq!(daemon.status_value(now)["devices"].as_array().unwrap().len(), 1);

        let stale = presence::advertise(addr(3), "old", UnixMs(now.unix.0 - 30_001)).unwrap();
        daemon.step(Input::Advertisement(stale), now);
        assert_eq!(daemon.status_value(now)["devices"].as_array().unwrap().len(), 1);

        let mut member = Daemon::new("gram");
        member.restore_fleet(Fleet {
            id: FleetId::new([3; 16]),
            key: GroupKey::new([0x11; 32]),
            members: vec![Member { address: addr(2), label: "xps".into() }],
        });
        member.step(Input::Advertisement(frame), now);
        let status = member.status_value(now);
        let rows = status["devices"].as_array().unwrap();
        assert!(rows.iter().all(|row| row["discovered"] == false && row["nearby"] == false));
        let sealed_member =
            presence::advertise_sealed(addr(2), "xps", now.unix, &keys_for_test(), None).unwrap();
        member.step(Input::Advertisement(sealed_member), now);
        let status = member.status_value(now);
        let rows = status["devices"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["discovered"], false);
        assert_eq!(rows[0]["nearby"], true);

        let mut enrolled = Daemon::new("gram");
        enrolled.set_local_address(Some(addr(1)));
        enrolled.restore_fleet(Fleet {
            id: FleetId::new([3; 16]),
            key: GroupKey::new([0x11; 32]),
            members: vec![Member { address: addr(2), label: "xps".into() }],
        });
        let quiet = enrolled.step(crate::step::Input::Tick, now);
        let frame = advertised(&quiet.effects);
        assert_eq!(frame[0], crate::fleet::presence::SEALED_SESSION);
        let keys = keys_for_test();
        let sight = presence::observe(frame, Some(addr(2)), now.unix, Some(&keys)).unwrap();
        assert!(sight.authenticated);
        assert!(sight.session.is_some());
        assert_eq!(sight.name, "gram");
        assert!(quiet.effects.iter().any(|effect| matches!(effect, crate::step::Effect::Listen)));

        let sealed = presence::advertise_sealed(addr(4), "phone", now.unix, &keys, None).unwrap();
        enrolled.step(crate::step::Input::Advertisement(sealed), now);
        let status = enrolled.status_value(now);
        let rows = status["devices"].as_array().unwrap();
        assert!(rows.iter().any(|row| {
            row["address"] == "04:02:03:04:05:06"
                && row["label"] == "phone"
                && row["discovered"] == true
        }));
    }

    #[test]
    fn a_fleet_letter_from_an_unenrolled_peer_is_a_nearby_sighting() {
        use crate::fleet::cppmsg;
        use crate::fleet::letter::Letter;
        use crate::step::Input;
        use crate::types::InvitationId;

        let now = clock();
        let mut daemon = Daemon::new("xps");
        daemon.set_local_address(Some(addr(1)));
        // The previous daemon's acknowledgement, inside a version-1 fragment.
        let frame = cppmsg::encode(
            addr(2),
            addr(1),
            "lg-gram",
            &Letter::Ack { id: InvitationId::new([7; 16]) },
            None,
        )
        .unwrap();
        for part in crate::fleet::radio::fragments(&frame, addr(2), addr(1), [9; 8]) {
            daemon.step(Input::Advertisement(part), now);
        }
        let rows = daemon.status_value(now)["devices"].clone();
        assert!(
            rows.as_array().unwrap().iter().any(|row| {
                row["address"] == "02:02:03:04:05:06"
                    && row["label"] == "lg-gram"
                    && row["kind"] == "omarchy"
                    && row["discovered"] == true
            }),
            "devices: {rows}"
        );
        // The same packet keeps arriving (and is deduped as a letter); its
        // fragments alone keep the peer in the tray past the 30 s window.
        let later = Clock::new(now.mono.0 + 31_000, now.unix.0 + 31_000);
        for part in crate::fleet::radio::fragments(&frame, addr(2), addr(1), [9; 8]) {
            daemon.step(Input::Advertisement(part), later);
        }
        let rows = daemon.status_value(later)["devices"].clone();
        assert!(
            rows.as_array()
                .unwrap()
                .iter()
                .any(|row| { row["address"] == "02:02:03:04:05:06" && row["discovered"] == true }),
            "devices after refresh: {rows}"
        );
    }

    #[test]
    fn enrolled_presence_is_sealed_only_and_invisible_without_the_fleet_key() {
        use crate::fleet::presence;
        use crate::step::Input;
        let fleet = Fleet {
            id: FleetId::new([3; 16]),
            key: GroupKey::new([0x11; 32]),
            members: vec![
                Member { address: addr(1), label: "xps".into() },
                Member { address: addr(2), label: "gram".into() },
            ],
        };
        let mut sender = Daemon::new("xps");
        sender.set_local_address(Some(addr(1)));
        sender.restore_fleet(fleet.clone());
        let mut unenrolled = Daemon::new("gram");
        unenrolled.set_local_address(Some(addr(2)));
        let mut member = Daemon::new("gram");
        member.set_local_address(Some(addr(2)));
        member.restore_fleet(fleet);
        let mut public = 0;
        let mut private = 0;
        for elapsed in (0..=20_000).step_by(500) {
            let now = Clock::new(clock().mono.0 + elapsed, clock().unix.0 + elapsed);
            let outcome = sender.step(Input::Tick, now);
            for effect in outcome.effects {
                if let crate::step::Effect::Advertise(bytes) = effect {
                    if presence::is_public(&bytes) {
                        public += 1;
                    }
                    if bytes[0] == presence::SEALED_SESSION {
                        private += 1;
                    }
                    unenrolled.step(Input::Advertisement(bytes.clone()), now);
                    member.step(Input::Advertisement(bytes), now);
                }
            }
        }
        assert_eq!(public, 0);
        assert!(private > 0);
        // Without the fleet key the sender does not exist; sighting it
        // sealed still grants the member listener no new membership.
        assert!(unenrolled.saved_fleet().is_none());
        assert!(unenrolled.discovery.hosts().iter().all(|host| host.address != addr(1)));
        let nearby = member.discovery.hosts().iter().find(|host| host.address == addr(1)).unwrap();
        assert_eq!(nearby.name, "xps");
        assert!(nearby.authenticated);
        assert!(nearby.session.is_some());
    }

    #[test]
    fn a_new_fleet_reseals_on_the_next_slot() {
        use crate::fleet::members::{Fleet, GroupKey, Member};
        use crate::fleet::presence::{self, FleetKeys};
        use crate::step::Input;

        let mut daemon = Daemon::new("gram");
        daemon.set_local_address(Some(addr(1)));
        daemon.restore_fleet(Fleet {
            id: FleetId::new([3; 16]),
            key: GroupKey::new([0x11; 32]),
            members: vec![Member { address: addr(1), label: "gram".into() }],
        });
        let first = daemon.step(Input::Tick, clock());
        let frame = advertised(&first.effects);
        let old = FleetKeys { id: [3; 16], key: [0x11; 32] };
        assert!(presence::observe(frame, Some(addr(2)), clock().unix, Some(&old)).is_some());

        assert!(daemon.membership.mark_confirmed_empty());
        daemon.restore_fleet(Fleet {
            id: FleetId::new([4; 16]),
            key: GroupKey::new([0x22; 32]),
            members: vec![Member { address: addr(1), label: "gram".into() }],
        });
        let second = daemon.step(Input::Tick, Clock::new(1_500, 1_700_000_000_500));
        let frame = advertised(&second.effects);
        let new = FleetKeys { id: [4; 16], key: [0x22; 32] };
        assert!(presence::observe(frame, Some(addr(2)), clock().unix, Some(&new)).is_some());
        assert!(presence::observe(frame, Some(addr(2)), clock().unix, Some(&old)).is_none());
    }

    #[test]
    fn a_roster_advertisement_is_aired_and_a_replay_does_not_replace_it() {
        use crate::fleet::members::{Fleet, GroupKey, Member};
        use crate::fleet::presence::{self, FleetKeys};
        use crate::fleet::roster_air::{self, Snapshot};
        use crate::step::{Effect, Input};

        let now = clock();
        let pods = Address::parse("A0:00:00:00:00:03").unwrap();
        let keys = FleetKeys { id: [3; 16], key: [0x11; 32] };
        let mut daemon = Daemon::new("gram");
        daemon.set_local_address(Some(addr(1)));
        daemon.select_accessory(Some(pods));
        daemon.restore_fleet(Fleet {
            id: FleetId::new([3; 16]),
            key: GroupKey::new([0x11; 32]),
            members: vec![
                Member { address: addr(1), label: "gram".into() },
                Member { address: addr(2), label: "xps".into() },
            ],
        });
        let first = daemon.step(Input::Tick, now);
        let frame = advertised(&first.effects);
        assert_eq!(frame[0], presence::SEALED_SESSION);
        let ours = presence::observe(frame, Some(addr(2)), now.unix, Some(&keys)).unwrap();
        let second = daemon.step(Input::Tick, Clock::new(1_500, now.unix.0 + 500));
        let roster_frame = advertised(&second.effects);
        assert_eq!(roster_frame[0], roster_air::VERSION);
        let aired = roster_air::read(roster_frame, &keys).unwrap();
        assert_eq!(aired.reporter, addr(1));
        assert_eq!(aired.sequence, 1);
        assert_eq!(aired.session, ours.session.unwrap());
        assert!(aired.peers.is_empty());
        assert_eq!(aired.last_use, UnixMs(0));

        let session = [9u8; 16];
        let seen =
            presence::advertise_sealed(addr(2), "xps", now.unix, &keys, Some(session)).unwrap();
        daemon.step(Input::Advertisement(seen), now);
        let snapshot = Snapshot {
            reporter: addr(2),
            session,
            sequence: 3,
            sent: now.unix,
            accessory: pods,
            peers: vec![addr(2)],
            audio_source: Some(addr(2)),
            last_use: now.unix,
            flag: crate::fleet::roster_air::RosterFlag::AudioIdle,
        };
        let packet = roster_air::advertise(&snapshot, &keys).unwrap();
        let stored = daemon.step(Input::Advertisement(packet.clone()), now);
        let saved = stored.effects.iter().find_map(|effect| match effect {
            Effect::StoreWatermark(bytes) => Some(bytes.clone()),
            _ => None,
        });
        let Some(saved) = saved else {
            panic!("the watermark should be saved");
        };
        assert_eq!(daemon.status_value(now)["fleet"]["roster"]["reporter"], "02:02:03:04:05:06");
        let replay = daemon.step(Input::Advertisement(packet.clone()), now);
        assert!(replay.effects.iter().all(|effect| !matches!(effect, Effect::StoreWatermark(_))));

        let mut restarted = Daemon::new("other");
        restarted.import_roster_watermark(&saved);
        restarted.set_local_address(Some(addr(1)));
        restarted.select_accessory(Some(pods));
        restarted.restore_fleet(Fleet {
            id: FleetId::new([3; 16]),
            key: GroupKey::new([0x11; 32]),
            members: vec![
                Member { address: addr(1), label: "gram".into() },
                Member { address: addr(2), label: "xps".into() },
            ],
        });
        let again =
            presence::advertise_sealed(addr(2), "xps", now.unix, &keys, Some(session)).unwrap();
        restarted.step(Input::Advertisement(again), now);
        let rejected = restarted.step(Input::Advertisement(packet), now);
        assert!(rejected.effects.iter().all(|effect| !matches!(effect, Effect::StoreWatermark(_))));
        assert!(restarted.status_value(now)["fleet"]["roster"].as_object().unwrap().is_empty());
    }

    #[test]
    fn a_plaintext_announcement_cannot_supply_a_roster_or_seat() {
        use crate::fleet::members::{Fleet, GroupKey, Member};
        use crate::fleet::postcard;
        use crate::step::Input;

        let now = clock();
        let pods = Address::parse("A0:00:00:00:00:03").unwrap();
        let mut daemon = Daemon::new("xps");
        daemon.set_local_address(Some(addr(1)));
        daemon.select_accessory(Some(pods));
        daemon.restore_fleet(Fleet {
            id: FleetId::new([3; 16]),
            key: GroupKey::new([0x11; 32]),
            members: vec![
                Member { address: addr(1), label: "xps".into() },
                Member { address: addr(2), label: "gram".into() },
            ],
        });
        let forged = RosterReport {
            reporter: host_id(Some(addr(2))),
            reporter_address: addr(2),
            accessory: pods,
            session: crate::types::SessionId(99),
            seq: 999,
            at: crate::types::MonoMs(u64::MAX / 2),
            sent: now.unix,
            peers: vec![addr(2)],
            audio_source: Some(addr(2)),
            flag: crate::fleet::roster_air::RosterFlag::Plain,
            origin: crate::fleet::roster::ReportOrigin::InProcess,
            last_use: UnixMs(0),
        };
        let frame = postcard::encode_announce(addr(2), "gram", true, Some(&forged));
        daemon.step(Input::Radio(frame), now);
        assert!(daemon.peers.fresh(now, pods).is_none());
        assert!(daemon.status_value(now)["fleet"]["roster"].as_object().unwrap().is_empty());
        assert!(!daemon.selected.peers_seated.contains(&addr(2)));
        daemon.selected.peers_seated.push(addr(2));
        let frame = postcard::encode_announce(addr(2), "gram", false, None);
        daemon.step(Input::Radio(frame), now);
        assert!(daemon.selected.peers_seated.contains(&addr(2)));
    }

    #[test]
    fn a_plaintext_letter_cannot_confirm_or_grant_an_enrollment() {
        use crate::fleet::enroll::Phase;
        use crate::step::Input;

        let now = clock();
        let mut daemon = Daemon::new("gram");
        daemon.set_local_address(Some(addr(1)));
        let id = InvitationId::new([7; 16]);
        assert!(daemon.receive_invite(addr(2), "xps", id, now));
        daemon.take_letters();
        // A forged grant would hand us an attacker fleet key; a forged done
        // would mark the enrollment confirmed. Neither may move anything.
        for body in [
            format!(
                "{{\"t\":\"grant\",\"id\":\"{}\",\"confirm\":\"{}\",\"proposal\":{{\"id\":\"{}\",\"key\":\"{}\",\"members\":[{{\"address\":\"{}\",\"label\":\"xps\"}}]}}}}",
                id.hex(),
                "11".repeat(32),
                "22".repeat(16),
                "33".repeat(32),
                addr(2).display(),
            ),
            format!("{{\"t\":\"done\",\"id\":\"{}\"}}", id.hex()),
            format!("{{\"t\":\"commit\",\"id\":\"{}\"}}", id.hex()),
        ] {
            let frame = format!(
                "pf1\n{{\"k\":\"letter\",\"from\":\"{}\",\"to\":\"{}\",\"body\":{body}}}",
                addr(2).display(),
                addr(1).display(),
            );
            let result = daemon.step(Input::Radio(frame.into_bytes()), now);
            assert_eq!(daemon.enrollment.phase(), Phase::WaitingOffer);
            assert!(daemon.saved_fleet().is_none());
            assert!(!result
                .effects
                .iter()
                .any(|effect| matches!(effect, crate::step::Effect::WriteKeyring(_))));
        }
    }

    fn keys_for_test() -> crate::fleet::presence::FleetKeys {
        crate::fleet::presence::FleetKeys { id: [3; 16], key: [0x11; 32] }
    }

    fn advertised(effects: &[crate::step::Effect]) -> &[u8] {
        effects
            .iter()
            .find_map(|effect| match effect {
                crate::step::Effect::Advertise(bytes) => Some(bytes.as_slice()),
                _ => None,
            })
            .expect("an advertisement")
    }

    #[test]
    fn switching_accessories_resets_per_accessory_state_and_fences_stale_inputs() {
        use crate::step::Input;
        let (mut daemon, first, second, _irk) = two_pair_daemon();
        let now = clock();
        ready_link(&mut daemon, now);
        daemon.session.manual_output = true;
        daemon.selected.staged_controls.push(vec![0xAA]);
        daemon.step(Input::Transport { accessory: first, active: true }, now);
        daemon.step(Input::Volume { accessory: first, level: 80 }, now);
        assert!(daemon.selected.transport_active);
        assert!(daemon.selected.pods_volume.is_some());

        daemon.activate_accessory(second, now);
        assert_eq!(daemon.config.accessory, Some(second));
        assert!(!daemon.session.manual_output);
        assert!(daemon.selected.staged_controls.is_empty());
        assert!(!daemon.selected.transport_active);
        assert!(daemon.selected.pods_volume.is_none());

        // Stale Transport and Volume notices from the outgoing pair are ignored.
        daemon.step(Input::Transport { accessory: first, active: true }, now);
        daemon.step(Input::Volume { accessory: first, level: 90 }, now);
        assert!(!daemon.selected.transport_active);
        assert!(daemon.selected.pods_volume.is_none());
    }

    #[test]
    fn enrollment_expiry_clears_pake_and_offer() {
        use crate::step::Input;
        let mut daemon = Daemon::new("xps");
        let now = clock();
        daemon.set_local_address(Some(addr(1)));
        let id = crate::types::InvitationId::new([7; 16]);
        let code = crate::types::Code::parse("123456").unwrap();
        assert!(daemon.invite(addr(2), "gram", code, id, now));
        let (pake, offer) = crate::fleet::crypto::Pake::start(true, b"123456", b"ctx");
        daemon.offer = Some(offer);
        daemon.pake = Some(pake);
        let expired = Clock::new(now.mono.0 + 600_000, now.unix.0 + 600_000);
        daemon.step(Input::Tick, expired);
        assert!(daemon.pake.is_none());
        assert!(daemon.offer.is_none());
    }
}
