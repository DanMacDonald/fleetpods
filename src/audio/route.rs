use std::collections::HashSet;

use crate::audio::play::StreamSnap;
use crate::types::{Address, MonoMs};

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

#[derive(Default)]
pub struct Health {
    pub outputs: Vec<Output>,
    failed: HashSet<(String, u32)>,
    suspect: Option<(u32, MonoMs)>,
    last_reset: Option<MonoMs>,
}

impl Health {
    pub fn observe(&mut self, outputs: Vec<Output>) {
        self.failed.retain(|(name, index)| {
            outputs
                .iter()
                .any(|o| o.name == *name && o.index == *index && o.state != SinkState::Running)
        });
        for o in &outputs {
            if o.state == SinkState::Unlinked {
                self.failed.insert((o.name.clone(), o.index));
            }
        }
        self.outputs = outputs;
    }
    pub fn failed(&self, address: Address) -> bool {
        self.output(address).is_some_and(|o| self.failed.contains(&(o.name.clone(), o.index)))
    }
    pub fn running(&self, address: Address) -> bool {
        self.output(address).is_some_and(|o| o.state == SinkState::Running)
    }
    pub fn forget_server(&mut self) {
        self.outputs.clear();
        self.failed.clear();
        self.suspect = None;
    }
    pub fn output(&self, address: Address) -> Option<&Output> {
        self.outputs.iter().find(|o| {
            o.address == Some(address)
                && o.profile.as_deref().is_some_and(|p| p.contains("a2dp-sink"))
        })
    }
    pub fn check(
        &mut self,
        address: Option<Address>,
        graph: Option<&Graph>,
        eligible: bool,
        now: MonoMs,
    ) -> bool {
        let Some(index) = address
            .and_then(|a| self.output(a))
            .filter(|o| {
                eligible
                    && !matches!(o.state, SinkState::Running | SinkState::Other(_))
                    && !o.muted
                    && o.volume_percent > 0.0
                    && graph.is_some_and(|g| {
                        g.streams.iter().any(|s| {
                            s.sink == o.name
                                && !s.corked
                                && !s.mute
                                && !s.temporarily_muted
                                && s.volume > 0.0
                        })
                    })
            })
            .map(|o| o.index)
        else {
            self.suspect = None;
            return false;
        };
        let since = match self.suspect {
            Some((i, since)) if i == index => since,
            _ => {
                self.suspect = Some((index, now));
                now
            }
        };
        now.saturating_since(since) >= 3_000
            && !self.last_reset.is_some_and(|last| now.saturating_since(last) < 30_000)
    }
    pub fn started(&mut self, now: MonoMs) {
        (self.last_reset, self.suspect) = (Some(now), None);
    }
}

const HANDOFF_DRAIN_MS: u64 = 500;
const HANDOFF_MUTE_MS: u64 = 1_000;
const _: () = assert!(HANDOFF_MUTE_MS > HANDOFF_DRAIN_MS);
const RETRY_MS: u64 = 1_000;
pub(crate) const ASKED_SINK_TTL_MS: u64 = 5_000;
pub(crate) const TAKEOVER_HOLD_MS: u64 = 12_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sink {
    pub name: String,
    pub address: Option<Address>,
    pub profile: Option<String>,
}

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
    pub sinks: Vec<Sink>,
    pub streams: Vec<LiveStream>,
    pub cards: Vec<Card>,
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
    Restore(Vec<StreamSnap>),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub routed: bool,
    pub streams_ready: bool,
    pub failure: Option<&'static str>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
enum Recovery {
    #[default]
    Idle,
    Parking {
        id: u64,
        sink: String,
        via: String,
        started: MonoMs,
        until: MonoMs,
    },
    Resetting {
        output: Restart,
        started: MonoMs,
        until: MonoMs,
    },
    Relinking {
        output: Restart,
        until: MonoMs,
    },
    Settling {
        output: Restart,
        since: MonoMs,
        until: MonoMs,
        direct: bool,
    },
    Starting {
        id: u64,
        until: MonoMs,
        direct: bool,
    },
}

