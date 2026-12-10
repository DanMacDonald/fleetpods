use super::*;
use crate::audio::route::SinkState;
use crate::pods::lifecycle::{Action as LifecycleAction, Facts, Intent as LifecycleIntent};
use crate::pods::link::{Advance, FailReason, InterruptReason};
use crate::pods::setup;
use crate::retry::{Delay, Limit, Policy, Requests, State as TaskState, Task};
use crate::step::Effect;

const RELEASE_OUTPUT_MS: u64 = 3_000;
/// How much longer than the meter's own sustain an unattended-by-the-phone stream must keep
/// playing before it may take the AirPods from another device that is using them.
const STEAL_SUSTAIN_MS: u64 = 2_500;
/// How long a video waits, paused, for the AirPods to connect before it plays on the speakers.
const CONNECT_PAUSE_MS: u64 = 12_000;
/// How often a blocked hand-back explains itself in the journal.
const RETURN_NOTE_MS: u64 = 30_000;

/// Players this computer paused until the AirPods are connected: the name, and whether the
/// player has reported the pause yet (a later pause is the user's own).
pub(crate) struct ConnectPause {
    until: MonoMs,
    players: Vec<(String, bool)>,
}
const SETUP_CLAIM_SETTLE_MS: u64 = 1_500;
const CLAIM_ANSWER_MS: u64 = 300;
const REBOUND_WINDOW_MS: u64 = 10_000;
const INPUT_INTENT_MS: u64 = 15_000;
const INTENT_HOLD_MS: u64 = 12_000;
const INTENT_AIR_MS: u64 = 15_000;
const UNWORN_PLAY_GRACE_MS: u64 = 800;
const RESUMED_ECHO_TTL_MS: u64 = 5_000;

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

pub(super) enum Rejoin {
    Waiting(MonoMs, Vec<String>),
    Opened(MonoMs, Vec<String>),
}

