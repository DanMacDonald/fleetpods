use std::collections::{BTreeMap, BTreeSet};

use crate::audio::play::StreamSnap;
use crate::types::{Address, MonoMs};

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
}

#[derive(Clone, Debug, Default, PartialEq)]
struct RouteAction {
    routed: bool,
    quiet: Vec<StreamTarget>,
    set_default: Option<String>,
    move_streams: Option<Move>,
    restore: Vec<StreamSnap>,
    state: RouteState,
    restart_output: Option<Restart>,
    start_output: Option<Restart>,
    failure: Option<&'static str>,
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
    traced: String,
}

impl Router {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn trace_unrouted(&mut self, routed: bool, context: &str) {
        let text = if routed || !self.state.want {
            String::new()
        } else {
            format!(
                "{context} from={:?} held={} quieted={} takeover={} asked_default={} recovery={:?}",
                self.state.from,
                self.state.held.len(),
                self.state.quieted.len(),
                self.state.takeover_started.is_some(),
                self.state.asked_default.is_some(),
                self.state.recovery,
            )
        };
        if text != self.traced {
            if !text.is_empty() {
                eprintln!("fleetpodsd: stream route incomplete: {text}");
            }
            self.traced = text;
        }
    }

    pub fn own_default(&mut self, sink: &str, now: MonoMs) -> bool {
        self.asked_sink.take().is_some_and(|(asked, at)| {
            asked == sink && now.saturating_since(at) <= ASKED_SINK_TTL_MS
        })
    }

    pub fn claim(&mut self) {
        self.state.want = true;
        self.state.returning = false;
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
            self.state.recovery = Recovery::Idle;
            self.state.direct = false;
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
        self.state.quiet_at = None;
        self.state.asked_move = None;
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
        self.state.recovery = Recovery::Idle;
        self.state.direct = false;
        if !ok {
            self.state.want = false;
        }
        true
    }

