use super::*;
use crate::audio::route::{SinkState, TAKEOVER_HOLD_MS};
use crate::pods::lifecycle::{Action as LifecycleAction, Facts, Intent as LifecycleIntent};
use crate::pods::link::{Advance, Claim, FailReason, InterruptReason};
use crate::pods::setup;
use crate::retry::{Delay, Limit, Policy, Requests, State as TaskState, Task};
use crate::step::Effect;

const RELEASE_OUTPUT_MS: u64 = 3_000;
const SETUP_CLAIM_SETTLE_MS: u64 = 1_500;
const CLAIM_ANSWER_MS: u64 = 1_000;
const STEM_REASSERT_DELAY_MS: u64 = 800;
const REBOUND_WINDOW_MS: u64 = 10_000;
const INPUT_INTENT_MS: u64 = 15_000;
const INTENT_HOLD_MS: u64 = 12_000;
const INTENT_AIR_MS: u64 = 15_000;
const APPLE_RECONNECT_DROP_GUARD_MS: u64 = 2_000;
const APPLE_RECONNECT_SETTLE_MS: u64 = 2_500;
const APPLE_RECONNECT_WAIT_MS: u64 = 300_000;
const UNWORN_PLAY_GRACE_MS: u64 = 800;
const IDLE_REMOTE_PLAY_GRACE_MS: u64 = 120;
const RESUMED_ECHO_TTL_MS: u64 = 5_000;
const PAUSE_RETRY_MS: u64 = 60_000;

enum ConnectionHold {
    Pairing,
    Stowed,
    Superseded,
}

enum Release {
    Handoff,
    Speakers,
    Preference,
    AwaitAvailability,
}

pub(crate) struct OutputRecovery {
    task: Task,
    requests: Requests,
    repair_requested: bool,
    rebuild_pause_until: Option<MonoMs>,
    pub(crate) resets: u64,
    pub(crate) last_ok: Option<bool>,
}

impl Default for OutputRecovery {
    fn default() -> Self {
        Self {
            task: Task::new(Policy {
                delay: Delay::Fixed(0),
                limit: Limit::Attempts(3),
                request_timeout_ms: None,
                confirmation_timeout_ms: Some(2_500),
            }),
            requests: Requests::default(),
            repair_requested: false,
            rebuild_pause_until: None,
            resets: 0,
            last_ok: None,
        }
    }
}

impl OutputRecovery {
    fn cancel(&mut self) {
        if self.resets > 0 && self.last_ok.is_none() {
            self.last_ok = Some(false);
        }
        self.task.reset();
        self.repair_requested = false;
        self.rebuild_pause_until = None;
    }
    pub(crate) fn note_restarted(&mut self, until: MonoMs) {
        self.rebuild_pause_until = Some(until);
    }
    fn in_rebuild_pause(&self, now: MonoMs) -> bool {
        self.rebuild_pause_until.is_some_and(|u| now.0 < u.0)
    }
    pub(crate) fn finish_start(&mut self, serial: u64, ok: bool, now: MonoMs) -> bool {
        if ok {
            if let TaskState::Running { id, .. } = self.task.state() {
                if id.serial == serial {
                    self.task.reply(id, true, now);
                    self.last_ok = Some(true);
                }
            }
            false
        } else {
            !matches!(self.task.state(), TaskState::Confirming { .. })
        }
    }
    fn watchdog_ready(&self) -> bool {
        matches!(self.task.state(), TaskState::Idle | TaskState::Succeeded { .. })
    }
    fn retry_due(&mut self, granted: bool, streaming: bool, playing: bool, now: MonoMs) -> bool {
        let checking =
            matches!(self.task.state(), TaskState::Confirming { until, .. } if now >= until);
        let retry = matches!(self.task.state(), TaskState::Backoff { .. });
        if !granted || (checking && !streaming && !playing) {
            self.cancel();
        } else if (checking || retry) && streaming {
            self.task.observed_success();
        } else {
            self.task.tick(now);
        }
        matches!(self.task.state(), TaskState::Backoff { .. }) && playing
    }
    fn begin(
        &mut self,
        requested: bool,
        generation: Generation,
        now: MonoMs,
        direct: bool,
        admit: impl FnOnce(u64) -> bool,
    ) -> bool {
        if direct
            && matches!(self.task.state(), TaskState::Running { .. } | TaskState::Confirming { .. })
        {
            return true;
        }
        if (direct || requested)
            && matches!(self.task.state(), TaskState::Succeeded { .. } | TaskState::Exhausted)
        {
            self.cancel();
        }
        let Some(id) = self
            .task
            .try_launch(&mut self.requests, generation, now, |id| direct | admit(id.serial))
        else {
            return false;
        };
        if direct {
            self.task.reply(id, true, now);
        } else {
            self.repair_requested = false;
            self.resets += 1;
            self.last_ok = None;
        }
        true
    }
}

#[derive(Default)]
pub(super) enum PendingJoin {
    #[default]
    None,
    Background,
    DeferredClaim(MonoMs),
    RejoinWaiting(MonoMs, Vec<String>),
    RejoinOpened(MonoMs, Vec<String>),
    AppleReconnect {
        dropped_at: MonoMs,
        apple_seen_at: Option<MonoMs>,
    },
}