pub(crate) struct OutputRecovery {
    task: Task,
    requests: Requests,
    repair_requested: bool,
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
pub(crate) struct Session {
    pub(super) rejoin: Option<Rejoin>,
    rejoined_at: Option<MonoMs>,
    pub(super) background_requested: bool,
    deferred_claim: Option<MonoMs>,
    /// Audio started unattended while another device was using the AirPods.
    /// Since when, and whether the desk was attended at the time.
    pub(crate) claim_waiting: Option<(MonoMs, bool)>,
    /// This computer claimed the AirPods for playback and may owe them back; since when idle.
    pub(crate) played: bool,
    /// Another device was seen using the AirPods since this computer last gave them back.
    pub(crate) other_seen: bool,
    return_note: Option<MonoMs>,
    pub(crate) connect_pause: Option<ConnectPause>,
    no_pause_until: Option<MonoMs>,
    idle_since: Option<MonoMs>,
    pub(super) manual_output: bool,
    pub(super) moved_off_ear: bool,
    claim_settle_until: Option<MonoMs>,
    yield_pending: bool,
    yield_guard: Option<(MonoMs, Vec<String>)>,
    last_input_at: Option<MonoMs>,
    pub(super) intent_hold: Option<(MonoMs, Vec<String>)>,
    link_ready_at: Option<MonoMs>,
    resume_output_on_grant: bool,
    rearm_after_loss: bool,
    pub(crate) output_recovery: OutputRecovery,
    pub(crate) rebuild_pause_until: Option<MonoMs>,
    resume_players: Vec<String>,
    pub(crate) resumed_players: Vec<(String, MonoMs)>,
    release_output_until: Option<MonoMs>,
    pub(super) stem_pause: Option<(String, Option<MonoMs>)>,
    pub(super) desk: Option<(bool, MonoMs)>,
    unworn_play: Option<(String, MonoMs)>,
}

impl Session {
    pub(crate) fn retire_player_work(&mut self) {
        self.resume_players.clear();
        self.rebuild_pause_until = None;
        self.output_recovery.cancel();
    }
    fn extend_claim_settle(&mut self, until: MonoMs) {
        self.claim_settle_until =
            Some(self.claim_settle_until.map_or(until, |prev| prev.max(until)));
    }
    fn prune_resumed(&mut self, now: MonoMs) {
        self.resumed_players.retain(|(_, at)| now.saturating_since(*at) <= RESUMED_ECHO_TTL_MS);
    }
    fn clear_playback_guards(&mut self, keep_yield_guard: bool) {
        (self.claim_settle_until, self.yield_pending, self.stem_pause) = Default::default();
        self.resumed_players.clear();
        if !keep_yield_guard {
            self.yield_guard = None;
        }
    }
    pub(super) fn reset_accessory(&mut self) {
        let (last_input_at, desk) = (self.last_input_at, self.desk);
        *self = Self { last_input_at, desk, ..Self::default() };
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
            self.session.background_requested = false;
            if matches!(self.routing.phase, Phase::Connecting | Phase::WaitingCompletion) {
                self.abort_routing();
            }
        }
        self.refresh_other_use(now);
        self.advance_rejoin(now);
        self.reconnect_preferred(now);
        if self.session.yield_pending
            && self.session.claim_settle_until.is_none_or(|until| now.mono >= until)
        {
            self.session.yield_pending = false;
            if !self.owns_airpods() {
                self.yield_to_remote_report(now);
            }
        }
        self.introduce_peers();
        self.claim_idle_on_activity(now);
        let ear_action = self.audio.ears_tick(self.config.prefs.ear, now.mono);
        self.apply_ear_action(ear_action);
        self.follow_insertion(now);
        let mut off_ear_resume = Vec::new();
        if matches!(self.selected.worn, Some((false, since)) if now.mono.saturating_since(since) >= 1_000)
            && self.accessory.playback_blocked()
            && self.output.wants_output()
        {
            self.session.moved_off_ear = true;
            self.release_playback(Release::Speakers, now);
            off_ear_resume = self.audio.release_ear_pause();
        }
        self.route_owned_playback(false, now);
        if let Some((player, at)) = self
            .session
            .unworn_play
            .take_if(|(_, at)| now.mono.saturating_since(*at) >= UNWORN_PLAY_GRACE_MS)
        {
            if self.session.desk.is_some_and(|(idle, since)| idle && since <= at)
                && self.accessory.wearing() == Some(false)
                && self.audio.player_playing(&player)
            {
                self.effects.pause_players.push(player);
            }
        }
        let mut effects = self.collect_background_effects(now);
        if let Some((until, _)) = self.session.intent_hold {
            if self.accessory.ownership.as_fresh() == Some(&false) {
                self.session.intent_hold = None;
            } else if now.mono.0 >= until.0 {
                if let Some((_, players)) = self.session.intent_hold.take() {
                    self.resume_now(players, now.mono, &mut effects);
                }
            }
        }
        if let Some((player, _)) =
            self.session.stem_pause.take_if(|(_, at)| at.is_some_and(|at| now.mono.0 >= at.0))
        {
            if self.owns_airpods()
                && !self.audio.local_playing
                && !self.audio.player_playing(&player)
                && !self.session.intent_hold.as_ref().is_some_and(|(u, _)| now.mono.0 < u.0)
                && !self.peer_playback.keys().any(|peer| {
                    self.membership.contains(*peer)
                        && self.remote_playback(*peer, now).is_some_and(|(p, _)| p)
                })
            {
                self.resume_now(vec![player], now.mono, &mut effects);
            }
        }
        self.finish_session(now, off_ear_resume, &mut effects);
        effects
    }
    /// Gives the AirPods back to the phone or Mac that is connected to them once this computer
    /// has played nothing for a while. Without a device waiting for them it keeps the link.
    fn advance_return(&mut self, now: Clock) {
        if !self.session.played {
            return;
        }
        // The pods list only this computer once it has the link, so the other device is
        // remembered from the evidence read before: the advertisement or the link reports.
        let waiting = self.session.other_seen
            || self.pod_pair_other().is_some_and(|other| !self.membership.contains(other));
        let reason = [
            (!self.ready(), "no link"),
            (!waiting, "no other device seen"),
            (self.audio.local_playing, "local playback"),
            (self.audio.has_withheld(), "withheld stream"),
            (self.session.connect_pause.is_some(), "waiting for a connection"),
            (!self.session.resume_players.is_empty(), "players to resume"),
            (self.routing_busy(), "routing"),
            (self.microphone.capturing(), "microphone"),
            (
                matches!(self.resolved(now).holder, Holder::Local { playing: true }),
                "holder playing",
            ),
        ]
        .into_iter()
        .find_map(|(blocked, why)| blocked.then_some(why));
        if let Some(why) = reason {
            if self.ready()
                && waiting
                && self.session.idle_since.is_some()
                && self
                    .session
                    .return_note
                    .is_none_or(|at| now.mono.saturating_since(at) >= RETURN_NOTE_MS)
            {
                self.session.return_note = Some(now.mono);
                eprintln!("fleetpodsd: not returning the AirPods yet: {why}");
            }
            self.session.idle_since = None;
            return;
        }
        let since = *self.session.idle_since.get_or_insert(now.mono);
        if now.mono.saturating_since(since) < RETURN_IDLE_MS {
            return;
        }
        eprintln!(
            "fleetpodsd: returning the AirPods after {} s without playback",
            RETURN_IDLE_MS / 1000
        );
        self.session.played = false;
        self.session.other_seen = false;
        self.session.idle_since = None;
        self.step_back(now);
        self.hold.mark_handed_back(now.mono);
        self.effects.drop_link = true;
    }
    fn tick_session(&mut self, now: Clock) {
        if let Some((gen, deadline)) = self.roster_probe {
            if gen != self.connection.generation || !self.ready() {
                self.roster_probe = None;
            } else if now.mono >= deadline {
                let was_busy = self.routing.phase.busy();
                self.note_socket(false, gen, now.mono);
                if !was_busy {
                    self.step_back(now);
                }
                self.effects.drop_link = true;
            }
        }
        if self.config.accessory.is_none() && self.nearby_pods.refresh(now.mono) {
            self.refresh_nearby_accessory(now.mono);
        }
        self.accessory.expire(now.mono, self.ready());
        self.tracked.values_mut().for_each(|r| r.expire(now.mono, false));
        self.discovery.expire(now.unix);
        self.enrollment.on_tick(now.mono);
        self.advance_return(now);
        if let Some((since, attended)) = self.session.claim_waiting {
            let sustained = attended
                && self.audio.has_withheld()
                && now.mono.saturating_since(since) >= STEAL_SUSTAIN_MS;
            if !self.wants_playback() && !self.audio.has_withheld() {
                self.session.claim_waiting = None;
            } else if sustained || (!self.other_in_use(now) && !self.remote_is_playing(now)) {
                self.session.claim_waiting = None;
                self.audio.release_withheld();
                self.remember_activity(now);
                self.claim_playback(now);
            }
        }
        if let Some(at) = self.session.deferred_claim {
            if now.mono.saturating_since(at) > 30_000 || !self.wants_playback() {
                self.session.deferred_claim = None;
            } else if !self.accessory.playback_blocked()
                && self.preferred_connection_allowed()
                && self.accessory.playback_available(now.mono)
            {
                self.session.deferred_claim = None;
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
            let failure = (p.release.is_none() && !self.ready())
                .then_some(Answer::Unavailable)
                .or_else(|| (now.mono.0 >= p.until.0).then_some(Answer::TimedOut));
            if let Some(reason) = failure {
                self.finish_admission(reason, now);
            }
        }
        if self.enforce_connection_admission(now.mono) && !self.radio_quiet() {
            let resume_existing = self.preferred_connection_allowed()
                && !self.other_in_use(now)
                && !self.hold.is_handed_back(now.mono)
                && self.connection.bluez == Some(true)
                && self
                    .connection
                    .interrupt_reason()
                    .is_some_and(InterruptReason::is_service_outage);
            self.connection.on_tick(now.mono, self.connection_intended() || resume_existing);
        }
        self.session.prune_resumed(now.mono);
        self.session.yield_guard.take_if(|(at, paused)| {
            paused.is_empty() && now.mono.saturating_since(*at) > REBOUND_WINDOW_MS
        });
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
                // The Apple device has the AirPods now: nothing passive takes them back.
                eprintln!("fleetpodsd: reconnect-peer handed the AirPods to the Apple device");
                self.session.background_requested = false;
                self.hold.mark_handed_back(now.mono);
                self.seat.updated = Some(now.unix);
            }
            Advance::Fail(reason) => {
                eprintln!("fleetpodsd: reconnect-peer failed: {reason}");
                self.session.background_requested = false;
                self.seat.note_failure(reason, now);
            }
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
                if self.membership.contains(other) {
                    if self.selected.pair_audio_owner == Some(other) {
                        self.hold.wait_for_owner();
                    }
                } else if !self.hold.is_displaced()
                    && !self.seat.held()
                    && !self.routing.phase.busy()
                {
                    self.hold.mark_displaced();
                }
            }
        }
        if self.connection.note_socket(up, generation) {
            self.session.background_requested = false;
            self.drop_reports();
        }
    }
    fn advance_rejoin(&mut self, now: Clock) {
        let Some(rejoin) = &self.session.rejoin else { return };
        match rejoin {
            Rejoin::Waiting(at, _) | Rejoin::Opened(at, _) if now.mono.0 < at.0 => return,
            Rejoin::Opened(_, _) => {
                self.session.rejoin = None;
                return;
            }
            Rejoin::Waiting(_, _) => {}
        }
        if self.output.wants_output()
            || self.routing_busy()
            || self.radio_quiet()
            || self.disconnected()
            || !self.preferred_connection_allowed()
            || self.other_in_use(now)
            || self.hold.is_handed_back(now.mono)
            || self.connection.apple_reconnect()
            || self.accessory.playback_blocked()
        {
            self.session.rejoin = None;
            return;
        }
        if let Some(Rejoin::Waiting(_, players)) = self.session.rejoin.take() {
            self.session.rejoin =
                Some(Rejoin::Opened(now.mono.saturating_add(REJOIN_WINDOW_MS), players));
        }
        if self.ready() {
            self.claim_rejoin(now);
        } else if !self.connection.stage().is_opening() {
            self.hold.clear_slot_loss();
            self.routing.claim_audio();
            self.open_connection(now.mono);
        }
    }
    fn reconnect_preferred(&mut self, now: Clock) {
        let available = self.accessory.connection_available(now.mono);
        self.activity_preference.observe_availability(available, now.mono);
        if !self.ready()
            && !self.preferred_connection_allowed()
            && !self.connection.apple_reconnect()
        {
            self.cancel_connection_attempt(ConnectionHold::Superseded);
            self.session.deferred_claim = None;
            if self.output.wants_output() {
                self.release_playback(Release::Preference, now);
            }
            return;
        }
        if !available
            || self.disconnected()
            || self.radio_quiet()
            || self.keyring_locked
            || !matches!(self.connection.stage(), Stage::Idle | Stage::Waiting | Stage::Interrupted)
            || self.routing_busy()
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
            self.session.background_requested = true;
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
        if self.session.desk.is_none_or(|(_, seen)| input >= seen) {
            self.session.desk = Some((false, input));
        }
        if reported
            && self.session.yield_guard.as_ref().is_some_and(|(yielded, _)| input <= *yielded)
        {
            return "ignored";
        }
        self.remember_activity(Clock { mono: input, unix: observed_at });
        if self.config.accessory.is_none()
            || self.radio_quiet()
            || !self.enforce_connection_admission(now.mono)
            || self.routing_busy()
            || self.connection.stage().is_attempting()
        {
            return "ignored";
        }
        if self.ready() {
            self.activity_at = Some(input);
            return if self.claim_idle_on_activity(now) { "accepted" } else { "ignored" };
        }
        if self.other_in_use(now)
            || self.hold.is_handed_back(now.mono)
            || self.hold.slot_held(now.mono)
        {
            return "ignored";
        }
        let target = self.activity_target(now);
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
                    self.session.background_requested = true;
                    "accepted"
                } else {
                    "ignored"
                }
            }
            ActivityTarget::None => {
                self.connection.prepare();
                self.open_background_connection(now);
                "accepted"
            }
        }
    }
    fn background_connection_allowed(&self, now: MonoMs) -> bool {
        self.preferred_connection_allowed()
            && self.config.accessory.is_some()
            && !self.radio_quiet()
            && !self.disconnected()
            && self.accessory.connection_available(now)
    }
    pub(super) fn open_background_connection(&mut self, now: Clock) {
        self.session.background_requested = self.background_connection_allowed(now.mono);
        if self.session.background_requested {
            self.begin_direct_open(now);
        }
    }
    pub(super) fn begin_direct_open(&mut self, now: Clock) {
        if self.routing.phase == Phase::Failed {
            (
                self.routing.phase,
                self.routing.error,
                self.routing.peer,
                self.routing.retain,
                self.routing.admission,
            ) = (Phase::Idle, "", None, None, "none");
        }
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
        self.session.background_requested = false;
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
        self.session.background_requested
            || self.routing.intent == crate::fleet::route::Intent::Claim
            || matches!(self.routing.phase, Phase::Connecting | Phase::WaitingCompletion)
    }
    fn route_owned_playback(&mut self, new_stream: bool, now: Clock) {
        if self.session.manual_output {
            return;
        }
        if new_stream && self.accessory.playback_blocked() {
            self.release_playback(Release::Speakers, now);
            return;
        }
        if self.config.accessory.is_none()
            || self.output.wants_output()
            || !self.ready()
            || self.audio.yielded
            || self.accessory.playback_blocked()
            || (!new_stream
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
            || !matches!(self.connection.stage(), Stage::Idle | Stage::Waiting)
            || self.connection.bluez != Some(true)
            || self.routing.phase.busy()
            || self.radio_quiet()
            || !self.enforce_connection_admission(now)
        {
            return;
        }
        self.session.background_requested = true;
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
        if self.local_address == Some(peer)
            || self.connection.apple_reconnect()
            || !self.membership.contains(peer)
        {
            return;
        }
        self.step_back(now);
        self.effects.drop_link = true;
        self.hold.hold_slot(now.mono.saturating_add(SLOT_HOLD_MS));
    }
    pub(super) fn claim_handoff(&mut self, now: Clock) -> &'static str {
        self.remember_activity(now);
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
        self.open_connection(now.mono);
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
        if self.routing.phase.busy() {
            if self.routing.phase == Phase::WaitingCompletion {
                (self.routing.want_seat, self.session.manual_output) = (true, false);
                return "accepted";
            }
            return "error: fleet routing in progress";
        }
        if self.config.accessory.is_none() {
            return "error: no paired AirPods address";
        }
        self.hold.clear_displacement();
        self.hold.take_over();
        self.session.manual_output = false;
        self.routing.claim_audio();
        self.open_connection(now.mono);
        "accepted"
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
        let fleet_laptop = self
            .pod_peers
            .iter()
            .any(|p| Some(*p) != self.local_address && self.membership.contains(*p));
        // Reports are about to be dropped: read who is using the AirPods while they last.
        self.refresh_other_use(now);
        let evicted = !up
            && was_ready
            && self.output.wants_output()
            && self.audio.local_playing
            && !fleet_laptop
            && !self.routing_busy()
            && !self.radio_quiet()
            && !self.disconnected()
            && self.preferred_connection_allowed()
            && !self.other_in_use(now)
            && self
                .session
                .rejoined_at
                .is_none_or(|at| now.mono.saturating_since(at) >= REJOIN_WINDOW_MS);
        self.note_socket(up, generation, now.mono);
        if !up
            && was_ready
            && !self.routing_busy()
            && !self.connection.apple_reconnect()
            && !self.hold.is_handed_back(now.mono)
        {
            // The link ended without this computer asking: leave time to learn who took it.
            self.hold.other_kicked(now.mono);
        }
        if up {
            if let Some(hello) = self.connection.begin_setup(generation, now.mono) {
                self.effects.control_out.push((generation, hello.to_vec()));
            }
        } else if was_ready && !released_audio && !self.routing_busy() {
            self.step_back(now);
            if evicted {
                let players = self.effects.pause_players.clone();
                self.session.rejoined_at = Some(now.mono);
                self.session.rejoin =
                    Some(Rejoin::Waiting(now.mono.saturating_add(REJOIN_DELAY_MS), players));
            }
        }
    }
    pub(super) fn claim_seat(&mut self, now: Clock, user: bool) {
        if user {
            self.session.manual_output = false;
        } else if self.session.manual_output {
            return;
        }
        self.seat.claim(now, user);
        self.hold.take_over();
        (self.session.deferred_claim, self.session.intent_hold) = (None, None);
        self.session.claim_waiting = None;
        self.session.played = true;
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
            || self
                .session
                .deferred_claim
                .is_some_and(|at| now.mono.saturating_since(at) <= INTENT_AIR_MS);
        pending && !self.owns_airpods() && !self.accessory.playback_blocked()
    }
    pub(crate) fn note_fleet_intent(&mut self, _reporter: Address, now: Clock) {
        if self.session.intent_hold.is_some()
            || !self.owns_airpods()
            || !self.ready()
            || self.seat.user_intent_fresh(now.mono)
        {
            return;
        }
        self.session.intent_hold =
            Some((now.mono.saturating_add(INTENT_HOLD_MS), self.audio.playing_players()));
        self.step_back(now);
    }
    pub(crate) fn step_back(&mut self, now: Clock) {
        (self.session.rejoin, self.session.background_requested) = (None, false);
        self.release_playback(Release::Handoff, now);
    }
    fn release_playback(&mut self, how: Release, now: Clock) {
        self.lifecycle.reset_audio();
        self.session.retire_player_work();
        self.session.resume_output_on_grant = false;
        self.session.release_output_until = Some(now.mono.saturating_add(RELEASE_OUTPUT_MS));
        (self.routing.want_seat, self.routing.intent) =
            (false, crate::fleet::route::Intent::Release);
        let pause = matches!(how, Release::Handoff);
        if !matches!(how, Release::AwaitAvailability) {
            self.session.deferred_claim = None;
            self.session.clear_playback_guards(pause);
        }
        match how {
            Release::Handoff => {
                self.output.handoff(self.config.accessory, self.last_graph.as_ref(), now.mono);
            }
            Release::Speakers | Release::AwaitAvailability => self.output.return_to_speakers(),
            Release::Preference => self.output.release(),
        }
        if let Some(pause) =
            self.session.connect_pause.take_if(|_| !matches!(how, Release::AwaitAvailability))
        {
            // A hand-off keeps its players paused; any other release plays on the speakers.
            if !matches!(how, Release::Handoff) {
                let players = pause.players.into_iter().map(|(n, _)| n).collect();
                let mut effects = Vec::new();
                self.resume_now(players, now.mono, &mut effects);
                self.effects.queued.extend(effects);
            }
        }
        if matches!(how, Release::AwaitAvailability) {
            return;
        }
        self.seat.step_back(now);
        if !matches!(how, Release::Speakers) {
            let _ = self.audio.release_ear_pause();
            self.audio.audible_streams.values_mut().for_each(|v| *v = false);
        }
        let players = self.audio.step_aside();
        if pause {
            self.session.yield_guard = Some((now.mono, players.clone()));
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
        (self.activity_at, self.idle_claimed) = (None, None);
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
                self.session.background_requested = false;
                self.release_playback(Release::Handoff, now);
                "accepted"
            }
            Err(message) => message.trim_end(),
        }
    }
    pub(crate) fn claim_playback(&mut self, now: Clock) {
        if self.session.manual_output {
            return;
        }
        self.activity_at = None;
        let candidate = self
            .tracked
            .iter()
            .find(|(a, r)| {
                self.membership.accessory_keys.contains_key(*a) && r.wearing() == Some(true)
            })
            .or_else(|| self.tracked.iter().find(|(_, r)| r.bluez_connected))
            .map(|(a, _)| *a);
        if let Some(candidate) = candidate {
            self.maybe_promote(candidate, now);
        }
        if self.pairing_elsewhere(now.mono) {
            self.cancel_connection_attempt(ConnectionHold::Pairing);
            return;
        }
        if self.accessory.playback_blocked() {
            self.release_playback(Release::Speakers, now);
            self.session.deferred_claim = Some(now.mono);
            return;
        }
        if !self.accessory.playback_available(now.mono)
            && (self.accessory.model == Model::Unknown
                || (!self.ready() && self.connection.bluez == Some(false)))
        {
            self.session.deferred_claim = Some(now.mono);
            self.release_playback(Release::AwaitAvailability, now);
            return;
        }
        self.session.deferred_claim = None;
        if self.config.accessory.is_none() {
            return;
        }
        let busy_unlinked = self.routing.phase.busy() && !self.ready();
        self.session.resume_output_on_grant = busy_unlinked
            || (self.ready()
                && (self.seat.yielded()
                    || self.accessory.ownership.as_fresh() == Some(&false)
                    || self.accessory.source.as_fresh().is_some_and(|s| !s.local)));
        self.claim_seat(now, false);
        if !busy_unlinked {
            self.open_connection(now.mono);
        }
        self.seat.ownership_at_claim = self.accessory.ownership.at();
        if self.ready() {
            self.request_playback_ownership(now);
        }
        self.pause_until_connected(now);
    }
    /// A claim that needs a connection pauses what is playing, so nothing is missed or heard on
    /// the speakers first. It resumes once the AirPods are ours, or on the speakers if they fail.
    fn pause_until_connected(&mut self, now: Clock) {
        if (self.ready() && self.owns_airpods())
            || self.session.no_pause_until.is_some_and(|u| now.mono.0 < u.0)
        {
            return;
        }
        let paused = |s: &Session, p: &str| {
            s.connect_pause.as_ref().is_some_and(|c| c.players.iter().any(|(n, _)| n == p))
        };
        let players: Vec<String> = self
            .audio
            .playing_players()
            .into_iter()
            .filter(|p| !paused(&self.session, p))
            .collect();
        if players.is_empty() {
            return;
        }
        let until = now.mono.saturating_add(CONNECT_PAUSE_MS);
        let pause = self
            .session
            .connect_pause
            .get_or_insert_with(|| ConnectPause { until, players: Vec::new() });
        pause.players.extend(players.iter().map(|p| (p.clone(), false)));
        eprintln!("fleetpodsd: pausing {} until the AirPods connect", players.join(", "));
        self.effects.queued.push(Effect::PausePlayers(players));
    }
    /// Resumes what was paused for the connection: when the AirPods are ready, when the wait
    /// runs out, or when the claim was given up (then on the speakers).
    fn resolve_connect_pause(&mut self, now: Clock, connected: bool, effects: &mut Vec<Effect>) {
        let Some(pause) = &self.session.connect_pause else { return };
        let connected = connected && !self.output.recovering();
        let expired = now.mono.0 >= pause.until.0;
        if !(connected || expired || !self.output.wants_output()) {
            return;
        }
        if let Some(pause) = self.session.connect_pause.take() {
            if !connected {
                // Do not pause again for the same failing claim.
                self.session.no_pause_until = Some(now.mono.saturating_add(CONNECT_PAUSE_MS * 5));
            }
            let players = pause.players.into_iter().map(|(n, _)| n).collect();
            self.resume_now(players, now.mono, effects);
        }
    }
    /// Reads a player's report against the pause this computer asked for. True when the report is
    /// only the echo of that pause.
    fn connect_pause_echo(&mut self, service: &str, playing: Option<bool>, now: MonoMs) -> bool {
        let Some(pause) = &mut self.session.connect_pause else { return false };
        let Some(i) = pause.players.iter().position(|(n, _)| n == service) else { return false };
        if playing == Some(false) && !pause.players[i].1 {
            pause.players[i].1 = true;
            return true;
        }
        // Anything later is the user: a pause keeps it paused, a play keeps it playing.
        pause.players.remove(i);
        if pause.players.is_empty() {
            self.session.connect_pause = None;
        }
        if playing == Some(true) {
            self.session.no_pause_until = Some(now.saturating_add(CONNECT_PAUSE_MS));
        }
        false
    }
    pub(super) fn drop_reports(&mut self) {
        (
            self.roster_probe,
            self.roster_probe_after,
            self.session.resume_output_on_grant,
            self.session.link_ready_at,
            self.selected.priority_until,
            self.idle_claimed,
            self.activity_at,
            self.pod_peers_at,
            self.session.idle_since,
            self.session.played,
        ) = Default::default();
        self.session.clear_playback_guards(false);
        self.end_capture();
        self.microphone.set_control_ready(false);
        self.accessory.drop_control_reports();
        self.peer_playback.clear();
        self.pod_peers.clear();
    }
    pub fn interrupt(&mut self, reason: InterruptReason, now: Clock) {
        (self.session.background_requested, self.session.intent_hold) = (false, None);
        self.refresh_other_use(now);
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
        let Some(Rejoin::Opened(_, players)) =
            self.session.rejoin.take_if(|r| matches!(r, Rejoin::Opened(_, _)))
        else {
            return;
        };
        if !self.other_in_use(now) {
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
            may_open: (self.preferred_connection_allowed() || self.connection.apple_reconnect())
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
            self.wants_playback(),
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
        self.session.background_requested = false;
        self.microphone.set_control_ready(true);
        self.session.link_ready_at = Some(now.mono);
        self.output.extend_takeover(now.mono);
        self.claim_rejoin(now);
        if self.output.wants_output() {
            self.seat.ownership_at_claim = self.accessory.ownership.at();
        }
        if self.request_playback_ownership(now) {
            self.session.extend_claim_settle(now.mono.saturating_add(SETUP_CLAIM_SETTLE_MS));
        }
        for bytes in std::mem::take(&mut self.selected.staged_controls) {
            self.effects.control_out.push((generation, bytes));
        }
    }
    pub(crate) fn observe_ownership(&mut self, local: bool, now: Clock) {
        self.accessory.note_ownership(local, now.mono);
        if let (Some(local_addr), Some(other)) = (self.local_address, self.pod_pair_other()) {
            if self.membership.contains(other) {
                self.selected.pair_audio_owner = Some(if local { local_addr } else { other });
            }
        }
        if local && self.idle_claimed.is_some_and(|(_, req)| now.mono >= req) {
            self.idle_claimed = None;
            self.audio.clear_yield();
            if self.seat.state == crate::audio::seat::SeatState::Yielded {
                self.seat.state = crate::audio::seat::SeatState::Neutral;
            }
        }
        if local {
            (
                self.session.claim_settle_until,
                self.session.yield_pending,
                self.session.yield_guard,
            ) = (None, false, None);
        } else {
            self.session.rearm_after_loss = true;
            self.session.stem_pause = None;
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
        self.idle_claimed = None;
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
            self.yield_to_remote_report(now);
        }
    }
    fn yield_to_remote_report(&mut self, now: Clock) {
        if self.seat.user_intent_fresh(now.mono) {
            return;
        }
        if self.session.claim_settle_until.is_some_and(|until| now.mono < until) {
            self.session.yield_pending = true;
            return;
        }
        if self.ready() && self.output.wants_output() {
            self.step_back(now);
        }
    }
    pub(crate) fn observe_audio_graph(&mut self, graph: &Graph, now: Clock) {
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
        if switched {
            let own = self.output.asked_sink.take().is_some_and(|(asked, at)| {
                asked == graph.default_sink
                    && now.mono.saturating_since(at) <= crate::audio::route::ASKED_SINK_TTL_MS
            });
            if self.session.manual_output && selected_pods {
                self.claim_seat(now, true);
            } else if self.output.wants_output()
                && self.audio.routed
                && !self.output.recovering()
                && !own
                && !selected_pods
                && self.last_graph.as_ref().is_some_and(is_pods)
            {
                self.session.manual_output = true;
                (self.session.rejoin, self.activity_at, self.idle_claimed) = (None, None, None);
                self.release_playback(Release::Preference, now);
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
            && (s.is_attempting() || s == Stage::Waiting);
        self.session.deferred_claim = defer.then_some(now.mono);
        if defer {
            self.seat.note_failure(failure, now);
        }
    }
    pub(crate) fn player_changed(&mut self, service: String, playing: Option<bool>, now: Clock) {
        if self.connect_pause_echo(&service, playing, now.mono) {
            self.audio.update_player(&service, playing);
            return;
        }
        let was_playing = self.audio.player_playing(&service);
        if playing == Some(false)
            && was_playing
            && self.output.wants_output()
            && (self.output.recovering()
                || self.session.rebuild_pause_until.is_some_and(|u| now.mono.0 < u.0))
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
            if !self.may_claim_from_stream(now) {
                self.session.claim_waiting.get_or_insert((now.mono, false));
                return;
            }
            self.remember_activity(now);
            self.claim_playback(now);
            if self.ready()
                && self.accessory.wearing() == Some(false)
                && self.session.desk.is_some_and(|(idle, since)| idle && since <= now.mono)
            {
                self.session.unworn_play = Some((service.clone(), now.mono));
            }
        }
        if playing == Some(false) && was_playing {
            if !self.audio.any_mpris_playing() && !self.audio.audible_streams.is_empty() {
                self.audio.clear_audible_streams(false);
                self.effects.queued.push(Effect::RecheckAudio);
            }
            if !self.audio.local_playing
                && self.ready()
                && self.output.wants_output()
                && self.owns_airpods()
            {
                self.session.stem_pause = Some((service.clone(), None));
                self.emit_ownership_claim();
            }
        }
        if playing == Some(true)
            && self.session.stem_pause.as_ref().is_some_and(|(name, _)| name == &service)
        {
            self.session.stem_pause = None;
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
    /// Names the streams behind a claim, so a sound that should not have switched is findable.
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
        eprintln!("fleetpodsd: audio stream claims the AirPods: {}", names.join("; "));
    }
    /// Something is playing here, or was paused only until the AirPods connect.
    pub(crate) fn wants_playback(&self) -> bool {
        self.audio.local_playing
            || !self.session.resume_players.is_empty()
            || self.session.connect_pause.is_some()
    }
    pub(crate) fn desk_attended(&self, now: Clock) -> bool {
        !self
            .session
            .desk
            .is_some_and(|(idle, since)| idle && now.mono.saturating_since(since) >= 3_000)
    }
    pub(crate) fn may_claim_from_stream(&self, now: Clock) -> bool {
        self.desk_attended(now) || !(self.remote_is_playing(now) || self.other_in_use(now))
    }
    fn replay_after_yield(&mut self, service: &str, now: Clock) -> bool {
        let Some((at, paused)) = &self.session.yield_guard else { return false };
        let at = *at;
        let input = self
            .session
            .last_input_at
            .filter(|i| *i > at && now.mono.saturating_since(*i) <= INPUT_INTENT_MS);
        if paused.iter().any(|n| n == service) && !self.owns_airpods() && input.is_none() {
            self.effects.pause_players.push(service.to_string());
            return true;
        }
        if now.mono.saturating_since(at) > REBOUND_WINDOW_MS {
            self.session.yield_guard = None;
            return false;
        }
        if !self.remote_is_playing(now) {
            return false;
        }
        if input.is_some() {
            self.session.yield_guard = None;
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
        if let Some(effect) = self.pace_microphone() {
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
            }
        }
        let mut before_link = std::mem::take(effects);
        let mut after_setup = Vec::new();
        before_link.retain(|e| {
            if matches!(e, Effect::FollowLink) {
                after_setup.push(Effect::FollowLink);
                false
            } else {
                true
            }
        });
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
                Work::SetDefault(name) => {
                    if !self.output.wants_output() && self.selected.transport_active {
                        self.session
                            .release_output_until
                            .get_or_insert(now.mono.saturating_add(RELEASE_OUTPUT_MS));
                    }
                    after_setup.push(Effect::SetDefaultSink { name });
                }
                Work::Move(moves) => {
                    if !self.output.wants_output() && self.selected.transport_active {
                        self.session
                            .release_output_until
                            .get_or_insert(now.mono.saturating_add(RELEASE_OUTPUT_MS));
                    }
                    after_setup.push(Effect::MoveStreams(moves));
                }
            }
        }
        self.resolve_connect_pause(now, granted && has_output, &mut after_setup);
        if !self.output.wants_output() {
            self.session.retire_player_work();
        } else if !self.session.yield_pending && !self.output.recovering() {
            let players = std::mem::take(&mut self.session.resume_players);
            self.resume_now(players, now.mono, &mut after_setup);
        }
        self.resume_now(off_ear_resume, now.mono, &mut after_setup);
        *effects = [quiet, before_link, setup, after_setup].concat();
    }
}
