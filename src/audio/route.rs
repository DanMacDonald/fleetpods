use std::collections::{BTreeMap, BTreeSet};

use crate::audio::play::StreamSnap;
use crate::types::{Address, MonoMs};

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
    /// PipeWire node or application name. The speaker-tuning output is not a playback stream.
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
        match self {
            Self::Parking { started, .. } | Self::Resetting { started, .. } => {
                now.saturating_since(*started) >= 1_500
            }
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Restart {
    pub id: u64,
    pub name: String,
}

impl RouteState {
    fn retire_missing(&mut self, graph: &Graph, now: MonoMs) {
        self.held.retain(|saved| {
            let key = (saved.id, saved.generation);
            if find_held(graph, saved).is_some() {
                self.missing_since.remove(&key);
                return true;
            }
            let since = *self.missing_since.entry(key).or_insert(now);
            now.saturating_since(since) < RETRY_MS
        });
        self.missing_since.retain(|key, _| self.held.iter().any(|s| (s.id, s.generation) == *key));
        self.quieted.retain(|key| self.held.iter().any(|s| (s.id, s.generation) == *key));
        self.restore_sent.retain(|key| self.held.iter().any(|s| (s.id, s.generation) == *key));
    }

    pub fn recovering(&self) -> bool {
        !matches!(self.recovery, Recovery::Idle)
    }

    pub fn holding_takeover(&self) -> bool {
        self.takeover_started.is_some()
    }

    pub fn forget_server(&mut self) {
        self.recovery = Recovery::Idle;
        self.direct = false;
        self.held.clear();
        self.missing_since.clear();
        self.quieted.clear();
        self.quiet_at = None;
        self.asked_default = None;
        self.asked_move = None;
        self.restore_sent.clear();
        self.takeover_started = None;
        self.from = None;
    }

    pub fn new() -> Self {
        Self {
            want: false,
            from: None,
            held: Vec::new(),
            quieted: BTreeSet::new(),
            quiet_at: None,
            asked_default: None,
            asked_move: None,
            restore_sent: BTreeSet::new(),
            takeover_started: None,
            missing_since: BTreeMap::new(),
            recovery: Recovery::Idle,
            direct: false,
            returning: false,
            asked_return: None,
        }
    }

    pub fn begin_direct(
        &mut self,
        id: u64,
        accessory: Address,
        graph: &Graph,
        now: MonoMs,
    ) -> bool {
        if self.recovering() || !self.want {
            return false;
        }
        let Some(sink) = sink_for(graph, accessory) else {
            return false;
        };
        self.recovery = Recovery::Settling {
            output: Restart { id, name: sink.name.clone() },
            since: now,
            until: now.saturating_add(5_000),
        };
        self.direct = true;
        true
    }

    pub fn begin_recovery(
        &mut self,
        id: u64,
        accessory: Address,
        graph: &Graph,
        now: MonoMs,
    ) -> bool {
        if self.direct {
            self.recovery = Recovery::Idle;
            self.direct = false;
        }
        if self.recovering() || !self.want {
            return false;
        }
        let Some(sink) = sink_for(graph, accessory) else {
            return false;
        };
        let via = self
            .from
            .as_ref()
            .and_then(|from| graph.sinks.iter().find(|s| &s.name == from && s.name != sink.name))
            .or_else(|| graph.sinks.iter().find(|s| s.name == "omarchy_speaker_tuning"))
            .or_else(|| {
                graph.sinks.iter().find(|s| s.address.is_none() && follows_seat(&s.name, None))
            })
            .or_else(|| {
                graph.sinks.iter().find(|s| {
                    let name = s.name.to_ascii_lowercase();
                    s.address.is_none()
                        && s.name != sink.name
                        && !name.contains("hdmi")
                        && !name.contains("displayport")
                })
            });
        let Some(via) = via else {
            eprintln!("fleetpodsd: no local output to park streams on; cannot re-arm AirPods");
            return false;
        };
        self.from = Some(via.name.clone());
        for stream in graph.streams.iter().filter(|stream| {
            stream.sink == sink.name || (stream.sink == via.name && managed(stream))
        }) {
            if !self.held.iter().any(|s| s.id == stream.id && s.generation == stream.generation) {
                self.held.push(snap(stream));
            }
            self.quieted.insert((stream.id, stream.generation));
        }
        self.quiet_at = None;
        self.asked_move = None;
        self.restore_sent.clear();
        self.recovery = Recovery::Parking {
            id,
            sink: sink.name.clone(),
            via: via.name.clone(),
            started: now,
            until: now.saturating_add(5_000),
        };
        true
    }

    pub fn adopt_quieted(&mut self, streams: Vec<StreamSnap>) {
        for saved in streams {
            if self.quieted.insert((saved.id, saved.generation)) {
                self.held.push(saved);
            }
        }
    }

    pub fn finish_recovery(&mut self, id: u64, ok: bool) -> bool {
        let Recovery::Resetting { output, until, .. } = &self.recovery else { return false };
        if output.id != id {
            return false;
        }
        self.recovery = if ok {
            Recovery::Relinking { output: output.clone(), until: *until }
        } else {
            self.want = false;
            Recovery::Idle
        };
        self.asked_move = None;
        true
    }

    pub fn finish_start(&mut self, id: u64, ok: bool) -> bool {
        if !matches!(self.recovery, Recovery::Starting { id: current, .. } if current == id) {
            return false;
        }
        self.recovery = Recovery::Idle;
        self.direct = false;
        if !ok {
            self.want = false;
        }
        true
    }
}

impl Default for RouteState {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Move {
    pub sink: String,
    pub streams: Vec<StreamTarget>,
}

#[derive(Clone, Debug, PartialEq)]
struct RouteAction {
    pub routed: bool,
    pub quiet: Vec<StreamTarget>,
    pub set_default: Option<String>,
    pub move_streams: Option<Move>,
    pub restore: Vec<StreamSnap>,
    pub state: RouteState,
    pub restart_output: Option<Restart>,
    pub start_output: Option<Restart>,
    pub failure: Option<&'static str>,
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

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Router {
    state: RouteState,
    pending: Vec<Work>,
    restores: Vec<StreamSnap>,
    handoff: Option<Handoff>,
    handoff_quiet: Vec<StreamTarget>,
    asked_sink: Option<(String, MonoMs)>,
    traced: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Handoff {
    streams: Vec<StreamSnap>,
    muted_at: MonoMs,
    quiet_since: Option<MonoMs>,
}

impl Router {
    pub fn new() -> Self {
        Self {
            state: RouteState::new(),
            pending: Vec::new(),
            restores: Vec::new(),
            handoff: None,
            handoff_quiet: Vec::new(),
            asked_sink: None,
            traced: String::new(),
        }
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
        if let Some(handoff) = self.handoff.take() {
            self.state.adopt_quieted(handoff.streams);
        }
    }
    pub fn release(&mut self) {
        self.state.want = false;
        self.state.recovery = Recovery::Idle;
        self.state.direct = false;
        self.state.takeover_started = None;
    }
    pub fn return_to_speakers(&mut self) {
        self.state.want = false;
        self.state.returning = true;
        self.state.recovery = Recovery::Idle;
        self.state.direct = false;
        self.state.takeover_started = None;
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
        self.state.recovering()
    }
    pub fn holding_takeover(&self) -> bool {
        self.state.holding_takeover()
    }
    pub fn extend_takeover(&mut self, now: MonoMs) {
        if let Some(started) = self.state.takeover_started.as_mut() {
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
        self.state.forget_server();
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
        if !self.state.begin_recovery(id, accessory, graph, now) {
            return false;
        }
        self.restores.retain(|saved| {
            !self
                .state
                .held
                .iter()
                .any(|held| held.id == saved.id && held.generation == saved.generation)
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
        if direct {
            return self.state.begin_direct(id, accessory, graph, now);
        }
        self.begin_recovery(id, accessory, graph, now)
    }

    pub fn finish_recovery(&mut self, id: u64, ok: bool) -> bool {
        self.state.finish_recovery(id, ok)
    }

    pub fn finish_start(&mut self, id: u64, ok: bool) -> bool {
        self.state.finish_start(id, ok)
    }

    pub fn handoff(&mut self, accessory: Option<Address>, graph: Option<&Graph>, now: MonoMs) {
        self.restores.extend(std::mem::take(&mut self.state.held));
        self.defer_restores(now);
        self.state.quieted.clear();
        self.state.restore_sent.clear();
        if let (Some(accessory), Some(graph)) = (accessory, graph) {
            for saved in audible_on_accessory(graph, accessory) {
                let handoff = self.handoff.get_or_insert_with(|| Handoff {
                    streams: Vec::new(),
                    muted_at: now,
                    quiet_since: None,
                });
                if !handoff
                    .streams
                    .iter()
                    .any(|s| s.id == saved.id && s.generation == saved.generation)
                {
                    handoff.streams.push(saved);
                }
                let target = StreamTarget { id: saved.id, generation: saved.generation };
                if !self.handoff_quiet.contains(&target) {
                    self.handoff_quiet.push(target);
                }
            }
        }
        if let Some(handoff) = &mut self.handoff {
            handoff.quiet_since = None;
        }
        self.pending.clear();
        self.release();
    }

    fn defer_restores(&mut self, now: MonoMs) {
        for saved in std::mem::take(&mut self.restores) {
            let handoff = self.handoff.get_or_insert_with(|| Handoff {
                streams: Vec::new(),
                muted_at: now,
                quiet_since: None,
            });
            if !handoff.streams.iter().any(|s| s.id == saved.id && s.generation == saved.generation)
            {
                handoff.streams.push(saved);
            }
        }
    }

    fn pace_handoff(&mut self, now: MonoMs, playing: bool) {
        let Some(handoff) = &mut self.handoff else {
            return;
        };
        if !self.state.want {
            let quiet = if playing {
                handoff.quiet_since = None;
                false
            } else {
                let since = *handoff.quiet_since.get_or_insert(now);
                now.saturating_since(since) >= HANDOFF_DRAIN_MS
            };
            if !quiet && now.saturating_since(handoff.muted_at) < HANDOFF_MUTE_MS {
                return;
            }
        }
        let handoff = self.handoff.take().unwrap();
        if self.state.want {
            self.state.adopt_quieted(handoff.streams);
        } else {
            self.restores.extend(handoff.streams);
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
        if let Some(restart) = action.restart_output {
            work.push(Work::Restart(restart));
        }
        if let Some(start) = action.start_output {
            work.push(Work::Start(start));
        }
        if let Some(name) = action.set_default {
            self.asked_sink = Some((name.clone(), now));
            work.push(Work::SetDefault(name));
        }
        if let Some(moves) = action.move_streams {
            work.push(Work::Move(moves));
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
        self.pace_handoff(now, playing);
        let mut work = Vec::new();
        if !self.handoff_quiet.is_empty() {
            work.push(Work::Quiet(std::mem::take(&mut self.handoff_quiet)));
        }
        if !self.restores.is_empty() {
            work.push(Work::Restore(std::mem::take(&mut self.restores)));
        }
        work.append(&mut self.pending);
        work.sort_by_key(|item| if matches!(item, Work::Quiet(_)) { 0 } else { 1 });
        work
    }
}

impl Default for Router {
    fn default() -> Self {
        Self::new()
    }
}

const HANDOFF_DRAIN_MS: u64 = 500;
const HANDOFF_MUTE_MS: u64 = 1_000;
const _: () = assert!(HANDOFF_MUTE_MS > HANDOFF_DRAIN_MS);

const RETRY_MS: u64 = 1_000;
const ASKED_SINK_TTL_MS: u64 = 5_000;
const TAKEOVER_HOLD_MS: u64 = 12_000;

fn hold_for_takeover(
    mut state: RouteState,
    accessory: Option<Address>,
    graph: &Graph,
    now: MonoMs,
) -> RouteAction {
    state.retire_missing(graph, now);
    let pods = accessory.and_then(|address| sink_for(graph, address));
    if !state.want {
        return release(state, pods, graph, now);
    }
    if accessory.is_none() {
        return waiting(state);
    }
    if state.takeover_started.is_some_and(|at| now.saturating_since(at) >= TAKEOVER_HOLD_MS) {
        let mut action = release(state, pods, graph, now);
        action.failure = Some("audio takeover timed out");
        return action;
    }
    if state.from.is_none()
        && !graph.default_sink.is_empty()
        && pods.is_none_or(|sink| graph.default_sink != sink.name)
    {
        state.from = Some(graph.default_sink.clone());
    }
    let mut quiet = Vec::new();
    for stream in graph.streams.iter().filter(|stream| {
        managed(stream)
            && !fixed(stream)
            && follows_seat(&stream.sink, state.from.as_deref())
            && pods.is_none_or(|sink| stream.sink != sink.name)
    }) {
        if state.quieted.insert((stream.id, stream.generation)) {
            state.held.push(snap(stream));
            quiet.push(target(stream));
        } else if due(&state.quiet_at, now) {
            quiet.push(target(stream));
        }
    }
    if !state.held.is_empty() {
        state.takeover_started.get_or_insert(now);
    }
    if !quiet.is_empty() {
        state.quiet_at = Some(now);
    }
    waiting_with(state, quiet, Vec::new())
}

fn plan(
    mut state: RouteState,
    accessory: Option<Address>,
    graph: &Graph,
    now: MonoMs,
) -> RouteAction {
    state.retire_missing(graph, now);
    let accessory_sink = accessory.and_then(|address| sink_for(graph, address));
    if !state.want {
        return release(state, accessory_sink, graph, now);
    }
    if state.recovery.deadline().is_some_and(|until| now >= until) {
        let mut action = release(state, accessory_sink, graph, now);
        action.failure = Some("audio relink/start timed out");
        return action;
    }
    if state.recovery.reset_timed_out(now) {
        let mut action = release(state, accessory_sink, graph, now);
        action.failure = Some("audio recovery timed out");
        return action;
    }
    if matches!(state.recovery, Recovery::Resetting { .. }) {
        return waiting(state);
    }
    if let Recovery::Parking { id, sink, via, started, until } = state.recovery.clone() {
        let on_pods: Vec<_> = state
            .held
            .iter()
            .filter_map(|s| find_held(graph, s))
            .filter(|s| s.sink == sink)
            .collect();
        let hot: Vec<_> = state
            .held
            .iter()
            .filter_map(|saved| find_held(graph, saved))
            .filter(|s| (s.sink == sink || s.sink == via) && !s.mute && !s.temporarily_muted)
            .map(target)
            .collect();
        if !hot.is_empty() {
            if due(&state.quiet_at, now) {
                state.quiet_at = Some(now);
                return waiting_with(state, hot, Vec::new());
            }
            return waiting(state);
        }
        let moving: Vec<_> = on_pods.iter().map(|s| target(s)).collect();
        if !moving.is_empty() {
            let ask = due(&state.asked_move, now);
            if ask {
                state.asked_move = Some(now);
            }
            let mut action = waiting(state);
            if ask {
                action.move_streams = Some(Move { sink: via, streams: moving });
            }
            return action;
        }
        let output = Restart { id, name: sink };
        state.recovery = Recovery::Resetting { output: output.clone(), started, until };
        let mut action = waiting(state);
        action.restart_output = Some(output);
        return action;
    }
    let Some(sink) = accessory_sink else {
        return hold_for_takeover(state, accessory, graph, now);
    };
    state.takeover_started = None;
    if state.from.is_none() && !graph.default_sink.is_empty() && graph.default_sink != sink.name {
        state.from = Some(graph.default_sink.clone());
    }
    let on_from = on_sink(graph, state.from.as_deref());
    let mut quiet = Vec::new();
    for stream in &on_from {
        let key = (stream.id, stream.generation);
        if state.quieted.insert(key) {
            state.held.push(snap(stream));
            quiet.push(target(stream));
        }
    }
    if !quiet.is_empty() {
        state.quiet_at = Some(now);
        return waiting_with(state, quiet, Vec::new());
    }
    let still_hot: Vec<StreamTarget> = on_from
        .iter()
        .filter(|stream| {
            !stream.mute
                && !stream.temporarily_muted
                && state.quieted.contains(&(stream.id, stream.generation))
        })
        .map(|stream| target(stream))
        .collect();
    if !still_hot.is_empty() {
        if due(&state.quiet_at, now) {
            state.quiet_at = Some(now);
            return waiting_with(state, still_hot, Vec::new());
        }
        return waiting(state);
    }
    let restore = take_arrived(&mut state, graph, &sink.name);
    if graph.default_sink != sink.name {
        let set_default = if due(&state.asked_default, now) {
            state.asked_default = Some(now);
            Some(sink.name.clone())
        } else {
            None
        };
        return RouteAction {
            routed: false,
            quiet: Vec::new(),
            set_default,
            move_streams: None,
            restore,
            state,
            restart_output: None,
            start_output: None,
            failure: None,
        };
    }
    state.asked_default = None;
    let moving = streams_to_move(&state, graph, &sink.name);
    let move_streams = if moving.is_empty() {
        None
    } else if due(&state.asked_move, now) {
        state.asked_move = Some(now);
        Some(Move { sink: sink.name.clone(), streams: moving })
    } else {
        None
    };
    let mut start_output = None;
    let complete = state.held.is_empty() && moving_is_complete(&state, graph, &sink.name);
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
        quiet: Vec::new(),
        set_default: None,
        move_streams,
        restore,
        state,
        restart_output: None,
        start_output,
        failure: None,
    }
}

fn moving_is_complete(state: &RouteState, graph: &Graph, sink: &str) -> bool {
    streams_to_move(state, graph, sink).is_empty()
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
    let on_accessory = accessory_sink.is_some_and(|sink| sink.name == graph.default_sink);
    let speakers = if state.returning {
        graph
            .sinks
            .iter()
            .find(|sink| !on_accessory && sink.name == graph.default_sink)
            .map(|sink| sink.name.clone())
            .or_else(|| {
                state
                    .from
                    .as_ref()
                    .filter(|name| {
                        graph.sinks.iter().any(|sink| &sink.name == *name)
                            && !accessory_sink.is_some_and(|sink| &sink.name == *name)
                    })
                    .cloned()
            })
            .or_else(|| speaker_sink(graph, accessory_sink))
    } else {
        state.from.clone()
    };
    let returning: Vec<StreamTarget> = match accessory_sink {
        Some(sink) if state.returning => graph
            .streams
            .iter()
            .filter(|stream| stream.sink == sink.name && returnable(stream))
            .map(target)
            .collect(),
        _ => Vec::new(),
    };
    if !on_accessory && restore.is_empty() && returning.is_empty() {
        return RouteAction {
            routed: false,
            quiet: Vec::new(),
            set_default: None,
            move_streams: None,
            restore,
            state: RouteState::new(),
            restart_output: None,
            start_output: None,
            failure: None,
        };
    }
    let move_streams = match speakers.clone() {
        Some(sink) if !returning.is_empty() && due(&state.asked_return, now) => {
            state.asked_return = Some(now);
            Some(Move { sink, streams: returning })
        }
        _ => None,
    };
    let set_default = if on_accessory {
        speakers.and_then(|from| {
            if due(&state.asked_default, now) {
                state.asked_default = Some(now);
                Some(from)
            } else {
                None
            }
        })
    } else {
        state.from = None;
        state.asked_default = None;
        None
    };
    RouteAction {
        routed: false,
        quiet: Vec::new(),
        set_default,
        move_streams,
        restore,
        state,
        restart_output: None,
        start_output: None,
        failure: None,
    }
}

fn waiting(state: RouteState) -> RouteAction {
    waiting_with(state, Vec::new(), Vec::new())
}

fn waiting_with(
    state: RouteState,
    quiet: Vec<StreamTarget>,
    restore: Vec<StreamSnap>,
) -> RouteAction {
    RouteAction {
        routed: false,
        quiet,
        set_default: None,
        move_streams: None,
        restore,
        state,
        restart_output: None,
        start_output: None,
        failure: None,
    }
}

fn due(asked: &Option<MonoMs>, now: MonoMs) -> bool {
    asked.is_none_or(|at| now.saturating_since(at) >= RETRY_MS)
}

fn on_sink<'a>(graph: &'a Graph, sink: Option<&str>) -> Vec<&'a LiveStream> {
    let Some(sink) = sink else {
        return Vec::new();
    };
    graph
        .streams
        .iter()
        .filter(|stream| stream.sink == sink && managed(stream) && !fixed(stream))
        .collect()
}

fn take_arrived(state: &mut RouteState, graph: &Graph, accessory: &str) -> Vec<StreamSnap> {
    let from = state.from.clone();
    let mut restore = Vec::new();
    let mut keep = Vec::new();
    for saved in state.held.drain(..) {
        let Some(live) = find_held(graph, &saved) else {
            keep.push(saved);
            continue;
        };
        let saved = StreamSnap {
            id: live.id,
            generation: live.generation,
            mute: saved.mute,
            volume: saved.volume,
        };
        if from.as_deref().is_some_and(|from| live.sink == from) && live.sink != accessory {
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
    state.quieted.retain(|&(id, generation)| {
        state.held.iter().any(|saved| saved.id == id && saved.generation == generation)
    });
    state.restore_sent.retain(|&(id, generation)| {
        state.held.iter().any(|saved| saved.id == id && saved.generation == generation)
    });
    restore
}

fn find_held<'a>(graph: &'a Graph, saved: &StreamSnap) -> Option<&'a LiveStream> {
    graph
        .streams
        .iter()
        .find(|stream| stream.id == saved.id && stream.generation == saved.generation)
        .or_else(|| {
            graph
                .streams
                .iter()
                .find(|stream| saved.generation != 0 && stream.generation == saved.generation)
        })
}

fn streams_to_move(state: &RouteState, graph: &Graph, accessory: &str) -> Vec<StreamTarget> {
    let mut moving = still_on(state, graph);
    for stream in &graph.streams {
        if !managed(stream) || stream.sink == accessory || fixed(stream) {
            continue;
        }
        if !follows_seat(&stream.sink, state.from.as_deref()) {
            continue;
        }
        let next = target(stream);
        if moving.iter().any(|item| item.id == next.id && item.generation == next.generation) {
            continue;
        }
        moving.push(next);
    }
    moving
}

fn follows_seat(sink: &str, from: Option<&str>) -> bool {
    if from.is_some_and(|from| sink == from) {
        return true;
    }
    let name = sink.to_ascii_lowercase();
    name.contains("speaker") && !name.contains("hdmi") && !name.contains("displayport")
}

pub fn playback_started(
    previous: Option<&Graph>,
    graph: &Graph,
    accessory: Address,
    from: Option<&str>,
) -> bool {
    let Some(previous) = previous else {
        return false;
    };
    let pods = sink_for(graph, accessory);
    graph.streams.iter().any(|stream| {
        managed(stream)
            && !fixed(stream)
            && (pods.is_some_and(|sink| stream.sink == sink.name)
                || follows_seat(&stream.sink, from))
            && !previous.streams.iter().any(|old| {
                old.generation == stream.generation
                    && (stream.generation != 0 || old.id == stream.id)
                    && managed_ignoring_soft_mute(old)
            })
    })
}

pub fn playing_on_speakers(graph: &Graph, from: Option<&str>) -> bool {
    graph
        .streams
        .iter()
        .any(|stream| managed(stream) && !fixed(stream) && follows_seat(&stream.sink, from))
}

fn returnable(stream: &LiveStream) -> bool {
    !fixed(stream)
}

fn speaker_sink(graph: &Graph, accessory: Option<&Sink>) -> Option<String> {
    let mut found: Option<&Sink> = None;
    for sink in &graph.sinks {
        if accessory.is_some_and(|pods| pods.name == sink.name) || !follows_seat(&sink.name, None) {
            continue;
        }
        if !sink.name.starts_with("alsa_output") {
            return Some(sink.name.clone());
        }
        found.get_or_insert(sink);
    }
    found.map(|sink| sink.name.clone())
}

fn fixed(stream: &LiveStream) -> bool {
    stream.pinned || stream.node.contains("omarchy_speaker_tuning")
}

fn still_on(state: &RouteState, graph: &Graph) -> Vec<StreamTarget> {
    let Some(from) = state.from.as_deref() else {
        return Vec::new();
    };
    state
        .held
        .iter()
        .filter(|saved| {
            graph.streams.iter().any(|stream| {
                stream.id == saved.id
                    && stream.generation == saved.generation
                    && stream.sink == from
            })
        })
        .map(|saved| StreamTarget { id: saved.id, generation: saved.generation })
        .collect()
}

fn sink_for(graph: &Graph, address: Address) -> Option<&Sink> {
    let mut found: Option<&Sink> = None;
    for sink in &graph.sinks {
        if sink.address != Some(address) {
            continue;
        }
        if sink.profile.as_deref().is_some_and(|profile| profile.contains("a2dp")) {
            return Some(sink);
        }
        if found.is_none()
            && sink
                .profile
                .as_deref()
                .is_none_or(|profile| !profile.contains("headset") && !profile.contains("sco"))
        {
            found = Some(sink);
        }
    }
    found.or_else(|| graph.sinks.iter().find(|sink| sink.address == Some(address)))
}

fn managed_ignoring_soft_mute(stream: &LiveStream) -> bool {
    if stream.corked || stream.mute {
        return false;
    }
    let role = stream.role.to_ascii_lowercase();
    role != "event" && role != "notification"
}

pub fn managed(stream: &LiveStream) -> bool {
    !stream.temporarily_muted && managed_ignoring_soft_mute(stream)
}

pub fn audible_on_accessory(graph: &Graph, accessory: Address) -> Vec<StreamSnap> {
    let Some(sink) = sink_for(graph, accessory) else {
        return Vec::new();
    };
    graph
        .streams
        .iter()
        .filter(|stream| stream.sink == sink.name && managed(stream))
        .map(snap)
        .collect()
}

fn snap(stream: &LiveStream) -> StreamSnap {
    StreamSnap {
        id: stream.id,
        generation: stream.generation,
        mute: stream.mute,
        volume: stream.volume,
    }
}

fn target(stream: &LiveStream) -> StreamTarget {
    StreamTarget { id: stream.id, generation: stream.generation }
}
