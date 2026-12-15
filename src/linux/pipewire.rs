use crate::audio::play::AudibleStream;
use crate::audio::route::{self, Card, Graph, LiveStream, Output, SinkState, StreamTarget};
use crate::linux::os::{MonoOrigin, Wake, WakingSender, Worker};
use crate::pods::lifecycle::RequestId;
use crate::retry::{Delay, Limit, Policy, Requests, State as TaskState, Task};
use crate::step::Input;
use crate::types::{Address, Generation, MonoMs};
use libpulse_binding::callbacks::ListResult;
use libpulse_binding::context::introspect::{CardInfo, ServerInfo, SinkInputInfo};
use libpulse_binding::context::{
    subscribe::InterestMaskSet, Context, FlagSet as ContextFlagSet, State,
};
use libpulse_binding::def::BufferAttr;
use libpulse_binding::mainloop::standard::{IterateResult, Mainloop};
use libpulse_binding::operation::Operation;
use libpulse_binding::proplist::Proplist;
use libpulse_binding::sample::{Format, Spec};
use libpulse_binding::stream::{FlagSet as StreamFlagSet, PeekResult, Stream};
use libpulse_binding::volume::{Volume, VolumeLinear};
use libpulse_sys as pa;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::ffi::CStr;
use std::os::raw::{c_ulong, c_void};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{
    mpsc::{self, Receiver},
    Arc,
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
pub enum Op {
    StartOutput { id: u64, name: String },
    Mute(StreamTarget),
    Default(String),
    Move { sink: String, stream: StreamTarget },
    Restore(StreamTarget),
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
    fn set_target(&mut self, target: Option<String>) {
        self.target = target;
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
                self.set_target(None);
                return None;
            }
            TaskState::Exhausted => {
                if let Some(n) = self.target.take() {
                    eprintln!("fleetpodsd: default source {n} was not selected");
                }
                self.task.reset();
                return None;
            }
            _ => {}
        }
        let target = self.target.as_ref()?;
        Some((self.task.launch(&mut self.requests, Generation(0), now)?, target.clone()))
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
    pub fn hold(&mut self, s: StreamTarget, obj: u32, mut set: impl FnMut(u32, bool) -> bool) {
        let h = self.held.entry(s.generation).or_insert(TemporaryMute {
            object_id: obj,
            confirmed: false,
            release: None,
        });
        h.release = None;
        h.confirmed |= set(obj, true);
    }
    pub fn release(&mut self, stream: StreamTarget) {
        if let Some(h) = self.held.get_mut(&stream.generation) {
            h.release.get_or_insert_with(|| Task::new(SOFT_MUTE_RELEASE_POLICY));
        }
    }
    pub fn release_all(&mut self) {
        self.held.values_mut().for_each(|h| {
            h.release.get_or_insert_with(|| Task::new(SOFT_MUTE_RELEASE_POLICY));
        });
    }
    fn live_match(cached: &HashMap<u32, StreamIdentity>, gen: u64, obj: u32) -> bool {
        cached.values().any(|&(g, o)| g == gen && o == Some(obj))
    }
    pub fn observe(&mut self, cached: &HashMap<u32, StreamIdentity>) {
        self.held.retain(|&gen, h| Self::live_match(cached, gen, h.object_id));
    }
    pub fn clean_up(
        &mut self,
        c: &HashMap<u32, StreamIdentity>,
        now: MonoMs,
        mut f: impl FnMut(u32, bool) -> bool,
    ) {
        self.held.retain(|&gen, h| {
            let Some(rel) = &mut h.release else { return true };
            ret!(!Self::live_match(c, gen, h.object_id), true);
            let Some(id) = rel.launch(&mut self.requests, Generation(gen), now) else {
                return true;
            };
            let ok = f(h.object_id, false);
            rel.reply(id, ok, now);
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
    fn expire(&mut self, now: MonoMs) {
        self.startup_until.take_if(|u| now > *u);
        self.recheck_until.take_if(|u| now > *u);
    }
    fn clear_burst(&mut self) {
        (self.audible, self.initial, self.burst_since, self.last_sound) =
            (false, false, None, None);
    }
    fn observe_peak(&mut self, peak: f32, now: MonoMs) {
        self.expire(now);
        if peak < 0.005 {
            self.tick(now);
            return;
        }
        let start = match (self.burst_since, self.last_sound) {
            (Some(s), Some(l)) if now.saturating_since(l) <= 160 => s,
            _ => now,
        };
        (self.burst_since, self.last_sound) = (Some(start), Some(now));
        if !self.audible {
            let recheck = self.recheck_until.is_some_and(|u| now <= u);
            if now.saturating_since(start) >= if recheck { 120 } else { 1_500 } {
                self.audible = true;
                self.initial = recheck || self.startup_until.is_some_and(|u| now <= u);
                (self.startup_until, self.recheck_until) = (None, None);
            }
        }
    }
    fn tick(&mut self, now: MonoMs) {
        self.expire(now);
        if self.audible {
            if self.temporarily_muted {
                self.last_sound = Some(now);
            } else if self.last_sound.is_some_and(|l| now.saturating_since(l) >= 2_000) {
                self.clear_burst();
            }
        } else if self.last_sound.is_some_and(|l| now.saturating_since(l) > 160) {
            (self.burst_since, self.last_sound) = (None, None);
        }
    }
}
struct PeakStream {
    stream: Rc<RefCell<Stream>>,
    peak: Rc<Cell<Option<f32>>>,
}
impl PeakStream {
    fn open(context: &mut Context, sink_input_id: u32) -> Option<Self> {
        let mut props = Proplist::new()?;
        let _ = props.set_str("application.id", "org.fleetpods.daemon");
        let _ = props.set_str("node.passive", "true");
        let spec = Spec { format: Format::FLOAT32NE, rate: 25, channels: 1 };
        let mut raw =
            Stream::new_with_proplist(context, "FleetPods Peak Monitor", &spec, None, &mut props)?;
        raw.set_monitor_stream(sink_input_id).ok()?;
        let (stream, peak) = (Rc::new(RefCell::new(raw)), Rc::new(Cell::new(None::<f32>)));
        let (weak, slot) = (Rc::downgrade(&stream), Rc::clone(&peak));
        stream.borrow_mut().set_read_callback(Some(Box::new(move |_| {
            let Some(cell) = weak.upgrade() else { return };
            let mut s = cell.borrow_mut();
            match s.peek() {
                Ok(PeekResult::Data(bytes)) => {
                    let max = bytes
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|&c| f32::from_ne_bytes(c))
                        .filter(|v| v.is_finite())
                        .fold(0.0f32, |m, v| m.max(v.abs()));
                    slot.set(Some(slot.get().map_or(max, |cur| cur.max(max))));
                    let _ = s.discard();
                }
                Ok(PeekResult::Hole(_)) => {
                    let _ = s.discard();
                }
                _ => {}
            }
        })));
        let attr = BufferAttr {
            maxlength: u32::MAX,
            tlength: u32::MAX,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: std::mem::size_of::<f32>() as u32,
        };
        let flags = StreamFlagSet::PEAK_DETECT
            | StreamFlagSet::DONT_MOVE
            | StreamFlagSet::DONT_INHIBIT_AUTO_SUSPEND
            | StreamFlagSet::ADJUST_LATENCY;
        if stream.borrow_mut().connect_record(None, Some(&attr), flags).is_err() {
            stream.borrow_mut().set_read_callback(None);
            return None;
        }
        Some(Self { stream, peak })
    }
}
impl Drop for PeakStream {
    fn drop(&mut self) {
        let mut s = self.stream.borrow_mut();
        s.set_read_callback(None);
        let _ = s.disconnect();
    }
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
    fn reconcile(&mut self, graph: &Graph, context: &mut Context) {
        let now = self.origin.ms();
        let startup_until =
            (!std::mem::replace(&mut self.primed, true)).then(|| now.saturating_add(2_500));
        let live: HashMap<StreamTarget, bool> = graph
            .streams
            .iter()
            .filter(|s| route::monitorable(s))
            .map(|s| (StreamTarget { id: s.id, generation: s.generation }, s.temporarily_muted))
            .collect();
        self.meters.retain(|t, _| live.contains_key(t));
        for (target, muted) in live {
            if let Some((st, _)) = self.meters.get_mut(&target) {
                st.temporarily_muted = muted;
            } else if let Some(stream) = PeakStream::open(context, target.id) {
                self.meters.insert(
                    target,
                    (
                        MeterState {
                            startup_until,
                            temporarily_muted: muted,
                            ..Default::default()
                        },
                        stream,
                    ),
                );
            }
        }
    }
    fn recheck(&mut self) {
        let now = self.origin.ms();
        for (st, _) in self.meters.values_mut() {
            if st.audible {
                st.clear_burst();
                st.recheck_until = Some(now.saturating_add(500));
            }
        }
        self.published.clear();
    }
    fn poll(&mut self) -> Option<Vec<AudibleStream>> {
        let now = self.origin.ms();
        for (st, stream) in self.meters.values_mut() {
            if let Some(p) = stream.peak.take() {
                st.observe_peak(p, now);
            } else {
                st.tick(now);
            }
        }
        let mut cur: Vec<_> = self
            .meters
            .iter()
            .filter(|(_, (s, _))| s.audible)
            .map(|(t, (s, _))| AudibleStream { target: *t, initial: s.initial })
            .collect();
        cur.sort_by_key(|s| s.target);
        ret!(cur == self.published, None);
        self.published.clone_from(&cur);
        Some(cur)
    }
}
type RawStream = (LiveStream, u32, Option<u32>);
struct Picture {
    remaining: u8,
    failed: bool,
    default_sink: String,
    sinks: Vec<Output>,
    streams: Vec<RawStream>,
    cards: Vec<Card>,
}
impl Picture {
    fn feed<I, T>(
        &mut self,
        item: ListResult<&I>,
        fail_on_err: bool,
        slot: impl FnOnce(&mut Self) -> &mut Vec<T>,
        map: impl FnOnce(&I) -> Option<T>,
    ) {
        match item {
            ListResult::Item(info) => {
                if let Some(v) = map(info) {
                    slot(self).push(v);
                }
            }
            ListResult::End => self.remaining = self.remaining.saturating_sub(1),
            ListResult::Error => {
                self.failed |= fail_on_err;
                self.remaining = self.remaining.saturating_sub(1);
            }
        }
    }
}
type StreamQuery = Operation<dyn FnMut(ListResult<&SinkInputInfo>)>;
type CardQuery = Operation<dyn FnMut(ListResult<&CardInfo>)>;
struct Query {
    picture: Rc<RefCell<Picture>>,
    _sinks: Option<SinkList>,
    _streams: StreamQuery,
    _server: Operation<dyn FnMut(&ServerInfo)>,
    _cards: CardQuery,
}
struct SinkList {
    op: *mut pa::pa_operation,
    userdata: *mut Rc<RefCell<Picture>>,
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
        let picture = Rc::new(RefCell::new(Picture {
            remaining: 4,
            failed: false,
            default_sink: String::new(),
            sinks: Vec::new(),
            streams: Vec::new(),
            cards: Vec::new(),
        }));
        let watch = Box::into_raw(Box::new(Rc::clone(&picture)));
        let op = unsafe { pa::pa_context_get_sink_info_list(raw, Some(on_sink), watch.cast()) };
        let _sinks = if op.is_null() {
            drop(unsafe { Box::from_raw(watch) });
            picture.borrow_mut().remaining -= 1;
            None
        } else {
            Some(SinkList { op, userdata: watch })
        };
        let (st, cd, sv) = (Rc::clone(&picture), Rc::clone(&picture), Rc::clone(&picture));
        let _streams = context.introspect().get_sink_input_info_list(move |item| {
            st.borrow_mut().feed(item, true, |p| &mut p.streams, |info| Some(raw_stream(info)));
        });
        let _cards = context.introspect().get_card_info_list(move |item| {
            cd.borrow_mut().feed(
                item,
                false,
                |p| &mut p.cards,
                |info| {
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
                },
            );
        });
        let _server = context.introspect().get_server_info(move |info| {
            let mut p = sv.borrow_mut();
            if let Some(n) = info.default_sink_name.as_deref() {
                p.default_sink = n.to_string();
            }
            p.remaining = p.remaining.saturating_sub(1);
        });
        Self { picture, _sinks, _streams, _server, _cards }
    }
    fn finish(self) -> Option<(Graph, HashMap<u32, StreamIdentity>)> {
        let mut p = self.picture.borrow_mut();
        ret!(p.failed, None);
        let sinks = std::mem::take(&mut p.sinks);
        let names: HashMap<u32, String> = sinks.iter().map(|s| (s.index, s.name.clone())).collect();
        let mut cache = HashMap::new();
        let streams = std::mem::take(&mut p.streams)
            .into_iter()
            .filter_map(|(s, sink_idx, obj)| {
                cache.insert(s.id, (s.generation, obj));
                Some(LiveStream { sink: names.get(&sink_idx)?.clone(), ..s })
            })
            .collect();
        Some((
            Graph {
                default_sink: std::mem::take(&mut p.default_sink),
                sinks,
                streams,
                cards: std::mem::take(&mut p.cards),
            },
            cache,
        ))
    }
}
pub fn spawn(reports: WakingSender<Input>) -> Option<Handle> {
    Worker::spawn("fleetpods-audio", move |jobs, wake| run(jobs, reports, wake))
}
// Field order enforces PulseAudio drop order: operations and monitor streams drop before contexts.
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
        let sinks = SinkContext::open(mainloop)?;
        context.connect(None, ContextFlagSet::NOFLAGS, None).ok()?;
        let flag = Arc::clone(dirty);
        context.set_subscribe_callback(Some(Box::new(move |_, _, _| {
            flag.store(true, Ordering::Relaxed)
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
}
#[derive(Default)]
struct WorkerState {
    cached: HashMap<u32, StreamIdentity>,
    soft_mutes: TemporaryMutes,
    default_source: DefaultSourceSelection,
    output_starts: Vec<JoinHandle<()>>,
}
impl WorkerState {
    fn clean_up_mutes(&mut self) {
        self.soft_mutes.clean_up(&self.cached, self.soft_mutes.origin.ms(), soft_mute_once);
    }
    fn advance_default_source(&mut self, pw: &mut PipeWireSession) {
        ret!(pw.context.get_state() != State::Ready);
        if let Some((id, name)) = self.default_source.advance(self.soft_mutes.origin.ms()) {
            let reply = Rc::clone(&self.default_source.reply);
            pw.source_op =
                Some(pw.context.set_default_source(&name, move |ok| reply.set(Some((id, ok)))));
        }
    }
}
fn run(jobs: Receiver<Option<Vec<Op>>>, reports: WakingSender<Input>, wake: Wake) {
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
    let (mut st, mut subscribed, mut server_up) = (WorkerState::default(), false, true);
    let (mut last, mut refreshed) = (None::<Graph>, Instant::now());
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
                    let mask = InterestMaskSet::SINK
                        | InterestMaskSet::SOURCE
                        | InterestMaskSet::SINK_INPUT
                        | InterestMaskSet::SERVER
                        | InterestMaskSet::CARD;
                    let _ = pw.context.subscribe(mask, |_| {});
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
                st.default_source.set_target(None);
                st.cached.clear();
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
        if pw.query.as_ref().is_some_and(|q| q.picture.borrow().remaining == 0) {
            if let Some((mut graph, cache)) = pw.query.take().and_then(Query::finish) {
                st.cached = cache;
                st.soft_mutes.observe(&st.cached);
                st.clean_up_mutes();
                for s in &mut graph.streams {
                    s.temporarily_muted =
                        st.soft_mutes.held.get(&s.generation).is_some_and(|h| h.confirmed);
                }
                if pw.context.get_state() == State::Ready {
                    pw.stream_meters.reconcile(&graph, &mut pw.context);
                }
                if last.as_ref() != Some(&graph) {
                    last = Some(graph.clone());
                    let _ = reports.send(Input::Audio(graph));
                }
            }
        }
        if pw.context.get_state() == State::Ready {
            if let Some(audible) = pw.stream_meters.poll() {
                let _ = reports.send(Input::AudibleStreams(audible));
            }
        }
        if refreshed.elapsed() >= Duration::from_secs(1) {
            refreshed = Instant::now();
            dirty.store(true, Ordering::Relaxed);
        }
        if pw.query.is_none()
            && pw.context.get_state() == State::Ready
            && pw.sinks.state() == pa::pa_context_state_t::Ready
            && dirty.swap(false, Ordering::Relaxed)
        {
            pw.query = Some(Query::start(&pw.context, pw.sinks.raw));
        }
        st.advance_default_source(&mut pw);
        if matches!(mainloop.iterate(true), IterateResult::Quit(_) | IterateResult::Err(_)) {
            break;
        }
    }
    st.output_starts.drain(..).for_each(|t| {
        let _ = t.join();
    });
    drop(pw);
    st.soft_mutes.release_all();
    let until = Instant::now() + Duration::from_secs(7);
    while !st.soft_mutes.held.is_empty() && Instant::now() < until {
        st.clean_up_mutes();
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
extern "C" fn poll_with_wake(u: *mut libc::pollfd, n: c_ulong, t: i32, d: *mut c_void) -> i32 {
    let count = n as usize;
    let mut fds = Vec::with_capacity(count + 1);
    if !u.is_null() && count > 0 {
        fds.extend_from_slice(unsafe { std::slice::from_raw_parts(u, count) });
    }
    fds.push(libc::pollfd { fd: d as usize as i32, events: libc::POLLIN, revents: 0 });
    let timeout = if t < 0 { 1_000 } else { t.min(1_000) };
    let res = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
    if !u.is_null() && count > 0 {
        unsafe { std::ptr::copy_nonoverlapping(fds.as_ptr(), u, count) };
    }
    res
}
fn apply(pw: &mut PipeWireSession, st: &mut WorkerState, rep: &WakingSender<Input>, ops: &[Op]) {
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
                st.soft_mutes.release(*s);
                if ready {
                    st.clean_up_mutes();
                }
            }
            Op::RecheckAudio => pw.stream_meters.recheck(),
            Op::CancelDefaultSource => {
                st.default_source.set_target(None);
                pw.source_op = None;
            }
            Op::DefaultSource(name) => {
                st.default_source.set_target(Some(name.clone()));
                pw.source_op = None;
                st.advance_default_source(pw);
            }
            _ if !ready => {}
            Op::Default(_) => {}
            Op::StartOutput { id, name } => {
                st.output_starts.retain(|t| !t.is_finished());
                let (id, name, tx) = (*id, name.clone(), rep.clone());
                match std::thread::Builder::new().name("fleetpods-output-start".into()).spawn(
                    move || {
                        let ok = run_pw_cli(&["send-command", &name, "Start", "{}"], 1_000, 10)
                            .unwrap_or(false);
                        let _ = tx.send(Input::OutputStarted { id, ok });
                    },
                ) {
                    Ok(t) => st.output_starts.push(t),
                    Err(_) => {
                        let _ = rep.send(Input::OutputStarted { id, ok: false });
                    }
                }
            }
            Op::Mute(s) => {
                if let Some(&(g, Some(obj))) = st.cached.get(&s.id) {
                    if s.generation != 0 && g == s.generation {
                        st.soft_mutes.hold(*s, obj, soft_mute_once);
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
                let (id, tx, card_name) = (*id, rep.clone(), card.clone());
                pw.profile_op = Some(pw.context.introspect().set_card_profile_by_name(
                    card,
                    name,
                    Some(Box::new(move |ok| {
                        let _ = tx.send(Input::ProfileResult { id, ok });
                        if !ok {
                            eprintln!("fleetpodsd: card profile on {card_name} was not selected");
                        }
                    })),
                ));
            }
            Op::Refresh { card, name, restart } => {
                let mut intro = pw.context.introspect();
                let _ = intro.set_card_profile_by_name(card, "off", None);
                let (tx, card_name, id) = (rep.clone(), card.clone(), *restart);
                let _ = intro.set_card_profile_by_name(
                    card,
                    name,
                    Some(Box::new(move |ok| {
                        if !ok {
                            eprintln!("fleetpodsd: audio output refresh on {card_name} failed");
                        }
                        let _ = tx.send(Input::OutputRestarted { id, ok });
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
            Ok(Some(st)) => return Some(st.success()),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(poll_ms))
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
    let val = if muted { "{ softMute: true }" } else { "{ softMute: false }" };
    run_pw_cli(&["set-param", &object_id.to_string(), "Props", val], 500, 5).unwrap_or(false)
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
    fn open(mainloop: &Mainloop) -> Option<Self> {
        let s = Self::new(mainloop)?;
        let ok = unsafe {
            pa::pa_context_connect(
                s.raw,
                std::ptr::null(),
                pa::PA_CONTEXT_NOFLAGS,
                std::ptr::null(),
            ) >= 0
        };
        ok.then_some(s)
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
    i: *const pa::pa_sink_info,
    eol: i32,
    u: *mut c_void,
) {
    let mut p = unsafe { &*u.cast::<Rc<RefCell<Picture>>>() }.borrow_mut();
    if eol != 0 {
        p.remaining = p.remaining.saturating_sub(1);
    } else if let Some(sink) = read_sink(i) {
        p.sinks.push(sink);
    }
}
fn read_sink(info: *const pa::pa_sink_info) -> Option<Output> {
    ret!(info.is_null(), None);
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
    ret!(name_ptr.is_null(), None);
    let props = unsafe { (*info).proplist };
    let vol = unsafe { (*info).volume };
    let volume_percent = vol.values[..usize::from(vol.channels).min(vol.values.len())]
        .iter()
        .map(|v| f64::from(*v) * 100.0 / f64::from(Volume::NORMAL.0))
        .fold(0.0, f64::max);
    Some(Output {
        index: unsafe { (*info).index },
        name: unsafe { CStr::from_ptr(name_ptr) }.to_string_lossy().into_owned(),
        address: prop(props, c"api.bluez5.address")
            .or_else(|| prop(props, c"device.string"))
            .as_deref()
            .and_then(Address::parse),
        profile: prop(props, c"api.bluez5.profile"),
        state,
        muted: unsafe { (*info).mute } != 0,
        volume_percent,
    })
}
fn prop(list: *mut pa::pa_proplist, key: &CStr) -> Option<String> {
    ret!(list.is_null(), None);
    let v = unsafe { pa::pa_proplist_gets(list, key.as_ptr()) };
    (!v.is_null()).then(|| unsafe { CStr::from_ptr(v) }.to_str().ok().map(str::to_string)).flatten()
}
fn raw_stream(info: &SinkInputInfo) -> RawStream {
    let p = |k| info.proplist.get_str(k);
    let mut role = p("media.role").unwrap_or_default();
    let node_name = p("node.name");
    let canberra = node_name.as_deref().is_some_and(|n| {
        matches!(n.to_ascii_lowercase().as_str(), "libcanberra" | "canberra-gtk-play")
    });
    if role.is_empty() && (p("event.id").is_some_and(|v| !v.is_empty()) || canberra) {
        role = "event".into();
    }
    let stream = LiveStream {
        id: info.index,
        generation: p("object.serial").and_then(|t| t.parse().ok()).unwrap_or(0),
        sink: String::new(),
        role,
        node: p("application.name").or(node_name).unwrap_or_default(),
        binary: p("application.process.binary").unwrap_or_default(),
        mute: info.mute,
        temporarily_muted: false,
        volume: VolumeLinear::from(info.volume.avg()).0,
        corked: info.corked,
        pinned: ["node.dont-reconnect", "node.dont-move"]
            .iter()
            .any(|k| p(k).is_some_and(|v| v == "true")),
    };
    (stream, info.sink, p("object.id").and_then(|t| t.parse().ok()))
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
            state.write(-3);
            let sink = read_sink(ptr).expect("unlinked sink");
            assert_eq!(
                (sink.state, sink.index, sink.name.as_str()),
                (SinkState::Unlinked, 7, "bluez_output.CC_22_FE_54_DF_C7.1")
            );
            assert!(
                sink.address.is_none() && sink.muted && (sink.volume_percent - 100.0).abs() < 1e-6
            );
            state.write(-2);
            assert_eq!(read_sink(ptr).unwrap().state, SinkState::Init);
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
        for t in (0..=800).step_by(40) {
            meter.observe_peak(0.4, MonoMs(t));
            assert!(!meter.audible);
        }
        for t in (840..=1_600).step_by(40) {
            meter.observe_peak(0.003, MonoMs(t));
            assert!(!meter.audible);
        }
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
        sel.set_target(Some("fleetpods.hires-microphone".into()));
        let (id1, name) = sel.advance(MonoMs(0)).expect("initial launch");
        assert_eq!(name, "fleetpods.hires-microphone");
        assert!(sel.advance(MonoMs(10)).is_none());
        sel.reply.set(Some((id1, false)));
        assert!(sel.advance(MonoMs(10)).is_none() && sel.advance(MonoMs(59)).is_none());
        let (id2, _) = sel.advance(MonoMs(60)).expect("retry after 50ms");
        assert_ne!(id1, id2);
        sel.reply.set(Some((id2, true)));
        assert!(sel.advance(MonoMs(70)).is_none() && sel.target.is_none());
        assert!(sel.advance(MonoMs(5_000)).is_none());
        sel.set_target(Some("fleetpods.hires-microphone".into()));
        let (id3, _) = sel.advance(MonoMs(6_000)).expect("fresh request");
        sel.set_target(None);
        sel.reply.set(Some((id3, false)));
        assert!(sel.advance(MonoMs(7_000)).is_none());
    }
}
