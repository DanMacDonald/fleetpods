use super::*;
use crate::audio::health::SinkState;
use crate::audio::seat::Intent as SeatIntent;
use crate::pods::link::InterruptReason;
use crate::pods::setup;
use crate::retry::{Delay, Limit, Policy, Requests, State as TaskState, Task};
use crate::step::Effect;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PlaybackClaim {
    #[default]
    Idle,
    Deferred(MonoMs),
    Active,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaimReason {
    Playback,
    IdleActivity,
    OwnershipReassert,
    StemContest,
}

#[derive(Default)]
pub(super) struct Session {
    rejoin: Option<Rejoin>,
    rejoined_at: Option<MonoMs>,
    background_requested: bool,
    claim: PlaybackClaim,
    pub(super) manual_output: bool,
    pub(super) moved_off_ear: bool,
    claim_sent_at: Option<MonoMs>,
    yield_pending: bool,
    setup_claim_at: Option<MonoMs>,
    yield_pause_at: Option<MonoMs>,
    last_input_at: Option<MonoMs>,
    pub(super) intent_until: Option<MonoMs>,
    intent_paused: Vec<String>,
    yield_paused: Vec<String>,
    link_ready_at: Option<MonoMs>,

    resume_output_on_grant: bool,
    rearm_after_loss: bool,
    output_recovery: OutputRecovery,
    rebuild_pause_until: Option<MonoMs>,
    resume_players: Vec<String>,
    resumed_players: Vec<(String, MonoMs)>,
    release_output_until: Option<MonoMs>,
    ownership_loss_at: Option<MonoMs>,
    stem_loss_at: Option<MonoMs>,
    stem_peer: Option<Address>,
    stem_claims_sent: u8,
    stem_paused: Option<(String, MonoMs)>,
    stem_resume_at: Option<MonoMs>,
    desk: Option<(bool, MonoMs)>,
    unworn_play: Option<(String, MonoMs)>,
}

struct OutputRecovery {
    task: Task,
    requests: Requests,
    repair_requested: bool,
    resets: u64,
    last_ok: Option<bool>,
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

    fn request_repair(&mut self) {
        self.cancel();
        self.repair_requested = true;
    }

    fn watchdog_allowed(&self) -> bool {
        matches!(self.task.state(), TaskState::Idle | TaskState::Succeeded { .. })
    }

    fn started(&mut self, serial: u64, now: MonoMs) {
        if let TaskState::Running { id, .. } = self.task.state() {
            if id.serial == serial {
                self.task.reply(id, true, now);
                self.last_ok = Some(true);
            }
        }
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
        if direct {
            if matches!(self.task.state(), TaskState::Running { .. } | TaskState::Confirming { .. })
            {
                return true;
            }
            if matches!(self.task.state(), TaskState::Succeeded { .. } | TaskState::Exhausted) {
                self.cancel();
            }
            let Some(id) = self.task.try_launch(&mut self.requests, generation, now, |id| {
                admit(id.serial);
                true
            }) else {
                return false;
            };
            self.task.reply(id, true, now);
            return true;
        }
        if requested
            && matches!(self.task.state(), TaskState::Succeeded { .. } | TaskState::Exhausted)
        {
            self.cancel();
        }
        let began = self
            .task
            .try_launch(&mut self.requests, generation, now, |id| admit(id.serial))
            .is_some();
        if began {
            self.repair_requested = false;
            self.resets += 1;
            self.last_ok = None;
        }
        began
    }
}
const REBUILD_PAUSE_MS: u64 = 500;
const RELEASE_OUTPUT_MS: u64 = 3_000;
const SETUP_CLAIM_SETTLE_MS: u64 = 1_500;
const CLAIM_ANSWER_MS: u64 = 300;
const REBOUND_WINDOW_MS: u64 = 10_000;
const INPUT_INTENT_MS: u64 = 15_000;
const INTENT_HOLD_MS: u64 = 12_000;
const INTENT_AIR_MS: u64 = 15_000;
const STEM_CONTEST_WINDOW_MS: u64 = 5_000;
const STEM_CONTEST_MAX_CLAIMS: u8 = 3;
const STEM_RESUME_DELAY_MS: u64 = 600;
const UNWORN_PLAY_GRACE_MS: u64 = 800;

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

enum RejoinPhase {
    Waiting { at: MonoMs },
    Opened { until: MonoMs },
}

struct Rejoin {
    phase: RejoinPhase,
    players: Vec<String>,
}

const RESUMED_ECHO_TTL_MS: u64 = 5_000;

impl Session {
    fn retire_player_work(&mut self) {
        self.resume_players.clear();
        self.rebuild_pause_until = None;
        self.output_recovery.cancel();
    }

    fn record_resumed(&mut self, players: &[String], now: MonoMs) {
        for player in players {
            if let Some((_, at)) = self.resumed_players.iter_mut().find(|(name, _)| name == player)
            {
                *at = now;
            } else {
                self.resumed_players.push((player.clone(), now));
            }
        }
    }

    fn expire_resumed(&mut self, now: MonoMs) {
        self.resumed_players.retain(|(_, at)| now.saturating_since(*at) <= RESUMED_ECHO_TTL_MS);
    }

    fn take_resumed(&mut self, service: &str, now: MonoMs) -> bool {
        self.expire_resumed(now);
        self.resumed_players
            .iter()
            .position(|(name, _)| name == service)
            .map(|at| self.resumed_players.remove(at))
            .is_some()
    }

    fn clear_claim_timers(&mut self) {
        self.claim_sent_at = None;
        self.setup_claim_at = None;
        self.yield_pending = false;
    }

    fn clear_stem_resume(&mut self) {
        self.stem_paused = None;
        self.stem_resume_at = None;
    }

    fn clear_yield_guard(&mut self) {
        self.yield_pause_at = None;
        self.yield_paused.clear();
    }

    pub(super) fn clear_intent(&mut self) {
        self.intent_until = None;
        self.intent_paused.clear();
    }

    pub(super) fn reset_accessory(&mut self) {
        self.rejoin = None;
        self.rejoined_at = None;
        self.background_requested = false;
        self.claim = PlaybackClaim::Idle;
        self.manual_output = false;
        self.moved_off_ear = false;
        self.clear_claim_timers();
        self.clear_yield_guard();
        self.clear_intent();
        self.link_ready_at = None;
        self.resume_output_on_grant = false;
        self.rearm_after_loss = false;
        self.retire_player_work();
        self.resumed_players.clear();
        self.release_output_until = None;
        self.ownership_loss_at = None;
        self.stem_loss_at = None;
        self.stem_peer = None;
        self.stem_claims_sent = 0;
        self.clear_stem_resume();
        self.unworn_play = None;
    }
}

impl Daemon {
    pub(crate) fn advance_session(&mut self, now: Clock, tick: bool) -> Vec<Effect> {
        if tick {
            self.tick_session(now);
        }
        if self.connection.stage() == Stage::Failed {
            self.session.background_requested = false;
            if matches!(self.routing.phase(), Phase::Connecting | Phase::WaitingCompletion) {
                eprintln!("fleetpodsd: admitted AirPods request ended: the connection failed");
                self.routing.restart();
                self.pending_admission = None;
            }
        }
        self.advance_rejoin(now);
        self.reconnect_preferred(now);
        self.settle_playback_reports(now);
        self.introduce_peers();
        self.claim_idle_on_activity(now);
        self.tick_ears(now.mono);
        self.follow_insertion(now);
        self.follow_removal(now);
        self.route_owned_playback(false, now);
        self.pause_unworn_play(now);
        let mut effects = self.collect_background_effects(now);
        self.expire_intent_hold(now, &mut effects);
        self.fire_stem_resume(now, &mut effects);
        self.finish_session(now, &mut effects);
        self.announce_session(now, &mut effects);
        effects
    }

    fn tick_session(&mut self, now: Clock) {
        self.expire_roster_probe(now);
        if self.config.accessory.is_none() && self.nearby_pods.refresh(now.mono) {
            if let Some(report) = self.nearby_pods.selected_report(now.mono) {
                self.accessory = report;
            }
        }
        self.accessory.expire(now.mono, self.connection.stage() == Stage::Ready);
        for report in self.tracked.values_mut() {
            report.expire(now.mono, false);
        }
        self.discovery.expire(now.unix);
        if self.enrollment.on_tick(now.mono) {
            self.pake = None;
            self.offer = None;
        }
        self.advance_deferred_claim(now);
        if let Some(pending) = &self.pending_admission {
            let failure = if pending.release.is_none() && self.connection.stage() != Stage::Ready {
                Some(crate::fleet::route_air::Answer::Unavailable)
            } else if now.mono.0 >= pending.until.0 {
                Some(crate::fleet::route_air::Answer::TimedOut)
            } else {
                None
            };
            if let Some(reason) = failure {
                self.finish_admission(reason, now);
            }
        }
        self.tick_connection(now);
        self.audio.touch_players(now.unix);
        self.session.expire_resumed(now.mono);
        if self.session.yield_paused.is_empty()
            && self
                .session
                .yield_pause_at
                .is_some_and(|at| now.mono.saturating_since(at) > REBOUND_WINDOW_MS)
        {
            self.session.yield_pause_at = None;
        }
        if self.selected.priority_until.is_some_and(|at| now.mono.0 >= at.0) {
            self.selected.priority_until = None;
        }
        self.consider_capture_stall(now.mono);
        self.advance_reconnect(now);
    }

    pub(super) fn background_admission_failed(&mut self, unavailable: bool, now: Clock) {
        if unavailable && self.session.background_requested {
            self.open_background_connection(now);
        } else {
            self.session.background_requested = false;
        }
    }

    pub fn note_socket(&mut self, up: bool, generation: Generation, now: MonoMs) {
        if generation != self.connection.generation() {
            return;
        }
        if !up {
            if self.connection.stage() == Stage::Ready
                && !self.routing.phase().busy()
                && !self.connection.apple_reconnect()
            {
                self.hold.hold_slot(now.saturating_add(DISPLACEMENT_HOLD_MS));
            }
            self.consider_apple_displacement(now);
            self.consider_reopen_order();
        }
        if self.connection.note_socket(up, generation) {
            self.session.background_requested = false;
            self.drop_reports();
        }
    }

    pub fn mark_control_ready(&mut self, generation: Generation) -> bool {
        let ready = self.connection.mark_ready(generation);
        if ready {
            self.hold.clear();
            self.session.background_requested = false;
            self.microphone.set_control_ready(true);
        }
        ready
    }

    pub fn note_setup_failed(&mut self, generation: Generation, reason: FailReason, now: MonoMs) {
        let intent_valid = self.connection_intended();
        let stage = self.connection.stage();
        self.connection.setup_failed(generation, reason, now, intent_valid);
        eprintln!(
            "fleetpodsd: setup failure generation={} stage={} reason={} intent={} next={} attempt={}",
            generation.0, stage.wire(), reason.label(), intent_valid,
            self.connection.stage().wire(), self.connection.retry().0
        );
    }

    fn evicted_while_playing(&self, now: Clock) -> bool {
        let fleet_laptop = self
            .pod_peers
            .iter()
            .any(|peer| Some(*peer) != self.local_address && self.membership.contains(*peer));
        self.output.wants_output()
            && self.audio.local_playing()
            && !fleet_laptop
            && !self.routing.phase().busy()
            && !self.connection.apple_reconnect()
            && !self.radio_quiet()
            && self.connection.interrupt_reason() != Some(InterruptReason::Disconnect)
            && self.preferred_connection_allowed()
            && !self.outside_device_playing(now)
            && self
                .session
                .rejoined_at
                .is_none_or(|at| now.mono.saturating_since(at) >= REJOIN_WINDOW_MS)
    }

    fn plan_rejoin(&mut self, players: Vec<String>, now: MonoMs) {
        eprintln!("fleetpodsd: the pods dropped this laptop mid-playback; rejoining in {REJOIN_DELAY_MS} ms");
        self.session.rejoined_at = Some(now);
        self.session.rejoin = Some(Rejoin {
            phase: RejoinPhase::Waiting { at: now.saturating_add(REJOIN_DELAY_MS) },
            players,
        });
    }

    fn advance_rejoin(&mut self, now: Clock) {
        let Some(rejoin) = &self.session.rejoin else {
            return;
        };
        match rejoin.phase {
            RejoinPhase::Waiting { at } if now.mono.0 < at.0 => return,
            RejoinPhase::Opened { until } if now.mono.0 < until.0 => return,
            RejoinPhase::Opened { .. } => {
                eprintln!("fleetpodsd: rejoin gave up; the AirPods link did not come back");
                self.session.rejoin = None;
                return;
            }
            RejoinPhase::Waiting { .. } => {}
        }
        let cancel = if self.output.wants_output() {
            Some("a newer play took over")
        } else if self.routing.phase().busy() || self.connection.apple_reconnect() {
            Some("routing in progress")
        } else if self.radio_quiet()
            || self.connection.interrupt_reason() == Some(InterruptReason::Disconnect)
        {
            Some("link unavailable")
        } else if !self.preferred_connection_allowed() {
            Some("another laptop is preferred")
        } else if self.outside_device_playing(now) {
            Some("a device outside the fleet is playing")
        } else if self.accessory.playback_blocked() {
            Some("the selected accessory is not available for playback")
        } else {
            None
        };
        if let Some(reason) = cancel {
            eprintln!("fleetpodsd: rejoin cancelled: {reason}");
            self.session.rejoin = None;
            return;
        }
        if let Some(rejoin) = &mut self.session.rejoin {
            rejoin.phase = RejoinPhase::Opened { until: now.mono.saturating_add(REJOIN_WINDOW_MS) };
        }
        if self.connection.stage() == Stage::Ready {
            self.claim_rejoin(now);
        } else if !self.connection.stage().is_opening() {
            eprintln!("fleetpodsd: rejoining the AirPods alongside the device that took this link");
            self.hold.clear_slot_loss();
            self.routing.claim_audio();
            self.open_connection(now.mono);
        }
    }

    fn reconnect_preferred(&mut self, now: Clock) {
        let available = self.accessory.connection_available(now.mono);
        self.activity_preference.observe_availability(available, now.mono);
        if self.connection.stage() != Stage::Ready
            && !self.preferred_connection_allowed()
            && !self.connection.apple_reconnect()
        {
            self.cancel_connection_attempt(ConnectionHold::Superseded);
            self.session.claim = PlaybackClaim::Idle;
            if self.output.wants_output() {
                self.release_preference(now);
            }
            return;
        }
        if !available
            || self.connection.interrupt_reason() == Some(InterruptReason::Disconnect)
            || self.radio_quiet()
            || self.keyring_locked
            || !matches!(self.connection.stage(), Stage::Idle | Stage::Waiting | Stage::Interrupted)
            || self.routing.phase().busy()
            || self.connection.apple_reconnect()
            || self.outside_device_playing(now)
            || self.hold.passive_blocked(now.mono)
        {
            return;
        }
        let (Some(record), Some(local)) = (self.preferred_connector(), self.local_address) else {
            return;
        };
        if self.wake_can_open(now) && self.activity_preference.take_wake(record, local, now.mono) {
            self.connection.prepare();
            self.session.background_requested = true;
            self.begin_background_open(now);
        }
    }

    pub(super) fn desk_idle(&mut self, idle: bool, observed_at: UnixMs, now: Clock) -> Response {
        let Some(age) = now.unix.0.checked_sub(observed_at.0) else {
            return Response::line("ignored");
        };
        if age > INPUT_INTENT_MS || age > now.mono.0 {
            return Response::line("ignored");
        }
        self.note_desk(idle, MonoMs(now.mono.0 - age));
        Response::line("ok")
    }

    fn note_desk(&mut self, idle: bool, at: MonoMs) {
        if self.session.desk.is_none_or(|(_, seen)| at >= seen) {
            self.session.desk = Some((idle, at));
        }
    }

    fn desk_idle_at(&self, at: MonoMs) -> bool {
        self.session.desk.is_some_and(|(idle, since)| idle && since <= at)
    }

    fn note_unworn_play(&mut self, service: &str, now: Clock) {
        if self.connection.stage() == Stage::Ready
            && self.accessory.wearing() == Some(false)
            && self.desk_idle_at(now.mono)
        {
            self.session.unworn_play = Some((service.to_string(), now.mono));
        }
    }

    fn pause_unworn_play(&mut self, now: Clock) {
        let Some((_, at)) = &self.session.unworn_play else {
            return;
        };
        if now.mono.saturating_since(*at) < UNWORN_PLAY_GRACE_MS {
            return;
        }
        let Some((player, at)) = self.session.unworn_play.take() else {
            return;
        };
        if !self.desk_idle_at(at)
            || self.accessory.wearing() != Some(false)
            || !self.audio.player_playing(&player)
        {
            return;
        }
        eprintln!(
            "fleetpodsd: player {player:?} started by the {} off the body at an idle desk; pausing it",
            self.accessory.model.display_name()
        );
        self.effects.pause_players.push(player);
    }

    fn wake_can_open(&self, now: Clock) -> bool {
        self.preferred_connection_allowed()
            && self.config.accessory.is_some()
            && !self.radio_quiet()
            && self.connection_hold(now.mono).is_none()
            && self.accessory.connection_available(now.mono)
    }

    pub(super) fn activity(&mut self, observed_at: Option<UnixMs>, now: Clock) -> Response {
        let reported = observed_at.is_some();
        let observed_at = observed_at.unwrap_or(now.unix);
        let Some(age) = now.unix.0.checked_sub(observed_at.0) else {
            return Response::line("ignored");
        };
        if age > INPUT_INTENT_MS || age > now.mono.0 {
            return Response::line("ignored");
        }
        let input = MonoMs(now.mono.0 - age);
        if reported && self.session.last_input_at.is_some_and(|previous| input <= previous) {
            return Response::line("ignored");
        }
        self.session.last_input_at = Some(input);
        self.note_desk(false, input);
        if reported && self.session.yield_pause_at.is_some_and(|yielded| input <= yielded) {
            return Response::line("ignored");
        }
        self.remember_activity(Clock { mono: input, unix: observed_at });
        if self.config.accessory.is_none()
            || self.radio_quiet()
            || !self.enforce_connection_admission(now.mono)
            || self.routing.phase().busy()
            || self.connection.apple_reconnect()
            || self.connection.stage().is_opening()
            || self.connection.stage() == Stage::Retrying
        {
            return Response::line("ignored");
        }
        if self.connection.stage() == Stage::Ready {
            self.activity_at = Some(input);
            return Response::line(if self.claim_idle_on_activity(now) {
                "accepted"
            } else {
                "ignored"
            });
        }
        if self.outside_device_playing(now) {
            eprintln!("fleetpodsd: activity ignored while a device outside the fleet plays on the AirPods");
            return Response::line("ignored");
        }
        if self.hold.outside_playing_blocks_input(now.mono) {
            eprintln!(
                "fleetpodsd: activity ignored while the playing device that took this laptop's connection holds it"
            );
            return Response::line("ignored");
        }
        if self.hold.slot_held(now.mono) {
            eprintln!("fleetpodsd: activity ignored while a yielded slot is held");
            return Response::line("ignored");
        }
        let target = self.activity_target(now);
        if matches!(target, ActivityTarget::One(_)) {
            self.hold.owner_landed();
        } else if self.hold.owner_blocked(now.mono) {
            eprintln!("fleetpodsd: activity ignored while the audio owner reconnects first");
            return Response::line("ignored");
        }
        match target {
            ActivityTarget::Several => Response::line("ignored"),
            ActivityTarget::One(peer) => {
                self.connection.prepare();
                match self.routing.start(peer) {
                    crate::fleet::route::Start::Sent { .. }
                    | crate::fleet::route::Start::Duplicate => {
                        self.session.background_requested = true;
                        Response::line("accepted")
                    }
                    crate::fleet::route::Start::Busy => Response::line("ignored"),
                }
            }
            ActivityTarget::None => {
                self.connection.prepare();
                self.open_background_connection(now);
                Response::line("accepted")
            }
        }
    }

    fn background_connection_allowed(&self, now: MonoMs) -> bool {
        self.preferred_connection_allowed()
            && self.config.accessory.is_some()
            && !self.radio_quiet()
            && self.connection.interrupt_reason() != Some(InterruptReason::Disconnect)
            && self.accessory.connection_available(now)
    }

    fn open_background_connection(&mut self, now: Clock) {
        self.session.background_requested = self.background_connection_allowed(now.mono);
        if self.session.background_requested {
            self.begin_background_open(now);
        }
    }

    fn begin_background_open(&mut self, now: Clock) {
        self.routing.clear_failure();
        self.hold.clear_displacement();
        self.open_connection(now.mono);
        eprintln!("fleetpodsd: activity opening the background control connection");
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
        let requested = self.lifecycle.link_requested(self.connection.generation());
        if self.connection.interrupt_reason() != Some(InterruptReason::Disconnect)
            && self.connection.wait_for_request()
        {
            self.effects.drop_link |= requested || matches!(hold, ConnectionHold::Stowed);
            if !matches!(hold, ConnectionHold::Superseded) {
                self.drop_reports();
            }
        }
        let cancel_routing = match hold {
            ConnectionHold::Superseded => matches!(
                self.routing.phase(),
                Phase::WaitingAdmission | Phase::Connecting | Phase::WaitingCompletion
            ),
            _ => self.routing.phase().busy(),
        };
        if cancel_routing {
            self.routing.restart();
            self.pending_admission = None;
        }
    }

    pub(super) fn enforce_connection_admission(&mut self, now: MonoMs) -> bool {
        let Some(hold) = self.connection_hold(now) else { return true };
        self.cancel_connection_attempt(hold);
        false
    }

    fn advance_deferred_claim(&mut self, now: Clock) {
        if let PlaybackClaim::Deferred(at) = self.session.claim {
            if now.mono.saturating_since(at) > 30_000 || !self.audio.local_playing() {
                self.session.claim = PlaybackClaim::Idle;
            } else if !self.accessory.playback_blocked()
                && self.preferred_connection_allowed()
                && self.accessory.playback_available(now.mono)
            {
                self.session.claim = PlaybackClaim::Idle;
                self.claim_playback(now);
                if self.output.wants_output()
                    && self.session.link_ready_at.is_some_and(|ready| {
                        now.mono.saturating_since(ready) < SETUP_CLAIM_SETTLE_MS
                    })
                {
                    self.session.setup_claim_at = Some(now.mono);
                }
            }
        }
    }

    fn connection_intended(&self) -> bool {
        self.session.background_requested
            || self.routing.intent() == crate::fleet::route::Intent::Claim
            || matches!(
                self.routing.phase(),
                crate::fleet::route::Phase::Connecting
                    | crate::fleet::route::Phase::WaitingCompletion
            )
    }

    fn tick_connection(&mut self, now: Clock) {
        if self.enforce_connection_admission(now.mono) && !self.radio_quiet() {
            let resume_existing = self.preferred_connection_allowed()
                && self.connection.bluez() == Some(true)
                && self
                    .connection
                    .interrupt_reason()
                    .is_some_and(InterruptReason::is_service_outage);
            self.connection.on_tick(now.mono, self.connection_intended() || resume_existing);
        }
    }

    fn can_open_link(&self, now: MonoMs) -> bool {
        (self.preferred_connection_allowed() || self.connection.apple_reconnect())
            && !self.pairing_elsewhere(now)
            && self.connection.may_open(now)
    }

    fn fail_reconnect(&mut self, reason: &'static str, now: Clock) {
        self.session.background_requested = false;
        self.seat.note_failure(reason, now);
        if self.background_connection_allowed(now.mono)
            && !self.accessory.playback_blocked()
            && self.enforce_connection_admission(now.mono)
        {
            self.session.background_requested = matches!(
                self.connection.reopen_background(now.mono),
                crate::pods::link::Claim::Started(_)
            );
        }
    }

    fn advance_reconnect(&mut self, now: Clock) {
        use crate::pods::reconnect::Advance;
        let peers_left = self.reconnect_peers().is_empty();
        match self.connection.advance_reconnect(now.mono, !self.audio.local_playing(), peers_left) {
            Advance::None => {}
            Advance::SendRequests => self.send_reconnect_requests(),
            Advance::DropLink => self.effects.drop_link = true,
            Advance::Rejoin => {
                self.session.background_requested = true;
            }
            Advance::Done => self.seat.note_reconnected(now),
            Advance::Fail(reason) => self.fail_reconnect(reason, now),
        }
    }

    fn route_owned_playback(&mut self, new_stream: bool, now: Clock) {
        if !self.automatic_playback_allowed() {
            return;
        }
        if new_stream && self.accessory.playback_blocked() {
            self.return_to_speakers(now);
            return;
        }
        if self.config.accessory.is_none()
            || self.output.wants_output()
            || self.connection.stage() != Stage::Ready
            || self.audio.yielded()
            || self.accessory.playback_blocked()
            || (!new_stream
                && (!self.accessory.model.is_headset()
                    || !self.audio.local_playing()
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
        self.claim_seat(now);
        eprintln!("fleetpodsd: routing playback through already-owned AirPods");
    }

    pub(crate) fn attach_available(&mut self, generation: Generation, now: MonoMs) {
        if !self.preferred_connection_allowed() {
            if generation == self.connection.generation()
                && self.connection.bluez() == Some(true)
                && self.connection.stage() != Stage::Ready
            {
                self.effects.drop_link = true;
            }
            return;
        }
        if self.hold.passive_blocked(now) {
            return;
        }
        if generation != self.connection.generation()
            || !matches!(self.connection.stage(), Stage::Idle | Stage::Waiting)
            || self.connection.bluez() != Some(true)
            || self.routing.phase().busy()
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
            .map(|at| at.saturating_add(crate::pods::link::CASE_WAKE_GRACE_MS))
            .unwrap_or(now);
        self.connection.claim_after(now, not_before);
    }

    pub(crate) fn free_slot(&mut self, peer: Address, now: Clock) {
        if self.local_address == Some(peer) || self.connection.apple_reconnect() {
            return;
        }
        let known = self.membership.contains(peer) || self.selected.peers_seated.contains(&peer);
        if !known {
            return;
        }
        self.step_back(now);
        self.effects.drop_link = true;
        self.hold.hold_slot(now.mono.saturating_add(SLOT_HOLD_MS));
    }

    pub(super) fn claim_handoff(&mut self, now: Clock) -> Response {
        self.remember_activity(now);
        if self.routing.phase().busy() && self.routing.phase() != Phase::WaitingCompletion {
            return Response::line("fleet_routing_busy");
        }
        let linked = self.connection.socket_up() == Some(true);
        let packet = if linked {
            if self.selected.priority_until.is_some() {
                return Response::line("request_pending");
            }
            let Some(local) = self.local_address else {
                return Response::line("control_unavailable");
            };
            let Some(packet) = crate::pods::setup::priority(local, None) else {
                return Response::line("invalid_priority_pair");
            };
            Some(packet)
        } else {
            None
        };
        self.claim_seat_user(now);
        if let Some(packet) = packet {
            self.queue_priority(packet, now);
            return Response::line("written_waiting_for_ack");
        }
        self.open_connection(now.mono);
        Response::line("queued")
    }

    pub(super) fn connect(&mut self, now: Clock) -> Response {
        self.remember_activity(now);
        if self.pairing_elsewhere(now.mono) {
            self.cancel_connection_attempt(ConnectionHold::Pairing);
            return Response::line("error: AirPods are in pairing mode; finish pairing first");
        }
        if self.connection.apple_reconnect() {
            return Response::line("error: reconnect already in progress");
        }
        if self.routing.phase().busy() {
            if self.routing.phase() == Phase::WaitingCompletion
                && self.routing.queue_claim_until_route_lands()
            {
                self.session.manual_output = false;
                return Response::line("accepted");
            }
            return Response::line("error: fleet routing in progress");
        }
        if self.config.accessory.is_none() {
            return Response::line("error: no paired AirPods address");
        }
        self.hold.clear_displacement();
        self.session.manual_output = false;
        self.routing.claim_audio();
        self.open_connection(now.mono);
        Response::line("accepted")
    }

    pub(crate) fn link_failed(&mut self, generation: Generation, busy: bool, now: Clock) {
        if generation != self.connection.generation() {
            return;
        }
        if self.connection.apple_reconnect_releasing() {
            self.connection.note_socket(false, generation);
            return;
        }
        if !busy && !self.output.holding_takeover() {
            self.output.fail_acquisition();
        }
        let reason = if busy { FailReason::Busy } else { FailReason::Transport };
        self.note_setup_failed(generation, reason, now.mono);
    }

    pub(crate) fn control_socket_changed(&mut self, up: bool, generation: Generation, now: Clock) {
        if generation != self.connection.generation() {
            return;
        }
        let was_ready = self.connection.stage() == Stage::Ready;
        let released_audio = !self.output.wants_output() && self.audio.yielded();
        let evicted = !up && was_ready && self.evicted_while_playing(now);
        self.note_socket(up, generation, now.mono);
        if up {
            self.begin_setup(generation, now);
        } else {
            if was_ready
                && !released_audio
                && !self.routing.phase().busy()
                && !self.connection.apple_reconnect()
            {
                self.step_back(now);
                if evicted {
                    let players = self.effects.pause_players.clone();
                    self.plan_rejoin(players, now.mono);
                }
            }
        }
    }

    pub(super) fn claim_seat(&mut self, now: Clock) {
        if !self.automatic_playback_allowed() {
            return;
        }
        let intent = self.seat.claim(now);
        self.apply_claim(intent);
        self.output.extend_takeover(now.mono);
    }

    pub(super) fn claim_seat_user(&mut self, now: Clock) {
        self.session.manual_output = false;
        let intent = self.seat.claim_user(now);
        self.apply_claim(intent);
        self.output.extend_takeover(now.mono);
    }

    fn apply_claim(&mut self, intent: SeatIntent) {
        debug_assert_eq!(intent, SeatIntent::Claim);
        self.session.claim = PlaybackClaim::Active;
        self.session.intent_until = None;
        self.session.intent_paused.clear();
        self.session.clear_claim_timers();
        self.session.clear_stem_resume();
        self.session.clear_yield_guard();
        self.session.retire_player_work();
        self.session.resumed_players.clear();
        self.lifecycle.reset_audio();
        self.routing.claim_audio();
        self.output.claim();
        self.audio.clear_yield();
    }

    pub(crate) fn roster_intent(&self, now: Clock) -> bool {
        let pending = match self.session.claim {
            PlaybackClaim::Active => true,
            PlaybackClaim::Deferred(at) => now.mono.saturating_since(at) <= INTENT_AIR_MS,
            PlaybackClaim::Idle => false,
        };
        pending
            && self.accessory.ownership.as_fresh() != Some(&true)
            && !self.accessory.playback_blocked()
    }

    pub(crate) fn note_fleet_intent(&mut self, reporter: Address, now: Clock) {
        if self.session.intent_until.is_some()
            || self.accessory.ownership.as_fresh() != Some(&true)
            || self.connection.stage() != Stage::Ready
            || self.seat.user_intent_fresh(now.mono)
        {
            return;
        }
        eprintln!(
            "fleetpodsd: fleet playback intent from {reporter}; stepping back ahead of its claim"
        );
        self.session.intent_paused = self.audio.playing_players();
        self.session.intent_until = Some(now.mono.saturating_add(INTENT_HOLD_MS));
        self.session.release_output_until = Some(now.mono.saturating_add(RELEASE_OUTPUT_MS));
        self.step_back(now);
    }

    fn expire_intent_hold(&mut self, now: Clock, effects: &mut Vec<Effect>) {
        let Some(until) = self.session.intent_until else {
            return;
        };
        if self.accessory.ownership.as_fresh() == Some(&false) {
            self.session.intent_until = None;
            self.session.intent_paused.clear();
            return;
        }
        if now.mono.0 < until.0 {
            return;
        }
        self.session.intent_until = None;
        let players = std::mem::take(&mut self.session.intent_paused);
        if !players.is_empty() {
            eprintln!("fleetpodsd: fleet intent expired without a claim; resuming local players");
            self.session.record_resumed(&players, now.mono);
            effects.push(Effect::ResumePlayers(players));
        }
    }

    pub(crate) fn step_back(&mut self, now: Clock) {
        self.session.yield_pause_at = Some(now.mono);
        self.session.rejoin = None;
        self.session.background_requested = false;
        self.session.claim = PlaybackClaim::Idle;
        self.release_playback(Release::Handoff, now);
    }

    fn release_playback(&mut self, how: Release, now: Clock) {
        self.lifecycle.reset_audio();
        self.session.retire_player_work();
        self.session.resume_output_on_grant = false;
        self.routing.release_audio();
        let pause = matches!(how, Release::Handoff);
        if !matches!(how, Release::AwaitAvailability) {
            self.session.claim = PlaybackClaim::Idle;
            self.session.clear_claim_timers();
            self.session.clear_stem_resume();
            self.session.resumed_players.clear();
            if !pause {
                self.session.clear_yield_guard();
            }
        }
        match how {
            Release::Handoff => {
                self.output.handoff(self.config.accessory, self.last_graph.as_ref(), now.mono);
            }
            Release::Speakers | Release::AwaitAvailability => self.output.return_to_speakers(),
            Release::Preference => self.output.release(),
        }
        match how {
            Release::AwaitAvailability => return,
            _ => {
                let intent = self.seat.step_back(now);
                debug_assert_eq!(intent, SeatIntent::Release);
            }
        }
        let players = if matches!(how, Release::Speakers) {
            self.audio.step_aside()
        } else {
            self.audio.yield_playback()
        };
        if pause {
            self.session.yield_paused.clone_from(&players);
            if !players.is_empty() {
                self.effects.pause_players = players;
            }
        }
    }

    fn release_preference(&mut self, now: Clock) {
        self.release_playback(Release::Preference, now);
    }

    pub(super) fn queue_resume(&mut self, players: Vec<String>) {
        for player in players {
            if !self.session.resume_players.contains(&player) {
                self.session.resume_players.push(player);
            }
        }
    }

    pub(super) fn disconnect_session(&mut self, now: Clock) {
        self.session.rejoin = None;
        self.effects.drop_link = true;
        self.interrupt(InterruptReason::Disconnect, now);
    }

    pub(super) fn release(&mut self, now: Clock) -> Response {
        self.activity_at = None;
        self.idle_claimed = None;
        if self.routing.phase().busy() {
            return Response::line("fleet_routing_busy");
        }
        self.step_back(now);
        Response::line("ok")
    }

    pub(super) fn reconnect_peer(&mut self, now: Clock) -> Response {
        if self.bluetooth_bonded == Some(false) {
            return Response::line("error: Bluetooth pairing was not saved. Pair the AirPods again before reconnecting.");
        }
        if self.routing.phase().busy() {
            return Response::line("error: fleet routing in progress");
        }
        match self.connection.begin_apple_reconnect(now.mono) {
            Ok(()) => {
                self.session.background_requested = false;
                self.session.claim = PlaybackClaim::Idle;
                self.release_playback(Release::Handoff, now);
                Response::line("accepted")
            }
            Err(message) => Response::line(message.trim_end()),
        }
    }

    fn return_to_speakers(&mut self, now: Clock) {
        eprintln!(
            "fleetpodsd: {} cannot take playback (wear={:?}); playing on the speakers",
            self.accessory.model.display_name(),
            self.accessory.wearing()
        );
        self.release_playback(Release::Speakers, now);
    }

    pub(crate) fn follow_removal(&mut self, now: Clock) {
        const REMOVAL_SETTLE_MS: u64 = 1_000;
        let settled = matches!(self.selected.worn, Some((false, since))
            if now.mono.saturating_since(since) >= REMOVAL_SETTLE_MS);
        if !settled || !self.accessory.playback_blocked() || !self.output.wants_output() {
            return;
        }
        self.session.moved_off_ear = true;
        self.return_to_speakers(now);
        let players = self.audio.release_ear_pause();
        if !players.is_empty() {
            eprintln!("fleetpodsd: resuming {players:?} on the speakers");
            self.effects.resume_players.extend(players);
        }
    }

    pub(crate) fn claim_playback(&mut self, now: Clock) {
        if !self.automatic_playback_allowed() {
            return;
        }
        self.activity_at = None;
        self.session.stem_loss_at = None;
        self.session.stem_peer = None;
        self.session.stem_claims_sent = 0;
        let candidate = self
            .tracked
            .iter()
            .find(|(address, report)| {
                self.membership.accessory_keys_ready(**address) && report.wearing() == Some(true)
            })
            .map(|(address, _)| *address)
            .or_else(|| {
                self.tracked
                    .iter()
                    .find(|(_, report)| report.bluez_connected)
                    .map(|(address, _)| *address)
            });
        if let Some(candidate) = candidate {
            self.maybe_promote(candidate, now);
        }
        if self.pairing_elsewhere(now.mono) {
            self.cancel_connection_attempt(ConnectionHold::Pairing);
            return;
        }
        if self.accessory.playback_blocked() {
            self.return_to_speakers(now);
            self.session.claim = PlaybackClaim::Deferred(now.mono);

            return;
        }
        if !self.accessory.playback_available(now.mono)
            && (self.accessory.model == crate::types::Model::Unknown
                || (self.connection.stage() != Stage::Ready
                    && self.connection.bluez() == Some(false)))
        {
            self.session.claim = PlaybackClaim::Deferred(now.mono);
            self.release_playback(Release::AwaitAvailability, now);

            return;
        }
        self.session.claim = PlaybackClaim::Idle;
        if self.config.accessory.is_none() {
            return;
        }
        if self.routing.phase().busy() && self.connection.stage() != Stage::Ready {
            self.session.resume_output_on_grant = true;
            self.claim_seat(now);
            self.seat.note_claim(self.accessory.ownership.at());

            return;
        }
        self.session.resume_output_on_grant = self.connection.stage() == Stage::Ready
            && (self.seat.yielded()
                || self.accessory.ownership.as_fresh() == Some(&false)
                || self.accessory.source.as_fresh().is_some_and(|source| !source.local));
        self.claim_seat(now);
        self.open_connection(now.mono);
        self.seat.note_claim(self.accessory.ownership.at());

        if self.connection.stage() == Stage::Ready {
            self.request_playback_ownership(now);
        }
    }

    pub(super) fn drop_reports(&mut self) {
        self.roster_probe = None;
        self.roster_probe_after = None;
        self.session.resume_output_on_grant = false;
        self.session.ownership_loss_at = None;
        self.session.stem_loss_at = None;
        self.session.stem_peer = None;
        self.session.stem_claims_sent = 0;
        self.session.clear_claim_timers();
        self.session.clear_stem_resume();
        self.session.clear_yield_guard();
        self.session.link_ready_at = None;
        self.session.resumed_players.clear();
        self.selected.priority_until = None;
        self.end_capture();
        self.microphone.set_control_ready(false);
        self.accessory.drop_control_reports();
        self.peer_playback.clear();
        self.idle_claimed = None;
        self.activity_at = None;
        self.pod_peers.clear();
        self.pod_peers_known = false;
        self.pod_peers_at = None;
    }

    pub fn interrupt(&mut self, reason: InterruptReason, now: Clock) {
        self.session.background_requested = false;
        self.session.intent_until = None;
        self.session.intent_paused.clear();
        self.connection.interrupt(reason);
        self.drop_reports();
        if reason == InterruptReason::Disconnect {
            self.step_back(now);
        }
        if reason.resets_fleet_routing() {
            self.routing.restart();
            self.pending_admission = None;
            if self.peers.has_air() {
                self.roster_dirty = true;
            }
            self.peers.invalidate();
        }
    }

    fn claim_rejoin(&mut self, now: Clock) {
        if !self
            .session
            .rejoin
            .as_ref()
            .is_some_and(|rejoin| matches!(rejoin.phase, RejoinPhase::Opened { .. }))
        {
            return;
        }
        let Some(Rejoin { players, .. }) = self.session.rejoin.take() else {
            return;
        };
        if self.outside_device_playing(now) {
            eprintln!("fleetpodsd: rejoin cancelled: a device outside the fleet is playing");
            return;
        }
        eprintln!("fleetpodsd: rejoined the AirPods; resuming {players:?}");
        self.claim_seat(now);
        self.queue_resume(players);
    }

    fn output_running(&self) -> bool {
        self.config.accessory.is_some_and(|address| self.output_health.running(address))
    }

    fn playback_running(&self) -> bool {
        self.selected.transport_active && self.output_running()
    }

    fn lifecycle_facts(&self, now: MonoMs) -> crate::pods::lifecycle::Facts<'_> {
        crate::pods::lifecycle::Facts {
            accessory: self.config.accessory,
            generation: self.connection.generation(),
            control: self.connection.stage(),
            bluetooth: self.connection.bluez(),
            may_open: self.can_open_link(now),
            intent: if self.output.wants_output() {
                crate::pods::lifecycle::Intent::TakeAudio
            } else {
                crate::pods::lifecycle::Intent::JoinInBackground
            },
            early_audio_allowed: self.preferred_connection_allowed(),
            graph: self.last_graph.as_ref(),
            selected_codec: self.audio.selected(),
            routed: self.audio.routed(),
            recovering: self.output.recovering(),
            output_running: self.output_running(),
            transport_active: self.selected.transport_active,
        }
    }

    pub(super) fn advance_connection_tasks(&mut self, now: MonoMs) -> Vec<crate::step::Effect> {
        use crate::pods::lifecycle::Action;
        use crate::step::Effect;
        let mut lifecycle = std::mem::take(&mut self.lifecycle);
        let previous = lifecycle.progress().state;
        let actions = lifecycle.advance(&self.lifecycle_facts(now), now);
        let progress = lifecycle.progress();
        if previous != progress.state {
            eprintln!(
                "fleetpodsd: connection lifecycle {} -> {} waiting_for={}",
                previous.wire(),
                progress.state.wire(),
                progress.waiting_for
            );
        }
        self.lifecycle = lifecycle;
        let Some(accessory) = self.config.accessory else { return Vec::new() };
        actions
            .into_iter()
            .map(|action| match action {
                Action::OpenLink(generation) => {
                    eprintln!(
                        "fleetpodsd: opening control generation={} attempt={} background={}",
                        generation.0,
                        self.connection.retry().0,
                        self.session.background_requested
                    );
                    if !self.session.background_requested {
                        if let Some(peer) = self.selected.peers_seated.first().copied() {
                            self.request_route(peer);
                        }
                    }
                    Effect::OpenLink { generation }
                }
                Action::ConnectAudio(id) => {
                    eprintln!("fleetpodsd: requesting audio profile {id:?}");
                    Effect::ConnectTransport { accessory, id }
                }
                Action::CompleteProfiles(id) => {
                    eprintln!("fleetpodsd: completing hands-free setup {id:?}");
                    Effect::ConnectHandsfree { accessory, id }
                }
                Action::SelectCodec { id, card, profile } => {
                    Effect::SelectProfile { id, card, profile }
                }
            })
            .collect()
    }

    pub(crate) fn note_transport_reply(
        &mut self,
        id: crate::pods::lifecycle::RequestId,
        reply: crate::step::TransportReply,
        now: MonoMs,
    ) {
        if self.lifecycle.note_audio(id, reply, now)
            && reply == crate::step::TransportReply::Connected
        {
            self.output.extend_takeover(now);
        }
    }

    pub(crate) fn note_profile(
        &mut self,
        id: crate::pods::lifecycle::RequestId,
        ok: bool,
        now: Clock,
    ) {
        if self.lifecycle.note_codec(id, ok, now.mono) && !ok {
            self.seat.note_failure_if_empty("profile was not selected", now);
        }
    }

    pub(crate) fn wants_local_confirm(&self, now: MonoMs) -> bool {
        self.seat.wants_local_confirm(
            self.output.wants_output(),
            self.audio.local_playing() || !self.session.resume_players.is_empty(),
            self.audio.yielded(),
            &self.accessory.ownership,
            now,
        )
    }

    pub(crate) fn emit_ownership_claim(&mut self, reason: ClaimReason) {
        match reason {
            ClaimReason::Playback => {
                eprintln!("fleetpodsd: claiming AirPods audio on the existing control link")
            }
            ClaimReason::IdleActivity => {
                eprintln!("fleetpodsd: claiming idle AirPods ownership on desktop activity")
            }
            ClaimReason::OwnershipReassert => eprintln!(
                "fleetpodsd: local playback paused while owning the AirPods; re-asserting ownership"
            ),
            ClaimReason::StemContest => {}
        }
        self.effects.control_out.push((self.connection.generation(), setup::ownership(true)));
    }

    fn request_playback_ownership(&mut self, now: Clock) -> bool {
        if !self.wants_local_confirm(now.mono) {
            return false;
        }
        self.emit_ownership_claim(ClaimReason::Playback);
        self.session.claim_sent_at = Some(now.mono);
        true
    }

    pub(crate) fn control_ready(&mut self, generation: Generation, now: Clock) {
        if !self.mark_control_ready(generation) {
            return;
        }

        if let Some(peer) = self.selected.peers_seated.first().copied() {
            self.note_alongside(peer, now.unix);
        }
        self.session.link_ready_at = Some(now.mono);
        self.output.extend_takeover(now.mono);
        self.claim_rejoin(now);
        if self.output.wants_output() {
            self.seat.note_claim(self.accessory.ownership.at());
        }
        if self.request_playback_ownership(now) {
            self.session.setup_claim_at = Some(now.mono);
        }
        self.flush_settings();
        self.effects.announce_dirty = true;
    }

    pub(crate) fn observe_ownership(&mut self, local: bool, now: Clock) {
        eprintln!(
            "fleetpodsd: media event source=airpods ownership_local={local} mono_ms={}",
            now.mono.0
        );
        let was_local = self.accessory.ownership.as_fresh() == Some(&true);
        if !local && was_local && self.audio.local_playing() && self.output.wants_output() {
            self.session.ownership_loss_at = Some(now.mono);
        }
        self.note_ownership(local, now.mono);
        if local {
            self.session.ownership_loss_at = None;
            self.session.clear_claim_timers();
            self.session.clear_yield_guard();
        }
        if !local {
            self.session.rearm_after_loss = true;
            self.session.stem_paused = None;
            self.session.stem_resume_at = None;
            self.yield_to_remote_report(now);
        }
        self.effects.announce_dirty = true;
    }

    fn outside_owner(&self, now: Clock) -> Option<Address> {
        let peer = match self.resolved(now).holder {
            crate::audio::seat::Holder::Remote { address: Some(peer), .. } => Some(peer),
            crate::audio::seat::Holder::Remote { address: None, .. } => {
                self.accessory.remote_address.as_fresh().copied()
            }
            _ => None,
        }?;
        (self.local_address != Some(peer) && !self.membership.contains(peer)).then_some(peer)
    }

    fn note_stem_context(&mut self, peer: Address, now: Clock) {
        self.session.stem_loss_at = Some(now.mono);
        self.session.stem_peer = Some(peer);
        self.session.stem_claims_sent = 0;
    }

    pub(crate) fn contest_started_outside_playback(
        &mut self,
        peer: Address,
        playing: bool,
        now: Clock,
    ) {
        if !playing
            || self.session.stem_peer != Some(peer)
            || self.session.stem_claims_sent >= STEM_CONTEST_MAX_CLAIMS
        {
            return;
        }
        let Some(loss_at) = self.session.stem_loss_at else {
            return;
        };
        if now.mono.saturating_since(loss_at) > STEM_CONTEST_WINDOW_MS {
            self.session.stem_loss_at = None;
            self.session.stem_peer = None;
            self.session.stem_claims_sent = 0;
            return;
        }
        if self.connection.stage() != Stage::Ready || self.audio.local_playing() {
            return;
        }
        self.session.stem_claims_sent += 1;
        eprintln!(
            "fleetpodsd: outside peer {} started {} ms after ownership moved; contesting ownership ({}/{})",
            peer.display(),
            now.mono.saturating_since(loss_at),
            self.session.stem_claims_sent,
            STEM_CONTEST_MAX_CLAIMS
        );
        self.emit_ownership_claim(ClaimReason::StemContest);
    }

    pub(crate) fn observe_source(
        &mut self,
        local: bool,
        kind: u8,
        remote: Option<Address>,
        now: Clock,
    ) {
        eprintln!("fleetpodsd: media event source=airpods audio_local={local} kind={kind} remote={remote:?} mono_ms={}", now.mono.0);
        self.note_source(local, kind, now.mono);
        if local && kind > 0 {
            self.session.resume_output_on_grant = false;
            self.session.rearm_after_loss = false;
        }
        if let Some(address) = remote {
            self.note_remote(address, now.mono);
        }
        if !local && kind > 0 {
            self.yield_to_remote_report(now);
        }
        self.effects.announce_dirty = true;
    }

    fn yield_to_remote_report(&mut self, now: Clock) {
        if self.seat.user_intent_fresh(now.mono) {
            eprintln!("fleetpodsd: holding the seat for an explicit user switch");
            return;
        }
        if self
            .session
            .setup_claim_at
            .is_some_and(|at| now.mono.saturating_since(at) < SETUP_CLAIM_SETTLE_MS)
        {
            if !self.session.yield_pending {
                eprintln!(
                    "fleetpodsd: deferring a remote report until this laptop's claim settles"
                );
            }
            self.session.yield_pending = true;
            return;
        }
        if self.output.wants_output()
            && self
                .session
                .claim_sent_at
                .is_some_and(|at| now.mono.saturating_since(at) < CLAIM_ANSWER_MS)
        {
            if !self.session.yield_pending {
                eprintln!("fleetpodsd: waiting for the pods to answer this laptop's claim");
            }
            self.session.yield_pending = true;
            return;
        }
        if self.connection.stage() == Stage::Ready && self.output.wants_output() {
            let stem_peer =
                if self.audio.local_playing() && self.session.ownership_loss_at.is_some() {
                    self.outside_owner(now)
                } else {
                    None
                };
            self.session.ownership_loss_at = None;
            eprintln!("fleetpodsd: AirPods audio moved remotely; pausing local players");
            self.session.yield_pause_at = Some(now.mono);
            self.step_back(now);
            self.session.release_output_until = Some(now.mono.saturating_add(RELEASE_OUTPUT_MS));
            if let Some(peer) = stem_peer {
                self.note_stem_context(peer, now);
            }
        }
    }
    pub(crate) fn observe_audio_graph(&mut self, graph: &crate::audio::route::Graph, now: Clock) {
        let selected = graph.sinks.iter().find(|sink| sink.name == graph.default_sink);
        let selected_pods = selected.is_some_and(|sink| {
            self.config.accessory.is_some() && sink.address == self.config.accessory
        });
        let changed_between_present_outputs = selected.is_some()
            && self.last_graph.as_ref().is_some_and(|previous| {
                previous.default_sink != graph.default_sink
                    && graph.sinks.iter().any(|sink| sink.name == previous.default_sink)
            });
        if changed_between_present_outputs {
            let own = self.output.own_default(&graph.default_sink, now.mono);
            if self.session.manual_output && selected_pods {
                eprintln!("fleetpodsd: AirPods selected as output; resuming playback claims");
                self.claim_seat_user(now);
            } else if self.output.wants_output()
                && self.audio.routed()
                && !self.output.recovering()
                && !own
                && !selected_pods
                && self.last_graph.as_ref().is_some_and(|previous| {
                    previous.sinks.iter().any(|sink| {
                        sink.name == previous.default_sink
                            && self.config.accessory.is_some()
                            && sink.address == self.config.accessory
                    })
                })
            {
                eprintln!(
                    "fleetpodsd: manual output switch to {}; releasing AirPods playback",
                    graph.default_sink
                );
                self.session.manual_output = true;
                self.session.claim = PlaybackClaim::Idle;
                self.session.rejoin = None;
                self.activity_at = None;
                self.idle_claimed = None;
                self.release_preference(now);
            }
        }
        let started = self.config.accessory.is_some_and(|accessory| {
            crate::audio::route::playback_started(
                self.last_graph.as_ref(),
                graph,
                accessory,
                self.output.source_sink(),
            )
        });
        let has_pods_sink = self.config.accessory.is_some_and(|accessory| {
            graph.sinks.iter().any(|sink| sink.address == Some(accessory))
        });
        let route_stream = started
            && (has_pods_sink || self.audio.local_playing() || self.accessory.playback_blocked());
        self.route_owned_playback(route_stream, now);
        self.last_graph = Some(graph.clone());
    }

    pub(crate) fn automatic_playback_allowed(&self) -> bool {
        !self.session.manual_output
    }

    fn follow_graph(&mut self, graph: &crate::audio::route::Graph, now: Clock) {
        self.last_graph = Some(graph.clone());
        if !self.output.wants_output() && matches!(self.resolved(now).holder, Holder::Remote { .. })
        {
            self.output.return_to_speakers();
        }
        let waiting_for_grant = self.output.wants_output()
            && (self.session.resume_output_on_grant
                || (self.connection.stage() != Stage::Ready && self.routing.phase().busy()));
        let outcome =
            self.output.on_graph(self.config.accessory, graph, waiting_for_grant, now.mono);
        if let Some(failure) = outcome.failure {
            self.output_recovery_failed(failure, now);
        }
        let pods = self.config.accessory.and_then(|address| {
            graph.sinks.iter().find(|sink| sink.address == Some(address)).map(|sink| &sink.name)
        });
        self.output.trace_unrouted(
            outcome.routed,
            &format!(
                "grant_wait={waiting_for_grant} resume_on_grant={} default={:?} pods={pods:?}",
                self.session.resume_output_on_grant, graph.default_sink
            ),
        );
        self.audio.set_routed(outcome.routed);
    }

    pub(crate) fn output_restarted(&mut self, id: u64, ok: bool, now: Clock) {
        if self.output.finish_recovery(id, ok) {
            eprintln!("fleetpodsd: AirPods sink restart {id} completed (ok={ok})");
            if !ok {
                self.output_recovery_failed("audio sink restart failed", now);
            } else {
                self.session.rebuild_pause_until = Some(now.mono.saturating_add(REBUILD_PAUSE_MS));
            }
        }
    }

    pub(crate) fn output_started(&mut self, id: u64, ok: bool, now: Clock) {
        if self.output.finish_start(id, ok) {
            if ok {
                self.session.output_recovery.started(id, now.mono);
            } else if matches!(
                self.session.output_recovery.task.state(),
                TaskState::Confirming { .. }
            ) {
                eprintln!("fleetpodsd: direct output start failed; awaiting the rebuild check");
            } else {
                self.output_recovery_failed("audio output start failed", now);
            }
        }
    }

    fn output_recovery_failed(&mut self, failure: &'static str, now: Clock) {
        self.session.retire_player_work();
        self.session.resumed_players.clear();
        self.session.resume_output_on_grant = false;
        if failure == "audio takeover timed out"
            && self.audio.local_playing()
            && matches!(
                self.connection.stage(),
                Stage::Waiting
                    | Stage::Connecting
                    | Stage::Handshake
                    | Stage::Features
                    | Stage::Notifications
                    | Stage::Retrying
            )
        {
            self.session.claim = PlaybackClaim::Deferred(now.mono);
            self.seat_audio_failure(failure, now);
        } else {
            self.session.claim = PlaybackClaim::Idle;
        }
    }
    pub(crate) fn audio_server_lost(&mut self) {
        self.lifecycle.audio_lost();
        self.last_graph = None;
        self.output.forget_server();
        self.session.retire_player_work();
        self.session.resumed_players.clear();
        self.output_health.forget_server();
        self.audio.set_routed(false);
        self.audio.clear_audible_streams(true);
    }

    pub(crate) fn audible_streams_changed(
        &mut self,
        streams: Vec<crate::audio::play::AudibleStream>,
        now: Clock,
    ) {
        let was_playing = self.audio.local_playing();
        let after_yield = self.audio.yielded();
        if self.audio.update_audible_streams(&streams) {
            eprintln!("fleetpodsd: audible non-MPRIS playback started (after_yield={after_yield})");
            self.remember_activity(now);
            self.claim_playback(now);
            self.effects.announce_dirty = true;
        } else if self.audio.local_playing() != was_playing {
            self.effects.announce_dirty = true;
        }
    }

    pub(crate) fn player_changed(&mut self, service: String, playing: Option<bool>, now: Clock) {
        if playing == Some(false)
            && self.output.wants_output()
            && self.audio.player_playing(&service)
            && (self.output.recovering()
                || self.session.rebuild_pause_until.is_some_and(|until| now.mono.0 < until.0))
        {
            eprintln!("fleetpodsd: player {service:?} paused during the AirPods rebuild; deferring resume until output start");
            self.queue_resume(vec![service.clone()]);
        }
        let was_playing = self.audio.player_playing(&service);
        let after_yield = self.audio.yielded();
        let resumed = playing == Some(true) && self.session.take_resumed(&service, now.mono);
        if self.audio.update_player(&service, playing) && !resumed {
            if self.replay_after_yield(&service, now) {
                self.effects.announce_dirty = true;
                return;
            }
            eprintln!("fleetpodsd: player {service:?} reported new Playing state (after_yield={after_yield})");
            self.remember_activity(now);
            self.claim_playback(now);
            self.note_unworn_play(&service, now);
            self.effects.announce_dirty = true;
        }
        if playing == Some(false)
            && was_playing
            && !self.audio.any_mpris_playing()
            && self.audio.has_audible_streams()
        {
            self.audio.clear_audible_streams(false);
            self.effects.recheck_audio = true;
            self.effects.announce_dirty = true;
        }
        if playing == Some(false) && was_playing && !self.audio.local_playing() {
            self.reassert_ownership_on_pause(&service, now);
        }
        if playing == Some(true)
            && self.session.stem_paused.as_ref().is_some_and(|(name, _)| name == &service)
        {
            self.session.stem_paused = None;
            self.session.stem_resume_at = None;
        }
    }

    fn reassert_ownership_on_pause(&mut self, service: &str, now: Clock) {
        if self.connection.stage() != Stage::Ready
            || !self.output.wants_output()
            || self.accessory.ownership.as_fresh() != Some(&true)
        {
            return;
        }
        self.session.stem_paused = Some((service.to_string(), now.mono));
        self.emit_ownership_claim(ClaimReason::OwnershipReassert);
    }

    pub(crate) fn note_peer_stem_relay(&mut self, peer: Address, playing: bool, now: Clock) {
        if !playing
            || !self.membership.contains(peer)
            || self.accessory.ownership.as_fresh() != Some(&true)
            || self.audio.local_playing()
            || self.session.stem_paused.is_none()
        {
            return;
        }
        self.session.stem_resume_at = Some(now.mono.saturating_add(STEM_RESUME_DELAY_MS));
        eprintln!(
            "fleetpodsd: fleet peer {} started while this laptop owns the AirPods; treating it as a possible stem blip",
            peer.display()
        );
    }

    fn fire_stem_resume(&mut self, now: Clock, effects: &mut Vec<Effect>) {
        let Some(at) = self.session.stem_resume_at else {
            return;
        };
        if now.mono.0 < at.0 {
            return;
        }
        self.session.stem_resume_at = None;
        let Some((player, _)) = self.session.stem_paused.take() else {
            return;
        };
        if self.accessory.ownership.as_fresh() != Some(&true)
            || self.audio.local_playing()
            || self.audio.player_playing(&player)
            || self.session.intent_until.is_some_and(|until| now.mono.0 < until.0)
            || self.peer_playback.keys().any(|peer| {
                self.membership.contains(*peer)
                    && self.remote_playback(*peer, now).is_some_and(|(playing, _)| playing)
            })
        {
            return;
        }
        eprintln!("fleetpodsd: peer stem blip confirmed; resuming paused player {player:?}");
        self.session.record_resumed(std::slice::from_ref(&player), now.mono);
        effects.push(Effect::ResumePlayers(vec![player]));
    }
    fn replay_after_yield(&mut self, service: &str, now: Clock) -> bool {
        let Some(at) = self.session.yield_pause_at else {
            return false;
        };
        let input = self
            .session
            .last_input_at
            .filter(|input| *input > at && now.mono.saturating_since(*input) <= INPUT_INTENT_MS);
        if self.session.yield_paused.iter().any(|name| name == service)
            && self.accessory.ownership.as_fresh() != Some(&true)
            && input.is_none()
        {
            eprintln!(
                "fleetpodsd: player {service:?} toggled by the pods while yielded; keeping it paused"
            );
            self.effects.pause_players.push(service.to_string());
            return true;
        }
        if now.mono.saturating_since(at) > REBOUND_WINDOW_MS {
            self.session.clear_yield_guard();
            return false;
        }
        let remote_playing = match self.resolved(now).holder {
            crate::audio::seat::Holder::Remote { address: None, playing } => {
                playing
                    || self.peer_playback.keys().any(|peer| {
                        self.remote_playback(*peer, now).is_some_and(|(observed, _)| observed)
                    })
            }
            crate::audio::seat::Holder::Remote { playing, .. } => playing,
            _ => false,
        };
        if !remote_playing {
            return false;
        }
        if input.is_some() {
            self.session.clear_yield_guard();
            self.session.last_input_at = None;
            eprintln!(
                "fleetpodsd: player {service:?} played after desktop input; treating it as a press"
            );
            return false;
        }
        eprintln!(
            "fleetpodsd: player {service:?} replayed right after a yield; treating it as a rebound"
        );
        self.effects.pause_players.push(service.to_string());
        true
    }
    fn settle_playback_reports(&mut self, now: Clock) {
        if !self.session.yield_pending {
            return;
        }
        let claim_answered = self
            .session
            .claim_sent_at
            .is_none_or(|at| now.mono.saturating_since(at) >= CLAIM_ANSWER_MS);
        let setup_settled = self
            .session
            .setup_claim_at
            .is_none_or(|at| now.mono.saturating_since(at) >= SETUP_CLAIM_SETTLE_MS);
        if claim_answered && setup_settled {
            self.session.yield_pending = false;
            if self.accessory.ownership.as_fresh() != Some(&true) {
                self.yield_to_remote_report(now);
            }
        }
    }
    fn announce_session(&mut self, now: Clock, effects: &mut Vec<Effect>) {
        if self.effects.announce_dirty {
            self.effects.announce_dirty = false;
            if let Some(address) = self.local_address {
                let seated = self.connection.stage() == Stage::Ready;
                let roster = self.audio_roster(now);
                effects.push(Effect::Announce(crate::fleet::postcard::encode_announce(
                    address,
                    &self.local_name,
                    seated,
                    roster.as_ref(),
                )));
            }
        }
    }

    pub(super) fn can_repair_output(&self) -> bool {
        self.connection.stage() == Stage::Ready
            && !self.suspending
            && !self.adapter_down
            && !self.routing.phase().busy()
            && !self.accessory.playback_blocked()
            && self.output.wants_output()
            && self.output.held_streams().is_empty()
            && !self.output.holding_takeover()
            && !self.output.recovering()
            && self.accessory.ownership.as_fresh() == Some(&true)
            && !self.session.output_recovery.repair_requested
    }

    pub(super) fn reset_audio_output(&mut self) -> Response {
        if !self.can_repair_output() {
            return Response::line("error: this machine must own the ready AirPods output, with no handoff or reset in progress");
        }
        if self.config.accessory.and_then(|a| self.output_health.output(a)).is_none() {
            return Response::line("error: no AirPods audio output");
        }
        self.session.output_recovery.request_repair();
        Response::line("accepted: rebuilding AirPods audio output")
    }

    pub(super) fn output_health_status(&self) -> serde_json::Value {
        serde_json::json!({
            "state": self.config.accessory.and_then(|a| self.output_health.output(a)).map(|o| o.state.raw()),
            "resets": self.session.output_recovery.resets,
            "last_reset_ok": self.session.output_recovery.last_ok,
        })
    }

    fn finish_session(&mut self, now: Clock, effects: &mut Vec<Effect>) {
        let accessory = self.config.accessory;
        let players = std::mem::take(&mut self.effects.pause_players);
        if !players.is_empty() {
            self.session.resume_players.clear();
            effects.push(Effect::PausePlayers(players));
        }
        if self.effects.recheck_audio {
            self.effects.recheck_audio = false;
            effects.push(Effect::RecheckAudio);
        }
        if let Some(until) = self.session.release_output_until {
            if self.output.wants_output()
                || !self.selected.transport_active
                || now.mono.0 >= until.0
            {
                self.session.release_output_until = None;
            } else if let Some(idle) = self.output_health.outputs.iter().find(|output| {
                output.address.is_some()
                    && output.address == accessory
                    && output.state != SinkState::Running
            }) {
                // Paused players have left the output. PipeWire would keep
                // streaming silence to the pods for another second or so.
                eprintln!("fleetpodsd: releasing the idle AirPods output for the new owner");
                effects.push(Effect::SuspendOutput { name: idle.name.clone() });
                self.session.release_output_until = None;
            }
        }
        if self.effects.drop_link {
            self.effects.drop_link = false;
            if let Some(accessory) = accessory {
                effects.push(Effect::Disconnect { accessory });
            }
        }
        if let Some(accessory) = self.effects.remove_device.take() {
            effects.push(Effect::RemoveDevice { accessory });
        }
        if let Some(effect) = self.pace_microphone() {
            effects.push(effect);
        }
        let has_output = self.config.accessory.is_some_and(|address| {
            self.last_graph
                .as_ref()
                .is_some_and(|graph| graph.sinks.iter().any(|sink| sink.address == Some(address)))
        });
        if !has_output {
            self.session.rearm_after_loss = false;
            self.session.resume_output_on_grant = false;
        }
        let granted = self.output.wants_output()
            && self.connection.stage() == Stage::Ready
            && self.accessory.ownership.as_fresh() == Some(&true);
        let retry = self.session.output_recovery.retry_due(
            granted,
            self.playback_running(),
            self.audio.local_playing(),
            now.mono,
        );
        if granted && self.playback_running() {
            self.session.rearm_after_loss = false;
            self.session.resume_output_on_grant = false;
        }
        let watchdog = self
            .output_health
            .check(
                self.config.accessory,
                self.last_graph.as_ref(),
                self.can_repair_output()
                    && self.audio.local_playing()
                    && self.session.output_recovery.watchdog_allowed(),
                now.mono,
            )
            .is_some();
        let repair = self.session.output_recovery.repair_requested || watchdog;
        let requested =
            self.session.resume_output_on_grant || self.session.rearm_after_loss || repair;
        if granted && (requested || retry) {
            let failed_output = self.config.accessory.is_some_and(|a| self.output_health.failed(a));
            let direct = requested && !retry && !failed_output && !repair;
            let began = match (self.config.accessory, self.last_graph.as_ref()) {
                (Some(address), Some(graph)) => self.session.output_recovery.begin(
                    requested,
                    self.connection.generation(),
                    now.mono,
                    direct,
                    |id| self.output.begin_output(id, direct, address, graph, now.mono),
                ),
                _ if direct => self.session.output_recovery.begin(
                    requested,
                    self.connection.generation(),
                    now.mono,
                    true,
                    |_| true,
                ),
                _ => false,
            };
            if began {
                if direct {
                    self.session.resume_output_on_grant = false;
                    self.session.rearm_after_loss = false;
                    eprintln!(
                        "fleetpodsd: routing directly after ownership grant; verifying running output and active transport"
                    );
                } else {
                    self.output_health.started(now.mono);
                    let players = self.audio.playing_players();
                    self.queue_resume(players.clone());
                    if !players.is_empty() {
                        effects.push(Effect::PausePlayers(players));
                    }
                    self.session.resume_output_on_grant = false;
                    self.session.rearm_after_loss = false;
                    eprintln!("fleetpodsd: rebuilding AirPods playback (failed_node={failed_output}, verification_retry={retry}, repair={repair})");
                }
            }
        }
        if !self.radio_quiet() {
            if let Some(graph) = self.last_graph.clone() {
                self.follow_graph(&graph, now);
            }
        }
        struct EffectBatch {
            quiet: Vec<Effect>,
            before_link: Vec<Effect>,
            setup: Vec<Effect>,
            after_setup: Vec<Effect>,
        }
        impl EffectBatch {
            fn into_vec(self) -> Vec<Effect> {
                let mut out = Vec::with_capacity(
                    self.quiet.len()
                        + self.before_link.len()
                        + self.setup.len()
                        + self.after_setup.len(),
                );
                out.extend(self.quiet);
                out.extend(self.before_link);
                out.extend(self.setup);
                out.extend(self.after_setup);
                out
            }
        }
        let mut incoming = std::mem::take(effects);
        let setup_at = incoming
            .iter()
            .position(|effect| {
                matches!(
                    effect,
                    Effect::OpenLink { .. } | Effect::FollowLink | Effect::WriteControl { .. }
                )
            })
            .unwrap_or(incoming.len());
        let after_setup = incoming.split_off(setup_at);
        let mut batch = EffectBatch {
            quiet: Vec::new(),
            before_link: incoming,
            setup: self.advance_connection_tasks(now.mono),
            after_setup,
        };
        for work in self.output.take_work(now.mono, self.audio.local_playing()) {
            match work {
                crate::audio::route::Work::Restore(streams) => {
                    batch.after_setup.push(Effect::Restore(streams));
                }
                crate::audio::route::Work::Quiet(streams) => {
                    batch.quiet.push(Effect::MuteStreams(streams));
                }
                crate::audio::route::Work::Restart(restart) => {
                    if let Some(accessory) = accessory {
                        batch.after_setup.push(Effect::RestartOutput {
                            id: restart.id,
                            name: restart.name,
                            accessory,
                            card: self.playback_card(),
                        });
                    }
                }
                crate::audio::route::Work::Start(start) => {
                    batch.after_setup.push(Effect::StartOutput { id: start.id, name: start.name });
                }
                crate::audio::route::Work::SetDefault(name) => {
                    batch.after_setup.push(Effect::SetDefaultSink { name });
                }
                crate::audio::route::Work::Move(moves) => {
                    batch.after_setup.push(Effect::MoveStreams(moves));
                }
            }
        }
        if !self.output.wants_output() {
            self.session.retire_player_work();
        } else if !self.session.resume_players.is_empty()
            && !self.session.yield_pending
            && !self.output.recovering()
        {
            let players = std::mem::take(&mut self.session.resume_players);
            self.session.record_resumed(&players, now.mono);
            batch.after_setup.push(Effect::ResumePlayers(players));
        }
        let players = std::mem::take(&mut self.effects.resume_players);
        if !players.is_empty() {
            self.session.record_resumed(&players, now.mono);
            batch.after_setup.push(Effect::ResumePlayers(players));
        }
        *effects = batch.into_vec();
    }
}
