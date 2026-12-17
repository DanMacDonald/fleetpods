use super::*;
use crate::audio::route::{self, Health, SinkState, Work, TAKEOVER_HOLD_MS};
use crate::fleet::route::{Intent, Start};
use crate::pods::lifecycle::{Action as LifecycleAction, Facts, Intent as LifecycleIntent};
use crate::pods::link::{Advance, Claim, InterruptReason, CASE_WAKE_GRACE_MS, RETRY_LIMIT};
use crate::pods::reports::BLE_LINK_TTL_MS;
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
const TRANSPORT_WAIT_MS: u64 = 2_000;
const RECOVERY_POLICY: Policy = Policy {
    delay: Delay::Fixed(0),
    limit: Limit::Attempts(3),
    request_timeout_ms: None,
    confirmation_timeout_ms: Some(2_500),
};
#[derive(Clone, Copy, PartialEq, Eq)]
enum ConnectionHold {
    Pairing,
    Stowed,
    Superseded,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Release {
    Handoff,
    Speakers,
    Preference,
    AwaitAvailability,
}
pub(crate) struct OutputRecovery {
    task: Task,
    requests: Requests,
    resume_on_grant: bool,
    rearm_after_loss: bool,
    pub(crate) repair_requested: bool,
    pub(crate) rebuild_pause_until: Option<MonoMs>,
    pub(crate) resets: u64,
    pub(crate) last_ok: Option<bool>,
}
impl Default for OutputRecovery {
    fn default() -> Self {
        Self {
            task: Task::new(RECOVERY_POLICY),
            requests: Requests::default(),
            resume_on_grant: false,
            rearm_after_loss: false,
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
        (self.repair_requested, self.rebuild_pause_until) = (false, None);
    }
    pub(crate) fn finish_start(&mut self, serial: u64, ok: bool, now: MonoMs) -> bool {
        ret!(!ok, !matches!(self.task.state(), TaskState::Confirming { .. }));
        if let TaskState::Running { id, .. } = self.task.state() {
            if id.serial == serial {
                self.task.reply(id, true, now);
                self.last_ok = Some(true);
            }
        }
        false
    }
    fn retry_due(&mut self, granted: bool, streaming: bool, playing: bool, now: MonoMs) -> bool {
        let s = self.task.state();
        let chk = matches!(s, TaskState::Confirming { until, .. } if now >= until);
        if !granted || (chk && !streaming && !playing) {
            self.cancel();
        } else if (chk || matches!(s, TaskState::Backoff { .. })) && streaming {
            self.task.observed_success();
        } else {
            self.task.tick(now);
        }
        matches!(self.task.state(), TaskState::Backoff { .. }) && playing
    }
    fn begin(
        &mut self,
        requested: bool,
        gen: Generation,
        now: MonoMs,
        direct: bool,
        admit: impl FnOnce(u64) -> bool,
    ) -> bool {
        let s = self.task.state();
        ret!(direct && matches!(s, TaskState::Running { .. } | TaskState::Confirming { .. }), true);
        if (direct || requested) && matches!(s, TaskState::Succeeded { .. } | TaskState::Exhausted)
        {
            self.cancel();
        }
        let Some(id) = self.task.try_launch(&mut self.requests, gen, now, |id| admit(id.serial))
        else {
            return false;
        };
        if direct {
            self.task.reply(id, true, now);
        } else {
            (self.repair_requested, self.last_ok) = (false, None);
            self.resets += 1;
        }
        true
    }
}
#[derive(Default)]
pub(crate) enum PendingJoin {
    #[default]
    None,
    Background,
    DeferredClaim(MonoMs),
    RejoinWaiting(MonoMs, Vec<String>),
    RejoinOpened(MonoMs, Vec<String>),
    AppleReconnect(MonoMs, Option<MonoMs>),
}
impl PendingJoin {
    pub(super) fn is_background(&self) -> bool {
        matches!(self, Self::Background)
    }
    pub(super) fn clear_background(&mut self) {
        if self.is_background() {
            *self = Self::None;
        }
    }
    fn clear_deferred(&mut self) {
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
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum SpeakerReturn {
    #[default]
    None,
    Manual,
    OffEar,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IdlePlayReason {
    Unworn,
    RemoteOwned,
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
        ret!(matches!(*self, Self::Active(p) | Self::Idle(p) if at < p), false);
        *self = if idle { Self::Idle(at) } else { Self::Active(at) };
        true
    }
    fn is_idle_by(self, at: MonoMs) -> bool {
        matches!(self, Self::Idle(since) if since <= at)
    }
}
#[derive(Default)]
pub(crate) struct Session {
    pub(crate) intent: Intent,
    pub(crate) pending_join: PendingJoin,
    rejoined_at: Option<MonoMs>,
    pub(super) speaker_return: SpeakerReturn,
    claim_settle: Option<(MonoMs, bool, bool)>,
    pub(super) handoff: HandoffGuard,
    last_input_at: Option<MonoMs>,
    link_ready_at: Option<MonoMs>,
    pub(crate) output_recovery: OutputRecovery,
    connect_pause: Option<(Vec<String>, MonoMs)>,
    no_pause_until: Option<MonoMs>,
    resume_players: Vec<String>,
    transport_wait_until: Option<MonoMs>,
    pub(crate) resumed_players: Vec<(String, MonoMs)>,
    release_output_until: Option<MonoMs>,
    pub(super) desk: DeskState,
    pub(crate) idle_play: Option<(String, MonoMs, IdlePlayReason)>,
}
impl Session {
    pub(crate) fn desk_idle_for(&self, now: MonoMs, ms: u64) -> bool {
        matches!(self.desk, DeskState::Idle(s) if now.saturating_since(s) >= ms)
    }
    pub(crate) fn want_seat(&self) -> bool {
        self.intent == Intent::Claim
    }
    pub(crate) fn take_connect_pause(&mut self) -> Vec<String> {
        self.connect_pause.take().map_or_else(Vec::new, |(p, _)| p)
    }
    pub(crate) fn retire_player_work(&mut self) {
        self.resume_players.clear();
        self.transport_wait_until = None;
        self.output_recovery.cancel();
    }
    pub(crate) fn claim_settle_active(&self, now: MonoMs) -> bool {
        self.claim_settle.is_some_and(|(u, _, _)| now < u)
    }
    fn extend_claim_settle(&mut self, until: MonoMs) {
        match &mut self.claim_settle {
            None => self.claim_settle = Some((until, false, false)),
            Some((prev, _, _)) => *prev = (*prev).max(until),
        }
    }
    fn clear_playback_guards(&mut self, keep_yield: bool) {
        (self.claim_settle, self.idle_play, self.transport_wait_until) = (None, None, None);
        self.resumed_players.clear();
        if !keep_yield || !matches!(self.handoff, HandoffGuard::Yielded { .. }) {
            self.handoff = HandoffGuard::None;
        }
    }
    pub(super) fn reset_accessory(&mut self) {
        let (last_input_at, desk, connect_pause) =
            (self.last_input_at, self.desk, self.connect_pause.take());
        *self = Self { last_input_at, desk, connect_pause, ..Self::default() };
    }
}
pub(super) fn recent_input(observed_at: UnixMs, now: Clock) -> Option<MonoMs> {
    let age = now.unix.0.checked_sub(observed_at.0)?;
    (age <= INPUT_INTENT_MS && age <= now.mono.0).then(|| MonoMs(now.mono.0 - age))
}
impl Daemon {
    fn resume_now(&mut self, players: Vec<String>, now: MonoMs, effects: &mut Vec<Effect>) {
        ret!(players.is_empty());
        for p in &players {
            if let Some((_, at)) = self.session.resumed_players.iter_mut().find(|(n, _)| n == p) {
                *at = now;
            } else {
                self.session.resumed_players.push((p.clone(), now));
            }
        }
        effects.push(Effect::ResumePlayers(players));
    }
    fn start_route(&mut self, peer: Address) -> bool {
        self.connection.prepare();
        matches!(self.routing.start(peer), Start::Sent { .. } | Start::Duplicate)
    }
    fn clear_claim_holds(&mut self) {
        if matches!(self.session.pending_join, PendingJoin::AppleReconnect(..)) {
            self.session.pending_join = PendingJoin::None;
        }
        self.connection.cancel_apple_reconnect();
        self.hold.clear_displacement();
    }
    pub(crate) fn advance_session(&mut self, now: Clock, tick: bool) -> Vec<Effect> {
        let m = now.mono;
        if tick {
            self.tick_session(now);
        }
        if self.connection.stage() == Stage::Failed {
            self.session.pending_join.clear_background();
            if matches!(self.routing.phase, Phase::Connecting | Phase::WaitingCompletion) {
                self.abort_routing();
            }
        }
        match &self.session.pending_join {
            PendingJoin::RejoinOpened(at, _) if m >= *at => {
                self.session.pending_join = PendingJoin::None;
            }
            PendingJoin::RejoinWaiting(at, _) if m >= *at => {
                let blocked = self.output.wants_output()
                    || self.routing_busy()
                    || self.radio_quiet()
                    || self.disconnected()
                    || !self.preferred_connection_allowed()
                    || self.outside_device_playing(now)
                    || self.hold.is_displaced()
                    || self.accessory.playback_blocked();
                let prev = std::mem::take(&mut self.session.pending_join);
                if !blocked {
                    if let PendingJoin::RejoinWaiting(_, ps) = prev {
                        self.session.pending_join =
                            PendingJoin::RejoinOpened(m + REJOIN_WINDOW_MS, ps);
                    }
                    if self.ready() {
                        self.claim_rejoin(now);
                    } else if !self.connection.stage().is_opening() {
                        self.hold.clear_slot_loss();
                        self.session.intent = Intent::Claim;
                        self.open_connection(m);
                    }
                }
            }
            _ => {}
        }
        let avail = self.accessory_available(m);
        self.activity_preference.observe_availability(avail, m);
        let pref_ok = self.preferred_connection_allowed();
        if !self.ready() && !pref_ok && !self.connection.apple_reconnect() {
            self.cancel_connection_attempt(ConnectionHold::Superseded);
            self.session.pending_join.clear_deferred();
            if self.output.wants_output() {
                self.release_playback(Release::Preference, now);
            }
        } else if avail
            && pref_ok
            && self.config.accessory.is_some()
            && !self.disconnected()
            && !self.radio_quiet()
            && !self.membership.is_unavailable()
            && matches!(self.connection.stage(), Stage::Idle | Stage::Interrupted)
            && !self.routing_busy()
            && !self.outside_device_playing(now)
            && !self.hold.passive_blocked(m)
            && self.connection_hold(m).is_none()
        {
            if let (Some(rec), Some(local)) = (self.preferred_connector(), self.local_address) {
                if self.activity_preference.take_wake(rec, local, m) {
                    self.connection.prepare();
                    self.session.pending_join = PendingJoin::Background;
                    self.begin_direct_open(now);
                }
            }
        }
        if let Some((_, pending, _)) = self.session.claim_settle.take_if(|(u, _, _)| m >= *u) {
            if pending && !self.owns_airpods() {
                self.yield_to_remote_report(now);
            }
        }
        self.introduce_peers();
        self.claim_idle_on_activity(now);
        let ear = self.audio.ears_tick(
            self.config.prefs.ear,
            self.output.routed,
            self.seat.stepped_aside(),
            m,
        );
        self.apply_ear_action(ear);
        self.follow_insertion(now);
        let mut off_ear_resume = Vec::new();
        if self.off_ear_settled(m)
            && self.accessory.playback_blocked()
            && self.output.wants_output()
        {
            self.session.speaker_return = SpeakerReturn::OffEar;
            self.release_playback(Release::Speakers, now);
            off_ear_resume = self.audio.release_ear_pause();
        }
        self.route_owned_playback(false, now);
        if let Some((player, at, reason)) = self.session.idle_play.take_if(|(_, at, r)| {
            let g = if *r == IdlePlayReason::Unworn {
                UNWORN_PLAY_GRACE_MS
            } else {
                IDLE_REMOTE_PLAY_GRACE_MS
            };
            m.saturating_since(*at) >= g
        }) {
            let remote = reason == IdlePlayReason::RemoteOwned;
            let blocked = if remote {
                self.ready() && self.accessory.ownership.as_fresh() == Some(&false)
            } else {
                self.accessory.wearing() == Some(false)
            };
            if self.audio.player_playing(&player) {
                if self.session.desk.is_idle_by(at) && blocked {
                    if remote {
                        eprintln!("fleetpodsd: paused idle non-owner playback ({player})");
                        self.audio.update_player(&player, Some(false));
                    } else {
                        eprintln!("fleetpodsd: paused unworn idle playback ({player})");
                    }
                    self.effects.pause_players.push(player);
                } else if remote {
                    eprintln!("fleetpodsd: local wake promoted idle playback ({player})");
                    self.claim_playback(now);
                }
            }
        }
        let mut effects = self.collect_background_effects(now);
        let peer_playing = self.remote_is_playing(now)
            || self.peer_playback.keys().any(|&p| {
                self.is_fleet_peer(p) && self.remote_playback(p, now).is_some_and(|(o, _)| o)
            });
        match &mut self.session.handoff {
            HandoffGuard::None => {}
            HandoffGuard::Yielded { resume_at, .. } => {
                if self.accessory.ownership.as_fresh() == Some(&false) {
                    *resume_at = None;
                } else if resume_at.is_some_and(|u| m >= u) {
                    if let HandoffGuard::Yielded { paused, .. } =
                        std::mem::take(&mut self.session.handoff)
                    {
                        self.resume_now(paused, m, &mut effects);
                    }
                }
            }
            HandoffGuard::StemPause { player, phase } => match *phase {
                StemPhase::Reassert { until, .. } | StemPhase::Armed { until } if m >= until => {
                    self.session.handoff = HandoffGuard::None;
                }
                StemPhase::Reassert { at, until } if m >= at => {
                    *phase = StemPhase::Armed { until };
                    let p = player.clone();
                    if self.ready()
                        && !self.seat.stepped_aside()
                        && self.session.speaker_return == SpeakerReturn::None
                        && self.owns_airpods()
                        && !self.audio.local_playing
                        && !self.audio.player_playing(&p)
                        && !peer_playing
                    {
                        eprintln!("fleetpodsd: stem pause reasserting ownership");
                        self.emit_ownership_claim();
                    }
                }
                StemPhase::Resume { at } if m >= at => {
                    if let HandoffGuard::StemPause { player, .. } =
                        std::mem::take(&mut self.session.handoff)
                    {
                        if self.owns_airpods()
                            && !self.audio.local_playing
                            && !self.audio.player_playing(&player)
                            && !peer_playing
                        {
                            eprintln!("fleetpodsd: stem pause resuming paused player ({player})");
                            self.resume_now(vec![player], m, &mut effects);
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
        let m = now.mono;
        if let Some(gen) =
            self.roster_probe.tick_expired(self.connection.generation, self.ready(), m)
        {
            let busy = self.routing.phase.busy();
            self.note_socket(false, gen, m);
            if !busy {
                self.step_back(now);
            }
            self.effects.drop_link = true;
        }
        if self.config.accessory.is_none() && self.nearby_pods.refresh(m) {
            self.refresh_nearby_accessory(m);
        }
        self.accessory.expire(m, self.ready());
        self.tracked.values_mut().for_each(|r| r.expire(m, false));
        self.discovery.expire(now.unix);
        self.enrollment.on_tick(m);
        if let PendingJoin::DeferredClaim(at) = self.session.pending_join {
            if m.saturating_since(at) > 30_000 || !self.audio.local_playing {
                self.session.pending_join = PendingJoin::None;
            } else if !self.accessory.playback_blocked()
                && self.preferred_connection_allowed()
                && self.accessory.playback_available(m)
            {
                self.session.pending_join = PendingJoin::None;
                self.claim_playback(now);
                let recent = self
                    .session
                    .link_ready_at
                    .is_some_and(|r| m.saturating_since(r) < SETUP_CLAIM_SETTLE_MS);
                if self.output.wants_output() && recent {
                    self.session.extend_claim_settle(m + SETUP_CLAIM_SETTLE_MS);
                }
            }
        }
        if let Some(p) = &self.route_air.pending_admission {
            let fail = (p.prereq == AdmissionPrereq::PriorityAck && !self.ready())
                .then_some(Answer::Unavailable)
                .or_else(|| (m >= p.until).then_some(Answer::TimedOut));
            if let Some(reason) = fail {
                self.finish_admission(reason, now);
            }
        }
        self.route_air
            .observed_handover
            .take_if(|h| self.config.accessory.is_none() || m >= h.until);
        if self.enforce_connection_admission(m) && !self.radio_quiet() {
            let resume = self.preferred_connection_allowed()
                && self.connection.bluez == Some(true)
                && self
                    .connection
                    .interrupt_reason()
                    .is_some_and(InterruptReason::is_service_outage);
            self.connection.on_tick(m, self.connection_intended() || resume);
        }
        self.session
            .resumed_players
            .retain(|(_, at)| m.saturating_since(*at) <= RESUMED_ECHO_TTL_MS);
        if matches!(
            self.session.handoff,
            HandoffGuard::Yielded { at, ref paused, resume_at: None }
                if paused.is_empty() && m.saturating_since(at) > REBOUND_WINDOW_MS
        ) {
            self.session.handoff = HandoffGuard::None;
        }
        self.selected.priority_until.take_if(|at| m >= *at);
        let mic_stalled = self.microphone.capturing()
            && self
                .microphone
                .last_packet
                .or(self.microphone.started_at)
                .is_some_and(|at| m.saturating_since(at) >= mic::STALL_MS);
        if mic_stalled {
            match self.microphone.stalled() {
                mic::Phase::Capturing => {
                    self.end_capture();
                    self.begin_capture(m);
                }
                mic::Phase::NeedsReopen => self.end_capture(),
                _ => {}
            }
        }
        let empty = self.reconnect_peers().is_empty();
        match self.connection.advance_reconnect(m, !self.audio.local_playing, empty) {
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
                self.session.pending_join = PendingJoin::AppleReconnect(m, None);
                self.hold.mark_displaced(Displacement::BlockInputForever);
            }
            Advance::Fail(reason) => {
                self.session.pending_join.clear_background();
                self.seat.note_failure(reason, now);
                if self.background_connection_allowed(now)
                    && !self.accessory.playback_blocked()
                    && self.enforce_connection_admission(m)
                    && matches!(self.connection.reopen_background(m), Claim::Started(_))
                {
                    self.session.pending_join = PendingJoin::Background;
                }
            }
        }
        if let PendingJoin::AppleReconnect(dropped_at, seen) = self.session.pending_join {
            if self.ready()
                || self.accessory.stowed()
                || m.saturating_since(dropped_at) > APPLE_RECONNECT_WAIT_MS
            {
                self.session.pending_join = PendingJoin::None;
            } else if !(self.radio_quiet()
                || self.routing_busy()
                || self.pairing_elsewhere(m)
                || self.disconnected()
                || self.connection.bluez == Some(true)
                || !matches!(self.connection.stage(), Stage::Idle | Stage::Interrupted)
                || self.config.accessory.is_none())
            {
                let active = self.accessory.ble_streaming()
                    && self.accessory.ble.at().is_some_and(|at| {
                        at > dropped_at + APPLE_RECONNECT_DROP_GUARD_MS
                            && m.saturating_since(at) < BLE_LINK_TTL_MS
                    });
                let next_seen = active.then(|| seen.unwrap_or(m));
                if next_seen.is_some_and(|s| m.saturating_since(s) >= APPLE_RECONNECT_SETTLE_MS) {
                    self.session.pending_join = PendingJoin::Background;
                    self.begin_direct_open(now);
                } else {
                    self.session.pending_join = PendingJoin::AppleReconnect(dropped_at, next_seen);
                }
            }
        }
    }
    pub fn note_socket(&mut self, up: bool, generation: Generation, now: MonoMs) {
        ret!(generation != self.connection.generation);
        if !up {
            if self.ready() && !self.routing_busy() {
                self.hold.hold_slot(now + DISPLACEMENT_HOLD_MS);
            }
            if let Some(other) = self.pod_pair_other() {
                if self.is_fleet_peer(other) {
                    if self.accessory.ownership.known() == Some(&false) {
                        self.hold.wait_for_owner();
                    }
                } else if !self.hold.is_displaced()
                    && !self.seat.held()
                    && !self.routing.phase.busy()
                {
                    let playing = self.peer_playback.get(&other).is_some_and(|p| p.playing);
                    self.hold.mark_displaced(if playing {
                        Displacement::BlockInputUntil(now + OUTSIDE_PLAYING_HOLD_MS)
                    } else {
                        Displacement::PassiveOnly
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
    fn accessory_available(&self, now: MonoMs) -> bool {
        self.accessory.connection_available(now)
            || (self.connection.bluez == Some(true) && !self.accessory.stowed())
    }
    pub(super) fn activity(&mut self, observed_at: Option<UnixMs>, now: Clock) -> &'static str {
        let (reported, observed_at) = (observed_at.is_some(), observed_at.unwrap_or(now.unix));
        let Some(input) = recent_input(observed_at, now) else { return "ignored" };
        ret!(reported && self.session.last_input_at.is_some_and(|p| input <= p), "ignored");
        self.session.last_input_at = Some(input);
        if self.session.desk.observe(false, input) {
            self.promote_idle_remote_play(now);
        }
        ret!(
            reported
                && matches!(self.session.handoff, HandoffGuard::Yielded { at, .. } if input <= at),
            "ignored"
        );
        if self.ready()
            && (self.remote_is_playing(now)
                || matches!(self.resolved(now).holder, Holder::Remote { address: Some(p), playing: false } if self.peer_recently_played(p, now.mono)))
        {
            self.idle_claim.pending = None;
            return "ignored";
        }
        ret!(self.routing_busy(), "ignored");
        self.remember_activity(Clock { mono: input, unix: observed_at });
        ret!(
            self.config.accessory.is_none()
                || self.radio_quiet()
                || !self.enforce_connection_admission(now.mono)
                || self.connection.stage().is_attempting(),
            "ignored"
        );
        if self.ready() {
            self.idle_claim.pending = Some(input);
            return if self.claim_idle_on_activity(now) { "accepted" } else { "ignored" };
        }
        let target = self.activity_target(now);
        let seated = matches!(target, ActivityTarget::One(p) if self.fresh_active_roster(now).is_some_and(|r| r.peers.contains(&p)));
        ret!(
            (self.outside_device_playing(now) && !seated)
                || self.hold.outside_playing_blocks_input(now.mono)
                || self.hold.slot_held(now.mono)
                || (self.accessory.model == Model::AirPodsMax2
                    && !self.accessory.connection_available(now.mono))
                || self.accessory.head_worn() == Some(false),
            "ignored"
        );
        if matches!(target, ActivityTarget::One(_)) {
            self.hold.owner_landed();
        } else if self.hold.owner_blocked(now.mono) {
            return "ignored";
        }
        match target {
            ActivityTarget::One(peer) if self.start_route(peer) => {
                self.session.pending_join = PendingJoin::Background;
                "accepted"
            }
            ActivityTarget::None => {
                ret!(
                    self.accessory.lid.known() == Some(&LidState::Closed)
                        && !self.accessory.connection_available(now.mono),
                    "ignored"
                );
                self.connection.prepare();
                self.open_background_connection(now);
                "accepted"
            }
            _ => "ignored",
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
        let req = self.lifecycle.link_requested(self.connection.generation);
        if !self.disconnected() && self.connection.wait_for_request() {
            self.effects.drop_link |= req || hold == ConnectionHold::Stowed;
            if hold != ConnectionHold::Superseded {
                self.drop_reports();
            }
        }
        let cancel = if hold == ConnectionHold::Superseded {
            matches!(
                self.routing.phase,
                Phase::WaitingAdmission | Phase::Connecting | Phase::WaitingCompletion
            )
        } else {
            self.routing.phase.busy()
        };
        if cancel {
            self.abort_routing();
        }
    }
    pub(crate) fn enforce_connection_admission(&mut self, now: MonoMs) -> bool {
        let Some(hold) = self.connection_hold(now) else { return true };
        self.cancel_connection_attempt(hold);
        false
    }
    pub(crate) fn connection_intended(&self) -> bool {
        self.session.pending_join.is_background()
            || self.session.want_seat()
            || matches!(self.routing.phase, Phase::Connecting | Phase::WaitingCompletion)
    }
    fn route_owned_playback(&mut self, new_stream: bool, now: Clock) {
        ret!(self.session.speaker_return == SpeakerReturn::Manual);
        if new_stream && self.accessory.playback_blocked() {
            self.release_playback(Release::Speakers, now);
            return;
        }
        let on_pods = self.audio.local_playing
            && self.config.accessory.is_some_and(|a| {
                self.last_graph
                    .as_ref()
                    .and_then(Graph::default_output)
                    .is_some_and(|s| s.address == Some(a))
            });
        ret!(
            self.config.accessory.is_none()
                || self.output.wants_output()
                || !self.ready()
                || self.seat.stepped_aside()
                || self.accessory.playback_blocked()
                || (!new_stream
                    && !on_pods
                    && (!self.accessory.model.is_headset()
                        || !self.audio.local_playing
                        || self.accessory.wearing() != Some(true)))
        );
        let r = self.resolved(now);
        ret!(
            r.source != crate::audio::seat::Source::Direct
                || !matches!(r.holder, Holder::Local { .. })
        );
        if new_stream {
            self.remember_activity(now);
        }
        self.clear_claim_holds();
        self.claim_seat(now, false);
        if !self.audio.local_playing {
            self.session.intent = Intent::None;
        }
    }
    pub(crate) fn attach_available(&mut self, generation: Generation, now: MonoMs) {
        if !self.preferred_connection_allowed() {
            self.effects.drop_link |= generation == self.connection.generation
                && self.connection.bluez == Some(true)
                && !self.ready();
            return;
        }
        ret!(
            self.hold.passive_blocked(now)
                || generation != self.connection.generation
                || self.connection.stage() != Stage::Idle
                || self.connection.bluez != Some(true)
                || self.routing.phase.busy()
                || self.radio_quiet()
                || !self.enforce_connection_admission(now)
                || self.accessory.head_worn() == Some(false)
        );
        self.session.pending_join = PendingJoin::Background;
        self.open_connection(now);
    }
    pub(super) fn open_connection(&mut self, now: MonoMs) {
        ret!(self.config.accessory.is_none() || !self.enforce_connection_admission(now));
        let not_before = self.selected.case_opened_at.map_or(now, |at| at + CASE_WAKE_GRACE_MS);
        self.connection.claim_with_budget(now, not_before, RETRY_LIMIT);
    }
    pub(super) fn connect(&mut self, now: Clock) -> &'static str {
        self.remember_activity(now);
        if self.pairing_elsewhere(now.mono) {
            self.cancel_connection_attempt(ConnectionHold::Pairing);
            return "error: AirPods are in pairing mode; finish pairing first";
        }
        ret!(self.connection.apple_reconnect(), "error: reconnect already in progress");
        if matches!(
            self.routing.phase,
            Phase::WaitingAdmission | Phase::Connecting | Phase::WaitingCompletion
        ) {
            self.session.speaker_return = SpeakerReturn::None;
            self.outbound.prioritize_route();
            self.session.intent = Intent::Claim;
            return "accepted";
        }
        ret!(self.routing.phase.busy(), "error: fleet routing in progress");
        ret!(self.config.accessory.is_none(), "error: no paired AirPods address");
        self.clear_claim_holds();
        self.session.speaker_return = SpeakerReturn::None;
        self.session.intent = Intent::Claim;
        let _ = self.acquire_audio_link(now);
        "accepted"
    }
    fn acquire_audio_link(&mut self, now: Clock) -> bool {
        if !self.ready() && self.connection.bluez != Some(true) && !self.routing.phase.busy() {
            if let Some(peer) = self.evictable_seated_peer(now) {
                ret!(self.start_route(peer), true);
            }
        }
        self.open_connection(now.mono);
        false
    }
    pub(crate) fn control_socket_changed(&mut self, up: bool, generation: Generation, now: Clock) {
        ret!(generation != self.connection.generation);
        let was_ready = self.ready();
        let released = !self.output.wants_output() && self.seat.stepped_aside();
        let evicted = !up
            && was_ready
            && self.output.wants_output()
            && self.audio.local_playing
            && !self.pod_peers().iter().any(|&p| self.is_fleet_peer(p))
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
        } else if was_ready && !released && !self.routing_busy() {
            self.step_back(now);
            if evicted {
                let ps = self.effects.pause_players.clone();
                self.session.rejoined_at = Some(now.mono);
                self.session.pending_join =
                    PendingJoin::RejoinWaiting(now.mono + REJOIN_DELAY_MS, ps);
            }
        }
    }
    pub(super) fn claim_seat(&mut self, now: Clock, user: bool) {
        if user {
            self.session.speaker_return = SpeakerReturn::None;
        } else if self.session.speaker_return == SpeakerReturn::Manual {
            return;
        }
        self.seat.claim(now, user);
        self.session.pending_join.clear_deferred();
        self.session.clear_playback_guards(false);
        self.session.retire_player_work();
        self.lifecycle.reset_audio();
        self.session.intent = Intent::Claim;
        self.output.claim();
        self.output.extend_takeover(now.mono);
        self.audio.clear_yield();
    }
    pub(crate) fn roster_intent(&self, now: Clock) -> bool {
        let active_play = self.audio.local_playing
            || self.session.connect_pause.is_some()
            || !self.session.resume_players.is_empty();
        let pending = (self.session.want_seat()
            && self.output.wants_output()
            && (!self.ready() || active_play))
            || matches!(self.session.pending_join, PendingJoin::DeferredClaim(at) if now.mono.saturating_since(at) <= INTENT_AIR_MS);
        pending && !self.owns_airpods() && !self.accessory.playback_blocked()
    }
    pub(crate) fn note_fleet_intent(&mut self, peer: Address, now: Clock) {
        ret!(
            matches!(self.session.handoff, HandoffGuard::Yielded { resume_at: Some(_), .. })
                || !self.owns_airpods()
                || !self.ready()
                || self.seat.user_intent_fresh(now.mono)
                || self.session.claim_settle_active(now.mono)
        );
        let label = self
            .membership
            .fleet()
            .and_then(|f| f.member(peer))
            .map_or("peer", |m| m.label.as_str());
        eprintln!("fleetpodsd: yielding to fleet playback intent from {label}");
        let players = self.audio.playing_players();
        self.step_back(now);
        if let HandoffGuard::Yielded { paused, resume_at, .. } = &mut self.session.handoff {
            (*paused, *resume_at) = (players, Some(now.mono + INTENT_HOLD_MS));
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
        self.session.output_recovery.resume_on_grant = false;
        self.session.release_output_until = Some(now.mono + RELEASE_OUTPUT_MS);
        self.session.intent = Intent::Release;
        let pause = how == Release::Handoff;
        if how != Release::AwaitAvailability {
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
        ret!(how == Release::AwaitAvailability);
        let stepped = how != Release::Speakers;
        self.seat.step_back(now, stepped);
        if !stepped {
            self.audio.recompute_local();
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
        ret!(self.routing.phase.busy(), "fleet_routing_busy");
        self.step_back(now);
        "ok"
    }
    pub(super) fn reconnect_peer(&mut self, now: Clock) -> &'static str {
        ret!(
            self.bluetooth_bonded == Some(false),
            "error: Bluetooth pairing was not saved. Pair the AirPods again before reconnecting."
        );
        ret!(self.routing.phase.busy(), "error: fleet routing in progress");
        match self.connection.begin_apple_reconnect(now.mono) {
            Ok(()) => {
                self.remember_activity(now);
                self.session.pending_join = PendingJoin::None;
                self.release_playback(Release::Handoff, now);
                "accepted"
            }
            Err(m) => m.trim_end(),
        }
    }
    pub(crate) fn claim_playback(&mut self, now: Clock) {
        ret!(self.session.speaker_return == SpeakerReturn::Manual);
        self.idle_claim.pending = None;
        if let Some(c) = self
            .tracked
            .iter()
            .find(|(a, r)| {
                self.membership.accessory_keys.contains_key(*a) && r.wearing() == Some(true)
            })
            .or_else(|| self.tracked.iter().find(|(_, r)| r.bluez_connected))
            .map(|(a, _)| *a)
        {
            self.try_promote(c, Promotion::Active, now);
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
            && self.fresh_active_roster(now).is_none()
            && (self.accessory.model == Model::Unknown
                || (!self.ready() && self.connection.bluez == Some(false)))
        {
            self.session.pending_join = PendingJoin::DeferredClaim(now.mono);
            self.release_playback(Release::AwaitAvailability, now);
            return;
        }
        self.session.pending_join.clear_deferred();
        ret!(self.config.accessory.is_none());
        self.acquire_claimed_audio(now, false);
        if !((self.ready() && self.owns_airpods())
            || self.session.no_pause_until.is_some_and(|u| now.mono < u))
        {
            let players = self.audio.playing_players();
            if !players.is_empty() {
                let (paused, _) = self
                    .session
                    .connect_pause
                    .get_or_insert_with(|| (Vec::new(), now.mono + TAKEOVER_HOLD_MS));
                for name in players {
                    if !paused.contains(&name) {
                        paused.push(name.clone());
                        self.effects.pause_players.push(name);
                    }
                }
            }
        }
    }
    fn acquire_claimed_audio(&mut self, now: Clock, user: bool) {
        let busy_unlinked = self.routing.phase.busy() && !self.ready();
        self.session.output_recovery.resume_on_grant = busy_unlinked
            || (self.ready()
                && (self.seat.yielded()
                    || self.accessory.ownership.as_fresh() == Some(&false)
                    || self.accessory.source.as_fresh().is_some_and(|s| !s.local)));
        self.clear_claim_holds();
        self.claim_seat(now, user);
        if busy_unlinked {
            self.outbound.prioritize_route();
        } else if self.acquire_audio_link(now) {
            self.session.output_recovery.resume_on_grant = true;
        }
        self.seat.note_ownership_at_claim(self.accessory.ownership.at());
        if self.ready() {
            self.request_playback_ownership(now);
        }
    }
    pub(super) fn drop_reports(&mut self) {
        (
            self.roster_probe,
            self.session.output_recovery.resume_on_grant,
            self.session.link_ready_at,
            self.selected.priority_until,
            self.idle_claim,
        ) = Default::default();
        self.session.clear_playback_guards(false);
        self.end_capture();
        self.microphone.set_control_ready(false);
        self.accessory.drop_control_reports();
        self.peer_playback.clear();
        self.selected.pod_peers.drop_reports();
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
        if let PendingJoin::RejoinOpened(_, players) =
            std::mem::take(&mut self.session.pending_join)
        {
            if !self.outside_device_playing(now) {
                self.hold.clear_displacement();
                self.claim_seat(now, false);
                self.queue_resume(players);
            }
        }
    }
    pub(crate) fn emit_ownership_claim(&mut self) {
        self.queue_control(setup::ownership(true));
    }
    fn request_playback_ownership(&mut self, now: Clock) -> bool {
        let playing = self.audio.local_playing
            || self.session.connect_pause.is_some()
            || !self.session.resume_players.is_empty();
        ret!(
            !self.seat.wants_local_confirm(
                self.output.wants_output(),
                playing,
                &self.accessory.ownership,
                now.mono,
            ),
            false
        );
        self.emit_ownership_claim();
        self.session.extend_claim_settle(now.mono + CLAIM_ANSWER_MS);
        true
    }
    pub(crate) fn control_ready(&mut self, generation: Generation, now: Clock) {
        ret!(!self.connection.mark_ready(generation));
        self.hold.clear();
        self.session.pending_join.clear_background();
        self.microphone.set_control_ready(true);
        self.session.link_ready_at = Some(now.mono);
        self.output.extend_takeover(now.mono);
        if matches!(self.session.pending_join, PendingJoin::RejoinOpened(_, _)) {
            self.claim_rejoin(now);
        }
        if self.output.wants_output() {
            self.seat.note_ownership_at_claim(self.accessory.ownership.at());
        }
        if self.request_playback_ownership(now) {
            self.session.extend_claim_settle(now.mono + SETUP_CLAIM_SETTLE_MS);
        }
        for bytes in std::mem::take(&mut self.selected.staged_controls) {
            self.effects.control_out.push((generation, bytes));
        }
    }
    pub(crate) fn observe_ownership(&mut self, local: bool, now: Clock) {
        let was_local = self.accessory.ownership.as_fresh() == Some(&true);
        if self.accessory.ownership.as_fresh() != Some(&local) {
            eprintln!("fleetpodsd: ownership -> {}", if local { "local" } else { "remote" });
        }
        self.accessory.note_ownership(local, now.mono);
        if local {
            if self.idle_claim.cooldown.is_some_and(|(_, req)| now.mono >= req) {
                self.idle_claim.cooldown = None;
                self.audio.clear_yield();
                self.seat.clear_yield();
            }
            if let Some((_, pending, _)) = &mut self.session.claim_settle {
                *pending = false;
            }
            if matches!(self.session.handoff, HandoffGuard::Yielded { .. }) {
                self.session.handoff = HandoffGuard::None;
            }
        } else {
            self.session.output_recovery.rearm_after_loss = true;
            if matches!(self.session.handoff, HandoffGuard::StemPause { .. }) {
                self.session.handoff = HandoffGuard::None;
            }
            if was_local
                && self.ready()
                && self.output.wants_output()
                && !self.remote_is_playing(now)
            {
                if let Some((until, _, reclaimed)) = &mut self.session.claim_settle {
                    if now.mono < *until && !*reclaimed {
                        *reclaimed = true;
                        self.emit_ownership_claim();
                    }
                }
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
            self.selected.introduced_peers.1.values_mut().for_each(|v| *v = None);
            if kind > 0 {
                let r = &mut self.session.output_recovery;
                (r.resume_on_grant, r.rearm_after_loss) = (false, false);
            }
        }
        if let Some(addr) = remote {
            self.accessory.remote_address = Evidence::fresh(addr, now.mono);
        }
        if !local && kind > 0 {
            if let Some(addr) = remote {
                self.note_peer_active_playback(addr, now.mono);
            }
            if matches!(self.session.handoff, HandoffGuard::StemPause { .. }) {
                self.session.handoff = HandoffGuard::None;
            }
            self.yield_to_remote_report(now);
        }
    }
    fn yield_to_remote_report(&mut self, now: Clock) {
        ret!(self.seat.user_intent_fresh(now.mono));
        if let Some((until, pending, _)) = &mut self.session.claim_settle {
            if now.mono < *until {
                *pending = true;
                return;
            }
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
        self.output_health.observe(&graph.sinks);
        for sink in &graph.sinks {
            if let Some(r) = sink.address.and_then(|a| self.tracked.get_mut(&a)) {
                r.bluez_connected = true;
            }
        }
        let acc = self.config.accessory;
        let def_tracked = graph
            .default_output()
            .and_then(|s| s.address)
            .filter(|a| Some(*a) != acc && self.tracked.contains_key(a));
        let is_pods =
            |g: &Graph| acc.is_some() && g.default_output().is_some_and(|s| s.address == acc);
        let sel_pods = is_pods(graph);
        let switched = graph.has_sink(&graph.default_sink)
            && self.last_graph.as_ref().is_some_and(|p| {
                p.default_sink != graph.default_sink && graph.has_sink(&p.default_sink)
            });
        let playing_def =
            graph.streams.iter().any(|s| s.sink == graph.default_sink && route::managed(s));
        let existed = self.last_graph.as_ref().is_some_and(|p| p.has_sink(&graph.default_sink));
        if let Some(addr) =
            def_tracked.filter(|_| switched || self.last_graph.is_none() || playing_def)
        {
            let reason = if switched && existed {
                Promotion::ExplicitSink
            } else {
                self.passive_promotion(addr, playing_def)
            };
            if self.try_promote(addr, reason, now)
                && (reason == Promotion::ExplicitSink || playing_def)
            {
                self.claim_promoted(now);
            }
        } else if switched {
            let own = self.output.asked_sink.take().is_some_and(|(a, at)| {
                a == graph.default_sink && now.mono.saturating_since(at) <= route::ASKED_SINK_TTL_MS
            });
            if sel_pods
                && !own
                && existed
                && !self.output.wants_output()
                && !(self.off_ear_settled(now.mono) && self.accessory.playback_blocked())
            {
                self.remember_activity(now);
                self.acquire_claimed_audio(now, true);
            } else if self.output.wants_output()
                && self.output.routed
                && !self.output.recovering()
                && !own
                && !sel_pods
                && self.last_graph.as_ref().is_some_and(is_pods)
            {
                self.session.speaker_return = SpeakerReturn::Manual;
                self.session.pending_join = PendingJoin::None;
                self.idle_claim.clear();
                self.release_playback(Release::Preference, now);
            }
        }
        let started = acc.is_some_and(|a| {
            route::playback_started(self.last_graph.as_ref(), graph, a, self.output.source_sink())
        });
        let has_sink = acc.is_some_and(|a| graph.has_accessory_sink(a));
        let had_sink = acc.is_some_and(|a| {
            self.last_graph.as_ref().is_some_and(|p| {
                p.sinks.iter().any(|s| s.address == Some(a) && s.state != SinkState::Unlinked)
            })
        });
        let sink_lost = had_sink
            && (!has_sink
                || acc.is_some_and(|a| {
                    Health::output(&graph.sinks, a).is_some_and(|o| o.state == SinkState::Unlinked)
                }));
        if sink_lost
            && self.ready()
            && self.owns_airpods()
            && self.output.wants_output()
            && !self.accessory.playback_blocked()
        {
            if self.audio.local_playing {
                self.session.output_recovery.rebuild_pause_until = Some(now.mono + 1_500);
            } else if matches!(
                self.session.handoff,
                HandoffGuard::StemPause { phase: StemPhase::Reassert { .. }, .. }
            ) {
                if let HandoffGuard::StemPause { player, .. } =
                    std::mem::take(&mut self.session.handoff)
                {
                    self.queue_resume(vec![player]);
                }
            }
        }
        if matches!(self.session.idle_play, Some((_, _, IdlePlayReason::RemoteOwned))) {
            self.output.quiet_streams(Some(graph), now.mono);
        }
        self.route_owned_playback(
            started && (has_sink || self.audio.local_playing || self.accessory.playback_blocked()),
            now,
        );
        self.last_graph = Some(graph.clone());
    }
    pub(crate) fn output_recovery_failed(&mut self, failure: &'static str, now: Clock) {
        self.session.retire_player_work();
        self.session.resumed_players.clear();
        self.session.output_recovery.resume_on_grant = false;
        let s = self.connection.stage();
        if failure == "audio takeover timed out"
            && self.audio.local_playing
            && (s.is_attempting() || s == Stage::Idle)
        {
            self.session.pending_join = PendingJoin::DeferredClaim(now.mono);
            self.seat.note_failure(failure, now);
        } else {
            self.session.pending_join.clear_deferred();
        }
    }
    pub(crate) fn player_changed(&mut self, service: String, playing: Option<bool>, now: Clock) {
        let m = now.mono;
        let was_playing = self.audio.player_playing(&service);
        if let Some((players, until)) = &mut self.session.connect_pause {
            if let Some(i) = players.iter().position(|p| p == &service) {
                if playing == Some(false) && was_playing {
                    if self.audio.update_player(&service, playing) {
                        self.seat.clear_step_aside();
                    }
                    return;
                }
                players.swap_remove(i);
                if playing == Some(true) {
                    self.session.no_pause_until = Some(*until);
                }
                if players.is_empty() {
                    self.session.connect_pause = None;
                }
            }
        }
        let in_rebuild = self.session.output_recovery.rebuild_pause_until.is_some_and(|u| m < u);
        let transient_pause = playing == Some(false)
            && was_playing
            && self.output.wants_output()
            && (self.output.recovering() || in_rebuild);
        if transient_pause {
            self.queue_resume(vec![service.clone()]);
        }
        self.session
            .resumed_players
            .retain(|(_, at)| m.saturating_since(*at) <= RESUMED_ECHO_TTL_MS);
        let resumed = playing == Some(true)
            && self
                .session
                .resumed_players
                .iter()
                .position(|(n, _)| n == &service)
                .map(|i| self.session.resumed_players.remove(i))
                .is_some();
        let fresh = self.audio.update_player(&service, playing);
        if fresh {
            self.seat.clear_step_aside();
        }
        if fresh && !resumed {
            ret!(self.replay_after_yield(&service, now));
            let desk_idle = self.session.desk.is_idle_by(m);
            if self.ready()
                && desk_idle
                && self.accessory.wearing() != Some(false)
                && self.accessory.ownership.as_fresh() == Some(&false)
            {
                self.output.quiet_streams(self.last_graph.as_ref(), m);
                self.session.idle_play = Some((service, m, IdlePlayReason::RemoteOwned));
                return;
            }
            self.claim_playback(now);
            if self.ready() && self.accessory.wearing() == Some(false) && desk_idle {
                self.session.idle_play = Some((service.clone(), m, IdlePlayReason::Unworn));
            }
        }
        match playing {
            Some(false) => {
                self.session.idle_play.take_if(|(p, _, _)| p == &service);
                if was_playing {
                    if !self.audio.any_mpris_playing() && !self.audio.audible_streams.is_empty() {
                        self.audio.clear_audible_streams(false);
                        self.effects.queued.push(Effect::RecheckAudio);
                    }
                    if !transient_pause
                        && !self.audio.local_playing
                        && self.ready()
                        && !self.seat.stepped_aside()
                        && self.session.speaker_return == SpeakerReturn::None
                        && self.owns_airpods()
                    {
                        self.session.handoff = HandoffGuard::StemPause {
                            player: service,
                            phase: StemPhase::Reassert {
                                at: m + STEM_REASSERT_DELAY_MS,
                                until: m + PAUSE_OWNERSHIP_HOLD_MS,
                            },
                        };
                    }
                }
            }
            Some(true) if matches!(&self.session.handoff, HandoffGuard::StemPause { player, .. } if player == &service) =>
            {
                self.session.handoff = HandoffGuard::None;
            }
            _ => {}
        }
    }
    pub(crate) fn remote_is_playing(&self, now: Clock) -> bool {
        match self.resolved(now).holder {
            Holder::Remote { address: None, playing } => {
                playing
                    || self
                        .peer_playback
                        .keys()
                        .any(|&p| self.remote_playback(p, now).is_some_and(|(o, _)| o))
            }
            Holder::Remote { playing, .. } => playing,
            _ => false,
        }
    }
    pub(crate) fn promote_idle_remote_play(&mut self, now: Clock) {
        if let Some((p, _, _)) =
            self.session.idle_play.take_if(|(_, _, r)| *r == IdlePlayReason::RemoteOwned)
        {
            if self.audio.player_playing(&p) {
                eprintln!("fleetpodsd: local input promoted idle playback ({p})");
                self.claim_playback(now);
            }
        }
    }
    fn replay_after_yield(&mut self, service: &str, now: Clock) -> bool {
        let HandoffGuard::Yielded { at, ref paused, .. } = self.session.handoff else {
            return false;
        };
        let input = (!self.session.desk.is_idle_by(now.mono))
            .then_some(self.session.last_input_at)
            .flatten()
            .filter(|i| *i > at && now.mono.saturating_since(*i) <= INPUT_INTENT_MS);
        if paused.iter().any(|n| n == service) && !self.owns_airpods() && input.is_none() {
            eprintln!("fleetpodsd: re-paused yielded player ({service})");
            self.output.quiet_streams(self.last_graph.as_ref(), now.mono);
            self.effects.pause_players.push(service.into());
            return true;
        }
        if now.mono.saturating_since(at) > REBOUND_WINDOW_MS {
            self.session.handoff = HandoffGuard::None;
            return false;
        }
        ret!(!self.remote_is_playing(now), false);
        if input.is_some() {
            (self.session.handoff, self.session.last_input_at) = (HandoffGuard::None, None);
            return false;
        }
        self.effects.pause_players.push(service.into());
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
        ret!(
            !self.can_repair_output(),
            "error: this machine must own the ready AirPods output, with no handoff or reset in progress"
        );
        ret!(
            self.config.accessory.and_then(|a| Health::output(self.graph_sinks(), a)).is_none(),
            "error: no AirPods audio output"
        );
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
        let (acc, m) = (self.config.accessory, now.mono);
        if self.session.connect_pause.as_ref().is_some_and(|(_, u)| m >= *u) {
            self.release_playback(Release::Speakers, now);
            if !self.session.pending_join.is_background()
                && self.routing.phase == Phase::WaitingAdmission
            {
                self.abort_routing();
            }
        }
        let paused = std::mem::take(&mut self.effects.pause_players);
        if !paused.is_empty() {
            self.session.resume_players.clear();
            effects.push(Effect::PausePlayers(paused));
        }
        if let Some(until) = self.session.release_output_until {
            if self.output.wants_output() || !self.transport_active() || m >= until {
                self.session.release_output_until = None;
            } else if let Some(idle) = self
                .graph_sinks()
                .iter()
                .find(|o| o.address.is_some() && o.address == acc && o.state != SinkState::Running)
            {
                effects.push(Effect::SuspendOutput { name: idle.name.clone() });
                self.session.release_output_until = None;
            }
        }
        effects.extend(
            std::mem::take(&mut self.effects.drop_link)
                .then_some(acc)
                .flatten()
                .map(|accessory| Effect::Disconnect { accessory }),
        );
        effects.extend(self.pace_microphone(m));
        let has_output =
            acc.is_some_and(|a| self.graph_sinks().iter().any(|s| s.address == Some(a)));
        let running =
            self.transport_active() && acc.is_some_and(|a| Health::running(self.graph_sinks(), a));
        let granted = self.output.wants_output() && self.ready() && self.owns_airpods();
        let retry =
            self.session.output_recovery.retry_due(granted, running, self.audio.local_playing, m);
        if granted
            && self.output.routed
            && (running || self.audio.local_playing)
            && self.session.connect_pause.is_none()
            && self.session.resume_players.is_empty()
        {
            self.session.claim_settle = None;
        }
        if !self.output.wants_output() || (granted && running) {
            let r = &mut self.session.output_recovery;
            (r.resume_on_grant, r.rearm_after_loss) = (false, false);
        }
        if !self.output.wants_output() || self.transport_active() {
            self.session.transport_wait_until = None;
        }
        let wd_ready = matches!(
            self.session.output_recovery.task.state(),
            TaskState::Idle | TaskState::Succeeded { .. }
        );
        let wd = self.output_health.check(
            acc,
            self.last_graph.as_ref(),
            self.can_repair_output() && self.audio.local_playing && wd_ready,
            m,
        );
        let waiting_resume =
            self.session.connect_pause.is_some() || !self.session.resume_players.is_empty();
        let wake_transport = granted
            && has_output
            && waiting_resume
            && !self.transport_active()
            && self.session.transport_wait_until.is_none()
            && wd_ready;
        let rec = &self.session.output_recovery;
        let repair = rec.repair_requested || wd;
        let requested = rec.resume_on_grant || rec.rearm_after_loss || repair || wake_transport;
        if granted && has_output && (requested || retry) {
            let failed = acc.is_some_and(|a| self.output_health.failed(self.graph_sinks(), a));
            let direct = requested && !retry && !failed && !repair;
            let gen = self.connection.generation;
            if self.session.output_recovery.begin(requested, gen, m, direct, |id| {
                acc.zip(self.last_graph.as_ref())
                    .is_some_and(|(a, g)| self.output.begin_output(id, direct, a, g, m))
            }) {
                let r = &mut self.session.output_recovery;
                (r.resume_on_grant, r.rearm_after_loss) = (false, false);
                if !direct {
                    self.output_health.started(m);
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
                        || self.seat.stepped_aside()
                        || !self.audio.local_playing
                        || self.accessory.playback_blocked())
                {
                    self.output.return_to_speakers();
                }
                let wait = self.output.wants_output()
                    && (self.session.output_recovery.resume_on_grant
                        || (!self.ready() && self.routing.phase.busy()));
                let out = self.output.on_graph(acc, &graph, wait, m);
                if let Some(failure) = out.failure {
                    self.output_recovery_failed(failure, now);
                }
                streams_ready = out.streams_ready;
            }
        }
        let (mut after, before): (Vec<_>, Vec<_>) =
            std::mem::take(effects).into_iter().partition(|e| matches!(e, Effect::FollowLink));
        let pref = self.preferred_connection_allowed();
        let facts = Facts {
            accessory: acc,
            generation: self.connection.generation,
            control: self.connection.stage(),
            bluetooth: self.connection.bluez,
            may_open: pref && !self.pairing_elsewhere(m) && self.connection.may_open(m),
            intent: if self.output.wants_output() {
                LifecycleIntent::TakeAudio
            } else {
                LifecycleIntent::JoinInBackground
            },
            early_audio_allowed: pref,
            graph: self.last_graph.as_ref(),
            routed: self.output.routed,
            recovering: self.output.recovering(),
            output_running: acc.is_some_and(|a| Health::running(self.graph_sinks(), a)),
            transport_active: self.transport_active(),
            awaiting_transport: waiting_resume || self.session.transport_wait_until.is_some(),
        };
        let acts = self.lifecycle.advance(&facts, m);
        let setup: Vec<_> = acc
            .into_iter()
            .flat_map(|accessory| {
                acts.iter().cloned().map(move |a| match a {
                    LifecycleAction::OpenLink(generation) => Effect::OpenLink { generation },
                    LifecycleAction::ConnectAudio(id) => Effect::ConnectTransport { accessory, id },
                    LifecycleAction::CompleteProfiles(id) => {
                        Effect::ConnectHandsfree { accessory, id }
                    }
                    LifecycleAction::SelectCodec { id, card, profile } => {
                        Effect::SelectProfile { id, card, profile }
                    }
                })
            })
            .collect();
        let ctrl = std::mem::take(&mut self.effects.control_out);
        if let Some(accessory) = acc {
            after.extend(ctrl.into_iter().map(|(generation, bytes)| Effect::WriteControl {
                accessory,
                generation,
                bytes,
            }));
        }
        let mut quiet = Vec::new();
        for work in self.output.take_work(m, self.audio.local_playing) {
            match work {
                Work::Quiet(s) => quiet.push(Effect::MuteStreams(s)),
                Work::Restore(s) => after.push(Effect::Restore(s)),
                Work::Restart(r) => {
                    if let Some(accessory) = acc {
                        let card = self.last_graph.as_ref().and_then(|g| {
                            let c = g.card_for(accessory)?;
                            let p = c.active.as_deref().filter(|p| p.starts_with("a2dp-sink"))?;
                            Some((c.name.clone(), p.to_string()))
                        });
                        after.push(Effect::RestartOutput {
                            id: r.id,
                            name: r.name,
                            accessory,
                            card,
                        });
                    }
                }
                Work::Start(s) => after.push(Effect::StartOutput { id: s.id, name: s.name }),
                Work::SetDefault(_) | Work::Move(_) => {
                    if !self.output.wants_output() && self.transport_active() {
                        self.session.release_output_until.get_or_insert(m + RELEASE_OUTPUT_MS);
                    }
                    after.push(match work {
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
                self.session.no_pause_until = Some(m + PAUSE_RETRY_MS);
                self.resume_now(players, m, &mut after);
            }
        } else if !self.session.claim_settle.is_some_and(|(_, p, _)| p) && !self.output.recovering()
        {
            if granted && streams_ready {
                let players = self.session.take_connect_pause();
                self.queue_resume(players);
            }
            let failed = acc.is_some_and(|a| self.output_health.failed(self.graph_sinks(), a));
            if self.last_graph.is_none() {
                let players = std::mem::take(&mut self.session.resume_players);
                self.resume_now(players, m, &mut after);
            } else if granted && has_output && self.output.routed && !failed {
                let ready = self.transport_active()
                    || self.session.transport_wait_until.is_some_and(|u| m >= u);
                if ready {
                    self.session.transport_wait_until = None;
                    let players = std::mem::take(&mut self.session.resume_players);
                    self.resume_now(players, m, &mut after);
                } else if !self.session.resume_players.is_empty() {
                    self.session.transport_wait_until.get_or_insert(m + TRANSPORT_WAIT_MS);
                }
            }
        }
        self.resume_now(off_ear_resume, m, &mut after);
        *effects = [quiet, before, setup, after].concat();
    }
}