impl PendingJoin {
    pub(super) fn is_background(&self) -> bool {
        matches!(self, Self::Background)
    }
    pub(super) fn is_apple_reconnect(&self) -> bool {
        matches!(self, Self::AppleReconnect { .. })
    }
    pub(super) fn apple_rejoining(&self) -> bool {
        matches!(self, Self::AppleReconnect { apple_seen_at: Some(_), .. })
    }
    pub(super) fn clear_background(&mut self) {
        if self.is_background() {
            *self = Self::None;
        }
    }
    pub(super) fn clear_apple_reconnect(&mut self) {
        if self.is_apple_reconnect() {
            *self = Self::None;
        }
    }
    pub(super) fn clear_deferred(&mut self) {
        if matches!(self, Self::DeferredClaim(_)) {
            *self = Self::None;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StemPhase {
    Reassert { at: MonoMs, until: MonoMs },
    Armed { until: MonoMs },
    Resume { at: MonoMs },
}

#[derive(Default)]
pub(super) enum HandoffGuard {
    #[default]
    None,
    StemPause {
        player: String,
        phase: StemPhase,
    },
    Yielded {
        at: MonoMs,
        paused: Vec<String>,
        resume_at: Option<MonoMs>,
    },
}

impl HandoffGuard {
    pub(super) fn is_intent_hold(&self) -> bool {
        matches!(self, Self::Yielded { resume_at: Some(_), .. })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum SpeakerReturn {
    #[default]
    None,
    Manual,
    OffEar,
}

impl SpeakerReturn {
    pub(super) fn is_manual(self) -> bool {
        matches!(self, Self::Manual)
    }
    pub(super) fn is_returning(self) -> bool {
        !matches!(self, Self::None)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum IdlePlayReason {
    Unworn,
    RemoteOwned,
}

struct ConnectPause {
    players: Vec<String>,
    until: MonoMs,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ClaimSettle {
    #[default]
    None,
    Settling {
        until: MonoMs,
        yield_pending: bool,
    },
}

impl ClaimSettle {
    fn extend(&mut self, until: MonoMs) {
        match self {
            Self::None => *self = Self::Settling { until, yield_pending: false },
            Self::Settling { until: prev, .. } => *prev = (*prev).max(until),
        }
    }
    fn defer_yield(&mut self, now: MonoMs) -> bool {
        if let Self::Settling { until, yield_pending } = self {
            if now < *until {
                *yield_pending = true;
                return true;
            }
        }
        false
    }
    fn take_due_yield(&mut self, now: MonoMs) -> bool {
        if matches!(*self, Self::Settling { until, yield_pending: true } if now >= until) {
            *self = Self::None;
            return true;
        }
        false
    }
    fn yield_pending(self) -> bool {
        matches!(self, Self::Settling { yield_pending: true, .. })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum DeskState {
    #[default]
    Unknown,
    Active(MonoMs),
    Idle(MonoMs),
}

impl DeskState {
    pub(crate) fn observe(&mut self, idle: bool, at: MonoMs) -> bool {
        let seen = match *self {
            Self::Unknown => None,
            Self::Active(t) | Self::Idle(t) => Some(t),
        };
        if seen.is_some_and(|prev| at < prev) {
            return false;
        }
        *self = if idle { Self::Idle(at) } else { Self::Active(at) };
        true
    }
    fn is_idle_by(self, at: MonoMs) -> bool {
        matches!(self, Self::Idle(since) if since <= at)
    }
    fn is_idle_for(self, now: MonoMs, min_ms: u64) -> bool {
        matches!(self, Self::Idle(since) if now.saturating_since(since) >= min_ms)
    }
}

#[derive(Default)]
pub(crate) struct Session {
    pub(super) pending_join: PendingJoin,
    rejoined_at: Option<MonoMs>,
    pub(super) speaker_return: SpeakerReturn,
    claim_settle: ClaimSettle,
    pub(super) handoff: HandoffGuard,
    last_input_at: Option<MonoMs>,
    link_ready_at: Option<MonoMs>,
    resume_output_on_grant: bool,
    rearm_after_loss: bool,
    pub(crate) output_recovery: OutputRecovery,
    connect_pause: Option<ConnectPause>,
    no_pause_until: Option<MonoMs>,
    resume_players: Vec<String>,
    pub(crate) resumed_players: Vec<(String, MonoMs)>,
    release_output_until: Option<MonoMs>,
    pub(super) desk: DeskState,
    idle_play: Option<(String, MonoMs, IdlePlayReason)>,
}

impl Session {
    pub(crate) fn take_connect_pause(&mut self) -> Vec<String> {
        self.connect_pause.take().map_or_else(Vec::new, |pause| pause.players)
    }
    fn connect_pause_echo(&mut self, name: &str, playing: Option<bool>, was_playing: bool) -> bool {
        let Some(pause) = &mut self.connect_pause else { return false };
        let Some(i) = pause.players.iter().position(|p| p == name) else { return false };
        if playing == Some(false) && was_playing {
            return true;
        }
        pause.players.swap_remove(i);
        if playing == Some(true) {
            self.no_pause_until = Some(pause.until);
        }
        if pause.players.is_empty() {
            self.connect_pause = None;
        }
        false
    }
    pub(crate) fn retire_player_work(&mut self) {
        self.resume_players.clear();
        self.output_recovery.cancel();
    }
    fn extend_claim_settle(&mut self, until: MonoMs) {
        self.claim_settle.extend(until);
    }
    fn prune_resumed(&mut self, now: MonoMs) {
        self.resumed_players.retain(|(_, at)| now.saturating_since(*at) <= RESUMED_ECHO_TTL_MS);
    }
    fn clear_playback_guards(&mut self, keep_yield_guard: bool) {
        self.claim_settle = ClaimSettle::None;
        self.resumed_players.clear();
        self.idle_play = None;
        if !keep_yield_guard || !matches!(self.handoff, HandoffGuard::Yielded { .. }) {
            self.handoff = HandoffGuard::None;
        }
    }
    pub(super) fn reset_accessory(&mut self) {
        let (last_input_at, desk) = (self.last_input_at, self.desk);
        let connect_pause = self.connect_pause.take();
        *self = Self { last_input_at, desk, connect_pause, ..Self::default() };
    }
}

pub(super) fn recent_input(observed_at: UnixMs, now: Clock) -> Option<MonoMs> {
    let age = now.unix.0.checked_sub(observed_at.0)?;
    (age <= INPUT_INTENT_MS && age <= now.mono.0).then(|| MonoMs(now.mono.0 - age))
}

impl Daemon {
    fn resume_now(&mut self, players: Vec<String>, now: MonoMs, effects: &mut Vec<Effect>) {
        if players.is_empty() {
            return;
        }
        for p in &players {
            if let Some((_, at)) = self.session.resumed_players.iter_mut().find(|(n, _)| n == p) {
                *at = now;
            } else {
                self.session.resumed_players.push((p.clone(), now));
            }
        }
        effects.push(Effect::ResumePlayers(players));
    }
    pub(crate) fn advance_session(&mut self, now: Clock, tick: bool) -> Vec<Effect> {
        if tick {
            self.tick_session(now);
        }
        if self.connection.stage() == Stage::Failed {
            self.session.pending_join.clear_background();
            if matches!(self.routing.phase, Phase::Connecting | Phase::WaitingCompletion) {
                self.abort_routing();
            }
        }
        self.advance_rejoin(now);
        self.reconnect_preferred(now);
        if self.session.claim_settle.take_due_yield(now.mono) && !self.owns_airpods() {
            self.yield_to_remote_report(now);
        }
        self.introduce_peers();
        self.claim_idle_on_activity(now);
        let ear_action = self.audio.ears_tick(self.config.prefs.ear, now.mono);
        self.apply_ear_action(ear_action);
        self.follow_insertion(now);
        let mut off_ear_resume = Vec::new();
        if self.off_ear_settled(now.mono)
            && self.accessory.playback_blocked()
            && self.output.wants_output()
        {
            self.session.speaker_return = SpeakerReturn::OffEar;
            self.release_playback(Release::Speakers, now);
            off_ear_resume = self.audio.release_ear_pause();
        }
        self.route_owned_playback(false, now);
        if let Some((player, at, reason)) = self.session.idle_play.take_if(|(_, at, reason)| {
            let grace = match reason {
                IdlePlayReason::Unworn => UNWORN_PLAY_GRACE_MS,
                IdlePlayReason::RemoteOwned => IDLE_REMOTE_PLAY_GRACE_MS,
            };
            now.mono.saturating_since(*at) >= grace
        }) {
            let still_idle = self.session.desk.is_idle_by(at);
            let still_blocked = match reason {
                IdlePlayReason::Unworn => self.accessory.wearing() == Some(false),
                IdlePlayReason::RemoteOwned => {
                    self.ready() && self.accessory.ownership.as_fresh() == Some(&false)
                }
            };
            if still_idle && still_blocked && self.audio.player_playing(&player) {
                match reason {
                    IdlePlayReason::RemoteOwned => {
                        eprintln!("fleetpodsd: paused idle non-owner playback ({player})");
                        self.audio.update_player(&player, Some(false));
                    }
                    IdlePlayReason::Unworn => {
                        eprintln!("fleetpodsd: paused unworn idle playback ({player})");
                    }
                }
                self.effects.pause_players.push(player);
            } else if reason == IdlePlayReason::RemoteOwned && self.audio.player_playing(&player) {
                eprintln!("fleetpodsd: local wake promoted idle playback ({player})");
                self.claim_playback(now);
            }
        }
        let mut effects = self.collect_background_effects(now);
        let peer_playing = self.remote_is_playing(now)
            || self.peer_playback.keys().any(|peer| {
                self.is_fleet_peer(*peer)
                    && self.remote_playback(*peer, now).is_some_and(|(p, _)| p)
            });
        match &mut self.session.handoff {
            HandoffGuard::None => {}
            HandoffGuard::Yielded { resume_at, .. } => {
                if self.accessory.ownership.as_fresh() == Some(&false) {
                    *resume_at = None;
                } else if resume_at.is_some_and(|until| now.mono.0 >= until.0) {
                    if let HandoffGuard::Yielded { paused, .. } =
                        std::mem::take(&mut self.session.handoff)
                    {
                        self.resume_now(paused, now.mono, &mut effects);
                    }
                }
            }
            HandoffGuard::StemPause { player, phase } => match *phase {
                StemPhase::Reassert { until, .. } | StemPhase::Armed { until }
                    if now.mono.0 >= until.0 =>
                {
                    self.session.handoff = HandoffGuard::None;
                }
                StemPhase::Reassert { at, until } if now.mono.0 >= at.0 => {
                    *phase = StemPhase::Armed { until };
                    let player = player.clone();
                    if self.ready()
                        && !self.audio.yielded
                        && !self.session.speaker_return.is_returning()
                        && self.owns_airpods()
                        && !self.audio.local_playing
                        && !self.audio.player_playing(&player)
                        && !peer_playing
                    {
                        eprintln!("fleetpodsd: stem pause reasserting ownership");
                        self.emit_ownership_claim();
                    }
                }
                StemPhase::Resume { at } if now.mono.0 >= at.0 => {
                    if let HandoffGuard::StemPause { player, .. } =
                        std::mem::take(&mut self.session.handoff)
                    {
                        if self.owns_airpods()
                            && !self.audio.local_playing
                            && !self.audio.player_playing(&player)
                            && !peer_playing
                        {
                            eprintln!("fleetpodsd: stem pause resuming paused player ({player})");
                            self.resume_now(vec![player], now.mono, &mut effects);
                        }
                    }
                }
                _ => {}
            },
        }
        self.finish_session(now, off_ear_resume, &mut effects);
        effects
    }
    fn tick_session(&mut self, now: Clock) {
        if let Some(gen) =
            self.roster_probe.tick_expired(self.connection.generation, self.ready(), now.mono)
        {
            let was_busy = self.routing.phase.busy();
            self.note_socket(false, gen, now.mono);
            if !was_busy {
                self.step_back(now);
            }
            self.effects.drop_link = true;
        }
        if self.config.accessory.is_none() && self.nearby_pods.refresh(now.mono) {
            self.refresh_nearby_accessory(now.mono);
        }
        self.accessory.expire(now.mono, self.ready());
        self.tracked.values_mut().for_each(|r| r.expire(now.mono, false));
        self.discovery.expire(now.unix);
        self.enrollment.on_tick(now.mono);
        if let PendingJoin::DeferredClaim(at) = self.session.pending_join {
            if now.mono.saturating_since(at) > 30_000 || !self.audio.local_playing {
                self.session.pending_join = PendingJoin::None;
            } else if !self.accessory.playback_blocked()
                && self.preferred_connection_allowed()
                && self.accessory.playback_available(now.mono)
            {
                self.session.pending_join = PendingJoin::None;
                self.claim_playback(now);
                if self.output.wants_output()
                    && self
                        .session
                        .link_ready_at
                        .is_some_and(|r| now.mono.saturating_since(r) < SETUP_CLAIM_SETTLE_MS)
                {
                    self.session
                        .extend_claim_settle(now.mono.saturating_add(SETUP_CLAIM_SETTLE_MS));
                }
            }
        }
        if let Some(p) = &self.route_air.pending_admission {
            let failure = (p.prereq == crate::daemon::AdmissionPrereq::PriorityAck
                && !self.ready())
            .then_some(Answer::Unavailable)
            .or_else(|| (now.mono.0 >= p.until.0).then_some(Answer::TimedOut));
            if let Some(reason) = failure {
                self.finish_admission(reason, now);
            }
        }
        if self
            .route_air
            .observed_handover
            .is_some_and(|h| self.config.accessory.is_none() || now.mono.0 >= h.until.0)
        {
            self.route_air.observed_handover = None;
        }
        if self.enforce_connection_admission(now.mono) && !self.radio_quiet() {
            let resume_existing = self.preferred_connection_allowed()
                && self.connection.bluez == Some(true)
                && self
                    .connection
                    .interrupt_reason()
                    .is_some_and(InterruptReason::is_service_outage);
            self.connection.on_tick(now.mono, self.connection_intended() || resume_existing);
        }
        self.session.prune_resumed(now.mono);
        if let HandoffGuard::Yielded { at, ref paused, resume_at: None } = self.session.handoff {
            if paused.is_empty() && now.mono.saturating_since(at) > REBOUND_WINDOW_MS {
                self.session.handoff = HandoffGuard::None;
            }
        }
        self.selected.priority_until.take_if(|at| now.mono.0 >= at.0);
        if self.microphone.capturing()
            && self
                .microphone
                .last_packet
                .or(self.microphone.started_at)
                .is_some_and(|at| now.mono.saturating_since(at) >= mic::STALL_MS)
        {
            match self.microphone.stalled() {
                mic::Phase::Capturing => {
                    self.end_capture();
                    self.begin_capture(now.mono);
                }
                mic::Phase::NeedsReopen => self.end_capture(),
                _ => {}
            }
        }
        let peers_left = self.reconnect_peers().is_empty();
        match self.connection.advance_reconnect(now.mono, !self.audio.local_playing, peers_left) {
            Advance::None => {}
            Advance::SendRequests => {
                if let Some(local) = self.local_address {
                    for peer in self.reconnect_peers() {
                        if let Some(pkt) = setup::reconnect_request(peer, local) {
                            self.queue_setting(pkt);
                        }
                    }
                }
            }
            Advance::DropLink => self.effects.drop_link = true,
            Advance::Done => {
                self.seat.updated = Some(now.unix);
                self.session.pending_join =
                    PendingJoin::AppleReconnect { dropped_at: now.mono, apple_seen_at: None };
                self.hold.mark_displaced(crate::daemon::Displacement::BlockInputForever);
            }
            Advance::Fail(reason) => {
                self.session.pending_join.clear_background();
                self.seat.note_failure(reason, now);
                if self.background_connection_allowed(now)
                    && !self.accessory.playback_blocked()
                    && self.enforce_connection_admission(now.mono)
                    && matches!(self.connection.reopen_background(now.mono), Claim::Started(_))
                {
                    self.session.pending_join = PendingJoin::Background;
                }
            }
        }
        self.advance_apple_reconnect_rejoin(now);
    }
    pub(crate) fn apple_reconnect_rejoining(&self) -> bool {
        self.session.pending_join.apple_rejoining()
    }
    fn advance_apple_reconnect_rejoin(&mut self, now: Clock) {
        let PendingJoin::AppleReconnect { dropped_at, .. } = self.session.pending_join else {
            return;
        };
        if self.ready()
            || self.accessory.stowed()
            || now.mono.saturating_since(dropped_at) > APPLE_RECONNECT_WAIT_MS
        {
            self.session.pending_join = PendingJoin::None;
            return;
        }
        if self.radio_quiet()
            || self.routing_busy()
            || self.pairing_elsewhere(now.mono)
            || self.disconnected()
            || self.connection.bluez == Some(true)
            || !matches!(self.connection.stage(), Stage::Idle | Stage::Interrupted)
            || self.config.accessory.is_none()
        {
            return;
        }
        let fresh_after_drop = self.accessory.ble.at().is_some_and(|at| {
            at.0 > dropped_at.saturating_add(APPLE_RECONNECT_DROP_GUARD_MS).0
                && now.mono.saturating_since(at) < crate::pods::reports::BLE_LINK_TTL_MS
        });
        let apple_playing = self.accessory.ble_streaming();
        let PendingJoin::AppleReconnect { apple_seen_at, .. } = &mut self.session.pending_join
        else {
            return;
        };
        if !fresh_after_drop || !apple_playing {
            *apple_seen_at = None;
            return;
        }
        let seen_at = *apple_seen_at.get_or_insert(now.mono);
        if now.mono.saturating_since(seen_at) >= APPLE_RECONNECT_SETTLE_MS {
            self.session.pending_join = PendingJoin::Background;
            self.begin_direct_open(now);
        }
    }
    pub fn note_socket(&mut self, up: bool, generation: Generation, now: MonoMs) {
        if generation != self.connection.generation {
            return;
        }
        if !up {
            if self.ready() && !self.routing_busy() {
                self.hold.hold_slot(now.saturating_add(DISPLACEMENT_HOLD_MS));
            }
            if let Some(other) = self.pod_pair_other() {
                if self.is_fleet_peer(other) {
                    if self.selected.pair_audio_owner == Some(other) {
                        self.hold.wait_for_owner();
                    }
                } else if !self.hold.is_displaced()
                    && !self.seat.held()
                    && !self.routing.phase.busy()
                {
                    let playing = self.peer_playback.get(&other).is_some_and(|p| p.playing);
                    self.hold.mark_displaced(if playing {
                        crate::daemon::Displacement::BlockInputUntil(
                            now.saturating_add(OUTSIDE_PLAYING_HOLD_MS),
                        )
                    } else {
                        crate::daemon::Displacement::PassiveOnly
                    });
                }
            }
        }
        let was_ready = self.ready();
        if self.connection.note_socket(up, generation) || (!up && was_ready) {
            self.session.pending_join.clear_background();
            self.drop_reports();
        }
    }
    fn advance_rejoin(&mut self, now: Clock) {
        match &self.session.pending_join {
            PendingJoin::RejoinWaiting(at, _) | PendingJoin::RejoinOpened(at, _)
                if now.mono.0 < at.0 =>
            {
                return;
            }
            PendingJoin::RejoinOpened(_, _) => {
                self.session.pending_join = PendingJoin::None;
                return;
            }
            PendingJoin::RejoinWaiting(_, _) => {}
            _ => return,
        }
        if self.output.wants_output()
            || self.routing_busy()
            || self.radio_quiet()
            || self.disconnected()
            || !self.preferred_connection_allowed()
            || self.outside_device_playing(now)
            || self.hold.is_displaced()
            || self.accessory.playback_blocked()
        {
            self.session.pending_join = PendingJoin::None;
            return;
        }
        if let PendingJoin::RejoinWaiting(_, players) =
            std::mem::take(&mut self.session.pending_join)
        {
            self.session.pending_join =
                PendingJoin::RejoinOpened(now.mono.saturating_add(REJOIN_WINDOW_MS), players);
        }
        if self.ready() {
            self.claim_rejoin(now);
        } else if !self.connection.stage().is_opening() {
            self.hold.clear_slot_loss();
            self.routing.claim_audio();
            self.open_connection(now.mono);
        }
    }
    fn accessory_available(&self, now: MonoMs) -> bool {
        self.accessory.connection_available(now)
            || (self.connection.bluez == Some(true) && !self.accessory.stowed())
    }
    fn reconnect_preferred(&mut self, now: Clock) {
        let available = self.accessory_available(now.mono);
        self.activity_preference.observe_availability(available, now.mono);
        if !self.ready()
            && !self.preferred_connection_allowed()
            && !self.connection.apple_reconnect()
        {
            self.cancel_connection_attempt(ConnectionHold::Superseded);
            self.session.pending_join.clear_deferred();
            if self.output.wants_output() {
                self.release_playback(Release::Preference, now);
            }
            return;
        }
        if !available
            || self.disconnected()
            || self.radio_quiet()
            || self.membership.is_unavailable()
            || !matches!(self.connection.stage(), Stage::Idle | Stage::Interrupted)
            || self.routing_busy()
            || self.outside_device_playing(now)
            || self.hold.passive_blocked(now.mono)
        {
            return;
        }
        let (Some(record), Some(local)) = (self.preferred_connector(), self.local_address) else {
            return;
        };
        if self.preferred_connection_allowed()
            && self.config.accessory.is_some()
            && self.connection_hold(now.mono).is_none()
            && self.activity_preference.take_wake(record, local, now.mono)
        {
            self.connection.prepare();
            self.session.pending_join = PendingJoin::Background;
            self.begin_direct_open(now);
        }
    }
    pub(super) fn activity(&mut self, observed_at: Option<UnixMs>, now: Clock) -> &'static str {
        let reported = observed_at.is_some();
        let observed_at = observed_at.unwrap_or(now.unix);
        let Some(input) = recent_input(observed_at, now) else { return "ignored" };
        if reported && self.session.last_input_at.is_some_and(|prev| input <= prev) {
            return "ignored";
        }
        self.session.last_input_at = Some(input);
        if self.session.desk.observe(false, input) {
            self.promote_idle_remote_play(now);
        }
        if reported
            && matches!(self.session.handoff, HandoffGuard::Yielded { at, .. } if input <= at)
        {
            return "ignored";
        }
        if self.ready()
            && (self.remote_is_playing(now)
                || matches!(
                    self.resolved(now).holder,
                    Holder::Remote { address: Some(peer), playing: false }
                        if self.peer_recently_played(peer, now.mono)
                ))
        {
            self.idle_claim.pending = None;
            return "ignored";
        }
        if self.routing_busy() {
            return "ignored";
        }
        self.remember_activity(Clock { mono: input, unix: observed_at });
        if self.config.accessory.is_none()
            || self.radio_quiet()
            || !self.enforce_connection_admission(now.mono)
            || self.connection.stage().is_attempting()
        {
            return "ignored";
        }
        if self.ready() {
            self.idle_claim.pending = Some(input);
            return if self.claim_idle_on_activity(now) { "accepted" } else { "ignored" };
        }
        let target = self.activity_target(now);
        let fleet_peer_seated = matches!(
            target,
            ActivityTarget::One(peer)
                if self.fresh_active_roster(now).is_some_and(|r| r.peers.contains(&peer))
        );
        if (self.outside_device_playing(now) && !fleet_peer_seated)
            || self.hold.outside_playing_blocks_input(now.mono)
            || self.hold.slot_held(now.mono)
            || (self.accessory.model == Model::AirPodsMax2
                && !self.accessory.connection_available(now.mono))
            || self.accessory.head_worn() == Some(false)
        {
            return "ignored";
        }
        if matches!(target, ActivityTarget::One(_)) {
            self.hold.owner_landed();
        } else if self.hold.owner_blocked(now.mono) {
            return "ignored";
        }
        match target {
            ActivityTarget::Several => "ignored",
            ActivityTarget::One(peer) => {
                self.connection.prepare();
                if matches!(
                    self.routing.start(peer),
                    crate::fleet::route::Start::Sent { .. } | crate::fleet::route::Start::Duplicate
                ) {
                    self.session.pending_join = PendingJoin::Background;
                    "accepted"
                } else {
                    "ignored"
                }
            }
            ActivityTarget::None => {
                if self.accessory.lid.last_known == Some(crate::types::LidState::Closed)
                    && !self.accessory.connection_available(now.mono)
                {
                    return "ignored";
                }
                self.connection.prepare();
                self.open_background_connection(now);
                "accepted"
            }
        }
    }
    fn background_connection_allowed(&self, now: Clock) -> bool {
        self.preferred_connection_allowed()
            && self.config.accessory.is_some()
            && !self.radio_quiet()
            && !self.disconnected()
            && !self.outside_device_playing(now)
            && self.accessory_available(now.mono)
    }
    pub(super) fn open_background_connection(&mut self, now: Clock) {
        if self.background_connection_allowed(now) {
            self.session.pending_join = PendingJoin::Background;
            self.begin_direct_open(now);
        } else {
            self.session.pending_join.clear_background();
        }
    }
    pub(super) fn begin_direct_open(&mut self, now: Clock) {
        self.routing.clear_failed();
        self.hold.clear_displacement();
        self.open_connection(now.mono);
    }
    fn connection_hold(&self, now: MonoMs) -> Option<ConnectionHold> {
        if self.pairing_elsewhere(now) {
            Some(ConnectionHold::Pairing)
        } else if self.accessory.stowed() {
            Some(ConnectionHold::Stowed)
        } else {
            None
        }
    }
    fn cancel_connection_attempt(&mut self, hold: ConnectionHold) {
        self.session.pending_join.clear_background();
        let requested = self.lifecycle.link_requested(self.connection.generation);
        if !self.disconnected() && self.connection.wait_for_request() {
            self.effects.drop_link |= requested || matches!(hold, ConnectionHold::Stowed);
            if !matches!(hold, ConnectionHold::Superseded) {
                self.drop_reports();
            }
        }
        let cancel_routing = match hold {
            ConnectionHold::Superseded => matches!(
                self.routing.phase,
                Phase::WaitingAdmission | Phase::Connecting | Phase::WaitingCompletion
            ),
            _ => self.routing.phase.busy(),
        };
        if cancel_routing {
            self.abort_routing();
        }
    }
    pub(crate) fn enforce_connection_admission(&mut self, now: MonoMs) -> bool {
        let Some(hold) = self.connection_hold(now) else { return true };
        self.cancel_connection_attempt(hold);
        false
    }
    fn connection_intended(&self) -> bool {
        self.session.pending_join.is_background()
            || self.routing.intent == crate::fleet::route::Intent::Claim
            || matches!(self.routing.phase, Phase::Connecting | Phase::WaitingCompletion)
    }
    fn route_owned_playback(&mut self, new_stream: bool, now: Clock) {
        if self.session.speaker_return.is_manual() {
            return;
        }
        if new_stream && self.accessory.playback_blocked() {
            self.release_playback(Release::Speakers, now);
            return;
        }
        let already_on_pods = self.audio.local_playing
            && self.config.accessory.is_some_and(|a| {
                self.last_graph.as_ref().is_some_and(|g| {
                    g.sinks.iter().any(|s| s.address == Some(a) && s.name == g.default_sink)
                })
            });
        if self.config.accessory.is_none()
            || self.output.wants_output()
            || !self.ready()
            || self.audio.yielded
            || self.accessory.playback_blocked()
            || (!new_stream
                && !already_on_pods
                && (!self.accessory.model.is_headset()
                    || !self.audio.local_playing
                    || self.accessory.wearing() != Some(true)))
        {
            return;
        }
        let resolved = self.resolved(now);
        if resolved.source != crate::audio::seat::Source::Direct
            || !matches!(resolved.holder, Holder::Local { .. })
        {
            return;
        }
        if new_stream {
            self.remember_activity(now);
        }
        self.session.pending_join.clear_apple_reconnect();
        self.connection.cancel_apple_reconnect();
        self.hold.clear_displacement();
        self.claim_seat(now, false);
    }
    pub(crate) fn attach_available(&mut self, generation: Generation, now: MonoMs) {
        if !self.preferred_connection_allowed() {
            if generation == self.connection.generation
                && self.connection.bluez == Some(true)
                && !self.ready()
            {
                self.effects.drop_link = true;
            }
            return;
        }
        if self.hold.passive_blocked(now)
            || generation != self.connection.generation
            || self.connection.stage() != Stage::Idle
            || self.connection.bluez != Some(true)
            || self.routing.phase.busy()
            || self.radio_quiet()
            || !self.enforce_connection_admission(now)
            || self.accessory.head_worn() == Some(false)
        {
            return;
        }
        self.session.pending_join = PendingJoin::Background;
        self.open_connection(now);
    }
    pub(super) fn open_connection(&mut self, now: MonoMs) {
        if self.config.accessory.is_none() || !self.enforce_connection_admission(now) {
            return;
        }
        let not_before = self
            .selected
            .case_opened_at
            .map_or(now, |at| at.saturating_add(crate::pods::link::CASE_WAKE_GRACE_MS));
        self.connection.claim_with_budget(now, not_before, crate::pods::link::RETRY_LIMIT);
    }
    pub(crate) fn free_slot(&mut self, peer: Address, now: Clock) {
        if self.connection.apple_reconnect() || !self.is_fleet_peer(peer) {
            return;
        }
        self.step_back(now);
        self.effects.drop_link = true;
        self.hold.hold_slot(now.mono.saturating_add(SLOT_HOLD_MS));
        self.hold.mark_displaced(crate::daemon::Displacement::BlockInputForever);
    }
    pub(super) fn claim_handoff(&mut self, now: Clock) -> &'static str {
        self.remember_activity(now);
        if self.upgrade_outgoing_route(now, true) {
            return "queued";
        }
        if self.routing.phase.busy() && self.routing.phase != Phase::WaitingCompletion {
            return "fleet_routing_busy";
        }
        let packet = if self.connection.socket == Some(true) {
            if self.selected.priority_until.is_some() {
                return "request_pending";
            }
            let Some(local) = self.local_address else { return "control_unavailable" };
            let Some(pkt) = setup::priority(local, None) else { return "invalid_priority_pair" };
            Some(pkt)
        } else {
            None
        };
        self.claim_seat(now, true);
        if let Some(pkt) = packet {
            self.queue_priority(pkt, now);
            return "written_waiting_for_ack";
        }
        let _ = self.acquire_audio_link(now);
        "queued"
    }
    pub(super) fn connect(&mut self, now: Clock) -> &'static str {
        self.remember_activity(now);
        if self.pairing_elsewhere(now.mono) {
            self.cancel_connection_attempt(ConnectionHold::Pairing);
            return "error: AirPods are in pairing mode; finish pairing first";
        }
        if self.connection.apple_reconnect() {
            return "error: reconnect already in progress";
        }
        if self.upgrade_outgoing_route(now, false) {
            return "accepted";
        }
        if self.routing.phase.busy() {
            return "error: fleet routing in progress";
        }
        if self.config.accessory.is_none() {
            return "error: no paired AirPods address";
        }
        self.session.pending_join.clear_apple_reconnect();
        self.hold.clear_displacement();
        self.session.speaker_return = SpeakerReturn::None;
        self.routing.claim_audio();
        let _ = self.acquire_audio_link(now);
        "accepted"
    }
    fn upgrade_outgoing_route(&mut self, now: Clock, claim_seat: bool) -> bool {
        let upgradable = if claim_seat {
            matches!(self.routing.phase, Phase::WaitingAdmission | Phase::Connecting)
        } else {
            matches!(
                self.routing.phase,
                Phase::WaitingAdmission | Phase::Connecting | Phase::WaitingCompletion
            )
        };
        if !upgradable {
            return false;
        }
        self.session.speaker_return = SpeakerReturn::None;
        self.outbound.prioritize_route();
        if claim_seat {
            self.claim_seat(now, true);
        } else {
            self.routing.claim_audio();
        }
        true
    }
    /// Acquire a physical/control link for an audio claim or explicit connect:
    /// routes through the evictable seated peer when both seats are full, otherwise opens directly.
    /// Returns `true` if a fleet route was started.
    fn acquire_audio_link(&mut self, now: Clock) -> bool {
        if !self.ready() && self.connection.bluez != Some(true) && !self.routing.phase.busy() {
            if let Some(peer) = self.evictable_seated_peer(now) {
                self.connection.prepare();
                if matches!(
                    self.routing.start(peer),
                    crate::fleet::route::Start::Sent { .. } | crate::fleet::route::Start::Duplicate
                ) {
                    return true;
                }
            }
        }
        self.open_connection(now.mono);
        false
    }
    pub(crate) fn link_failed(&mut self, generation: Generation, busy: bool, now: Clock) {
        if generation != self.connection.generation {
            return;
        }
        if self.connection.apple_reconnect() {
            self.connection.note_socket(false, generation);
            return;
        }
        if !busy && !self.output.holding_takeover() {
            self.output.fail_acquisition();
        }
        let reason = if busy { FailReason::Busy } else { FailReason::Transport };
        self.connection.setup_failed(generation, reason, now.mono, self.connection_intended());
    }
    pub(crate) fn control_socket_changed(&mut self, up: bool, generation: Generation, now: Clock) {
        if generation != self.connection.generation {
            return;
        }
        let was_ready = self.ready();
        let released_audio = !self.output.wants_output() && self.audio.yielded;
        let fleet_laptop = self.pod_peers.iter().any(|p| self.is_fleet_peer(*p));
        let evicted = !up
            && was_ready
            && self.output.wants_output()
            && self.audio.local_playing
            && !fleet_laptop
            && !self.routing_busy()
            && !self.radio_quiet()
            && !self.disconnected()
            && self.preferred_connection_allowed()
            && !self.outside_device_playing(now)
            && self
                .session
                .rejoined_at
                .is_none_or(|at| now.mono.saturating_since(at) >= REJOIN_WINDOW_MS);
        self.note_socket(up, generation, now.mono);
        if up {
            if let Some(hello) = self.connection.begin_setup(generation, now.mono) {
                self.effects.control_out.push((generation, hello.to_vec()));
            }
        } else if was_ready && !released_audio && !self.routing_busy() {
            self.step_back(now);
            if evicted {
                let players = self.effects.pause_players.clone();
                self.session.rejoined_at = Some(now.mono);
                self.session.pending_join =
                    PendingJoin::RejoinWaiting(now.mono.saturating_add(REJOIN_DELAY_MS), players);
            }
        }
    }
    pub(super) fn claim_seat(&mut self, now: Clock, user: bool) {
        if user {
            self.session.speaker_return = SpeakerReturn::None;
        } else if self.session.speaker_return.is_manual() {
            return;
        }
        self.seat.claim(now, user);
        self.session.pending_join.clear_deferred();
        self.session.clear_playback_guards(false);
        self.session.retire_player_work();
        self.lifecycle.reset_audio();
        self.routing.claim_audio();
        self.output.claim();
        self.output.extend_takeover(now.mono);
        self.audio.clear_yield();
    }
    pub(crate) fn roster_intent(&self, now: Clock) -> bool {
        let pending = self.output.wants_output()
            || matches!(
                self.session.pending_join,
                PendingJoin::DeferredClaim(at) if now.mono.saturating_since(at) <= INTENT_AIR_MS
            );
        pending && !self.owns_airpods() && !self.accessory.playback_blocked()
    }
    pub(crate) fn note_fleet_intent(&mut self, _reporter: Address, now: Clock) {
        if self.session.handoff.is_intent_hold()
            || !self.owns_airpods()
            || !self.ready()
            || self.seat.user_intent_fresh(now.mono)
        {
            return;
        }
        let players = self.audio.playing_players();
        self.step_back(now);
        if let HandoffGuard::Yielded { paused, resume_at, .. } = &mut self.session.handoff {
            *paused = players;
            *resume_at = Some(now.mono.saturating_add(INTENT_HOLD_MS));
        }
    }
    pub(crate) fn step_back(&mut self, now: Clock) {
        if matches!(
            self.session.pending_join,
            PendingJoin::Background
                | PendingJoin::RejoinWaiting(_, _)
                | PendingJoin::RejoinOpened(_, _)
        ) {
            self.session.pending_join = PendingJoin::None;
        }
        self.idle_claim.clear();
        self.release_playback(Release::Handoff, now);
    }
    fn release_playback(&mut self, how: Release, now: Clock) {
        self.lifecycle.reset_audio();
        self.session.retire_player_work();
        self.session.resume_output_on_grant = false;
        self.session.release_output_until = Some(now.mono.saturating_add(RELEASE_OUTPUT_MS));
        self.routing.intent = crate::fleet::route::Intent::Release;
        let pause = matches!(how, Release::Handoff);
        if !matches!(how, Release::AwaitAvailability) {
            self.session.pending_join.clear_deferred();
            self.session.clear_playback_guards(pause);
        }
        match how {
            Release::Handoff => {
                self.session.connect_pause = None;
                self.output.handoff(self.config.accessory, self.last_graph.as_ref(), now.mono);
            }
            Release::Speakers | Release::AwaitAvailability => self.output.return_to_speakers(),
            Release::Preference => self.output.release(),
        }
        if matches!(how, Release::AwaitAvailability) {
            return;
        }
        self.seat.step_back(now);
        if matches!(how, Release::Speakers) {
            self.audio.release_to_speakers();
            return;
        }
        let _ = self.audio.release_ear_pause();
        self.audio.audible_streams.values_mut().for_each(|v| *v = false);
        let players = self.audio.step_aside();
        if pause {
            self.session.handoff =
                HandoffGuard::Yielded { at: now.mono, paused: players.clone(), resume_at: None };
            if !players.is_empty() {
                self.effects.pause_players = players;
            }
        }
    }
    pub(super) fn queue_resume(&mut self, players: Vec<String>) {
        for p in players {
            if !self.session.resume_players.contains(&p) {
                self.session.resume_players.push(p);
            }
        }
    }
    pub(super) fn release(&mut self, now: Clock) -> &'static str {
        self.idle_claim.clear();
        if self.routing.phase.busy() {
            return "fleet_routing_busy";
        }
        self.step_back(now);
        "ok"
    }
    pub(super) fn reconnect_peer(&mut self, now: Clock) -> &'static str {
        if self.bluetooth_bonded == Some(false) {
            return "error: Bluetooth pairing was not saved. Pair the AirPods again before reconnecting.";
        }
        if self.routing.phase.busy() {
            return "error: fleet routing in progress";
        }
        match self.connection.begin_apple_reconnect(now.mono) {
            Ok(()) => {
                self.remember_activity(now);
                self.session.pending_join = PendingJoin::None;
                self.release_playback(Release::Handoff, now);
                "accepted"
            }
            Err(message) => message.trim_end(),
        }
    }
    pub(crate) fn claim_playback(&mut self, now: Clock) {
        if self.session.speaker_return.is_manual() {
            return;
        }
        self.idle_claim.pending = None;
        let candidate = self
            .tracked
            .iter()
            .find(|(a, r)| {
                self.membership.accessory_keys.contains_key(*a) && r.wearing() == Some(true)
            })
            .or_else(|| self.tracked.iter().find(|(_, r)| r.bluez_connected))
            .map(|(a, _)| *a);
        if let Some(candidate) = candidate {
            self.try_promote(candidate, crate::daemon::Promotion::Active, now);
        }
        self.remember_activity(now);
        if self.pairing_elsewhere(now.mono) {
            self.cancel_connection_attempt(ConnectionHold::Pairing);
            return;
        }
        if self.accessory.playback_blocked() {
            self.release_playback(Release::Speakers, now);
            self.session.pending_join = PendingJoin::DeferredClaim(now.mono);
            return;
        }
        if !self.accessory.playback_available(now.mono)
            && (self.accessory.model == Model::Unknown
                || (!self.ready() && self.connection.bluez == Some(false)))
        {
            self.session.pending_join = PendingJoin::DeferredClaim(now.mono);
            self.release_playback(Release::AwaitAvailability, now);
            return;
        }
        self.session.pending_join.clear_deferred();
        if self.config.accessory.is_none() {
            return;
        }
        self.acquire_claimed_audio(now, false);
        self.pause_until_connected(now.mono);
    }
    fn acquire_claimed_audio(&mut self, now: Clock, user: bool) {
        let busy_unlinked = self.routing.phase.busy() && !self.ready();
        self.session.resume_output_on_grant = busy_unlinked
            || (self.ready()
                && (self.seat.yielded()
                    || self.accessory.ownership.as_fresh() == Some(&false)
                    || self.accessory.source.as_fresh().is_some_and(|s| !s.local)));
        self.session.pending_join.clear_apple_reconnect();
        self.connection.cancel_apple_reconnect();
        self.hold.clear_displacement();
        self.claim_seat(now, user);
        if busy_unlinked {
            self.outbound.prioritize_route();
        } else if self.acquire_audio_link(now) {
            self.session.resume_output_on_grant = true;
        }
        self.seat.note_ownership_at_claim(self.accessory.ownership.at());
        if self.ready() {
            self.request_playback_ownership(now);
        }
    }
    fn pause_until_connected(&mut self, now: MonoMs) {
        if (self.ready() && self.owns_airpods())
            || self.session.no_pause_until.is_some_and(|until| now < until)
        {
            return;
        }
        let players = self.audio.playing_players();
        if players.is_empty() {
            return;
        }
        let pause = self.session.connect_pause.get_or_insert_with(|| ConnectPause {
            players: Vec::new(),
            until: now.saturating_add(TAKEOVER_HOLD_MS),
        });
        for name in players {
            if !pause.players.contains(&name) {
                pause.players.push(name.clone());
                self.effects.pause_players.push(name);
            }
        }
    }
    pub(super) fn drop_reports(&mut self) {
        (
            self.roster_probe,
            self.session.resume_output_on_grant,
            self.session.link_ready_at,
            self.selected.priority_until,
            self.idle_claim,
            self.pod_peers_at,
        ) = Default::default();
        self.session.clear_playback_guards(false);
        self.end_capture();
        self.microphone.set_control_ready(false);
        self.accessory.drop_control_reports();
        self.peer_playback.clear();
        self.selected.pod_pair_seen = false;
        self.pod_peers.clear();
    }
    pub fn interrupt(&mut self, reason: InterruptReason, now: Clock) {
        self.session.pending_join.clear_background();
        self.session.handoff = HandoffGuard::None;
        self.connection.interrupt(reason);
        self.drop_reports();
        if reason == InterruptReason::Disconnect {
            self.step_back(now);
        }
        if reason.is_service_outage() || reason == InterruptReason::Disconnect {
            self.abort_routing();
            self.peers.invalidate();
        }
    }
    fn claim_rejoin(&mut self, now: Clock) {
        let players = match std::mem::take(&mut self.session.pending_join) {
            PendingJoin::RejoinOpened(_, players) => players,
            other => {
                self.session.pending_join = other;
                return;
            }
        };
        if !self.outside_device_playing(now) {
            self.hold.clear_displacement();
            self.claim_seat(now, false);
            self.queue_resume(players);
        }
    }
    fn advance_connection_tasks(&mut self, now: MonoMs) -> Vec<Effect> {
        let mut lifecycle = std::mem::take(&mut self.lifecycle);
        let facts = Facts {
            accessory: self.config.accessory,
            generation: self.connection.generation,
            control: self.connection.stage(),
            bluetooth: self.connection.bluez,
            may_open: self.preferred_connection_allowed()
                && !self.pairing_elsewhere(now)
                && self.connection.may_open(now),
            intent: if self.output.wants_output() {
                LifecycleIntent::TakeAudio
            } else {
                LifecycleIntent::JoinInBackground
            },
            early_audio_allowed: self.preferred_connection_allowed(),
            graph: self.last_graph.as_ref(),
            selected_codec: self.audio.selected.as_deref(),
            routed: self.audio.routed,
            recovering: self.output.recovering(),
            output_running: self.config.accessory.is_some_and(|a| self.output_health.running(a)),
            transport_active: self.selected.transport_active,
        };
        let actions = lifecycle.advance(&facts, now);
        self.lifecycle = lifecycle;
        let Some(accessory) = self.config.accessory else { return Vec::new() };
        actions
            .into_iter()
            .map(|action| match action {
                LifecycleAction::OpenLink(generation) => Effect::OpenLink { generation },
                LifecycleAction::ConnectAudio(id) => Effect::ConnectTransport { accessory, id },
                LifecycleAction::CompleteProfiles(id) => Effect::ConnectHandsfree { accessory, id },
                LifecycleAction::SelectCodec { id, card, profile } => {
                    Effect::SelectProfile { id, card, profile }
                }
            })
            .collect()
    }
    pub(crate) fn emit_ownership_claim(&mut self) {
        self.queue_control(setup::ownership(true));
    }
    fn request_playback_ownership(&mut self, now: Clock) -> bool {
        if !self.seat.wants_local_confirm(
            self.output.wants_output(),
            self.audio.local_playing
                || self.session.connect_pause.is_some()
                || !self.session.resume_players.is_empty(),
            self.audio.yielded,
            &self.accessory.ownership,
            now.mono,
        ) {
            return false;
        }
        self.emit_ownership_claim();
        self.session.extend_claim_settle(now.mono.saturating_add(CLAIM_ANSWER_MS));
        true
    }
    pub(crate) fn control_ready(&mut self, generation: Generation, now: Clock) {
        if !self.connection.mark_ready(generation) {
            return;
        }
        self.hold.clear();
        self.session.pending_join.clear_background();
        self.microphone.set_control_ready(true);
        self.session.link_ready_at = Some(now.mono);
        self.output.extend_takeover(now.mono);
        self.claim_rejoin(now);
        if self.output.wants_output() {
            self.seat.note_ownership_at_claim(self.accessory.ownership.at());
        }
        if self.request_playback_ownership(now) {
            self.session.extend_claim_settle(now.mono.saturating_add(SETUP_CLAIM_SETTLE_MS));
        }
        for bytes in std::mem::take(&mut self.selected.staged_controls) {
            self.effects.control_out.push((generation, bytes));
        }
    }
    pub(crate) fn observe_ownership(&mut self, local: bool, now: Clock) {
        if self.accessory.ownership.as_fresh() != Some(&local) {
            eprintln!("fleetpodsd: ownership -> {}", if local { "local" } else { "remote" });
        }
        self.accessory.note_ownership(local, now.mono);
        if let (Some(local_addr), Some(other)) = (self.local_address, self.pod_pair_other()) {
            if self.is_fleet_peer(other) {
                self.selected.pair_audio_owner = Some(if local { local_addr } else { other });
            }
        }
        if local && self.idle_claim.cooldown.is_some_and(|(_, req)| now.mono >= req) {
            self.idle_claim.cooldown = None;
            self.audio.clear_yield();
            self.seat.clear_yield();
        }
        if local {
            self.session.claim_settle = ClaimSettle::None;
            if matches!(self.session.handoff, HandoffGuard::Yielded { .. }) {
                self.session.handoff = HandoffGuard::None;
            }
        } else {
            self.session.rearm_after_loss = true;
            if matches!(self.session.handoff, HandoffGuard::StemPause { .. }) {
                self.session.handoff = HandoffGuard::None;
            }
            self.yield_to_remote_report(now);
        }
    }
    pub(crate) fn observe_source(
        &mut self,
        local: bool,
        kind: u8,
        remote: Option<Address>,
        now: Clock,
    ) {
        self.idle_claim.cooldown = None;
        self.accessory.note_source(local, kind, now.mono);
        if local {
            self.selected.peer_media_sent.clear();
            if kind > 0 {
                (self.session.resume_output_on_grant, self.session.rearm_after_loss) =
                    (false, false);
            }
        }
        if let Some(address) = remote {
            self.accessory.remote_address = Evidence::fresh(address, now.mono);
        }
        if !local && kind > 0 {
            if let Some(address) = remote {
                self.note_peer_active_playback(address, now.mono);
            }
            if matches!(self.session.handoff, HandoffGuard::StemPause { .. }) {
                self.session.handoff = HandoffGuard::None;
            }
            self.yield_to_remote_report(now);
        }
    }
    fn yield_to_remote_report(&mut self, now: Clock) {
        if self.seat.user_intent_fresh(now.mono) {
            return;
        }
        if self.session.claim_settle.defer_yield(now.mono) {
            return;
        }
        if self.ready() && self.output.wants_output() {
            self.step_back(now);
        }
    }
    pub(crate) fn claim_promoted(&mut self, now: Clock) {
        self.remember_activity(now);
        self.claim_seat(now, true);
        self.open_connection(now.mono);
    }
    pub(crate) fn observe_audio_graph(&mut self, graph: &Graph, now: Clock) {
        for sink in &graph.sinks {
            if let Some(report) = sink.address.and_then(|a| self.tracked.get_mut(&a)) {
                report.bluez_connected = true;
            }
        }
        let default_tracked = graph
            .sinks
            .iter()
            .find(|s| s.name == graph.default_sink)
            .and_then(|s| s.address)
            .filter(|a| Some(*a) != self.config.accessory && self.tracked.contains_key(a));
        let is_pods = |g: &Graph| {
            g.sinks.iter().any(|s| {
                s.name == g.default_sink
                    && self.config.accessory.is_some()
                    && s.address == self.config.accessory
            })
        };
        let selected_pods = is_pods(graph);
        let switched = graph.sinks.iter().any(|s| s.name == graph.default_sink)
            && self.last_graph.as_ref().is_some_and(|prev| {
                prev.default_sink != graph.default_sink
                    && graph.sinks.iter().any(|s| s.name == prev.default_sink)
            });
        let playing_on_default = graph
            .streams
            .iter()
            .any(|s| s.sink == graph.default_sink && crate::audio::route::managed(s));
        let sink_existed = self
            .last_graph
            .as_ref()
            .is_some_and(|prev| prev.sinks.iter().any(|s| s.name == graph.default_sink));
        if switched {
            let own = self.output.asked_sink.take().is_some_and(|(asked, at)| {
                asked == graph.default_sink
                    && now.mono.saturating_since(at) <= crate::audio::route::ASKED_SINK_TTL_MS
            });
            if let Some(addr) = default_tracked {
                let reason = if sink_existed {
                    crate::daemon::Promotion::ExplicitSink
                } else {
                    self.passive_promotion(addr, playing_on_default)
                };
                if self.try_promote(addr, reason, now)
                    && (reason == crate::daemon::Promotion::ExplicitSink || playing_on_default)
                {
                    self.claim_promoted(now);
                }
            } else if selected_pods
                && !own
                && sink_existed
                && !self.output.wants_output()
                && !(self.off_ear_settled(now.mono) && self.accessory.playback_blocked())
            {
                self.remember_activity(now);
                self.acquire_claimed_audio(now, true);
            } else if self.output.wants_output()
                && self.audio.routed
                && !self.output.recovering()
                && !own
                && !selected_pods
                && self.last_graph.as_ref().is_some_and(is_pods)
            {
                self.session.speaker_return = SpeakerReturn::Manual;
                self.session.pending_join = PendingJoin::None;
                self.idle_claim.clear();
                self.release_playback(Release::Preference, now);
            }
        } else if let Some(addr) = default_tracked {
            if self.last_graph.is_none() || playing_on_default {
                let reason = self.passive_promotion(addr, playing_on_default);
                if self.try_promote(addr, reason, now) && playing_on_default {
                    self.claim_promoted(now);
                }
            }
        }
        let started = self.config.accessory.is_some_and(|a| {
            crate::audio::route::playback_started(
                self.last_graph.as_ref(),
                graph,
                a,
                self.output.source_sink(),
            )
        });
        let has_pods_sink =
            self.config.accessory.is_some_and(|a| graph.sinks.iter().any(|s| s.address == Some(a)));
        if matches!(self.session.idle_play, Some((_, _, IdlePlayReason::RemoteOwned))) {
            self.output.quiet_streams(Some(graph), now.mono);
        }
        self.route_owned_playback(
            started
                && (has_pods_sink || self.audio.local_playing || self.accessory.playback_blocked()),
            now,
        );
        self.last_graph = Some(graph.clone());
    }
    pub(crate) fn output_recovery_failed(&mut self, failure: &'static str, now: Clock) {
        self.session.retire_player_work();
        self.session.resumed_players.clear();
        self.session.resume_output_on_grant = false;
        let s = self.connection.stage();
        let defer = failure == "audio takeover timed out"
            && self.audio.local_playing
            && (s.is_attempting() || s == Stage::Idle);
        if defer {
            self.session.pending_join = PendingJoin::DeferredClaim(now.mono);
            self.seat.note_failure(failure, now);
        } else {
            self.session.pending_join.clear_deferred();
        }
    }
    pub(crate) fn player_changed(&mut self, service: String, playing: Option<bool>, now: Clock) {
        let was_playing = self.audio.player_playing(&service);
        if self.session.connect_pause_echo(&service, playing, was_playing) {
            self.audio.update_player(&service, playing);
            return;
        }
        if playing == Some(false)
            && was_playing
            && self.output.wants_output()
            && (self.output.recovering() || self.session.output_recovery.in_rebuild_pause(now.mono))
        {
            self.queue_resume(vec![service.clone()]);
        }
        self.session.prune_resumed(now.mono);
        let resumed = playing == Some(true)
            && self
                .session
                .resumed_players
                .iter()
                .position(|(n, _)| n == &service)
                .map(|i| self.session.resumed_players.remove(i))
                .is_some();
        if self.audio.update_player(&service, playing) && !resumed {
            if self.replay_after_yield(&service, now) {
                return;
            }
            let desk_idle = self.session.desk.is_idle_by(now.mono);
            if self.ready()
                && desk_idle
                && self.accessory.wearing() != Some(false)
                && self.accessory.ownership.as_fresh() == Some(&false)
            {
                self.output.quiet_streams(self.last_graph.as_ref(), now.mono);
                self.session.idle_play =
                    Some((service.clone(), now.mono, IdlePlayReason::RemoteOwned));
                return;
            }
            self.claim_playback(now);
            if self.ready() && self.accessory.wearing() == Some(false) && desk_idle {
                self.session.idle_play = Some((service.clone(), now.mono, IdlePlayReason::Unworn));
            }
        }
        if playing == Some(false)
            && self.session.idle_play.as_ref().is_some_and(|(p, _, _)| p == &service)
        {
            self.session.idle_play = None;
        }
        if playing == Some(false) && was_playing {
            if !self.audio.any_mpris_playing() && !self.audio.audible_streams.is_empty() {
                self.audio.clear_audible_streams(false);
                self.effects.queued.push(Effect::RecheckAudio);
            }
            if !self.audio.local_playing
                && self.ready()
                && !self.audio.yielded
                && !self.session.speaker_return.is_returning()
                && self.owns_airpods()
            {
                self.session.handoff = HandoffGuard::StemPause {
                    player: service.clone(),
                    phase: StemPhase::Reassert {
                        at: now.mono.saturating_add(STEM_REASSERT_DELAY_MS),
                        until: now.mono.saturating_add(crate::daemon::PAUSE_OWNERSHIP_HOLD_MS),
                    },
                };
            }
        }
        if playing == Some(true)
            && matches!(&self.session.handoff, HandoffGuard::StemPause { player, .. } if player == &service)
        {
            self.session.handoff = HandoffGuard::None;
        }
    }
    pub(crate) fn remote_is_playing(&self, now: Clock) -> bool {
        match self.resolved(now).holder {
            Holder::Remote { address: None, playing } => {
                playing
                    || self
                        .peer_playback
                        .keys()
                        .any(|p| self.remote_playback(*p, now).is_some_and(|(obs, _)| obs))
            }
            Holder::Remote { playing, .. } => playing,
            _ => false,
        }
    }
    pub(crate) fn promote_idle_remote_play(&mut self, now: Clock) {
        if let Some((player, _, _)) =
            self.session.idle_play.take_if(|(_, _, r)| *r == IdlePlayReason::RemoteOwned)
        {
            if self.audio.player_playing(&player) {
                eprintln!("fleetpodsd: local input promoted idle playback ({player})");
                self.claim_playback(now);
            }
        }
    }
    pub(crate) fn may_claim_from_stream(&self, now: Clock) -> bool {
        if matches!(self.session.idle_play, Some((_, _, IdlePlayReason::RemoteOwned))) {
            return false;
        }
        let idle = self.session.desk.is_idle_for(now.mono, 3_000);
        !(idle
            && (self.remote_is_playing(now)
                || (self.ready() && self.accessory.ownership.as_fresh() == Some(&false))))
    }
    fn replay_after_yield(&mut self, service: &str, now: Clock) -> bool {
        let HandoffGuard::Yielded { at, ref paused, .. } = self.session.handoff else {
            return false;
        };
        let desk_idle = self.session.desk.is_idle_by(now.mono);
        let input = (!desk_idle)
            .then_some(self.session.last_input_at)
            .flatten()
            .filter(|i| *i > at && now.mono.saturating_since(*i) <= INPUT_INTENT_MS);
        if paused.iter().any(|n| n == service) && !self.owns_airpods() && input.is_none() {
            eprintln!("fleetpodsd: re-paused yielded player ({service})");
            self.output.quiet_streams(self.last_graph.as_ref(), now.mono);
            self.effects.pause_players.push(service.to_string());
            return true;
        }
        if now.mono.saturating_since(at) > REBOUND_WINDOW_MS {
            self.session.handoff = HandoffGuard::None;
            return false;
        }
        if !self.remote_is_playing(now) {
            return false;
        }
        if input.is_some() {
            self.session.handoff = HandoffGuard::None;
            self.session.last_input_at = None;
            return false;
        }
        self.effects.pause_players.push(service.to_string());
        true
    }
    pub(super) fn can_repair_output(&self) -> bool {
        self.ready()
            && !self.radio_quiet()
            && !self.routing.phase.busy()
            && !self.accessory.playback_blocked()
            && self.output.wants_output()
            && self.output.state.held.is_empty()
            && !self.output.holding_takeover()
            && !self.output.recovering()
            && self.owns_airpods()
            && !self.session.output_recovery.repair_requested
    }
    pub(super) fn reset_audio_output(&mut self) -> &'static str {
        if !self.can_repair_output() {
            return "error: this machine must own the ready AirPods output, with no handoff or reset in progress";
        }
        if self.config.accessory.and_then(|a| self.output_health.output(a)).is_none() {
            return "error: no AirPods audio output";
        }
        self.session.output_recovery.cancel();
        self.session.output_recovery.repair_requested = true;
        "accepted: rebuilding AirPods audio output"
    }
    fn finish_session(
        &mut self,
        now: Clock,
        off_ear_resume: Vec<String>,
        effects: &mut Vec<Effect>,
    ) {
        let accessory = self.config.accessory;
        // A stream can appear after Play. End its mute with the player wait, even if
        // the router's own takeover timer started later.
        if self.session.connect_pause.as_ref().is_some_and(|p| now.mono >= p.until) {
            self.release_playback(Release::Speakers, now);
            if !self.session.pending_join.is_background()
                && self.routing.phase == Phase::WaitingAdmission
            {
                self.abort_routing();
            }
        }
        let players = std::mem::take(&mut self.effects.pause_players);
        if !players.is_empty() {
            self.session.resume_players.clear();
            effects.push(Effect::PausePlayers(players));
        }
        if let Some(until) = self.session.release_output_until {
            if self.output.wants_output()
                || !self.selected.transport_active
                || now.mono.0 >= until.0
            {
                self.session.release_output_until = None;
            } else if let Some(idle) = self.output_health.outputs.iter().find(|o| {
                o.address.is_some() && o.address == accessory && o.state != SinkState::Running
            }) {
                effects.push(Effect::SuspendOutput { name: idle.name.clone() });
                self.session.release_output_until = None;
            }
        }
        if std::mem::take(&mut self.effects.drop_link) {
            if let Some(accessory) = accessory {
                effects.push(Effect::Disconnect { accessory });
            }
        }
        if let Some(effect) = self.pace_microphone(now.mono) {
            effects.push(effect);
        }
        let has_output = accessory.is_some_and(|a| {
            self.last_graph.as_ref().is_some_and(|g| g.sinks.iter().any(|s| s.address == Some(a)))
        });
        let running = self.selected.transport_active
            && accessory.is_some_and(|a| self.output_health.running(a));
        let granted = self.output.wants_output() && self.ready() && self.owns_airpods();
        let retry = self.session.output_recovery.retry_due(
            granted,
            running,
            self.audio.local_playing,
            now.mono,
        );
        if !has_output || (granted && running) {
            (self.session.rearm_after_loss, self.session.resume_output_on_grant) = (false, false);
        }
        let watchdog = self.output_health.check(
            accessory,
            self.last_graph.as_ref(),
            self.can_repair_output()
                && self.audio.local_playing
                && self.session.output_recovery.watchdog_ready(),
            now.mono,
        );
        let repair = self.session.output_recovery.repair_requested || watchdog;
        let requested =
            self.session.resume_output_on_grant || self.session.rearm_after_loss || repair;
        if granted && (requested || retry) {
            let failed_output = accessory.is_some_and(|a| self.output_health.failed(a));
            let direct = requested && !retry && !failed_output && !repair;
            let gen = self.connection.generation;
            let began =
                self.session.output_recovery.begin(requested, gen, now.mono, direct, |id| {
                    accessory.zip(self.last_graph.as_ref()).is_some_and(|(addr, graph)| {
                        self.output.begin_output(id, direct, addr, graph, now.mono)
                    })
                });
            if began {
                (self.session.resume_output_on_grant, self.session.rearm_after_loss) =
                    (false, false);
                if !direct {
                    self.output_health.started(now.mono);
                    let players = self.audio.playing_players();
                    self.queue_resume(players.clone());
                    if !players.is_empty() {
                        effects.push(Effect::PausePlayers(players));
                    }
                }
            }
        }
        let mut streams_ready = false;
        if !self.radio_quiet() {
            if let Some(graph) = self.last_graph.clone() {
                if !self.output.wants_output()
                    && (matches!(self.resolved(now).holder, Holder::Remote { .. })
                        || self.audio.yielded
                        || !self.audio.local_playing
                        || self.accessory.playback_blocked())
                {
                    self.output.return_to_speakers();
                }
                let waiting_for_grant = self.output.wants_output()
                    && (self.session.resume_output_on_grant
                        || (!self.ready() && self.routing.phase.busy()));
                let outcome = self.output.on_graph(accessory, &graph, waiting_for_grant, now.mono);
                if let Some(failure) = outcome.failure {
                    self.output_recovery_failed(failure, now);
                }
                self.audio.routed = outcome.routed;
                streams_ready = outcome.streams_ready;
            }
        }
        let (mut after_setup, before_link): (Vec<_>, Vec<_>) =
            std::mem::take(effects).into_iter().partition(|e| matches!(e, Effect::FollowLink));
        let setup = self.advance_connection_tasks(now.mono);
        if let Some(accessory) = accessory {
            after_setup.extend(
                std::mem::take(&mut self.effects.control_out).into_iter().map(
                    |(generation, bytes)| Effect::WriteControl { accessory, generation, bytes },
                ),
            );
        } else {
            self.effects.control_out.clear();
        }
        let mut quiet = Vec::new();
        for work in self.output.take_work(now.mono, self.audio.local_playing) {
            use crate::audio::route::Work;
            match work {
                Work::Quiet(s) => quiet.push(Effect::MuteStreams(s)),
                Work::Restore(s) => after_setup.push(Effect::Restore(s)),
                Work::Restart(r) => {
                    if let Some(accessory) = accessory {
                        let card = self.last_graph.as_ref().and_then(|g| {
                            let c = g.cards.iter().find(|c| c.address == Some(accessory))?;
                            let p = c.active.as_deref().filter(|p| p.starts_with("a2dp-sink"))?;
                            Some((c.name.clone(), p.to_string()))
                        });
                        after_setup.push(Effect::RestartOutput {
                            id: r.id,
                            name: r.name,
                            accessory,
                            card,
                        });
                    }
                }
                Work::Start(s) => after_setup.push(Effect::StartOutput { id: s.id, name: s.name }),
                Work::SetDefault(_) | Work::Move(_) => {
                    if !self.output.wants_output() && self.selected.transport_active {
                        self.session
                            .release_output_until
                            .get_or_insert(now.mono.saturating_add(RELEASE_OUTPUT_MS));
                    }
                    after_setup.push(match work {
                        Work::SetDefault(name) => Effect::SetDefaultSink { name },
                        Work::Move(moves) => Effect::MoveStreams(moves),
                        _ => unreachable!(),
                    });
                }
            }
        }
        if !self.output.wants_output() {
            self.session.retire_player_work();
            let players = self.session.take_connect_pause();
            if !players.is_empty() {
                self.session.no_pause_until = Some(now.mono.saturating_add(PAUSE_RETRY_MS));
                self.resume_now(players, now.mono, &mut after_setup);
            }
        } else if !self.session.claim_settle.yield_pending() && !self.output.recovering() {
            // The player may be what starts the transport. Wait for routing, not running audio.
            if granted && streams_ready {
                let players = self.session.take_connect_pause();
                self.queue_resume(players);
            }
            let players = std::mem::take(&mut self.session.resume_players);
            self.resume_now(players, now.mono, &mut after_setup);
        }
        self.resume_now(off_ear_resume, now.mono, &mut after_setup);
        *effects = [quiet, before_link, setup, after_setup].concat();
    }
}