impl Recovery {
    fn deadline(&self) -> Option<MonoMs> {
        match self {
            Self::Idle => None,
            Self::Parking { until, .. }
            | Self::Resetting { until, .. }
            | Self::Relinking { until, .. }
            | Self::Settling { until, .. }
            | Self::Starting { until, .. } => Some(*until),
        }
    }
    fn is_direct(&self) -> bool {
        matches!(self, Self::Settling { direct: true, .. } | Self::Starting { direct: true, .. })
    }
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
    snap: StreamSnap,
    restore_sent: bool,
    missing_since: Option<MonoMs>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct RouteState {
    goal: RouteGoal,
    from: Option<String>,
    pub(crate) held: Vec<HeldStream>,
    quiet_at: Option<MonoMs>,
    asked_default: Option<MonoMs>,
    asked_move: Option<MonoMs>,
    takeover_started: Option<MonoMs>,
    recovery: Recovery,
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
    fn has_held(&self, id: u32, generation: u64) -> bool {
        self.held.iter().any(|h| h.snap.id == id && h.snap.generation == generation)
    }
    fn hold(&mut self, snap: StreamSnap) -> bool {
        if self.has_held(snap.id, snap.generation) {
            return false;
        }
        self.held.push(HeldStream { snap, restore_sent: false, missing_since: None });
        true
    }
    fn drain_held(&mut self) -> impl Iterator<Item = StreamSnap> + '_ {
        self.held.drain(..).map(|h| h.snap)
    }
    fn retire_missing(&mut self, graph: &Graph, now: MonoMs) {
        self.held.retain_mut(|h| {
            if find_held(graph, &h.snap).is_some() {
                h.missing_since = None;
                true
            } else {
                now.saturating_since(*h.missing_since.get_or_insert(now)) < RETRY_MS
            }
        });
    }
    pub(crate) fn adopt_quieted(&mut self, streams: Vec<StreamSnap>) {
        for saved in streams {
            self.hold(saved);
        }
    }
    fn quiet_due(&mut self, hot: Vec<StreamTarget>, now: MonoMs, work: &mut Vec<Work>) {
        if !hot.is_empty() && due_set(&mut self.quiet_at, now) {
            work.push(Work::Quiet(hot));
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Handoff {
    streams: Vec<StreamSnap>,
    quiet: Vec<StreamTarget>,
    muted_at: MonoMs,
    quiet_since: Option<MonoMs>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Router {
    pub(crate) state: RouteState,
    pending: Vec<Work>,
    restores: Vec<StreamSnap>,
    handoff: Option<Handoff>,
    pub(crate) asked_sink: Option<(String, MonoMs)>,
}

impl Router {
    pub fn claim(&mut self) {
        self.state.goal = RouteGoal::Claiming;
        if let Some(h) = self.handoff.take() {
            self.state.adopt_quieted(h.streams);
        }
    }
    pub fn release(&mut self) {
        if self.state.goal == RouteGoal::Claiming {
            self.state.goal = RouteGoal::Idle;
        }
        (self.state.recovery, self.state.takeover_started) = (Recovery::Idle, None);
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
        !matches!(self.state.recovery, Recovery::Idle)
    }
    pub fn holding_takeover(&self) -> bool {
        self.state.takeover_started.is_some()
    }
    pub fn extend_takeover(&mut self, now: MonoMs) {
        if let Some(started) = &mut self.state.takeover_started {
            *started = now;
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
    pub fn begin_recovery(
        &mut self,
        id: u64,
        accessory: Address,
        graph: &Graph,
        now: MonoMs,
    ) -> bool {
        if self.state.recovery.is_direct() {
            self.state.recovery = Recovery::Idle;
        }
        if self.recovering() || !self.wants_output() {
            return false;
        }
        let Some(sink) = sink_for(graph, accessory) else { return false };
        let Some(via) = speaker_sink(graph, self.state.from.as_deref(), Some(&sink.name)) else {
            eprintln!("fleetpodsd: no local output to park streams on; cannot re-arm AirPods");
            return false;
        };
        self.state.from = Some(via.clone());
        for s in
            graph.streams.iter().filter(|s| s.sink == sink.name || (s.sink == via && managed(s)))
        {
            self.state.hold(snap(s));
        }
        (self.state.quiet_at, self.state.asked_move) = (None, None);
        self.state.held.iter_mut().for_each(|h| h.restore_sent = false);
        self.state.recovery = Recovery::Parking {
            id,
            sink: sink.name.clone(),
            via,
            started: now,
            until: now.saturating_add(5_000),
        };
        self.restores.retain(|s| !self.state.has_held(s.id, s.generation));
        true
    }
    pub fn begin_output(
        &mut self,
        id: u64,
        direct: bool,
        accessory: Address,
        graph: &Graph,
        now: MonoMs,
    ) -> bool {
        if !direct {
            return self.begin_recovery(id, accessory, graph, now);
        }
        if self.recovering() || !self.wants_output() {
            return false;
        }
        let Some(sink) = sink_for(graph, accessory) else { return false };
        self.state.recovery = Recovery::Settling {
            output: Restart { id, name: sink.name.clone() },
            since: now,
            until: now.saturating_add(5_000),
            direct: true,
        };
        true
    }
    pub fn finish_recovery(&mut self, id: u64, ok: bool) -> bool {
        let Recovery::Resetting { output, until, .. } = &self.state.recovery else { return false };
        if output.id != id {
            return false;
        }
        self.state.recovery = if ok {
            Recovery::Relinking { output: output.clone(), until: *until }
        } else {
            self.state.goal = RouteGoal::Idle;
            Recovery::Idle
        };
        self.state.asked_move = None;
        true
    }
    pub fn finish_start(&mut self, id: u64, ok: bool) -> bool {
        if !matches!(self.state.recovery, Recovery::Starting { id: cur, .. } if cur == id) {
            return false;
        }
        self.state.recovery = Recovery::Idle;
        if !ok {
            self.state.goal = RouteGoal::Idle;
        }
        true
    }
    fn push_handoff(&mut self, saved: StreamSnap, now: MonoMs) -> &mut Handoff {
        let h = self.handoff.get_or_insert_with(|| Handoff {
            streams: Vec::new(),
            quiet: Vec::new(),
            muted_at: now,
            quiet_since: None,
        });
        push_unique_snap(&mut h.streams, saved);
        h
    }
    fn quiet_for_handoff(&mut self, s: &LiveStream, now: MonoMs) {
        let t = target(s);
        let h = self.push_handoff(snap(s), now);
        if !h.quiet.contains(&t) {
            h.quiet.push(t);
        }
    }
    pub fn quiet_streams(&mut self, graph: Option<&Graph>, now: MonoMs) {
        let Some(graph) = graph else { return };
        for s in &graph.streams {
            if s.mute
                || s.temporarily_muted
                || fixed(s)
                || system_sound(s)
                || self.handoff.as_ref().is_some_and(|h| {
                    h.streams.iter().any(|old| old.id == s.id && old.generation == s.generation)
                })
            {
                continue;
            }
            self.quiet_for_handoff(s, now);
        }
        if let Some(h) = &mut self.handoff {
            h.quiet_since = None;
        }
    }
    pub fn handoff(&mut self, accessory: Option<Address>, graph: Option<&Graph>, now: MonoMs) {
        self.restores.extend(self.state.drain_held());
        self.defer_restores(now);
        if let (Some(accessory), Some(graph)) = (accessory, graph) {
            if let Some(sink) = sink_for(graph, accessory) {
                for s in graph.streams.iter().filter(|s| s.sink == sink.name && managed(s)) {
                    self.quiet_for_handoff(s, now);
                }
            }
        }
        if let Some(h) = &mut self.handoff {
            h.quiet_since = None;
        }
        self.pending.clear();
        self.release();
    }
    fn defer_restores(&mut self, now: MonoMs) {
        for saved in std::mem::take(&mut self.restores) {
            self.push_handoff(saved, now);
        }
    }
    fn set_default_if_due(&mut self, sink: String, now: MonoMs, work: &mut Vec<Work>) {
        if due_set(&mut self.state.asked_default, now) {
            self.asked_sink = Some((sink.clone(), now));
            work.push(Work::SetDefault(sink));
        }
    }
    pub fn on_graph(
        &mut self,
        accessory: Option<Address>,
        graph: &Graph,
        waiting_for_grant: bool,
        now: MonoMs,
    ) -> Outcome {
        let mut work = Vec::new();
        self.state.retire_missing(graph, now);
        let pods = accessory.and_then(|a| sink_for(graph, a));
        let outcome = if !self.wants_output() {
            self.release_route(pods, graph, now, &mut work, None)
        } else if waiting_for_grant {
            self.hold_for_takeover(accessory, pods, graph, now, &mut work)
        } else {
            self.plan(accessory, pods, graph, now, &mut work)
        };
        self.pending = work;
        if self.handoff.is_some() {
            self.defer_restores(now);
        }
        outcome
    }
    fn hold_for_takeover(
        &mut self,
        accessory: Option<Address>,
        pods: Option<&Sink>,
        graph: &Graph,
        now: MonoMs,
        work: &mut Vec<Work>,
    ) -> Outcome {
        if accessory.is_none() {
            return Outcome::default();
        }
        if self
            .state
            .takeover_started
            .is_some_and(|at| now.saturating_since(at) >= TAKEOVER_HOLD_MS)
        {
            return self.release_route(pods, graph, now, work, Some("audio takeover timed out"));
        }
        self.state.note_from(graph, pods.map(|s| s.name.as_str()));
        let mut quiet = Vec::new();
        for s in &graph.streams {
            if managed(s)
                && !fixed(s)
                && follows_seat(&s.sink, self.state.from.as_deref())
                && pods.is_none_or(|p| s.sink != p.name)
                && (self.state.hold(snap(s)) || due(&self.state.quiet_at, now))
            {
                quiet.push(target(s));
            }
        }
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
        accessory: Option<Address>,
        accessory_sink: Option<&Sink>,
        graph: &Graph,
        now: MonoMs,
        work: &mut Vec<Work>,
    ) -> Outcome {
        let timeout = if self.state.recovery.deadline().is_some_and(|u| now >= u) {
            Some("audio relink/start timed out")
        } else if matches!(
            self.state.recovery,
            Recovery::Parking { started, .. } | Recovery::Resetting { started, .. }
            if now.saturating_since(started) >= 1_500
        ) {
            Some("audio recovery timed out")
        } else {
            None
        };
        if timeout.is_some() {
            return self.release_route(accessory_sink, graph, now, work, timeout);
        }
        if matches!(self.state.recovery, Recovery::Resetting { .. }) {
            return Outcome::default();
        }
        if let Recovery::Parking { id, sink, via, started, until } = self.state.recovery.clone() {
            let held_live = || self.state.held.iter().filter_map(|h| find_held(graph, &h.snap));
            let hot: Vec<_> = held_live()
                .filter(|s| (s.sink == sink || s.sink == via) && !s.mute && !s.temporarily_muted)
                .map(target)
                .collect();
            if !hot.is_empty() {
                self.state.quiet_due(hot, now, work);
                return Outcome::default();
            }
            let moving: Vec<_> = held_live().filter(|s| s.sink == sink).map(target).collect();
            if !moving.is_empty() {
                if due_set(&mut self.state.asked_move, now) {
                    work.push(Work::Move(Move { sink: via, streams: moving }));
                }
                return Outcome::default();
            }
            let output = Restart { id, name: sink };
            self.state.recovery = Recovery::Resetting { output: output.clone(), started, until };
            work.push(Work::Restart(output));
            return Outcome::default();
        }
        let Some(sink) = accessory_sink else {
            return self.hold_for_takeover(accessory, None, graph, now, work);
        };
        self.state.takeover_started = None;
        self.state.note_from(graph, Some(&sink.name));
        let on_from: Vec<&LiveStream> = self
            .state
            .from
            .as_deref()
            .map(|from| {
                graph.streams.iter().filter(|s| s.sink == from && managed(s) && !fixed(s)).collect()
            })
            .unwrap_or_default();
        let quiet: Vec<_> =
            on_from.iter().filter(|s| self.state.hold(snap(s))).map(|s| target(s)).collect();
        if !quiet.is_empty() {
            self.state.quiet_at = Some(now);
            work.push(Work::Quiet(quiet));
            return Outcome::default();
        }
        let still_hot: Vec<_> = on_from
            .iter()
            .filter(|s| !s.mute && !s.temporarily_muted && self.state.has_held(s.id, s.generation))
            .map(|s| target(s))
            .collect();
        if !still_hot.is_empty() {
            self.state.quiet_due(still_hot, now, work);
            return Outcome::default();
        }
        self.state.held.retain_mut(|h| {
            let Some(live) = find_held(graph, &h.snap) else {
                return true;
            };
            if live.id != h.snap.id || live.generation != h.snap.generation {
                (h.snap.id, h.snap.generation, h.restore_sent) = (live.id, live.generation, false);
            }
            if self.state.from.as_deref().is_some_and(|f| live.sink == f) && live.sink != sink.name
            {
                return true;
            }
            if !live.temporarily_muted && (h.snap.mute || h.restore_sent) {
                return false;
            }
            if !std::mem::replace(&mut h.restore_sent, true) {
                self.restores.push(h.snap);
            }
            true
        });
        if graph.default_sink != sink.name {
            self.set_default_if_due(sink.name.clone(), now, work);
            return Outcome::default();
        }
        self.state.asked_default = None;
        self.asked_sink = None;
        let mut moving: Vec<_> = self
            .state
            .from
            .as_deref()
            .map(|from| {
                self.state
                    .held
                    .iter()
                    .filter(|h| {
                        graph.streams.iter().any(|s| {
                            s.id == h.snap.id && s.generation == h.snap.generation && s.sink == from
                        })
                    })
                    .map(|h| StreamTarget { id: h.snap.id, generation: h.snap.generation })
                    .collect()
            })
            .unwrap_or_default();
        for s in graph.streams.iter().filter(|s| {
            managed(s)
                && s.sink != sink.name
                && !fixed(s)
                && follows_seat(&s.sink, self.state.from.as_deref())
        }) {
            let next = target(s);
            if !moving.contains(&next) {
                moving.push(next);
            }
        }
        if !moving.is_empty() && due_set(&mut self.state.asked_move, now) {
            work.push(Work::Move(Move { sink: sink.name.clone(), streams: moving.clone() }));
        }
        let complete = self.state.held.is_empty() && moving.is_empty();
        self.state.recovery = match std::mem::take(&mut self.state.recovery) {
            Recovery::Relinking { output, until } if complete => {
                Recovery::Settling { output, until, since: now, direct: false }
            }
            Recovery::Settling { output, until, .. } if !complete => {
                Recovery::Relinking { output, until }
            }
            Recovery::Settling { output, until, since, direct }
                if now.saturating_since(since) >= 250 =>
            {
                let id = output.id;
                work.push(Work::Start(output));
                Recovery::Starting { id, until, direct }
            }
            other => other,
        };
        Outcome { routed: true, streams_ready: complete, failure: None }
    }
    fn release_route(
        &mut self,
        accessory_sink: Option<&Sink>,
        graph: &Graph,
        now: MonoMs,
        work: &mut Vec<Work>,
        failure: Option<&'static str>,
    ) -> Outcome {
        self.release();
        let had_restore = !self.state.held.is_empty();
        self.restores.extend(self.state.drain_held());
        (self.state.quiet_at, self.state.asked_move) = (None, None);
        let on_accessory = accessory_sink.is_some_and(|s| s.name == graph.default_sink);
        let returning_goal = self.state.goal == RouteGoal::Returning;
        let speakers = if returning_goal {
            (!on_accessory && graph.sinks.iter().any(|s| s.name == graph.default_sink))
                .then(|| graph.default_sink.clone())
                .or_else(|| {
                    speaker_sink(
                        graph,
                        self.state.from.as_deref(),
                        accessory_sink.map(|s| s.name.as_str()),
                    )
                })
        } else {
            self.state.from.clone()
        };
        let returning: Vec<_> = match accessory_sink {
            Some(sink) if returning_goal => graph
                .streams
                .iter()
                .filter(|s| s.sink == sink.name && !fixed(s))
                .map(target)
                .collect(),
            _ => Vec::new(),
        };
        if !on_accessory && !had_restore && returning.is_empty() {
            self.state = RouteState::default();
            self.asked_sink = None;
            return Outcome { failure, ..Outcome::default() };
        }
        if let Some(sink) = speakers
            .clone()
            .filter(|_| !returning.is_empty() && due_set(&mut self.state.asked_return, now))
        {
            work.push(Work::Move(Move { sink, streams: returning }));
        }
        if on_accessory {
            if let Some(from) = speakers {
                self.set_default_if_due(from, now, work);
            }
        } else {
            (self.state.from, self.state.asked_default, self.asked_sink) = (None, None, None);
        }
        Outcome { failure, ..Outcome::default() }
    }
    pub fn take_work(&mut self, now: MonoMs, playing: bool) -> Vec<Work> {
        let mut work = Vec::new();
        let wants = self.wants_output();
        if let Some(h) = &mut self.handoff {
            if !h.quiet.is_empty() {
                work.push(Work::Quiet(std::mem::take(&mut h.quiet)));
            }
            let done = wants
                || now.saturating_since(h.muted_at) >= HANDOFF_MUTE_MS
                || (!playing
                    && now.saturating_since(*h.quiet_since.get_or_insert(now)) >= HANDOFF_DRAIN_MS);
            if playing {
                h.quiet_since = None;
            }
            if done {
                let h = self.handoff.take().unwrap();
                if wants {
                    self.state.adopt_quieted(h.streams);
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
    let not_ex = |s: &&Sink| exclude != Some(s.name.as_str());
    from.and_then(|f| graph.sinks.iter().find(|s| s.name == f && not_ex(s)))
        .or_else(|| {
            graph
                .sinks
                .iter()
                .find(|s| s.name == "omarchy_speaker_tuning" && not_ex(s))
                .or_else(|| {
                    graph
                        .sinks
                        .iter()
                        .filter(|s| s.address.is_none() && not_ex(s) && follows_seat(&s.name, None))
                        .min_by_key(|s| s.name.starts_with("alsa_output"))
                })
                .or_else(|| {
                    graph.sinks.iter().find(|s| {
                        let n = s.name.to_ascii_lowercase();
                        s.address.is_none()
                            && not_ex(s)
                            && !n.contains("hdmi")
                            && !n.contains("displayport")
                    })
                })
        })
        .map(|s| s.name.clone())
}

fn push_unique_snap(list: &mut Vec<StreamSnap>, item: StreamSnap) {
    if !list.iter().any(|s| s.id == item.id && s.generation == item.generation) {
        list.push(item);
    }
}

fn due(asked: &Option<MonoMs>, now: MonoMs) -> bool {
    asked.is_none_or(|at| now.saturating_since(at) >= RETRY_MS)
}

fn due_set(asked: &mut Option<MonoMs>, now: MonoMs) -> bool {
    if !due(asked, now) {
        return false;
    }
    *asked = Some(now);
    true
}

fn find_held<'a>(graph: &'a Graph, saved: &StreamSnap) -> Option<&'a LiveStream> {
    graph.streams.iter().find(|s| s.id == saved.id && s.generation == saved.generation).or_else(
        || graph.streams.iter().find(|s| saved.generation != 0 && s.generation == saved.generation),
    )
}

fn follows_seat(sink: &str, from: Option<&str>) -> bool {
    from == Some(sink) || {
        let n = sink.to_ascii_lowercase();
        (n.contains("speaker") && !n.contains("hdmi") && !n.contains("displayport"))
            || asahi_speaker_dsp(&n)
    }
}

/// Asahi Linux routes the built-in MacBook speakers through a DSP filter
/// chain named after the board (for example `audio_effect.j613-convolver`,
/// described as "MacBook Speakers"). Its node name never says "speaker".
fn asahi_speaker_dsp(lower: &str) -> bool {
    lower
        .strip_prefix("audio_effect.j")
        .and_then(|rest| rest.strip_suffix("-convolver"))
        .is_some_and(|board| !board.is_empty() && board.chars().all(|c| c.is_ascii_digit()))
}

pub fn playback_started(
    previous: Option<&Graph>,
    graph: &Graph,
    accessory: Address,
    from: Option<&str>,
) -> bool {
    let Some(previous) = previous else { return false };
    let pods = sink_for(graph, accessory);
    graph.streams.iter().any(|s| {
        managed(s)
            && !fixed(s)
            && (pods.is_some_and(|p| s.sink == p.name) || follows_seat(&s.sink, from))
            && !previous.streams.iter().any(|old| {
                old.generation == s.generation
                    && (s.generation != 0 || old.id == s.id)
                    && managed_ignoring_soft_mute(old)
            })
    })
}

pub fn playing_on_speakers(graph: &Graph, from: Option<&str>) -> bool {
    graph.streams.iter().any(|s| managed(s) && !fixed(s) && follows_seat(&s.sink, from))
}

pub fn monitorable(s: &LiveStream) -> bool {
    managed_ignoring_soft_mute(s) && !fixed(s)
}

/// A notification chime, volume pop or other desktop sound. It plays wherever audio already is
/// and never decides where audio should go.
pub fn system_sound(s: &LiveStream) -> bool {
    const ROLES: [&str; 5] = ["event", "notification", "alert", "a11y", "test"];
    const PROGRAMS: [&str; 14] = [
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
    let role = s.role.to_ascii_lowercase();
    let (node, binary) = (s.node.to_ascii_lowercase(), s.binary.to_ascii_lowercase());
    ROLES.contains(&role.as_str())
        || PROGRAMS
            .iter()
            .any(|p| node == *p || binary == *p || binary.rsplit('/').next() == Some(*p))
}

fn fixed(s: &LiveStream) -> bool {
    s.pinned || s.node.contains("omarchy_speaker_tuning")
}

fn sink_for(graph: &Graph, address: Address) -> Option<&Sink> {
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

fn snap(s: &LiveStream) -> StreamSnap {
    StreamSnap { id: s.id, generation: s.generation, mute: s.mute, volume: s.volume }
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
            sinks: vec![Sink {
                name: "audio_effect.j613-convolver".into(),
                address: None,
                profile: None,
            }],
            streams,
            cards: vec![],
        }
    }

    #[test]
    fn system_sounds_never_start_playback() {
        let pods = Address::parse("B4:59:76:45:41:1F").unwrap();
        let before = graph(vec![]);
        let sink = "audio_effect.j613-convolver";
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
            assert!(system_sound(&after.streams[0]));
            assert!(!managed(&after.streams[0]));
            assert!(!playback_started(Some(&before), &after, pods, None));
            assert!(!playing_on_speakers(&after, None));
        }
        assert!(!system_sound(&stream(sink)));
        let playing = graph(vec![stream(sink)]);
        assert!(playback_started(Some(&before), &playing, pods, None));
        assert!(playing_on_speakers(&playing, None));
    }

    #[test]
    fn asahi_speaker_dsp_counts_as_speakers() {
        assert!(follows_seat("audio_effect.j613-convolver", None));
        assert!(follows_seat("audio_effect.j314-convolver", None));
        assert!(!follows_seat("audio_effect.jx-convolver", None));
        assert!(!follows_seat("audio_effect.j-convolver", None));
        assert!(!follows_seat("audio_effect.mic-convolver", None));
        assert!(!follows_seat("alsa_output.platform-sound.HiFi__Headphones__sink", None));
    }
}
