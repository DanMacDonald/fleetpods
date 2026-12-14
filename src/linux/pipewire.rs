use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::ffi::CStr;
use std::os::raw::{c_ulong, c_void};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use libpulse_binding::callbacks::ListResult;
use libpulse_binding::context::introspect::{CardInfo, ServerInfo, SinkInputInfo};
use libpulse_binding::context::subscribe::InterestMaskSet;
use libpulse_binding::context::{Context, FlagSet as ContextFlagSet, State};
use libpulse_binding::mainloop::standard::{IterateResult, Mainloop};
use libpulse_binding::operation::Operation;
use libpulse_binding::volume::{Volume, VolumeLinear};
use libpulse_sys as pa;

use crate::audio::play::{AudibleStream, StreamSnap};
use crate::audio::route::{Card, Graph, LiveStream, Output, Sink, SinkState, StreamTarget};
use crate::linux::os::{MonoOrigin, Wake, Worker};
use crate::pods::lifecycle::RequestId;
use crate::retry::{Delay, Limit, Policy, Requests, State as TaskState, Task};
use crate::step::Input;
use crate::types::{Address, Generation, MonoMs};

const PEAK_SAMPLE_RATE_HZ: u32 = 25;
const PEAK_THRESHOLD: f32 = 0.005;
const AUDIO_SUSTAIN_MS: u64 = 1_500;
const AUDIO_RECHECK_MS: u64 = 120;
const AUDIO_RECHECK_WINDOW_MS: u64 = 500;
const AUDIO_GAP_MS: u64 = 160;
const AUDIO_SILENCE_HOLD_MS: u64 = 2_000;
const STARTUP_PROBE_MS: u64 = 2_500;

pub enum Op {
    StartOutput { id: u64, name: String },
    Mute(StreamTarget),
    Default(String),
    Move { sink: String, stream: StreamTarget },
    Restore(StreamSnap),
    Suspend(String),
    DefaultSource(String),
    CancelDefaultSource,
    Profile { id: RequestId, card: String, name: String },
    Refresh { card: String, name: String, restart: u64 },
    RecheckAudio,
}

pub type Handle = Worker<Vec<Op>>;

type StreamIdentity = (u64, Option<u32>);

const SOFT_MUTE_RELEASE_POLICY: Policy = Policy {
    delay: Delay::Staged(&[100, 250, 1_000, 5_000]),
    limit: Limit::UntilCancelled,
    request_timeout_ms: None,
    confirmation_timeout_ms: None,
};

const DEFAULT_SOURCE_POLICY: Policy = Policy {
    delay: Delay::Staged(&[50, 150, 350, 750]),
    limit: Limit::Attempts(6),
    request_timeout_ms: Some(2_000),
    confirmation_timeout_ms: None,
};

struct DefaultSourceSelection {
    target: Option<String>,
    task: Task,
    requests: Requests,
    reply: Rc<Cell<Option<(RequestId, bool)>>>,
}

impl Default for DefaultSourceSelection {
    fn default() -> Self {
        Self {
            target: None,
            task: Task::new(DEFAULT_SOURCE_POLICY),
            requests: Requests::default(),
            reply: Rc::new(Cell::new(None)),
        }
    }
}

