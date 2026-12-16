use crate::types::{Address, MonoMs};
use std::collections::HashSet;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SinkState {
    Running,
    Idle,
    Suspended,
    Invalid,
    Init,
    Unlinked,
    Other(i32),
}
impl SinkState {
    pub const fn from_raw(raw: i32) -> Self {
        match raw {
            0 => Self::Running,
            1 => Self::Idle,
            2 => Self::Suspended,
            -1 => Self::Invalid,
            -2 => Self::Init,
            -3 => Self::Unlinked,
            other => Self::Other(other),
        }
    }
    pub const fn raw(self) -> i32 {
        match self {
            Self::Running => 0,
            Self::Idle => 1,
            Self::Suspended => 2,
            Self::Invalid => -1,
            Self::Init => -2,
            Self::Unlinked => -3,
            Self::Other(other) => other,
        }
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    pub name: String,
    pub index: u32,
    pub address: Option<Address>,
    pub profile: Option<String>,
    pub state: SinkState,
    pub muted: bool,
    pub volume_percent: f64,
}
impl Output {
    pub fn simple(
        name: impl Into<String>,
        address: Option<Address>,
        profile: Option<String>,
    ) -> Self {
        Self {
            name: name.into(),
            index: 0,
            address,
            profile,
            state: SinkState::Idle,
            muted: false,
            volume_percent: 100.0,
        }
    }
    pub fn is_a2dp(&self) -> bool {
        self.profile.as_deref().is_some_and(|p| p.contains("a2dp-sink"))
    }
}
#[derive(Default)]
pub struct Health {
    failed: HashSet<(String, u32)>,
    suspect: Option<(u32, MonoMs)>,
    last_reset: Option<MonoMs>,
}
impl Health {
    pub fn observe(&mut self, outputs: &[Output]) {
        self.failed.retain(|(n, i)| {
            outputs.iter().any(|o| o.name == *n && o.index == *i && o.state != SinkState::Running)
        });
        for o in outputs.iter().filter(|o| o.state == SinkState::Unlinked) {
            self.failed.insert((o.name.clone(), o.index));
        }
    }
    pub fn failed(&self, outputs: &[Output], a: Address) -> bool {
        Self::output(outputs, a).is_some_and(|o| self.failed.contains(&(o.name.clone(), o.index)))
    }
    pub fn running(outputs: &[Output], a: Address) -> bool {
        Self::output(outputs, a).is_some_and(|o| o.state == SinkState::Running)
    }
    pub fn forget_server(&mut self) {
        self.failed.clear();
        self.suspect = None;
    }
    pub fn output(outputs: &[Output], a: Address) -> Option<&Output> {
        outputs.iter().find(|o| o.address == Some(a) && o.is_a2dp())
    }
    pub fn check(
        &mut self,
        addr: Option<Address>,
        g: Option<&Graph>,
        ok: bool,
        now: MonoMs,
    ) -> bool {
        let Some(index) = g
            .and_then(|g| addr.and_then(|a| Self::output(&g.sinks, a)).map(|o| (g, o)))
            .filter(|(g, o)| {
                ok && !matches!(o.state, SinkState::Running | SinkState::Other(_))
                    && !o.muted
                    && o.volume_percent > 0.0
                    && g.streams.iter().any(|s| {
                        s.sink == o.name
                            && !s.corked
                            && !s.mute
                            && !s.temporarily_muted
                            && s.volume > 0.0
                    })
            })
            .map(|(_, o)| o.index)
        else {
            self.suspect = None;
            return false;
        };
        let since = match self.suspect {
            Some((i, s)) if i == index => s,
            _ => {
                self.suspect = Some((index, now));
                now
            }
        };
        now.saturating_since(since) >= 3_000
            && !self.last_reset.is_some_and(|l| now.saturating_since(l) < 30_000)
    }
    pub fn started(&mut self, now: MonoMs) {
        (self.last_reset, self.suspect) = (Some(now), None);
    }
}
const RETRY_MS: u64 = 1_000;
pub(crate) const ASKED_SINK_TTL_MS: u64 = 5_000;
pub(crate) const TAKEOVER_HOLD_MS: u64 = 12_000;
#[derive(Clone, Debug, PartialEq)]
pub struct LiveStream {
    pub id: u32,
    pub generation: u64,
    pub sink: String,
    pub role: String,
    pub node: String,
    pub binary: String,
    pub mute: bool,
    pub temporarily_muted: bool,
    pub volume: f64,
    pub corked: bool,
    pub pinned: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Card {
    pub name: String,
    pub address: Option<Address>,
    pub profiles: Vec<String>,
    pub active: Option<String>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Graph {
    pub default_sink: String,
    pub sinks: Vec<Output>,
    pub streams: Vec<LiveStream>,
    pub cards: Vec<Card>,
}
impl Graph {
    pub fn default_output(&self) -> Option<&Output> {
        self.sinks.iter().find(|s| s.name == self.default_sink)
    }
    pub fn has_sink(&self, name: &str) -> bool {
        self.sinks.iter().any(|s| s.name == name)
    }
    pub fn has_accessory_sink(&self, a: Address) -> bool {
        self.sinks.iter().any(|s| s.address == Some(a))
    }
    pub fn card_for(&self, a: Address) -> Option<&Card> {
        self.cards.iter().find(|c| c.address == Some(a))
    }
    pub fn playing_on_accessory(&self, a: Address) -> bool {
        self.default_output().is_some_and(|s| s.address == Some(a))
            && self.streams.iter().any(|st| st.sink == self.default_sink && managed(st))
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StreamTarget {
    pub id: u32,
    pub generation: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Restart {
    pub id: u64,
    pub name: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Move {
    pub sink: String,
    pub streams: Vec<StreamTarget>,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Work {
    Quiet(Vec<StreamTarget>),
    Restart(Restart),
    Start(Restart),
    SetDefault(String),
    Move(Move),
    Restore(Vec<StreamTarget>),
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub routed: bool,
    pub streams_ready: bool,
    pub failure: Option<&'static str>,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum RecoveryPhase {
    Parking { via: String, started: MonoMs },
    Resetting { started: MonoMs },
    Relinking,
    Settling { since: MonoMs, direct: bool },
    Starting { direct: bool },
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ActiveRecovery {
    output: Restart,
    until: MonoMs,
    phase: RecoveryPhase,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum RouteGoal {
    #[default]
    Idle,
    Claiming,
    Returning,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct HeldStream {
    target: StreamTarget,
    restore_needed: bool,
    restore_sent: bool,
    missing_since: Option<MonoMs>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct RouteState {
    goal: RouteGoal,
    from: Option<String>,
    pub(crate) held: Vec<HeldStream>,
    quiet_at: Option<MonoMs>,
    asked_move: Option<MonoMs>,
    takeover_started: Option<MonoMs>,
    recovery: Option<ActiveRecovery>,
    asked_return: Option<MonoMs>,
}
impl RouteState {
    fn note_from(&mut self, graph: &Graph, exclude: Option<&str>) {
        if self.from.is_none()
            && !graph.default_sink.is_empty()
            && exclude != Some(graph.default_sink.as_str())
        {
            self.from = Some(graph.default_sink.clone());
        }
    }
    fn hold(&mut self, target: StreamTarget, restore_needed: bool) -> bool {
        ret!(self.held.iter().any(|h| h.target == target), false);
        self.held.push(HeldStream {
            target,
            restore_needed,
            restore_sent: false,
            missing_since: None,
        });
        true
    }
    fn drain_held(&mut self) -> impl Iterator<Item = StreamTarget> + '_ {
        self.held.drain(..).filter(|h| h.restore_needed).map(|h| h.target)
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Handoff {
    streams: Vec<StreamTarget>,
    quiet: Vec<StreamTarget>,
    muted_at: MonoMs,
    quiet_since: Option<MonoMs>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Router {
    pub(crate) state: RouteState,
    pub routed: bool,
    pending: Vec<Work>,
    restores: Vec<StreamTarget>,
    handoff: Option<Handoff>,
    pub(crate) asked_sink: Option<(String, MonoMs)>,
}
impl Router {
    pub fn claim(&mut self) {
        self.state.goal = RouteGoal::Claiming;
        if let Some(h) = self.handoff.take() {
            h.streams.into_iter().for_each(|s| {
                self.state.hold(s, true);
            });
        }
    }
    pub fn release(&mut self) {
        if self.state.goal == RouteGoal::Claiming {
            self.state.goal = RouteGoal::Idle;
        }
        (self.state.recovery, self.state.takeover_started) = (None, None);
    }
    pub fn return_to_speakers(&mut self) {
        self.release();
        self.state.goal = RouteGoal::Returning;
    }
    pub fn wants_output(&self) -> bool {
        self.state.goal == RouteGoal::Claiming
    }
    pub fn source_sink(&self) -> Option<&str> {
        self.state.from.as_deref()
    }
    pub fn recovering(&self) -> bool {
        self.state.recovery.is_some()
    }
    pub fn holding_takeover(&self) -> bool {
        self.state.takeover_started.is_some()
    }
    pub fn extend_takeover(&mut self, now: MonoMs) {
        if let Some(s) = &mut self.state.takeover_started {
            *s = now;
        }
    }
    pub fn fail_acquisition(&mut self) {
        self.restores.extend(self.state.drain_held());
    }
    pub fn forget_server(&mut self) {
        let (goal, asked_return) = (self.state.goal, self.state.asked_return);
        *self = Self {
            state: RouteState { goal, asked_return, ..RouteState::default() },
            ..Self::default()
        };
    }
    pub fn begin_recovery(&mut self, id: u64, acc: Address, graph: &Graph, now: MonoMs) -> bool {
        if self.state.recovery.as_ref().is_some_and(|r| {
            matches!(
                r.phase,
                RecoveryPhase::Settling { direct: true, .. }
                    | RecoveryPhase::Starting { direct: true }
            )
        }) {
            self.state.recovery = None;
        }
        ret!(self.recovering() || !self.wants_output(), false);
        let Some(sink) = sink_for(graph, acc) else { return false };
        let Some(via) = speaker_sink(graph, self.state.from.as_deref(), Some(&sink.name)) else {
            eprintln!("fleetpodsd: no local output to park streams on; cannot re-arm AirPods");
            return false;
        };
        self.state.from = Some(via.clone());
        for s in
            graph.streams.iter().filter(|s| s.sink == sink.name || (s.sink == via && managed(s)))
        {
            self.state.hold(target(s), !s.mute);
        }
        (self.state.quiet_at, self.state.asked_move) = (None, None);
        self.state.held.iter_mut().for_each(|h| h.restore_sent = false);
        self.state.recovery = Some(ActiveRecovery {
            output: Restart { id, name: sink.name.clone() },
            until: now + 5_000,
            phase: RecoveryPhase::Parking { via, started: now },
        });
        self.restores.retain(|&s| !self.state.held.iter().any(|h| h.target == s));
        true
    }
    pub fn begin_output(
        &mut self,
        id: u64,
        direct: bool,
        acc: Address,
        g: &Graph,
        now: MonoMs,
    ) -> bool {
        ret!(!direct, self.begin_recovery(id, acc, g, now));
        ret!(self.recovering() || !self.wants_output(), false);
        let Some(sink) = sink_for(g, acc) else { return false };
        self.state.recovery = Some(ActiveRecovery {
            output: Restart { id, name: sink.name.clone() },
            until: now + 5_000,
            phase: RecoveryPhase::Settling { since: now, direct: true },
        });
        true
    }
    pub fn finish_recovery(&mut self, id: u64, ok: bool) -> bool {
        let Some(rec) = &mut self.state.recovery else { return false };
        ret!(!matches!(rec.phase, RecoveryPhase::Resetting { .. }) || rec.output.id != id, false);
        if ok {
            rec.phase = RecoveryPhase::Relinking;
        } else {
            (self.state.goal, self.state.recovery) = (RouteGoal::Idle, None);
        }
        self.state.asked_move = None;
        true
    }
    pub fn finish_start(&mut self, id: u64, ok: bool) -> bool {
        ret!(
            !self
                .state
                .recovery
                .as_ref()
                .is_some_and(
                    |r| matches!(r.phase, RecoveryPhase::Starting { .. }) && r.output.id == id
                ),
            false
        );
        self.state.recovery = None;
        if !ok {
            self.state.goal = RouteGoal::Idle;
        }
        true
    }
    fn push_handoff(&mut self, saved: StreamTarget, now: MonoMs) -> &mut Handoff {
        let h = self.handoff.get_or_insert_with(|| Handoff {
            streams: Vec::new(),
            quiet: Vec::new(),
            muted_at: now,
            quiet_since: None,
        });
        if !h.streams.contains(&saved) {
            h.streams.push(saved);
        }
        h
    }
    fn quiet_for_handoff(&mut self, s: &LiveStream, now: MonoMs) {
        let t = target(s);
        let h = self.push_handoff(t, now);
        if !h.quiet.contains(&t) {
            h.quiet.push(t);
        }
    }
    pub fn quiet_streams(&mut self, graph: Option<&Graph>, now: MonoMs) {
        let Some(graph) = graph else { return };
        for s in &graph.streams {
            if !s.mute
                && !s.temporarily_muted
                && !fixed(s)
                && !system_sound(s)
                && !self.handoff.as_ref().is_some_and(|h| h.streams.contains(&target(s)))
            {
                self.quiet_for_handoff(s, now);
            }
        }
        if let Some(h) = &mut self.handoff {
            h.quiet_since = None;
        }
    }
    pub fn handoff(&mut self, acc: Option<Address>, graph: Option<&Graph>, now: MonoMs) {
        self.restores.extend(self.state.drain_held());
        for s in std::mem::take(&mut self.restores) {
            self.push_handoff(s, now);
        }
        if let Some((g, sink)) =
            graph.and_then(|g| acc.and_then(|a| sink_for(g, a)).map(|s| (g, s)))
        {
            for s in g.streams.iter().filter(|s| s.sink == sink.name && managed(s)) {
                self.quiet_for_handoff(s, now);
            }
        }
        if let Some(h) = &mut self.handoff {
            h.quiet_since = None;
        }
        self.pending.clear();
        self.release();
    }
    fn set_default_if_due(&mut self, sink: String, now: MonoMs, work: &mut Vec<Work>) {
        if self.asked_sink.as_ref().is_none_or(|(_, at)| now.saturating_since(*at) >= RETRY_MS) {
            self.asked_sink = Some((sink.clone(), now));
            work.push(Work::SetDefault(sink));
        }
    }
    pub fn on_graph(
        &mut self,
        acc: Option<Address>,
        graph: &Graph,
        wait: bool,
        now: MonoMs,
    ) -> Outcome {
        let mut work = Vec::new();
        self.state.held.retain_mut(|h| {
            if find_held(graph, h.target).is_some() {
                h.missing_since = None;
                true
            } else {
                now.saturating_since(*h.missing_since.get_or_insert(now)) < RETRY_MS
            }
        });
        let pods = acc.and_then(|a| sink_for(graph, a));
        let outcome = if !self.wants_output() {
            self.release_route(pods, graph, now, &mut work, None)
        } else if wait {
            self.hold_for_takeover(acc, pods, graph, now, &mut work)
        } else {
            self.plan(acc, pods, graph, now, &mut work)
        };
        (self.routed, self.pending) = (outcome.routed, work);
        if self.handoff.is_some() {
            for s in std::mem::take(&mut self.restores) {
                self.push_handoff(s, now);
            }
        }
        outcome
    }
    fn hold_for_takeover(
        &mut self,
        acc: Option<Address>,
        pods: Option<&Output>,
        g: &Graph,
        now: MonoMs,
        work: &mut Vec<Work>,
    ) -> Outcome {
        ret!(acc.is_none(), Outcome::default());
        ret!(
            self.state
                .takeover_started
                .is_some_and(|at| now.saturating_since(at) >= TAKEOVER_HOLD_MS),
            self.release_route(pods, g, now, work, Some("audio takeover timed out"))
        );
        self.state.note_from(g, pods.map(|s| s.name.as_str()));
        let quiet: Vec<_> = g
            .streams
            .iter()
            .filter(|s| {
                managed(s)
                    && !fixed(s)
                    && follows_seat(&s.sink, self.state.from.as_deref())
                    && pods.is_none_or(|p| s.sink != p.name)
                    && (self.state.hold(target(s), true)
                        || self
                            .state
                            .quiet_at
                            .is_none_or(|at| now.saturating_since(at) >= RETRY_MS))
            })
            .map(target)
            .collect();
        if !self.state.held.is_empty() {
            self.state.takeover_started.get_or_insert(now);
        }
        if !quiet.is_empty() {
            self.state.quiet_at = Some(now);
            work.push(Work::Quiet(quiet));
        }
        Outcome::default()
    }
    fn plan(
        &mut self,
        acc: Option<Address>,
        acc_sink: Option<&Output>,
        graph: &Graph,
        now: MonoMs,
        work: &mut Vec<Work>,
    ) -> Outcome {
        if let Some(rec) = &self.state.recovery {
            let timeout = if now >= rec.until {
                Some("audio relink/start timed out")
            } else if matches!(
                rec.phase,
                RecoveryPhase::Parking { started, .. } | RecoveryPhase::Resetting { started }
                    if now.saturating_since(started) >= 1_500
            ) {
                Some("audio recovery timed out")
            } else {
                None
            };
            ret!(timeout.is_some(), self.release_route(acc_sink, graph, now, work, timeout));
            ret!(matches!(rec.phase, RecoveryPhase::Resetting { .. }), Outcome::default());
        }
        if let Some(ActiveRecovery {
            output,
            phase: RecoveryPhase::Parking { via, started },
            until,
        }) = self.state.recovery.clone()
        {
            let held_live = || self.state.held.iter().filter_map(|h| find_held(graph, h.target));
            let hot: Vec<_> = held_live()
                .filter(|s| {
                    (s.sink == output.name || s.sink == via) && !s.mute && !s.temporarily_muted
                })
                .map(target)
                .collect();
            if !hot.is_empty() {
                if due_set(&mut self.state.quiet_at, now) {
                    work.push(Work::Quiet(hot));
                }
                return Outcome::default();
            }
            let moving: Vec<_> =
                held_live().filter(|s| s.sink == output.name).map(target).collect();
            if !moving.is_empty() {
                if due_set(&mut self.state.asked_move, now) {
                    work.push(Work::Move(Move { sink: via, streams: moving }));
                }
                return Outcome::default();
            }
            self.state.recovery = Some(ActiveRecovery {
                output: output.clone(),
                until,
                phase: RecoveryPhase::Resetting { started },
            });
            work.push(Work::Restart(output));
            return Outcome::default();
        }
        let Some(sink) = acc_sink else {
            return self.hold_for_takeover(acc, None, graph, now, work);
        };
        self.state.takeover_started = None;
        self.state.note_from(graph, Some(&sink.name));
        if let Some(from) = self.state.from.clone() {
            let (mut quiet, mut hot) = (Vec::new(), Vec::new());
            for s in graph.streams.iter().filter(|s| s.sink == from && managed(s) && !fixed(s)) {
                let t = target(s);
                if self.state.hold(t, true) {
                    quiet.push(t);
                } else if !s.mute
                    && !s.temporarily_muted
                    && self.state.held.iter().any(|h| h.target == t)
                {
                    hot.push(t);
                }
            }
            if !quiet.is_empty() {
                self.state.quiet_at = Some(now);
                work.push(Work::Quiet(quiet));
                return Outcome::default();
            }
            if !hot.is_empty() {
                if due_set(&mut self.state.quiet_at, now) {
                    work.push(Work::Quiet(hot));
                }
                return Outcome::default();
            }
        }
        self.state.held.retain_mut(|h| {
            let Some(live) = find_held(graph, h.target) else { return true };
            if target(live) != h.target {
                (h.target, h.restore_sent) = (target(live), false);
            }
            ret!(
                self.state.from.as_deref() == Some(live.sink.as_str()) && live.sink != sink.name,
                true
            );
            ret!(!live.temporarily_muted && (!h.restore_needed || h.restore_sent), false);
            if !std::mem::replace(&mut h.restore_sent, true) {
                self.restores.push(h.target);
            }
            true
        });
        if graph.default_sink != sink.name {
            self.set_default_if_due(sink.name.clone(), now, work);
            return Outcome::default();
        }
        self.asked_sink = None;
        let from = self.state.from.as_deref();
        let mut moving: Vec<_> = from
            .into_iter()
            .flat_map(|f| {
                self.state
                    .held
                    .iter()
                    .filter(move |h| {
                        graph.streams.iter().any(|s| target(s) == h.target && s.sink == f)
                    })
                    .map(|h| h.target)
            })
            .collect();
        for s in graph.streams.iter().filter(|s| {
            managed(s) && s.sink != sink.name && !fixed(s) && follows_seat(&s.sink, from)
        }) {
            let t = target(s);
            if !moving.contains(&t) {
                moving.push(t);
            }
        }
        if !moving.is_empty() && due_set(&mut self.state.asked_move, now) {
            work.push(Work::Move(Move { sink: sink.name.clone(), streams: moving.clone() }));
        }
        let complete = self.state.held.is_empty() && moving.is_empty();
        if let Some(rec) = &mut self.state.recovery {
            match rec.phase {
                RecoveryPhase::Relinking if complete => {
                    rec.phase = RecoveryPhase::Settling { since: now, direct: false }
                }
                RecoveryPhase::Settling { direct: false, .. } if !complete => {
                    rec.phase = RecoveryPhase::Relinking
                }
                RecoveryPhase::Settling { since, direct }
                    if complete && (direct || now.saturating_since(since) >= 250) =>
                {
                    work.push(Work::Start(rec.output.clone()));
                    rec.phase = RecoveryPhase::Starting { direct };
                }
                _ => {}
            }
        }
        Outcome { routed: true, streams_ready: complete, failure: None }
    }
    fn release_route(
        &mut self,
        sink: Option<&Output>,
        graph: &Graph,
        now: MonoMs,
        work: &mut Vec<Work>,
        fail: Option<&'static str>,
    ) -> Outcome {
        self.release();
        let had_restore = !self.state.held.is_empty();
        self.restores.extend(self.state.drain_held());
        (self.state.quiet_at, self.state.asked_move) = (None, None);
        let on_acc = sink.is_some_and(|s| s.name == graph.default_sink);
        let ret_goal = self.state.goal == RouteGoal::Returning;
        let speakers = if ret_goal {
            (!on_acc && graph.has_sink(&graph.default_sink))
                .then(|| graph.default_sink.clone())
                .or_else(|| {
                    speaker_sink(graph, self.state.from.as_deref(), sink.map(|s| s.name.as_str()))
                })
        } else {
            self.state.from.clone()
        };
        let returning: Vec<_> = sink
            .filter(|_| ret_goal)
            .map(|sink| {
                graph
                    .streams
                    .iter()
                    .filter(|s| s.sink == sink.name && !fixed(s))
                    .map(target)
                    .collect()
            })
            .unwrap_or_default();
        if !on_acc && !had_restore && returning.is_empty() {
            (self.state, self.asked_sink) = (RouteState::default(), None);
            return Outcome { failure: fail, ..Outcome::default() };
        }
        if let Some(sink) = speakers
            .clone()
            .filter(|_| !returning.is_empty() && due_set(&mut self.state.asked_return, now))
        {
            work.push(Work::Move(Move { sink, streams: returning }));
        }
        if on_acc {
            if let Some(from) = speakers {
                self.set_default_if_due(from, now, work);
            }
        } else {
            (self.state.from, self.asked_sink) = (None, None);
        }
        Outcome { failure: fail, ..Outcome::default() }
    }
    pub fn take_work(&mut self, now: MonoMs, playing: bool) -> Vec<Work> {
        let (mut work, wants) = (Vec::new(), self.wants_output());
        if let Some(h) = &mut self.handoff {
            if !h.quiet.is_empty() {
                work.push(Work::Quiet(std::mem::take(&mut h.quiet)));
            }
            let done = wants
                || now.saturating_since(h.muted_at) >= 1_000
                || (!playing && now.saturating_since(*h.quiet_since.get_or_insert(now)) >= 500);
            if playing {
                h.quiet_since = None;
            }
            if done {
                let h = self.handoff.take().unwrap();
                if wants {
                    h.streams.into_iter().for_each(|s| {
                        self.state.hold(s, true);
                    });
                } else {
                    self.restores.extend(h.streams);
                }
            }
        }
        if !self.restores.is_empty() {
            work.push(Work::Restore(std::mem::take(&mut self.restores)));
        }
        work.append(&mut self.pending);
        work.sort_by_key(|item| u8::from(!matches!(item, Work::Quiet(_))));
        work
    }
}
fn speaker_sink(graph: &Graph, from: Option<&str>, exclude: Option<&str>) -> Option<String> {
    let rank = |s: &Output| -> Option<u8> {
        ret!(exclude == Some(s.name.as_str()), None);
        ret!(from == Some(s.name.as_str()), Some(0));
        ret!(s.name == "omarchy_speaker_tuning", Some(1));
        ret!(s.address.is_some(), None);
        ret!(follows_seat(&s.name, None), Some(2 + u8::from(s.name.starts_with("alsa_output"))));
        let n = s.name.to_ascii_lowercase();
        (!n.contains("hdmi") && !n.contains("displayport")).then_some(4)
    };
    graph
        .sinks
        .iter()
        .filter_map(|s| rank(s).map(|r| (r, s)))
        .min_by_key(|(r, _)| *r)
        .map(|(_, s)| s.name.clone())
}
fn due_set(asked: &mut Option<MonoMs>, now: MonoMs) -> bool {
    asked
        .is_none_or(|at| now.saturating_since(at) >= RETRY_MS)
        .then(|| *asked = Some(now))
        .is_some()
}
fn find_held(graph: &Graph, saved: StreamTarget) -> Option<&LiveStream> {
    graph.streams.iter().find(|s| target(s) == saved).or_else(|| {
        graph.streams.iter().find(|s| saved.generation != 0 && s.generation == saved.generation)
    })
}
fn follows_seat(sink: &str, from: Option<&str>) -> bool {
    from == Some(sink) || {
        let n = sink.to_ascii_lowercase();
        (n.contains("speaker") && !n.contains("hdmi") && !n.contains("displayport"))
            || n.strip_prefix("audio_effect.j")
                .and_then(|r| r.strip_suffix("-convolver"))
                .is_some_and(|b| !b.is_empty() && b.chars().all(|c| c.is_ascii_digit()))
    }
}
pub fn playback_started(prev: Option<&Graph>, g: &Graph, acc: Address, from: Option<&str>) -> bool {
    let Some(prev) = prev else { return false };
    let pods = sink_for(g, acc);
    g.streams.iter().any(|s| {
        managed(s)
            && !fixed(s)
            && (pods.is_some_and(|p| s.sink == p.name) || follows_seat(&s.sink, from))
            && !prev.streams.iter().any(|o| {
                o.generation == s.generation
                    && (s.generation != 0 || o.id == s.id)
                    && managed_ignoring_soft_mute(o)
            })
    })
}
pub fn playing_on_speakers(graph: &Graph, from: Option<&str>) -> bool {
    graph.streams.iter().any(|s| managed(s) && !fixed(s) && follows_seat(&s.sink, from))
}
pub fn monitorable(s: &LiveStream) -> bool {
    managed_ignoring_soft_mute(s) && !fixed(s)
}
pub fn system_sound(s: &LiveStream) -> bool {
    const ROLES: [&str; 5] = ["event", "notification", "alert", "a11y", "test"];
    const PROGS: [&str; 14] = [
        "paplay",
        "pw-play",
        "pw-cat",
        "aplay",
        "canberra-gtk-play",
        "libcanberra",
        "quickshell",
        "omarchy-shell",
        "swayosd",
        "swayosd-server",
        "mako",
        "dunst",
        "speech-dispatcher",
        "xdg-desktop-portal",
    ];
    let (role, node, bin) =
        (s.role.to_ascii_lowercase(), s.node.to_ascii_lowercase(), s.binary.to_ascii_lowercase());
    ROLES.contains(&role.as_str())
        || PROGS.iter().any(|p| node == *p || bin == *p || bin.rsplit('/').next() == Some(*p))
}
fn fixed(s: &LiveStream) -> bool {
    s.pinned || s.node.contains("omarchy_speaker_tuning")
}
fn sink_for(graph: &Graph, address: Address) -> Option<&Output> {
    graph.sinks.iter().filter(|s| s.address == Some(address)).min_by_key(|s| {
        match s.profile.as_deref() {
            Some(p) if p.contains("a2dp") => 0,
            Some(p) if p.contains("headset") || p.contains("sco") => 2,
            _ => 1,
        }
    })
}
fn managed_ignoring_soft_mute(s: &LiveStream) -> bool {
    !s.corked && !s.mute && !system_sound(s)
}
pub fn managed(s: &LiveStream) -> bool {
    !s.temporarily_muted && managed_ignoring_soft_mute(s)
}
fn target(s: &LiveStream) -> StreamTarget {
    StreamTarget { id: s.id, generation: s.generation }
}
#[cfg(test)]
mod speaker_tests {
    use super::*;
    fn stream(sink: &str) -> LiveStream {
        LiveStream {
            id: 7,
            generation: 1,
            sink: sink.into(),
            role: "Music".into(),
            node: "firefox".into(),
            binary: "firefox".into(),
            mute: false,
            temporarily_muted: false,
            volume: 1.0,
            corked: false,
            pinned: false,
        }
    }
    fn graph(streams: Vec<LiveStream>) -> Graph {
        Graph {
            default_sink: "audio_effect.j613-convolver".into(),
            sinks: vec![Output::simple("audio_effect.j613-convolver", None, None)],
            streams,
            cards: vec![],
        }
    }
    #[test]
    fn system_sounds_never_start_playback() {
        let pods = Address::parse("B4:59:76:45:41:1F").unwrap();
        let (before, sink) = (graph(vec![]), "audio_effect.j613-convolver");
        let ding = |f: fn(&mut LiveStream)| {
            let mut s = stream(sink);
            f(&mut s);
            graph(vec![s])
        };
        for after in [
            ding(|s| s.role = "alert".into()),
            ding(|s| s.role = "Notification".into()),
            ding(|s| s.node = "pw-play".into()),
            ding(|s| s.binary = "/usr/bin/canberra-gtk-play".into()),
            ding(|s| s.binary = "quickshell".into()),
            ding(|s| s.binary = "/usr/bin/swayosd-server".into()),
            ding(|s| s.binary = "omarchy-shell".into()),
        ] {
            assert!(system_sound(&after.streams[0]) && !managed(&after.streams[0]));
            assert!(!playback_started(Some(&before), &after, pods, None));
            assert!(!playing_on_speakers(&after, None));
        }
        assert!(!system_sound(&stream(sink)));
        let playing = graph(vec![stream(sink)]);
        assert!(
            playback_started(Some(&before), &playing, pods, None)
                && playing_on_speakers(&playing, None)
        );
    }
    #[test]
    fn asahi_speaker_dsp_counts_as_speakers() {
        for (name, ok) in [
            ("audio_effect.j613-convolver", true),
            ("audio_effect.j314-convolver", true),
            ("audio_effect.jx-convolver", false),
            ("audio_effect.j-convolver", false),
            ("audio_effect.mic-convolver", false),
            ("alsa_output.platform-sound.HiFi__Headphones__sink", false),
        ] {
            assert_eq!(follows_seat(name, None), ok);
        }
    }
}
