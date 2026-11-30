use std::collections::{BTreeMap, BTreeSet, HashSet};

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
    pub const fn is_unhealthy(self) -> bool {
        matches!(self, Self::Unlinked | Self::Init | Self::Invalid | Self::Idle | Self::Suspended)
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
    ) -> Option<Output> {
        let bad = address.and_then(|a| self.output(a)).filter(|o| {
            eligible
                && o.state.is_unhealthy()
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
        });
        let Some(output) = bad.cloned() else {
            self.suspect = None;
            return None;
        };
        let since = match self.suspect {
            Some((i, since)) if i == output.index => since,
            _ => {
                self.suspect = Some((output.index, now));
                now
            }
        };
        (now.saturating_since(since) >= 3_000
            && !self.last_reset.is_some_and(|last| now.saturating_since(last) < 30_000))
        .then_some(output)
    }
    pub fn started(&mut self, now: MonoMs) {
        (self.last_reset, self.suspect) = (Some(now), None);
    }
}

const HANDOFF_DRAIN_MS: u64 = 500;
const HANDOFF_MUTE_MS: u64 = 1_000;
const _: () = assert!(HANDOFF_MUTE_MS > HANDOFF_DRAIN_MS);
const RETRY_MS: u64 = 1_000;
const ASKED_SINK_TTL_MS: u64 = 5_000;
const TAKEOVER_HOLD_MS: u64 = 12_000;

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub routed: bool,
    pub failure: Option<&'static str>,
}