impl DefaultSourceSelection {
    fn request(&mut self, name: String) {
        self.target = Some(name);
        self.task.reset();
        self.reply.set(None);
    }
    fn cancel(&mut self) {
        self.target = None;
        self.task.reset();
        self.reply.set(None);
    }
    fn advance(&mut self, now: MonoMs) -> Option<(RequestId, String)> {
        if let Some((id, ok)) = self.reply.take() {
            self.task.reply(id, ok, now);
        }
        self.task.tick(now);
        match self.task.state() {
            TaskState::Succeeded { .. } => {
                self.cancel();
                return None;
            }
            TaskState::Exhausted => {
                if let Some(name) = self.target.take() {
                    eprintln!("fleetpodsd: default source {name} was not selected");
                }
                self.task.reset();
                return None;
            }
            _ => {}
        }
        let target = self.target.as_ref()?;
        let id = self.task.launch(&mut self.requests, Generation(0), now)?;
        Some((id, target.clone()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TemporaryMute {
    object_id: u32,
    confirmed: bool,
    release: Option<Task>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct TemporaryMutes {
    held: BTreeMap<u64, TemporaryMute>,
    requests: Requests,
    origin: MonoOrigin,
}

impl TemporaryMutes {
    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }
    pub fn hold(
        &mut self,
        stream: StreamTarget,
        object_id: u32,
        mut set: impl FnMut(u32, bool) -> bool,
    ) {
        let held = self.held.entry(stream.generation).or_insert(TemporaryMute {
            object_id,
            confirmed: false,
            release: None,
        });
        held.release = None;
        held.confirmed |= set(object_id, true);
    }
    pub fn release(&mut self, stream: StreamTarget) {
        if let Some(held) = self.held.get_mut(&stream.generation) {
            held.release.get_or_insert_with(|| Task::new(SOFT_MUTE_RELEASE_POLICY));
        }
    }
    pub fn release_all(&mut self) {
        for held in self.held.values_mut() {
            held.release.get_or_insert_with(|| Task::new(SOFT_MUTE_RELEASE_POLICY));
        }
    }
    fn live_match(cached: &HashMap<u32, StreamIdentity>, gen: u64, obj: u32) -> bool {
        cached.values().any(|&(g, o)| g == gen && o == Some(obj))
    }
    pub fn observe(&mut self, cached: &HashMap<u32, StreamIdentity>) {
        self.held.retain(|&gen, held| Self::live_match(cached, gen, held.object_id));
    }
    pub fn clean_up(
        &mut self,
        cached: &HashMap<u32, StreamIdentity>,
        now: MonoMs,
        mut set: impl FnMut(u32, bool) -> bool,
    ) {
        self.held.retain(|&gen, held| {
            let Some(release) = &mut held.release else { return true };
            if !Self::live_match(cached, gen, held.object_id) {
                return true;
            }
            let Some(id) = release.launch(&mut self.requests, Generation(gen), now) else {
                return true;
            };
            let ok = set(held.object_id, false);
            release.reply(id, ok, now);
            !ok
        });
    }
}

#[derive(Default)]
struct MeterState {
    startup_until: Option<MonoMs>,
    recheck_until: Option<MonoMs>,
    audible: bool,
    initial: bool,
    burst_since: Option<MonoMs>,
    last_sound: Option<MonoMs>,
    temporarily_muted: bool,
}

impl MeterState {
    fn expire_windows(&mut self, now: MonoMs) {
        self.startup_until.take_if(|u| now > *u);
        self.recheck_until.take_if(|u| now > *u);
    }
    fn clear_burst(&mut self) {
        (self.audible, self.initial, self.burst_since, self.last_sound) =
            (false, false, None, None);
    }
    fn observe_peak(&mut self, peak: f32, now: MonoMs) {
        self.expire_windows(now);
        if peak < PEAK_THRESHOLD {
            self.tick(now);
            return;
        }
        let start = match (self.burst_since, self.last_sound) {
            (Some(s), Some(last)) if now.saturating_since(last) <= AUDIO_GAP_MS => s,
            _ => now,
        };
        (self.burst_since, self.last_sound) = (Some(start), Some(now));
        if !self.audible {
            let rechecking = self.recheck_until.is_some_and(|u| now <= u);
            let needed = if rechecking { AUDIO_RECHECK_MS } else { AUDIO_SUSTAIN_MS };
            if now.saturating_since(start) >= needed {
                self.audible = true;
                self.initial = rechecking || self.startup_until.is_some_and(|u| now <= u);
                (self.startup_until, self.recheck_until) = (None, None);
            }
        }
    }
    fn tick(&mut self, now: MonoMs) {
        self.expire_windows(now);
        if self.audible {
            if self.temporarily_muted {
                self.last_sound = Some(now);
            } else if self
                .last_sound
                .is_some_and(|last| now.saturating_since(last) >= AUDIO_SILENCE_HOLD_MS)
            {
                self.clear_burst();
            }
        } else if self.last_sound.is_some_and(|last| now.saturating_since(last) > AUDIO_GAP_MS) {
            (self.burst_since, self.last_sound) = (None, None);
        }
    }
}

struct PeakSink {
    max_peak: AtomicU32,
    saw_sample: AtomicBool,
}

impl PeakSink {
    fn record(&self, peak: f32) {
        let mut cur = self.max_peak.load(Ordering::Relaxed);
        while peak > f32::from_bits(cur) {
            match self.max_peak.compare_exchange_weak(
                cur,
                peak.to_bits(),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
        self.saw_sample.store(true, Ordering::Release);
    }
    fn take(&self) -> Option<f32> {
        self.saw_sample
            .swap(false, Ordering::AcqRel)
            .then(|| f32::from_bits(self.max_peak.swap(0, Ordering::Relaxed)))
    }
}

struct PeakStream {
    raw: *mut pa::pa_stream,
    sink: *mut PeakSink,
}

impl PeakStream {
    fn open(context: *mut pa::pa_context, sink_input_id: u32) -> Option<Self> {
        if context.is_null() {
            return None;
        }
        let spec = pa::pa_sample_spec {
            format: pa::PA_SAMPLE_FLOAT32NE,
            rate: PEAK_SAMPLE_RATE_HZ,
            channels: 1,
        };
        unsafe {
            let props = pa::pa_proplist_new();
            if !props.is_null() {
                pa::pa_proplist_sets(
                    props,
                    c"application.id".as_ptr(),
                    c"org.fleetpods.daemon".as_ptr(),
                );
                pa::pa_proplist_sets(props, c"node.passive".as_ptr(), c"true".as_ptr());
            }
            let raw = pa::pa_stream_new_with_proplist(
                context,
                c"FleetPods Peak Monitor".as_ptr(),
                &spec,
                std::ptr::null(),
                props,
            );
            if !props.is_null() {
                pa::pa_proplist_free(props);
            }
            if raw.is_null() {
                return None;
            }
            if pa::pa_stream_set_monitor_stream(raw, sink_input_id) < 0 {
                pa::pa_stream_unref(raw);
                return None;
            }
            let sink = Box::into_raw(Box::new(PeakSink {
                max_peak: AtomicU32::new(0),
                saw_sample: AtomicBool::new(false),
            }));
            pa::pa_stream_set_read_callback(raw, Some(on_peak_read), sink.cast());
            let attr = pa::pa_buffer_attr {
                maxlength: u32::MAX,
                tlength: u32::MAX,
                prebuf: u32::MAX,
                minreq: u32::MAX,
                fragsize: std::mem::size_of::<f32>() as u32,
            };
            let flags = pa::PA_STREAM_PEAK_DETECT
                | pa::PA_STREAM_DONT_MOVE
                | pa::PA_STREAM_DONT_INHIBIT_AUTO_SUSPEND
                | pa::PA_STREAM_ADJUST_LATENCY;
            if pa::pa_stream_connect_record(raw, std::ptr::null(), &attr, flags) < 0 {
                pa::pa_stream_set_read_callback(raw, None, std::ptr::null_mut());
                pa::pa_stream_unref(raw);
                drop(Box::from_raw(sink));
                return None;
            }
            Some(Self { raw, sink })
        }
    }
}

impl Drop for PeakStream {
    fn drop(&mut self) {
        unsafe {
            pa::pa_stream_set_read_callback(self.raw, None, std::ptr::null_mut());
            pa::pa_stream_disconnect(self.raw);
            pa::pa_stream_unref(self.raw);
            drop(Box::from_raw(self.sink));
        }
    }
}

extern "C" fn on_peak_read(stream: *mut pa::pa_stream, _: usize, userdata: *mut c_void) {
    if stream.is_null() || userdata.is_null() {
        return;
    }
    let (mut data, mut len) = (std::ptr::null(), 0usize);
    if unsafe { pa::pa_stream_peek(stream, &mut data, &mut len) } < 0 {
        return;
    }
    if !data.is_null() && len >= 4 {
        let mut max_abs = 0.0f32;
        let bytes = data.cast::<u8>();
        for i in 0..(len / 4) {
            let s = unsafe { bytes.add(i * 4).cast::<f32>().read_unaligned() };
            if s.is_finite() {
                max_abs = max_abs.max(s.abs());
            }
        }
        unsafe { &*userdata.cast::<PeakSink>() }.record(max_abs);
    }
    if len > 0 {
        unsafe { pa::pa_stream_drop(stream) };
    }
}

fn monitorable_stream(s: &LiveStream) -> bool {
    crate::audio::route::monitorable(s)
}

#[derive(Default)]
struct StreamMeters {
    primed: bool,
    meters: HashMap<StreamTarget, (MeterState, PeakStream)>,
    published: Vec<AudibleStream>,
    origin: MonoOrigin,
}

impl StreamMeters {
    fn clear(&mut self) {
        self.meters.clear();
        self.published.clear();
        self.primed = false;
    }
    fn reconcile(&mut self, graph: &Graph, context: *mut pa::pa_context) {
        let now = self.origin.ms();
        let startup_until = (!std::mem::replace(&mut self.primed, true))
            .then(|| now.saturating_add(STARTUP_PROBE_MS));
        let live: HashMap<StreamTarget, bool> = graph
            .streams
            .iter()
            .filter(|s| monitorable_stream(s))
            .map(|s| (StreamTarget { id: s.id, generation: s.generation }, s.temporarily_muted))
            .collect();
        self.meters.retain(|target, _| live.contains_key(target));
        for (target, muted) in live {
            if let Some((state, _)) = self.meters.get_mut(&target) {
                state.temporarily_muted = muted;
            } else if let Some(stream) = PeakStream::open(context, target.id) {
                self.meters.insert(
                    target,
                    (
                        MeterState {
                            startup_until,
                            temporarily_muted: muted,
                            ..MeterState::default()
                        },
                        stream,
                    ),
                );
            }
        }
    }
    fn recheck(&mut self) {
        let now = self.origin.ms();
        for (state, _) in self.meters.values_mut() {
            if state.audible {
                state.clear_burst();
                state.recheck_until = Some(now.saturating_add(AUDIO_RECHECK_WINDOW_MS));
            }
        }
        self.published.clear();
    }
    fn poll(&mut self) -> Option<Vec<AudibleStream>> {
        let now = self.origin.ms();
        for (state, stream) in self.meters.values_mut() {
            if let Some(peak) = unsafe { (&*stream.sink).take() } {
                state.observe_peak(peak, now);
            } else {
                state.tick(now);
            }
        }
        let mut cur: Vec<_> = self
            .meters
            .iter()
            .filter(|(_, (s, _))| s.audible)
            .map(|(t, (s, _))| AudibleStream { target: *t, initial: s.initial })
            .collect();
        cur.sort_by_key(|s| s.target);
        if cur == self.published {
            return None;
        }
        self.published.clone_from(&cur);
        Some(cur)
    }
}

type RawStream = (LiveStream, u32, Option<u32>);

enum Fetch<T> {
    Pending(T),
    Done(T),
    Failed,
}

impl<T> Fetch<T> {
    fn finished(&self) -> bool {
        !matches!(self, Self::Pending(_))
    }
    fn take_done(&mut self) -> Option<T> {
        match std::mem::replace(self, Self::Failed) {
            Self::Done(v) => Some(v),
            other => {
                *self = other;
                None
            }
        }
    }
    fn complete(&mut self) {
        if let Self::Pending(v) = std::mem::replace(self, Self::Failed) {
            *self = Self::Done(v);
        }
    }
    fn mut_pending(&mut self) -> Option<&mut T> {
        match self {
            Self::Pending(v) => Some(v),
            _ => None,
        }
    }
}

impl<T> Fetch<Vec<T>> {
    fn feed<I>(
        &mut self,
        item: ListResult<&I>,
        fail_on_err: bool,
        map: impl FnOnce(&I) -> Option<T>,
    ) {
        match item {
            ListResult::Item(info) => {
                if let (Some(list), Some(v)) = (self.mut_pending(), map(info)) {
                    list.push(v);
                }
            }
            ListResult::End => self.complete(),
            ListResult::Error if fail_on_err => *self = Self::Failed,
            ListResult::Error => self.complete(),
        }
    }
}

struct Picture {
    default_sink: Fetch<String>,
    sinks: Fetch<Vec<Output>>,
    streams: Fetch<Vec<RawStream>>,
    cards: Fetch<Vec<Card>>,
}

type StreamQuery = Operation<dyn FnMut(ListResult<&SinkInputInfo>)>;
type CardQuery = Operation<dyn FnMut(ListResult<&CardInfo>)>;

struct Query {
    picture: Arc<Mutex<Picture>>,
    _sinks: Option<SinkList>,
    _streams: StreamQuery,
    _server: Operation<dyn FnMut(&ServerInfo)>,
    _cards: CardQuery,
}

struct SinkList {
    op: *mut pa::pa_operation,
    userdata: *mut Arc<Mutex<Picture>>,
}

impl Drop for SinkList {
    fn drop(&mut self) {
        unsafe {
            if !self.op.is_null() {
                pa::pa_operation_cancel(self.op);
                pa::pa_operation_unref(self.op);
            }
            if !self.userdata.is_null() {
                drop(Box::from_raw(self.userdata));
            }
        }
    }
}

impl Query {
    fn start(context: &Context, raw: *mut pa::pa_context) -> Self {
        let picture = Arc::new(Mutex::new(Picture {
            default_sink: Fetch::Pending(String::new()),
            sinks: Fetch::Pending(Vec::new()),
            streams: Fetch::Pending(Vec::new()),
            cards: Fetch::Pending(Vec::new()),
        }));
        let watch = Box::into_raw(Box::new(Arc::clone(&picture)));
        let op = unsafe { pa::pa_context_get_sink_info_list(raw, Some(on_sink), watch.cast()) };
        let sink_op = if op.is_null() {
            drop(unsafe { Box::from_raw(watch) });
            if let Ok(mut p) = picture.lock() {
                p.sinks.complete();
            }
            None
        } else {
            Some(SinkList { op, userdata: watch })
        };
        let (st, cd, sv) = (Arc::clone(&picture), Arc::clone(&picture), Arc::clone(&picture));
        let stream_op = context.introspect().get_sink_input_info_list(move |item| {
            if let Ok(mut p) = st.lock() {
                p.streams.feed(item, true, |info| Some(raw_stream(info)));
            }
        });
        let card_op = context.introspect().get_card_info_list(move |item| {
            if let Ok(mut p) = cd.lock() {
                p.cards.feed(item, false, |info| {
                    Some(Card {
                        name: info.name.as_deref()?.to_string(),
                        address: info
                            .proplist
                            .get_str("api.bluez5.address")
                            .as_deref()
                            .and_then(Address::parse),
                        profiles: info
                            .profiles
                            .iter()
                            .filter(|pr| pr.available)
                            .filter_map(|pr| pr.name.as_deref().map(str::to_string))
                            .collect(),
                        active: info
                            .active_profile
                            .as_ref()
                            .and_then(|pr| pr.name.as_deref().map(str::to_string)),
                    })
                });
            }
        });
        let server_op = context.introspect().get_server_info(move |info| {
            if let Ok(mut p) = sv.lock() {
                if let (Some(name), Some(slot)) =
                    (info.default_sink_name.as_deref(), p.default_sink.mut_pending())
                {
                    *slot = name.to_string();
                }
                p.default_sink.complete();
            }
        });
        Self { picture, _sinks: sink_op, _streams: stream_op, _server: server_op, _cards: card_op }
    }
    fn ready(&self) -> bool {
        self.picture.lock().ok().is_some_and(|p| {
            p.sinks.finished()
                && p.streams.finished()
                && p.default_sink.finished()
                && p.cards.finished()
        })
    }
    fn finish(self) -> Option<(Graph, Vec<Output>, HashMap<u32, StreamIdentity>)> {
        let mut p = self.picture.lock().ok()?;
        let (raw_sinks, raw_streams) = (p.sinks.take_done()?, p.streams.take_done()?);
        let (default_sink, cards) = (p.default_sink.take_done()?, p.cards.take_done()?);
        let names: HashMap<u32, String> =
            raw_sinks.iter().map(|s| (s.index, s.name.clone())).collect();
        let mut cache = HashMap::new();
        let streams = raw_streams
            .into_iter()
            .filter_map(|(s, sink_index, object_id)| {
                cache.insert(s.id, (s.generation, object_id));
                Some(LiveStream { sink: names.get(&sink_index)?.clone(), ..s })
            })
            .collect();
        let sinks = raw_sinks
            .iter()
            .map(|s| Sink { name: s.name.clone(), address: s.address, profile: s.profile.clone() })
            .collect();
        Some((Graph { default_sink, sinks, streams, cards }, raw_sinks, cache))
    }
}

pub fn spawn(reports: Sender<Input>) -> Option<Handle> {
    Worker::spawn("fleetpods-audio", move |jobs, wake| run(jobs, reports, wake))
}

// Field order enforces PulseAudio drop order: operations and monitor streams
// drop before the contexts they borrow.
struct PipeWireSession {
    query: Option<Query>,
    profile_op: Option<Operation<dyn FnMut(bool)>>,
    source_op: Option<Operation<dyn FnMut(bool)>>,
    stream_meters: StreamMeters,
    context: Context,
    sinks: SinkContext,
}

impl PipeWireSession {
    fn open(mainloop: &Mainloop, dirty: &Arc<AtomicBool>) -> Option<Self> {
        let mut context = Context::new(mainloop, "FleetPods")?;
        let sinks = SinkContext::new(mainloop)?;
        let ok = unsafe {
            pa::pa_context_connect(
                sinks.raw,
                std::ptr::null(),
                pa::PA_CONTEXT_NOFLAGS,
                std::ptr::null(),
            ) >= 0
        };
        if !ok {
            return None;
        }
        context.connect(None, ContextFlagSet::NOFLAGS, None).ok()?;
        let flag = Arc::clone(dirty);
        context.set_subscribe_callback(Some(Box::new(move |_, _, _| {
            flag.store(true, Ordering::Relaxed);
        })));
        Some(Self {
            query: None,
            profile_op: None,
            source_op: None,
            stream_meters: StreamMeters::default(),
            context,
            sinks,
        })
    }
    fn sinks_ready(&self) -> bool {
        self.sinks.state() == pa::pa_context_state_t::Ready
    }
    fn both_ready(&self) -> bool {
        self.context.get_state() == State::Ready && self.sinks_ready()
    }
}

#[derive(Default)]
struct WorkerState {
    cached: HashMap<u32, StreamIdentity>,
    soft_mutes: TemporaryMutes,
    default_source: DefaultSourceSelection,
    pw_cli: PwCli,
    output_starts: Vec<JoinHandle<()>>,
}

impl WorkerState {
    fn clean_up_mutes(&mut self) {
        self.soft_mutes.clean_up(&self.cached, self.soft_mutes.origin.ms(), |id, m| {
            self.pw_cli.set_soft_mute(id, m)
        });
    }
    fn advance_default_source(&mut self, pw: &mut PipeWireSession) {
        if pw.context.get_state() != State::Ready {
            return;
        }
        let now = self.soft_mutes.origin.ms();
        if let Some((id, name)) = self.default_source.advance(now) {
            let reply = Rc::clone(&self.default_source.reply);
            pw.source_op = Some(pw.context.set_default_source(&name, move |ok| {
                reply.set(Some((id, ok)));
            }));
        }
    }
}

fn run(jobs: Receiver<Option<Vec<Op>>>, reports: Sender<Input>, wake: Wake) {
    let Some(mut mainloop) = Mainloop::new() else {
        eprintln!("fleetpodsd: PipeWire mainloop could not start");
        return;
    };
    mainloop.set_poll_func((poll_with_wake, wake.raw() as usize as *mut c_void));
    let dirty = Arc::new(AtomicBool::new(true));
    let Some(mut pw) = PipeWireSession::open(&mainloop, &dirty) else {
        eprintln!("fleetpodsd: PipeWire is not available");
        return;
    };
    let mut st = WorkerState::default();
    let (mut subscribed, mut server_up) = (false, true);
    let (mut last, mut last_outputs) = (None::<Graph>, Vec::<Output>::new());
    let mut refreshed = Instant::now();

    'outer: loop {
        wake.drain();
        loop {
            match jobs.try_recv() {
                Ok(None) | Err(mpsc::TryRecvError::Disconnected) => break 'outer,
                Ok(Some(ops)) => {
                    if ops.iter().any(|op| !matches!(op, Op::RecheckAudio)) {
                        dirty.store(true, Ordering::Relaxed);
                    }
                    apply(&mut pw, &mut st, &reports, &ops);
                }
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        match (pw.context.get_state(), pw.sinks.state()) {
            (State::Ready, pa::pa_context_state_t::Ready) => {
                server_up = true;
                if !subscribed {
                    let _ = pw.context.subscribe(
                        InterestMaskSet::SINK
                            | InterestMaskSet::SOURCE
                            | InterestMaskSet::SINK_INPUT
                            | InterestMaskSet::SERVER
                            | InterestMaskSet::CARD,
                        |_| {},
                    );
                    subscribed = true;
                    dirty.store(true, Ordering::Relaxed);
                }
            }
            (State::Failed | State::Terminated, _)
            | (_, pa::pa_context_state_t::Failed | pa::pa_context_state_t::Terminated) => {
                if std::mem::take(&mut server_up) {
                    let _ = reports.send(Input::AudioLost);
                }
                subscribed = false;
                st.soft_mutes.release_all();
                st.default_source.cancel();
                st.pw_cli.reset();
                st.cached.clear();
                last_outputs.clear();
                last = None;
                if let Some(next) = PipeWireSession::open(&mainloop, &dirty) {
                    pw = next;
                    dirty.store(true, Ordering::Relaxed);
                } else {
                    (pw.query, pw.profile_op, pw.source_op) = (None, None, None);
                    pw.stream_meters.clear();
                    wake.wait(1_000);
                    continue;
                }
            }
            _ => {}
        }
        if pw.query.as_ref().is_some_and(Query::ready) {
            if let Some((mut graph, outputs, cache)) = pw.query.take().and_then(Query::finish) {
                if last_outputs != outputs {
                    last_outputs.clone_from(&outputs);
                    let _ = reports.send(Input::Outputs(outputs));
                }
                st.cached = cache;
                st.soft_mutes.observe(&st.cached);
                st.clean_up_mutes();
                for s in &mut graph.streams {
                    s.temporarily_muted =
                        st.soft_mutes.held.get(&s.generation).is_some_and(|h| h.confirmed);
                }
                if pw.sinks_ready() {
                    pw.stream_meters.reconcile(&graph, pw.sinks.raw);
                }
                if last.as_ref() != Some(&graph) {
                    last = Some(graph.clone());
                    let _ = reports.send(Input::Audio(graph));
                }
            }
        }
        if pw.sinks_ready() {
            if let Some(audible) = pw.stream_meters.poll() {
                let _ = reports.send(Input::AudibleStreams(audible));
            }
        }
        if refreshed.elapsed() >= Duration::from_secs(1) {
            refreshed = Instant::now();
            dirty.store(true, Ordering::Relaxed);
        }
        if pw.query.is_none() && pw.both_ready() && dirty.swap(false, Ordering::Relaxed) {
            pw.query = Some(Query::start(&pw.context, pw.sinks.raw));
        }
        st.advance_default_source(&mut pw);
        if matches!(mainloop.iterate(true), IterateResult::Quit(_) | IterateResult::Err(_)) {
            break;
        }
    }
    for t in st.output_starts.drain(..) {
        let _ = t.join();
    }
    drop(pw);
    st.soft_mutes.release_all();
    drop(st.pw_cli);
    let until = Instant::now() + Duration::from_secs(7);
    while !st.soft_mutes.held.is_empty() && Instant::now() < until {
        st.soft_mutes.clean_up(&st.cached, st.soft_mutes.origin.ms(), soft_mute_once);
        if !st.soft_mutes.held.is_empty() {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    if !st.soft_mutes.held.is_empty() {
        eprintln!(
            "fleetpodsd: {} temporary stream mutes could not be released before shutdown",
            st.soft_mutes.held.len()
        );
    }
}

extern "C" fn poll_with_wake(
    ufds: *mut libc::pollfd,
    nfds: c_ulong,
    timeout: i32,
    data: *mut c_void,
) -> i32 {
    let count = nfds as usize;
    let mut fds = Vec::with_capacity(count + 1);
    if !ufds.is_null() && count > 0 {
        fds.extend_from_slice(unsafe { std::slice::from_raw_parts(ufds, count) });
    }
    fds.push(libc::pollfd { fd: data as usize as i32, events: libc::POLLIN, revents: 0 });
    let timeout = if timeout < 0 { 1_000 } else { timeout.min(1_000) };
    let res = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
    if !ufds.is_null() && count > 0 {
        unsafe { std::ptr::copy_nonoverlapping(fds.as_ptr(), ufds, count) };
    }
    res
}

fn apply(pw: &mut PipeWireSession, st: &mut WorkerState, reports: &Sender<Input>, ops: &[Op]) {
    let ready = pw.context.get_state() == State::Ready;
    if ready {
        for op in ops {
            if let Op::Default(name) = op {
                let _ = pw.context.set_default_sink(name, |_| {});
            }
        }
    }
    for op in ops {
        match op {
            Op::Restore(s) => {
                st.soft_mutes.release(StreamTarget { id: s.id, generation: s.generation });
                if ready {
                    st.clean_up_mutes();
                }
            }
            Op::RecheckAudio => pw.stream_meters.recheck(),
            Op::CancelDefaultSource => {
                st.default_source.cancel();
                pw.source_op = None;
            }
            Op::DefaultSource(name) => {
                st.default_source.request(name.clone());
                pw.source_op = None;
                st.advance_default_source(pw);
            }
            _ if !ready => {}
            Op::Default(_) => {}
            Op::StartOutput { id, name } => {
                st.output_starts.retain(|t| !t.is_finished());
                let (id, name, tx) = (*id, name.clone(), reports.clone());
                match std::thread::Builder::new().name("fleetpods-output-start".into()).spawn(
                    move || {
                        let ok = run_pw_cli(&["send-command", &name, "Start", "{}"], 1_000, 10)
                            .unwrap_or(false);
                        let _ = tx.send(Input::OutputStarted { id, ok });
                    },
                ) {
                    Ok(t) => st.output_starts.push(t),
                    Err(_) => {
                        let _ = reports.send(Input::OutputStarted { id, ok: false });
                    }
                }
            }
            Op::Mute(s) => {
                if let Some(&(g, Some(obj))) = st.cached.get(&s.id) {
                    if s.generation != 0 && g == s.generation {
                        st.soft_mutes.hold(*s, obj, |id, m| st.pw_cli.set_soft_mute(id, m));
                    }
                }
            }
            Op::Move { sink, stream } => {
                if st.cached.get(&stream.id).is_some_and(|&(g, _)| g == stream.generation) {
                    let _ = pw.context.introspect().move_sink_input_by_name(stream.id, sink, None);
                }
            }
            Op::Suspend(name) => {
                let mut intro = pw.context.introspect();
                let _ = intro.suspend_sink_by_name(name, true, None);
                let _ = intro.suspend_sink_by_name(name, false, None);
            }
            Op::Profile { id, card, name } => {
                let (id, reports, card_name) = (*id, reports.clone(), card.clone());
                pw.profile_op = Some(pw.context.introspect().set_card_profile_by_name(
                    card,
                    name,
                    Some(Box::new(move |ok| {
                        let _ = reports.send(Input::ProfileResult { id, ok });
                        if !ok {
                            eprintln!("fleetpodsd: card profile on {card_name} was not selected");
                        }
                    })),
                ));
            }
            Op::Refresh { card, name, restart } => {
                let mut intro = pw.context.introspect();
                let _ = intro.set_card_profile_by_name(card, "off", None);
                let (reports, card_name, restart) = (reports.clone(), card.clone(), *restart);
                let _ = intro.set_card_profile_by_name(
                    card,
                    name,
                    Some(Box::new(move |ok| {
                        if !ok {
                            eprintln!("fleetpodsd: audio output refresh on {card_name} failed");
                        }
                        let _ = reports.send(Input::OutputRestarted { id: restart, ok });
                    })),
                );
            }
        }
    }
}

fn run_pw_cli(args: &[&str], timeout_ms: u64, poll_ms: u64) -> Option<bool> {
    let mut child = Command::new("pw-cli")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status.success()),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(poll_ms));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Some(false);
            }
        }
    }
}

fn soft_mute_once(object_id: u32, muted: bool) -> bool {
    let value = if muted { "{ softMute: true }" } else { "{ softMute: false }" };
    run_pw_cli(&["set-param", &object_id.to_string(), "Props", value], 500, 5).unwrap_or(false)
}

struct PwCli(Option<(Child, ChildStdin)>);

impl Default for PwCli {
    fn default() -> Self {
        Self(Self::spawn())
    }
}

impl Drop for PwCli {
    fn drop(&mut self) {
        self.close();
    }
}

impl PwCli {
    fn spawn() -> Option<(Child, ChildStdin)> {
        let mut child = Command::new("pw-cli")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdin = child.stdin.take()?;
        Some((child, stdin))
    }
    fn close(&mut self) {
        if let Some((mut child, stdin)) = self.0.take() {
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    fn reset(&mut self) {
        self.close();
        self.0 = Self::spawn();
    }
    fn set_soft_mute(&mut self, object_id: u32, muted: bool) -> bool {
        use std::io::Write;
        let line = format!("set-param {object_id} Props {{ softMute: {muted} }}\n");
        let sent = self.0.as_mut().is_some_and(|(child, stdin)| {
            matches!(child.try_wait(), Ok(None))
                && stdin.write_all(line.as_bytes()).and_then(|()| stdin.flush()).is_ok()
        });
        if !sent {
            self.reset();
        }
        soft_mute_once(object_id, muted)
    }
}

struct SinkContext {
    raw: *mut pa::pa_context,
}

impl SinkContext {
    fn new(mainloop: &Mainloop) -> Option<Self> {
        let raw =
            unsafe { pa::pa_context_new(mainloop.get_api().as_ref(), c"FleetPods sinks".as_ptr()) };
        (!raw.is_null()).then_some(Self { raw })
    }
    fn state(&self) -> pa::pa_context_state_t {
        unsafe { pa::pa_context_get_state(self.raw) }
    }
}

impl Drop for SinkContext {
    fn drop(&mut self) {
        unsafe {
            pa::pa_context_disconnect(self.raw);
            pa::pa_context_unref(self.raw);
        }
    }
}

extern "C" fn on_sink(
    _: *mut pa::pa_context,
    info: *const pa::pa_sink_info,
    eol: i32,
    userdata: *mut c_void,
) {
    let picture = unsafe { &*userdata.cast::<Arc<Mutex<Picture>>>() };
    if eol != 0 {
        if let Ok(mut p) = picture.lock() {
            p.sinks.complete();
        }
        return;
    }
    if let Some(sink) = read_sink(info) {
        if let Ok(mut p) = picture.lock() {
            if let Some(list) = p.sinks.mut_pending() {
                list.push(sink);
            }
        }
    }
}

fn read_sink(info: *const pa::pa_sink_info) -> Option<Output> {
    if info.is_null() {
        return None;
    }
    const {
        assert!(std::mem::size_of::<pa::pa_sink_state_t>() == std::mem::size_of::<i32>());
    }
    let state = SinkState::from_raw(unsafe {
        info.cast::<u8>()
            .add(std::mem::offset_of!(pa::pa_sink_info, state))
            .cast::<i32>()
            .read_unaligned()
    });
    let name_ptr = unsafe { (*info).name };
    if name_ptr.is_null() {
        return None;
    }
    let name = unsafe { CStr::from_ptr(name_ptr) }.to_string_lossy().into_owned();
    let props = unsafe { (*info).proplist };
    let address = prop(props, c"api.bluez5.address")
        .or_else(|| prop(props, c"device.string"))
        .as_deref()
        .and_then(Address::parse);
    let volume = unsafe { (*info).volume };
    let volume_percent = volume.values[..usize::from(volume.channels).min(volume.values.len())]
        .iter()
        .map(|v| f64::from(*v) * 100.0 / f64::from(Volume::NORMAL.0))
        .fold(0.0, f64::max);
    Some(Output {
        index: unsafe { (*info).index },
        name,
        address,
        profile: prop(props, c"api.bluez5.profile"),
        state,
        muted: unsafe { (*info).mute } != 0,
        volume_percent,
    })
}

fn prop(list: *mut pa::pa_proplist, key: &CStr) -> Option<String> {
    if list.is_null() {
        return None;
    }
    let v = unsafe { pa::pa_proplist_gets(list, key.as_ptr()) };
    (!v.is_null()).then(|| unsafe { CStr::from_ptr(v) }.to_str().ok().map(str::to_string)).flatten()
}

fn raw_stream(info: &SinkInputInfo) -> RawStream {
    let mut role = info.proplist.get_str("media.role").unwrap_or_default();
    let app_name = info.proplist.get_str("application.name");
    let node_name = info.proplist.get_str("node.name");
    let has_event_id = info.proplist.get_str("event.id").is_some_and(|v| !v.is_empty());
    let node_is_canberra = node_name.as_deref().is_some_and(|n| {
        matches!(n.to_ascii_lowercase().as_str(), "libcanberra" | "canberra-gtk-play")
    });
    if role.is_empty() && (has_event_id || node_is_canberra) {
        role = "event".into();
    }
    let stream = LiveStream {
        id: info.index,
        generation: info
            .proplist
            .get_str("object.serial")
            .and_then(|t| t.parse().ok())
            .unwrap_or(0),
        sink: String::new(),
        role,
        node: app_name.or(node_name).unwrap_or_default(),
        binary: info.proplist.get_str("application.process.binary").unwrap_or_default(),
        mute: info.mute,
        temporarily_muted: false,
        volume: VolumeLinear::from(info.volume.avg()).0,
        corked: info.corked,
        pinned: ["node.dont-reconnect", "node.dont-move"]
            .iter()
            .any(|k| info.proplist.get_str(k).is_some_and(|v| v == "true")),
    };
    (stream, info.sink, info.proplist.get_str("object.id").and_then(|t| t.parse().ok()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_sink_states_are_read_as_integers_without_constructing_an_enum() {
        let name = c"bluez_output.CC_22_FE_54_DF_C7.1";
        let mut info = std::mem::MaybeUninit::<libpulse_sys::pa_sink_info>::zeroed();
        let ptr = info.as_mut_ptr();
        unsafe {
            (*ptr).name = name.as_ptr();
            (*ptr).index = 7;
            (*ptr).mute = 1;
            (*ptr).volume.channels = 2;
            (*ptr).volume.values[0] = Volume::NORMAL.0 / 2;
            (*ptr).volume.values[1] = Volume::NORMAL.0;
            let state = (ptr as *mut u8)
                .add(std::mem::offset_of!(libpulse_sys::pa_sink_info, state))
                .cast::<i32>();
            assert_eq!(
                std::mem::size_of::<libpulse_sys::pa_sink_state_t>(),
                std::mem::size_of::<i32>()
            );
            state.write(-3);
            let sink = read_sink(ptr).expect("unlinked sink");
            assert_eq!(sink.state, SinkState::Unlinked);
            assert_eq!(sink.index, 7);
            assert_eq!(sink.name, "bluez_output.CC_22_FE_54_DF_C7.1");
            assert!(sink.address.is_none());
            assert!(sink.muted && (sink.volume_percent - 100.0).abs() < 1e-6);
            state.write(-2);
            let init = read_sink(ptr).expect("init sink");
            assert_eq!(init.name, sink.name);
            assert_eq!(init.state, SinkState::Init);
            state.write(99);
            assert_eq!(read_sink(ptr).unwrap().state, SinkState::Other(99));
        }
    }

    #[test]
    fn sink_contexts_can_be_created_and_dropped_without_a_server() {
        let mainloop = Mainloop::new().expect("mainloop");
        for _ in 0..100 {
            let sinks = SinkContext::new(&mainloop).expect("sink context");
            assert_eq!(sinks.state(), libpulse_sys::pa_context_state_t::Unconnected);
        }
    }

    #[test]
    fn peak_meter_ignores_notification_chimes_and_reverb_tails() {
        let mut meter = MeterState::default();
        // Telegram-style ~1.1s chime: 800ms audible ring + 400ms quiet decay tail (-50 dBFS = 0.003).
        for t in (0..=800).step_by(40) {
            meter.observe_peak(0.4, MonoMs(t));
            assert!(!meter.audible);
        }
        for t in (840..=1_600).step_by(40) {
            meter.observe_peak(0.003, MonoMs(t));
            assert!(!meter.audible);
        }
        // Real sustained playback above threshold becomes audible at AUDIO_SUSTAIN_MS.
        for t in (2_000..3_500).step_by(40) {
            meter.observe_peak(0.08, MonoMs(t));
            assert!(!meter.audible);
        }
        meter.observe_peak(0.08, MonoMs(3_500));
        assert!(meter.audible && !meter.initial);
    }

    #[test]
    fn default_source_selection_retries_with_backoff_and_cancels() {
        let mut sel = DefaultSourceSelection::default();
        sel.request("fleetpods.hires-microphone".into());
        let (id1, name) = sel.advance(MonoMs(0)).expect("initial launch");
        assert_eq!(name, "fleetpods.hires-microphone");
        assert!(sel.advance(MonoMs(10)).is_none(), "in-flight request blocks duplicate launch");

        // First attempt fails (node not registered yet): waits 50ms backoff before retry.
        sel.reply.set(Some((id1, false)));
        assert!(sel.advance(MonoMs(10)).is_none());
        assert!(sel.advance(MonoMs(59)).is_none());
        let (id2, _) = sel.advance(MonoMs(60)).expect("retry after 50ms backoff");
        assert_ne!(id1, id2);

        // Second attempt succeeds: task completes and stops launching.
        sel.reply.set(Some((id2, true)));
        assert!(sel.advance(MonoMs(70)).is_none());
        assert!(sel.target.is_none());
        assert!(sel.advance(MonoMs(5_000)).is_none());

        // Cancellation clears pending retry cleanly.
        sel.request("fleetpods.hires-microphone".into());
        let (id3, _) = sel.advance(MonoMs(6_000)).expect("fresh request");
        sel.cancel();
        sel.reply.set(Some((id3, false)));
        assert!(sel.advance(MonoMs(7_000)).is_none());
    }
}