    pub fn handoff(&mut self, accessory: Option<Address>, graph: Option<&Graph>, now: MonoMs) {
        self.restores.extend(std::mem::take(&mut self.state.held));
        self.defer_restores(now);
        self.state.quieted.clear();
        self.state.restore_sent.clear();
        if let (Some(accessory), Some(graph)) = (accessory, graph) {
            for saved in audible_on_accessory(graph, accessory) {
                let h = self.handoff.get_or_insert_with(|| Handoff {
                    streams: Vec::new(),
                    muted_at: now,
                    quiet_since: None,
                });
                let target = StreamTarget { id: saved.id, generation: saved.generation };
                push_unique_snap(&mut h.streams, saved);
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
            let h = self.handoff.get_or_insert_with(|| Handoff {
                streams: Vec::new(),
                muted_at: now,
                quiet_since: None,
            });
            push_unique_snap(&mut h.streams, saved);
        }
    }

    pub fn on_graph(
        &mut self,
        accessory: Option<Address>,
        graph: &Graph,
        waiting_for_grant: bool,
        now: MonoMs,
    ) -> Outcome {
        let state = std::mem::take(&mut self.state);
        let action = if waiting_for_grant {
            hold_for_takeover(state, accessory, graph, now)
        } else {
            plan(state, accessory, graph, now)
        };
        let mut work = Vec::new();
        if !action.quiet.is_empty() {
            work.push(Work::Quiet(action.quiet));
        }
        if let Some(r) = action.restart_output {
            work.push(Work::Restart(r));
        }
        if let Some(s) = action.start_output {
            work.push(Work::Start(s));
        }
        if let Some(name) = action.set_default {
            self.asked_sink = Some((name.clone(), now));
            work.push(Work::SetDefault(name));
        }
        if let Some(m) = action.move_streams {
            work.push(Work::Move(m));
        }
        self.state = action.state;
        self.pending = work;
        self.restores.extend(action.restore);
        if self.handoff.is_some() {
            self.defer_restores(now);
        }
        Outcome { routed: action.routed, failure: action.failure }
    }

    pub fn take_work(&mut self, now: MonoMs, playing: bool) -> Vec<Work> {
        if let Some(h) = &mut self.handoff {
            let done = if self.state.want {
                true
            } else if playing {
                h.quiet_since = None;
                now.saturating_since(h.muted_at) >= HANDOFF_MUTE_MS
            } else {
                now.saturating_since(*h.quiet_since.get_or_insert(now)) >= HANDOFF_DRAIN_MS
                    || now.saturating_since(h.muted_at) >= HANDOFF_MUTE_MS
            };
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

fn hold_for_takeover(
    mut state: RouteState,
    accessory: Option<Address>,
    graph: &Graph,
    now: MonoMs,
) -> RouteAction {
    state.retire_missing(graph, now);
    let pods = accessory.and_then(|a| sink_for(graph, a));
    if !state.want {
        return release(state, pods, graph, now);
    }
    if accessory.is_none() {
        return RouteAction { state, ..RouteAction::default() };
    }
    if state.takeover_started.is_some_and(|at| now.saturating_since(at) >= TAKEOVER_HOLD_MS) {
        return RouteAction {
            failure: Some("audio takeover timed out"),
            ..release(state, pods, graph, now)
        };
    }
    if state.from.is_none()
        && !graph.default_sink.is_empty()
        && pods.is_none_or(|s| graph.default_sink != s.name)
    {
        state.from = Some(graph.default_sink.clone());
    }
    let mut quiet = Vec::new();
    for s in graph.streams.iter().filter(|s| {
        managed(s)
            && !fixed(s)
            && follows_seat(&s.sink, state.from.as_deref())
            && pods.is_none_or(|p| s.sink != p.name)
    }) {
        if state.quieted.insert((s.id, s.generation)) {
            state.held.push(snap(s));
            quiet.push(target(s));
        } else if due(&state.quiet_at, now) {
            quiet.push(target(s));
        }
    }
    if !state.held.is_empty() {
        state.takeover_started.get_or_insert(now);
    }
    if !quiet.is_empty() {
        state.quiet_at = Some(now);
    }
    RouteAction { quiet, state, ..RouteAction::default() }
}

fn plan(
    mut state: RouteState,
    accessory: Option<Address>,
    graph: &Graph,
    now: MonoMs,
) -> RouteAction {
    state.retire_missing(graph, now);
    let accessory_sink = accessory.and_then(|a| sink_for(graph, a));
    if !state.want {
        return release(state, accessory_sink, graph, now);
    }
    if state.recovery.deadline().is_some_and(|u| now >= u) {
        return RouteAction {
            failure: Some("audio relink/start timed out"),
            ..release(state, accessory_sink, graph, now)
        };
    }
    if state.recovery.reset_timed_out(now) {
        return RouteAction {
            failure: Some("audio recovery timed out"),
            ..release(state, accessory_sink, graph, now)
        };
    }
    if matches!(state.recovery, Recovery::Resetting { .. }) {
        return RouteAction { state, ..RouteAction::default() };
    }
    if let Recovery::Parking { id, sink, via, started, until } = state.recovery.clone() {
        let hot: Vec<_> = state
            .held
            .iter()
            .filter_map(|s| find_held(graph, s))
            .filter(|s| (s.sink == sink || s.sink == via) && !s.mute && !s.temporarily_muted)
            .map(target)
            .collect();
        if !hot.is_empty() {
            let quiet = if due(&state.quiet_at, now) {
                state.quiet_at = Some(now);
                hot
            } else {
                Vec::new()
            };
            return RouteAction { quiet, state, ..RouteAction::default() };
        }
        let moving: Vec<_> = state
            .held
            .iter()
            .filter_map(|s| find_held(graph, s))
            .filter(|s| s.sink == sink)
            .map(target)
            .collect();
        if !moving.is_empty() {
            let move_streams = due(&state.asked_move, now).then(|| {
                state.asked_move = Some(now);
                Move { sink: via, streams: moving }
            });
            return RouteAction { move_streams, state, ..RouteAction::default() };
        }
        let output = Restart { id, name: sink };
        state.recovery = Recovery::Resetting { output: output.clone(), started, until };
        return RouteAction { restart_output: Some(output), state, ..RouteAction::default() };
    }
    let Some(sink) = accessory_sink else {
        return hold_for_takeover(state, accessory, graph, now);
    };
    state.takeover_started = None;
    if state.from.is_none() && !graph.default_sink.is_empty() && graph.default_sink != sink.name {
        state.from = Some(graph.default_sink.clone());
    }
    let on_from: Vec<&LiveStream> = match state.from.as_deref() {
        Some(from) => {
            graph.streams.iter().filter(|s| s.sink == from && managed(s) && !fixed(s)).collect()
        }
        None => Vec::new(),
    };
    let mut quiet = Vec::new();
    for s in &on_from {
        if state.quieted.insert((s.id, s.generation)) {
            state.held.push(snap(s));
            quiet.push(target(s));
        }
    }
    if !quiet.is_empty() {
        state.quiet_at = Some(now);
        return RouteAction { quiet, state, ..RouteAction::default() };
    }
    let still_hot: Vec<_> = on_from
        .iter()
        .filter(|s| {
            !s.mute && !s.temporarily_muted && state.quieted.contains(&(s.id, s.generation))
        })
        .map(|s| target(s))
        .collect();
    if !still_hot.is_empty() {
        let quiet = if due(&state.quiet_at, now) {
            state.quiet_at = Some(now);
            still_hot
        } else {
            Vec::new()
        };
        return RouteAction { quiet, state, ..RouteAction::default() };
    }
    let restore = take_arrived(&mut state, graph, &sink.name);
    if graph.default_sink != sink.name {
        let set_default = due(&state.asked_default, now).then(|| {
            state.asked_default = Some(now);
            sink.name.clone()
        });
        return RouteAction { set_default, restore, state, ..RouteAction::default() };
    }
    state.asked_default = None;
    let moving = streams_to_move(&state, graph, &sink.name);
    let move_streams = (!moving.is_empty() && due(&state.asked_move, now)).then(|| {
        state.asked_move = Some(now);
        Move { sink: sink.name.clone(), streams: moving.clone() }
    });
    let mut start_output = None;
    let complete = state.held.is_empty() && moving.is_empty();
    state.recovery = match state.recovery {
        Recovery::Relinking { output, until } if complete => {
            Recovery::Settling { output, until, since: now }
        }
        Recovery::Settling { output, until, since } => {
            if !complete {
                Recovery::Relinking { output, until }
            } else if now.saturating_since(since) >= 250 {
                let id = output.id;
                start_output = Some(output);
                Recovery::Starting { id, until }
            } else {
                Recovery::Settling { output, until, since }
            }
        }
        other => other,
    };
    RouteAction {
        routed: true,
        move_streams,
        restore,
        state,
        start_output,
        ..RouteAction::default()
    }
}

fn release(
    mut state: RouteState,
    accessory_sink: Option<&Sink>,
    graph: &Graph,
    now: MonoMs,
) -> RouteAction {
    state.recovery = Recovery::Idle;
    state.direct = false;
    let restore = std::mem::take(&mut state.held);
    state.quieted.clear();
    state.restore_sent.clear();
    state.takeover_started = None;
    state.quiet_at = None;
    state.asked_move = None;
    state.want = false;
    let on_accessory = accessory_sink.is_some_and(|s| s.name == graph.default_sink);
    let speakers = if state.returning {
        graph
            .sinks
            .iter()
            .find(|s| !on_accessory && s.name == graph.default_sink)
            .map(|s| s.name.clone())
            .or_else(|| {
                state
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
        state.from.clone()
    };
    let returning: Vec<_> = match accessory_sink {
        Some(sink) if state.returning => {
            graph.streams.iter().filter(|s| s.sink == sink.name && !fixed(s)).map(target).collect()
        }
        _ => Vec::new(),
    };
    if !on_accessory && restore.is_empty() && returning.is_empty() {
        return RouteAction { restore, ..RouteAction::default() };
    }
    let move_streams = speakers
        .clone()
        .filter(|_| !returning.is_empty() && due(&state.asked_return, now))
        .map(|sink| {
            state.asked_return = Some(now);
            Move { sink, streams: returning }
        });
    let set_default = if on_accessory {
        speakers.and_then(|from| {
            due(&state.asked_default, now).then(|| {
                state.asked_default = Some(now);
                from
            })
        })
    } else {
        state.from = None;
        state.asked_default = None;
        None
    };
    RouteAction { set_default, move_streams, restore, state, ..RouteAction::default() }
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
    let mut moving: Vec<_> = match state.from.as_deref() {
        Some(from) => state
            .held
            .iter()
            .filter(|h| {
                graph
                    .streams
                    .iter()
                    .any(|s| s.id == h.id && s.generation == h.generation && s.sink == from)
            })
            .map(|h| StreamTarget { id: h.id, generation: h.generation })
            .collect(),
        None => Vec::new(),
    };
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