impl Outcome {
    const fn pending() -> Self {
        Self { routed: false, failure: None }
    }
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
    },
    Starting {
        id: u64,
        until: MonoMs,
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

    fn reset_timed_out(&self, now: MonoMs) -> bool {
        matches!(self, Self::Parking { started, .. } | Self::Resetting { started, .. } if now.saturating_since(*started) >= 1_500)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct RouteState {
    want: bool,
    from: Option<String>,
    held: Vec<StreamSnap>,
    quieted: BTreeSet<(u32, u64)>,
    quiet_at: Option<MonoMs>,
    asked_default: Option<MonoMs>,
    asked_move: Option<MonoMs>,
    restore_sent: BTreeSet<(u32, u64)>,
    takeover_started: Option<MonoMs>,
    missing_since: BTreeMap<(u32, u64), MonoMs>,
    recovery: Recovery,
    direct: bool,
    returning: bool,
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

    fn prune_sets(&mut self) {
        let held = &self.held;
        let has = |k: &(u32, u64)| held.iter().any(|s| (s.id, s.generation) == *k);
        self.missing_since.retain(|k, _| has(k));
        self.quieted.retain(has);
        self.restore_sent.retain(has);
    }

    fn retire_missing(&mut self, graph: &Graph, now: MonoMs) {
        self.held.retain(|saved| {
            let key = (saved.id, saved.generation);
            if find_held(graph, saved).is_some() {
                self.missing_since.remove(&key);
                true
            } else {
                now.saturating_since(*self.missing_since.entry(key).or_insert(now)) < RETRY_MS
            }
        });
        self.prune_sets();
    }

    fn adopt_quieted(&mut self, streams: Vec<StreamSnap>) {
        for saved in streams {
            if self.quieted.insert((saved.id, saved.generation)) {
                self.held.push(saved);
            }
        }
    }

    fn quiet_due(&mut self, hot: Vec<StreamTarget>, now: MonoMs, work: &mut Vec<Work>) {
        if !hot.is_empty() && due(&self.quiet_at, now) {
            self.quiet_at = Some(now);
            work.push(Work::Quiet(hot));
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Handoff {
    streams: Vec<StreamSnap>,
    muted_at: MonoMs,
    quiet_since: Option<MonoMs>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Router {
    state: RouteState,
    pending: Vec<Work>,
    restores: Vec<StreamSnap>,
    handoff: Option<Handoff>,
    handoff_quiet: Vec<StreamTarget>,
    asked_sink: Option<(String, MonoMs)>,
}

impl Router {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn own_default(&mut self, sink: &str, now: MonoMs) -> bool {
        self.asked_sink.take().is_some_and(|(asked, at)| {
            asked == sink && now.saturating_since(at) <= ASKED_SINK_TTL_MS
        })
    }

    pub fn claim(&mut self) {
        (self.state.want, self.state.returning) = (true, false);
        if let Some(h) = self.handoff.take() {
            self.state.adopt_quieted(h.streams);
        }
    }

    pub fn release(&mut self) {
        self.state.want = false;
        self.state.recovery = Recovery::Idle;
        self.state.direct = false;
        self.state.takeover_started = None;
    }

    pub fn return_to_speakers(&mut self) {
        self.release();
        self.state.returning = true;
    }

    pub fn wants_output(&self) -> bool {
        self.state.want
    }
    pub fn source_sink(&self) -> Option<&str> {
        self.state.from.as_deref()
    }
    pub fn held_streams(&self) -> &[StreamSnap] {
        &self.state.held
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
    pub fn hold_streams(&mut self, streams: &[StreamSnap]) {
        self.state.adopt_quieted(streams.to_vec());
    }
    pub fn fail_acquisition(&mut self) {
        self.restores.extend(std::mem::take(&mut self.state.held));
        self.state.quieted.clear();
    }

    pub fn forget_server(&mut self) {
        let (want, returning, asked_return) =
            (self.state.want, self.state.returning, self.state.asked_return);
        self.state = RouteState { want, returning, asked_return, ..RouteState::default() };
        self.pending.clear();
        self.restores.clear();
        self.handoff = None;
        self.handoff_quiet.clear();
        self.asked_sink = None;
    }

    pub fn begin_recovery(
        &mut self,
        id: u64,
        accessory: Address,
        graph: &Graph,
        now: MonoMs,
    ) -> bool {
        if self.state.direct {
            (self.state.recovery, self.state.direct) = (Recovery::Idle, false);
        }
        if self.recovering() || !self.state.want {
            return false;
        }
        let Some(sink) = sink_for(graph, accessory) else { return false };
        let via = self
            .state
            .from
            .as_ref()
            .and_then(|from| graph.sinks.iter().find(|s| &s.name == from && s.name != sink.name))
            .or_else(|| graph.sinks.iter().find(|s| s.name == "omarchy_speaker_tuning"))
            .or_else(|| {
                graph.sinks.iter().find(|s| s.address.is_none() && follows_seat(&s.name, None))
            })
            .or_else(|| {
                graph.sinks.iter().find(|s| {
                    let n = s.name.to_ascii_lowercase();
                    s.address.is_none()
                        && s.name != sink.name
                        && !n.contains("hdmi")
                        && !n.contains("displayport")
                })
            });
        let Some(via) = via else {
            eprintln!("fleetpodsd: no local output to park streams on; cannot re-arm AirPods");
            return false;
        };
        self.state.from = Some(via.name.clone());
        for s in graph
            .streams
            .iter()
            .filter(|s| s.sink == sink.name || (s.sink == via.name && managed(s)))
        {
            push_unique_snap(&mut self.state.held, snap(s));
            self.state.quieted.insert((s.id, s.generation));
        }
        (self.state.quiet_at, self.state.asked_move) = (None, None);
        self.state.restore_sent.clear();
        self.state.recovery = Recovery::Parking {
            id,
            sink: sink.name.clone(),
            via: via.name.clone(),
            started: now,
            until: now.saturating_add(5_000),
        };
        self.restores.retain(|s| {
            !self.state.held.iter().any(|h| h.id == s.id && h.generation == s.generation)
        });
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
        if self.recovering() || !self.state.want {
            return false;
        }
        let Some(sink) = sink_for(graph, accessory) else { return false };
        self.state.recovery = Recovery::Settling {
            output: Restart { id, name: sink.name.clone() },
            since: now,
            until: now.saturating_add(5_000),
        };
        self.state.direct = true;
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
            self.state.want = false;
            Recovery::Idle
        };
        self.state.asked_move = None;
        true
    }

    pub fn finish_start(&mut self, id: u64, ok: bool) -> bool {
        if !matches!(self.state.recovery, Recovery::Starting { id: cur, .. } if cur == id) {
            return false;
        }
        (self.state.recovery, self.state.direct) = (Recovery::Idle, false);
        if !ok {
            self.state.want = false;
        }
        true
    }

    fn push_handoff(&mut self, saved: StreamSnap, now: MonoMs) {
        let h = self.handoff.get_or_insert_with(|| Handoff {
            streams: Vec::new(),
            muted_at: now,
            quiet_since: None,
        });
        push_unique_snap(&mut h.streams, saved);
    }

    pub fn handoff(&mut self, accessory: Option<Address>, graph: Option<&Graph>, now: MonoMs) {
        self.restores.extend(std::mem::take(&mut self.state.held));
        self.defer_restores(now);
        self.state.quieted.clear();
        self.state.restore_sent.clear();
        if let (Some(accessory), Some(graph)) = (accessory, graph) {
            for saved in audible_on_accessory(graph, accessory) {
                let target = StreamTarget { id: saved.id, generation: saved.generation };
                self.push_handoff(saved, now);
                if !self.handoff_quiet.contains(&target) {
                    self.handoff_quiet.push(target);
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
        if due(&self.state.asked_default, now) {
            self.state.asked_default = Some(now);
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
        let outcome = if waiting_for_grant {
            self.hold_for_takeover(accessory, graph, now, &mut work)
        } else {
            self.plan(accessory, graph, now, &mut work)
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
        graph: &Graph,
        now: MonoMs,
        work: &mut Vec<Work>,
    ) -> Outcome {
        self.state.retire_missing(graph, now);
        let pods = accessory.and_then(|a| sink_for(graph, a));
        if !self.state.want {
            return self.release_route(pods, graph, now, work, None);
        }
        if accessory.is_none() {
            return Outcome::pending();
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
        for s in graph.streams.iter().filter(|s| {
            managed(s)
                && !fixed(s)
                && follows_seat(&s.sink, self.state.from.as_deref())
                && pods.is_none_or(|p| s.sink != p.name)
        }) {
            if self.state.quieted.insert((s.id, s.generation)) {
                self.state.held.push(snap(s));
                quiet.push(target(s));
            } else if due(&self.state.quiet_at, now) {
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
        Outcome::pending()
    }

    fn plan(
        &mut self,
        accessory: Option<Address>,
        graph: &Graph,
        now: MonoMs,
        work: &mut Vec<Work>,
    ) -> Outcome {
        self.state.retire_missing(graph, now);
        let accessory_sink = accessory.and_then(|a| sink_for(graph, a));
        if !self.state.want {
            return self.release_route(accessory_sink, graph, now, work, None);
        }
        if self.state.recovery.deadline().is_some_and(|u| now >= u) {
            return self.release_route(
                accessory_sink,
                graph,
                now,
                work,
                Some("audio relink/start timed out"),
            );
        }
        if self.state.recovery.reset_timed_out(now) {
            return self.release_route(
                accessory_sink,
                graph,
                now,
                work,
                Some("audio recovery timed out"),
            );
        }
        if matches!(self.state.recovery, Recovery::Resetting { .. }) {
            return Outcome::pending();
        }
        if let Recovery::Parking { id, sink, via, started, until } = self.state.recovery.clone() {
            let hot: Vec<_> = self
                .state
                .held
                .iter()
                .filter_map(|s| find_held(graph, s))
                .filter(|s| (s.sink == sink || s.sink == via) && !s.mute && !s.temporarily_muted)
                .map(target)
                .collect();
            if !hot.is_empty() {
                self.state.quiet_due(hot, now, work);
                return Outcome::pending();
            }
            let moving: Vec<_> = self
                .state
                .held
                .iter()
                .filter_map(|s| find_held(graph, s))
                .filter(|s| s.sink == sink)
                .map(target)
                .collect();
            if !moving.is_empty() {
                if due(&self.state.asked_move, now) {
                    self.state.asked_move = Some(now);
                    work.push(Work::Move(Move { sink: via, streams: moving }));
                }
                return Outcome::pending();
            }
            let output = Restart { id, name: sink };
            self.state.recovery = Recovery::Resetting { output: output.clone(), started, until };
            work.push(Work::Restart(output));
            return Outcome::pending();
        }
        let Some(sink) = accessory_sink else {
            return self.hold_for_takeover(accessory, graph, now, work);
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
        let mut quiet = Vec::new();
        for s in &on_from {
            if self.state.quieted.insert((s.id, s.generation)) {
                self.state.held.push(snap(s));
                quiet.push(target(s));
            }
        }
        if !quiet.is_empty() {
            self.state.quiet_at = Some(now);
            work.push(Work::Quiet(quiet));
            return Outcome::pending();
        }
        let still_hot: Vec<_> = on_from
            .iter()
            .filter(|s| {
                !s.mute
                    && !s.temporarily_muted
                    && self.state.quieted.contains(&(s.id, s.generation))
            })
            .map(|s| target(s))
            .collect();
        if !still_hot.is_empty() {
            self.state.quiet_due(still_hot, now, work);
            return Outcome::pending();
        }
        self.restores.extend(take_arrived(&mut self.state, graph, &sink.name));
        if graph.default_sink != sink.name {
            self.set_default_if_due(sink.name.clone(), now, work);
            return Outcome::pending();
        }
        self.state.asked_default = None;
        let moving = streams_to_move(&self.state, graph, &sink.name);
        if !moving.is_empty() && due(&self.state.asked_move, now) {
            self.state.asked_move = Some(now);
            work.push(Work::Move(Move { sink: sink.name.clone(), streams: moving.clone() }));
        }
        let complete = self.state.held.is_empty() && moving.is_empty();
        self.state.recovery = match std::mem::take(&mut self.state.recovery) {
            Recovery::Relinking { output, until } if complete => {
                Recovery::Settling { output, until, since: now }
            }
            Recovery::Settling { output, until, .. } if !complete => {
                Recovery::Relinking { output, until }
            }
            Recovery::Settling { output, until, since } if now.saturating_since(since) >= 250 => {
                let id = output.id;
                work.push(Work::Start(output));
                Recovery::Starting { id, until }
            }
            other => other,
        };
        Outcome { routed: true, failure: None }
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
        let restore = std::mem::take(&mut self.state.held);
        self.state.quieted.clear();
        self.state.restore_sent.clear();
        (self.state.quiet_at, self.state.asked_move) = (None, None);
        let on_accessory = accessory_sink.is_some_and(|s| s.name == graph.default_sink);
        let speakers = if self.state.returning {
            graph
                .sinks
                .iter()
                .find(|s| !on_accessory && s.name == graph.default_sink)
                .map(|s| s.name.clone())
                .or_else(|| {
                    self.state
                        .from
                        .as_ref()
                        .filter(|n| {
                            graph.sinks.iter().any(|s| &s.name == *n)
                                && !accessory_sink.is_some_and(|s| &s.name == *n)
                        })
                        .cloned()
                })
                .or_else(|| speaker_sink(graph, accessory_sink))
        } else {
            self.state.from.clone()
        };
        let returning: Vec<_> = match accessory_sink {
            Some(sink) if self.state.returning => graph
                .streams
                .iter()
                .filter(|s| s.sink == sink.name && !fixed(s))
                .map(target)
                .collect(),
            _ => Vec::new(),
        };
        let had_restore = !restore.is_empty();
        self.restores.extend(restore);
        if !on_accessory && !had_restore && returning.is_empty() {
            self.state = RouteState::default();
            return Outcome { routed: false, failure };
        }
        if let Some(sink) =
            speakers.clone().filter(|_| !returning.is_empty() && due(&self.state.asked_return, now))
        {
            self.state.asked_return = Some(now);
            work.push(Work::Move(Move { sink, streams: returning }));
        }
        if on_accessory {
            if let Some(from) = speakers {
                self.set_default_if_due(from, now, work);
            }
        } else {
            (self.state.from, self.state.asked_default) = (None, None);
        }
        Outcome { routed: false, failure }
    }

    pub fn take_work(&mut self, now: MonoMs, playing: bool) -> Vec<Work> {
        if let Some(h) = &mut self.handoff {
            let done = self.state.want
                || now.saturating_since(h.muted_at) >= HANDOFF_MUTE_MS
                || (!playing
                    && now.saturating_since(*h.quiet_since.get_or_insert(now)) >= HANDOFF_DRAIN_MS);
            if playing {
                h.quiet_since = None;
            }
            if done {
                let h = self.handoff.take().unwrap();
                if self.state.want {
                    self.state.adopt_quieted(h.streams);
                } else {
                    self.restores.extend(h.streams);
                }
            }
        }
        let mut work = Vec::new();
        if !self.handoff_quiet.is_empty() {
            work.push(Work::Quiet(std::mem::take(&mut self.handoff_quiet)));
        }
        if !self.restores.is_empty() {
            work.push(Work::Restore(std::mem::take(&mut self.restores)));
        }
        work.append(&mut self.pending);
        work.sort_by_key(|item| u8::from(!matches!(item, Work::Quiet(_))));
        work
    }
}

fn push_unique_snap(list: &mut Vec<StreamSnap>, item: StreamSnap) {
    if !list.iter().any(|s| s.id == item.id && s.generation == item.generation) {
        list.push(item);
    }
}

fn due(asked: &Option<MonoMs>, now: MonoMs) -> bool {
    asked.is_none_or(|at| now.saturating_since(at) >= RETRY_MS)
}

fn take_arrived(state: &mut RouteState, graph: &Graph, accessory: &str) -> Vec<StreamSnap> {
    let from = state.from.clone();
    let (mut restore, mut keep) = (Vec::new(), Vec::new());
    for saved in state.held.drain(..) {
        let Some(live) = find_held(graph, &saved) else {
            keep.push(saved);
            continue;
        };
        let saved = StreamSnap { id: live.id, generation: live.generation, ..saved };
        if from.as_deref().is_some_and(|f| live.sink == f) && live.sink != accessory {
            keep.push(saved);
            continue;
        }
        if !live.temporarily_muted
            && (saved.mute || state.restore_sent.contains(&(saved.id, saved.generation)))
        {
            continue;
        }
        if state.restore_sent.insert((saved.id, saved.generation)) {
            restore.push(saved);
        }
        keep.push(saved);
    }
    state.held = keep;
    state.prune_sets();
    restore
}

fn find_held<'a>(graph: &'a Graph, saved: &StreamSnap) -> Option<&'a LiveStream> {
    graph.streams.iter().find(|s| s.id == saved.id && s.generation == saved.generation).or_else(
        || graph.streams.iter().find(|s| saved.generation != 0 && s.generation == saved.generation),
    )
}

fn streams_to_move(state: &RouteState, graph: &Graph, accessory: &str) -> Vec<StreamTarget> {
    let mut moving: Vec<_> = state
        .from
        .as_deref()
        .map(|from| {
            state
                .held
                .iter()
                .filter(|h| {
                    graph
                        .streams
                        .iter()
                        .any(|s| s.id == h.id && s.generation == h.generation && s.sink == from)
                })
                .map(|h| StreamTarget { id: h.id, generation: h.generation })
                .collect()
        })
        .unwrap_or_default();
    for s in graph.streams.iter().filter(|s| {
        managed(s)
            && s.sink != accessory
            && !fixed(s)
            && follows_seat(&s.sink, state.from.as_deref())
    }) {
        let next = target(s);
        if !moving.contains(&next) {
            moving.push(next);
        }
    }
    moving
}

fn follows_seat(sink: &str, from: Option<&str>) -> bool {
    from == Some(sink) || {
        let n = sink.to_ascii_lowercase();
        n.contains("speaker") && !n.contains("hdmi") && !n.contains("displayport")
    }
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

fn speaker_sink(graph: &Graph, accessory: Option<&Sink>) -> Option<String> {
    let mut found = None;
    for s in &graph.sinks {
        if accessory.is_some_and(|p| p.name == s.name) || !follows_seat(&s.name, None) {
            continue;
        }
        if !s.name.starts_with("alsa_output") {
            return Some(s.name.clone());
        }
        found.get_or_insert(&s.name);
    }
    found.cloned()
}

fn fixed(s: &LiveStream) -> bool {
    s.pinned || s.node.contains("omarchy_speaker_tuning")
}

fn sink_for(graph: &Graph, address: Address) -> Option<&Sink> {
    let mut found = None;
    for s in graph.sinks.iter().filter(|s| s.address == Some(address)) {
        if s.profile.as_deref().is_some_and(|p| p.contains("a2dp")) {
            return Some(s);
        }
        if found.is_none()
            && s.profile.as_deref().is_none_or(|p| !p.contains("headset") && !p.contains("sco"))
        {
            found = Some(s);
        }
    }
    found.or_else(|| graph.sinks.iter().find(|s| s.address == Some(address)))
}

fn managed_ignoring_soft_mute(s: &LiveStream) -> bool {
    !s.corked
        && !s.mute
        && !matches!(s.role.to_ascii_lowercase().as_str(), "event" | "notification")
}

pub fn managed(s: &LiveStream) -> bool {
    !s.temporarily_muted && managed_ignoring_soft_mute(s)
}

pub fn audible_on_accessory(graph: &Graph, accessory: Address) -> Vec<StreamSnap> {
    let Some(sink) = sink_for(graph, accessory) else { return Vec::new() };
    graph.streams.iter().filter(|s| s.sink == sink.name && managed(s)).map(snap).collect()
}

fn snap(s: &LiveStream) -> StreamSnap {
    StreamSnap { id: s.id, generation: s.generation, mute: s.mute, volume: s.volume }
}

fn target(s: &LiveStream) -> StreamTarget {
    StreamTarget { id: s.id, generation: s.generation }
}
