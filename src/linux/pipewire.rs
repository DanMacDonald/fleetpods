use std::collections::{BTreeMap, HashMap};
use std::ffi::CStr;
use std::os::raw::{c_ulong, c_void};
use std::process::{Child, ChildStdin, Command, Stdio};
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

use crate::audio::health::{Output, SinkState};
use crate::audio::play::{AudibleStream, StreamSnap};
use crate::audio::route::{Card, Graph, LiveStream, Sink, StreamTarget};
use crate::linux::wake::Wake;
use crate::pods::lifecycle::RequestId;
use crate::retry::{Delay, Limit, Policy, Requests, Task};
use crate::step::Input;
use crate::types::{Address, Generation, MonoMs};

const PEAK_SAMPLE_RATE_HZ: u32 = 25;
const PEAK_THRESHOLD: f32 = 0.001;
const AUDIO_SUSTAIN_MS: u64 = 750;
const AUDIO_RECHECK_MS: u64 = 120;
const AUDIO_RECHECK_WINDOW_MS: u64 = 500;
const AUDIO_GAP_MS: u64 = 160;
const AUDIO_SILENCE_HOLD_MS: u64 = 2_000;
const STARTUP_PROBE_MS: u64 = 1_500;

pub enum Op {
    StartOutput { id: u64, name: String },
    Mute(StreamTarget),
    Default(String),
    Move { sink: String, stream: StreamTarget },
    Restore(StreamSnap),
    Suspend(String),
    DefaultSource(String),
    Profile { id: RequestId, card: String, name: String },
    Refresh { card: String, name: String, restart: u64 },
    RecheckAudio,
}

enum Job {
    Ops(Vec<Op>),
    Stop,
}

pub struct Handle {
    jobs: Sender<Job>,
    wake: Wake,
    thread: Option<JoinHandle<()>>,
}

impl Handle {
    pub fn send(&self, ops: Vec<Op>) {
        if !ops.is_empty() {
            let _ = self.jobs.send(Job::Ops(ops));
            self.wake.poke();
        }
    }

    pub fn stop(&mut self) {
        let _ = self.jobs.send(Job::Stop);
        self.wake.poke();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct StreamIdentity {
    generation: u64,
    object_id: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TemporaryMute {
    object_id: u32,
    confirmed: bool,
    release: Option<Task>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TemporaryMutes {
    held: BTreeMap<u64, TemporaryMute>,
    requests: Requests,
    origin: Instant,
}

impl Default for TemporaryMutes {
    fn default() -> Self {
        Self { held: BTreeMap::new(), requests: Requests::default(), origin: Instant::now() }
    }
}

#[cfg(feature = "formal")]
pub mod formal_mutes {
    use super::*;

    #[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
    pub struct MutesMachine {
        inner: TemporaryMutes,
    }

    impl MutesMachine {
        pub fn new() -> Self {
            Self::default()
        }
        pub fn hold(
            &mut self,
            stream: StreamTarget,
            object_id: u32,
            set: impl FnMut(u32, bool) -> bool,
        ) {
            self.inner.hold(stream, object_id, set);
        }
        pub fn release(&mut self, stream: StreamTarget) {
            self.inner.release(stream);
        }
        pub fn release_all(&mut self) {
            self.inner.release_all();
        }
        pub fn observe(&mut self, live: &[(u32, u64, Option<u32>)]) {
            let map = live
                .iter()
                .map(|&(id, generation, object_id)| (id, StreamIdentity { generation, object_id }))
                .collect();
            self.inner.observe(&map);
        }
        pub fn clean_up(
            &mut self,
            live: &[(u32, u64, Option<u32>)],
            now: MonoMs,
            set: impl FnMut(u32, bool) -> bool,
        ) {
            let map = live
                .iter()
                .map(|&(id, generation, object_id)| (id, StreamIdentity { generation, object_id }))
                .collect();
            self.inner.clean_up(&map, now, set);
        }
        pub fn is_empty(&self) -> bool {
            self.inner.held.is_empty()
        }
    }
}

impl TemporaryMutes {
    fn now(&self) -> MonoMs {
        MonoMs(self.origin.elapsed().as_millis() as u64)
    }

    fn hold(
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

    fn release(&mut self, stream: StreamTarget) {
        if let Some(held) = self.held.get_mut(&stream.generation) {
            held.release.get_or_insert_with(|| {
                Task::new(Policy {
                    delay: Delay::Staged(&[100, 250, 1_000, 5_000]),
                    limit: Limit::UntilCancelled,
                    request_timeout_ms: None,
                    confirmation_timeout_ms: None,
                })
            });
        }
    }

    fn release_all(&mut self) {
        for generation in self.held.keys().copied().collect::<Vec<_>>() {
            self.release(StreamTarget { id: 0, generation });
        }
    }

    fn live_match(cached: &HashMap<u32, StreamIdentity>, gen: u64, obj: u32) -> bool {
        cached.values().any(|s| s.generation == gen && s.object_id == Some(obj))
    }

    fn observe(&mut self, cached: &HashMap<u32, StreamIdentity>) {
        self.held.retain(|&gen, held| Self::live_match(cached, gen, held.object_id));
    }

    fn clean_up(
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
        if self.startup_until.is_some_and(|u| now > u) {
            self.startup_until = None;
        }
        if self.recheck_until.is_some_and(|u| now > u) {
            self.recheck_until = None;
        }
    }

    fn clear_burst(&mut self) {
        self.audible = false;
        self.initial = false;
        self.burst_since = None;
        self.last_sound = None;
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
        self.burst_since = Some(start);
        self.last_sound = Some(now);
        if !self.audible {
            let rechecking = self.recheck_until.is_some_and(|u| now <= u);
            let needed = if rechecking { AUDIO_RECHECK_MS } else { AUDIO_SUSTAIN_MS };
            if now.saturating_since(start) >= needed {
                self.audible = true;
                self.initial = rechecking || self.startup_until.is_some_and(|u| now <= u);
                self.startup_until = None;
                self.recheck_until = None;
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
            self.burst_since = None;
            self.last_sound = None;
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
    raw: *mut libpulse_sys::pa_stream,
    sink: *mut PeakSink,
}

impl PeakStream {
    fn open(context: *mut libpulse_sys::pa_context, sink_input_id: u32) -> Option<Self> {
        if context.is_null() {
            return None;
        }
        let spec = libpulse_sys::pa_sample_spec {
            format: libpulse_sys::PA_SAMPLE_FLOAT32NE,
            rate: PEAK_SAMPLE_RATE_HZ,
            channels: 1,
        };
        unsafe {
            let props = libpulse_sys::pa_proplist_new();
            if !props.is_null() {
                libpulse_sys::pa_proplist_sets(
                    props,
                    c"application.id".as_ptr(),
                    c"org.fleetpods.daemon".as_ptr(),
                );
                libpulse_sys::pa_proplist_sets(props, c"node.passive".as_ptr(), c"true".as_ptr());
            }
            let raw = libpulse_sys::pa_stream_new_with_proplist(
                context,
                c"FleetPods Peak Monitor".as_ptr(),
                &spec,
                std::ptr::null(),
                props,
            );
            if !props.is_null() {
                libpulse_sys::pa_proplist_free(props);
            }
            if raw.is_null() {
                return None;
            }
            if libpulse_sys::pa_stream_set_monitor_stream(raw, sink_input_id) < 0 {
                libpulse_sys::pa_stream_unref(raw);
                return None;
            }
            let sink = Box::into_raw(Box::new(PeakSink {
                max_peak: AtomicU32::new(0),
                saw_sample: AtomicBool::new(false),
            }));
            libpulse_sys::pa_stream_set_read_callback(raw, Some(on_peak_read), sink.cast());
            let attr = libpulse_sys::pa_buffer_attr {
                maxlength: u32::MAX,
                tlength: u32::MAX,
                prebuf: u32::MAX,
                minreq: u32::MAX,
                fragsize: std::mem::size_of::<f32>() as u32,
            };
            let flags = libpulse_sys::PA_STREAM_PEAK_DETECT
                | libpulse_sys::PA_STREAM_DONT_MOVE
                | libpulse_sys::PA_STREAM_DONT_INHIBIT_AUTO_SUSPEND
                | libpulse_sys::PA_STREAM_ADJUST_LATENCY;
            if libpulse_sys::pa_stream_connect_record(raw, std::ptr::null(), &attr, flags) < 0 {
                libpulse_sys::pa_stream_set_read_callback(raw, None, std::ptr::null_mut());
                libpulse_sys::pa_stream_unref(raw);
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
            libpulse_sys::pa_stream_set_read_callback(self.raw, None, std::ptr::null_mut());
            libpulse_sys::pa_stream_disconnect(self.raw);
            libpulse_sys::pa_stream_unref(self.raw);
            drop(Box::from_raw(self.sink));
        }
    }
}

extern "C" fn on_peak_read(stream: *mut libpulse_sys::pa_stream, _: usize, userdata: *mut c_void) {
    if stream.is_null() || userdata.is_null() {
        return;
    }
    let (mut data, mut len) = (std::ptr::null(), 0usize);
    if unsafe { libpulse_sys::pa_stream_peek(stream, &mut data, &mut len) } < 0 {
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
        unsafe { libpulse_sys::pa_stream_drop(stream) };
    }
}

fn monitorable_stream(s: &LiveStream) -> bool {
    !s.corked
        && !s.mute
        && !s.pinned
        && !s.node.contains("omarchy_speaker_tuning")
        && !matches!(s.role.to_ascii_lowercase().as_str(), "event" | "notification")
        && !matches!(
            s.node.to_ascii_lowercase().as_str(),
            "paplay" | "pw-play" | "canberra-gtk-play" | "libcanberra"
        )
}

struct MeterEntry {
    node: String,
    state: MeterState,
    stream: Option<PeakStream>,
}

struct StreamMeters {
    primed: bool,
    meters: HashMap<StreamTarget, MeterEntry>,
    published: Vec<AudibleStream>,
    origin: Instant,
}

impl Default for StreamMeters {
    fn default() -> Self {
        Self {
            primed: false,
            meters: HashMap::new(),
            published: Vec::new(),
            origin: Instant::now(),
        }
    }
}

impl StreamMeters {
    fn now(&self) -> MonoMs {
        MonoMs(self.origin.elapsed().as_millis() as u64)
    }

    fn clear(&mut self) {
        self.meters.clear();
        self.published.clear();
        self.primed = false;
    }

    fn reconcile(&mut self, graph: &Graph, context: *mut libpulse_sys::pa_context) {
        let now = self.now();
        let startup_until = (!std::mem::replace(&mut self.primed, true))
            .then(|| now.saturating_add(STARTUP_PROBE_MS));
        let live: HashMap<StreamTarget, (&str, bool)> = graph
            .streams
            .iter()
            .filter(|s| monitorable_stream(s))
            .map(|s| {
                (
                    StreamTarget { id: s.id, generation: s.generation },
                    (s.node.as_str(), s.temporarily_muted),
                )
            })
            .collect();
        self.meters.retain(|target, entry| {
            let keep = live.contains_key(target);
            if !keep && entry.state.audible {
                eprintln!(
                    "fleetpodsd: media audio source=pipewire id={} generation={} node={:?} audible=false reason=gone_or_corked",
                    target.id, target.generation, entry.node
                );
            }
            keep
        });
        for (target, (node, muted)) in live {
            if let Some(entry) = self.meters.get_mut(&target) {
                entry.state.temporarily_muted = muted;
            } else if let Some(stream) = PeakStream::open(context, target.id) {
                self.meters.insert(
                    target,
                    MeterEntry {
                        node: node.to_string(),
                        state: MeterState {
                            startup_until,
                            temporarily_muted: muted,
                            ..MeterState::default()
                        },
                        stream: Some(stream),
                    },
                );
            }
        }
    }

    fn recheck(&mut self) {
        let now = self.now();
        for entry in self.meters.values_mut() {
            if entry.state.audible {
                entry.state.clear_burst();
                entry.state.recheck_until = Some(now.saturating_add(AUDIO_RECHECK_WINDOW_MS));
            }
        }
        self.published.clear();
    }

    fn poll(&mut self) -> Option<Vec<AudibleStream>> {
        let now = self.now();
        for (target, entry) in &mut self.meters {
            let was = entry.state.audible;
            if let Some(peak) = entry.stream.as_ref().and_then(|s| unsafe { (&*s.sink).take() }) {
                entry.state.observe_peak(peak, now);
            } else {
                entry.state.tick(now);
            }
            if entry.state.audible != was {
                eprintln!(
                    "fleetpodsd: media audio source=pipewire id={} generation={} node={:?} audible={} initial={}",
                    target.id, target.generation, entry.node, entry.state.audible, entry.state.initial
                );
            }
        }
        let mut cur: Vec<_> = self
            .meters
            .iter()
            .filter(|(_, e)| e.state.audible)
            .map(|(t, e)| AudibleStream { target: *t, initial: e.state.initial })
            .collect();
        cur.sort_by_key(|s| s.target);
        if cur == self.published {
            return None;
        }
        self.published.clone_from(&cur);
        Some(cur)
    }
}

struct Sample {
    graph: Graph,
    outputs: Vec<Output>,
    cache: HashMap<u32, StreamIdentity>,
    levels: HashMap<String, SinkLevel>,
}

#[derive(Clone, Debug, PartialEq)]
struct SinkLevel {
    mute: bool,
    volume_percent: Vec<f64>,
}

#[derive(Default)]
struct MediaTrace {
    levels: HashMap<String, SinkLevel>,
    streams: HashMap<(u32, u64), LiveStream>,
}

impl MediaTrace {
    fn observe(&mut self, sample: &Sample) {
        for (name, level) in &sample.levels {
            let prev = self.levels.get(name);
            if prev != Some(level) {
                eprintln!("fleetpodsd: media output source=pulse sink={name:?} previous={prev:?} observed={level:?}");
            }
        }
        for name in self.levels.keys().filter(|n| !sample.levels.contains_key(*n)) {
            eprintln!("fleetpodsd: media output source=pulse sink={name:?} removed");
        }
        self.levels.clone_from(&sample.levels);
        let mut streams = HashMap::new();
        for s in &sample.graph.streams {
            let key = (s.id, s.generation);
            let prev = self.streams.get(&key);
            if prev != Some(s) {
                eprintln!("fleetpodsd: media stream source=pulse previous={prev:?} observed={s:?}");
            }
            streams.insert(key, s.clone());
        }
        for (id, gen) in self.streams.keys().filter(|k| !streams.contains_key(*k)) {
            eprintln!("fleetpodsd: media stream source=pulse id={id} generation={gen} removed");
        }
        self.streams = streams;
    }
}

struct RawStream {
    id: u32,
    object_id: Option<u32>,
    generation: u64,
    sink_index: u32,
    role: String,
    node: String,
    mute: bool,
    volume: f64,
    corked: bool,
    pinned: bool,
}

struct RawSink {
    index: u32,
    name: String,
    address: Option<Address>,
    profile: Option<String>,
    state: SinkState,
    level: SinkLevel,
}

enum Fetch<T> {
    Pending(T),
    Done(T),
    Failed,
}

impl<T> Fetch<T> {
    fn finished(&self) -> bool {
        !matches!(self, Self::Pending(_))
    }
    fn as_done(&self) -> Option<&T> {
        match self {
            Self::Done(v) => Some(v),
            _ => None,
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

struct Picture {
    default_sink: Fetch<String>,
    sinks: Fetch<Vec<RawSink>>,
    streams: Fetch<Vec<RawStream>>,
    cards: Fetch<Vec<Card>>,
}

type StreamQuery = Operation<dyn FnMut(ListResult<&SinkInputInfo>)>;
type CardQuery = Operation<dyn FnMut(ListResult<&CardInfo>)>;
type ProfileOp = Operation<dyn FnMut(bool)>;

struct Query {
    picture: Arc<Mutex<Picture>>,
    _sinks: Option<SinkList>,
    _streams: StreamQuery,
    _server: Operation<dyn FnMut(&ServerInfo)>,
    _cards: CardQuery,
}

struct SinkList {
    op: *mut libpulse_sys::pa_operation,
    userdata: *mut Arc<Mutex<Picture>>,
}

impl Drop for SinkList {
    fn drop(&mut self) {
        unsafe {
            if !self.op.is_null() {
                libpulse_sys::pa_operation_cancel(self.op);
                libpulse_sys::pa_operation_unref(self.op);
            }
            if !self.userdata.is_null() {
                drop(Box::from_raw(self.userdata));
            }
        }
    }
}

impl Query {
    fn start(context: &Context, raw: *mut libpulse_sys::pa_context) -> Self {
        let picture = Arc::new(Mutex::new(Picture {
            default_sink: Fetch::Pending(String::new()),
            sinks: Fetch::Pending(Vec::new()),
            streams: Fetch::Pending(Vec::new()),
            cards: Fetch::Pending(Vec::new()),
        }));
        let sink_op = SinkList::start(raw, &picture);
        let (st, cd, sv) = (Arc::clone(&picture), Arc::clone(&picture), Arc::clone(&picture));
        let stream_op = context.introspect().get_sink_input_info_list(move |item| {
            let Ok(mut p) = st.lock() else { return };
            match item {
                ListResult::Item(info) => {
                    if let Some(list) = p.streams.mut_pending() {
                        list.push(raw_stream(info));
                    }
                }
                ListResult::End => p.streams.complete(),
                ListResult::Error => p.streams = Fetch::Failed,
            }
        });
        let card_op = context.introspect().get_card_info_list(move |item| {
            let Ok(mut p) = cd.lock() else { return };
            match item {
                ListResult::Item(info) => {
                    if let (Some(name), Some(list)) = (info.name.as_deref(), p.cards.mut_pending())
                    {
                        list.push(Card {
                            name: name.to_string(),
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
                        });
                    }
                }
                ListResult::End | ListResult::Error => p.cards.complete(),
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

    fn finish(self) -> Option<Sample> {
        let p = self.picture.lock().ok()?;
        let (raw_sinks, raw_streams) = (p.sinks.as_done()?, p.streams.as_done()?);
        let (default_sink, cards) = (p.default_sink.as_done()?.clone(), p.cards.as_done()?.clone());
        let names: HashMap<u32, String> =
            raw_sinks.iter().map(|s| (s.index, s.name.clone())).collect();
        let mut cache = HashMap::new();
        let streams = raw_streams
            .iter()
            .filter_map(|s| {
                cache.insert(
                    s.id,
                    StreamIdentity { generation: s.generation, object_id: s.object_id },
                );
                Some(LiveStream {
                    id: s.id,
                    generation: s.generation,
                    sink: names.get(&s.sink_index)?.clone(),
                    role: s.role.clone(),
                    node: s.node.clone(),
                    mute: s.mute,
                    temporarily_muted: false,
                    volume: s.volume,
                    corked: s.corked,
                    pinned: s.pinned,
                })
            })
            .collect();
        let sinks = raw_sinks
            .iter()
            .map(|s| Sink { name: s.name.clone(), address: s.address, profile: s.profile.clone() })
            .collect();
        let outputs = raw_sinks
            .iter()
            .map(|s| Output {
                name: s.name.clone(),
                index: s.index,
                address: s.address,
                profile: s.profile.clone(),
                state: s.state,
                muted: s.level.mute,
                volume_percent: s.level.volume_percent.iter().copied().fold(0.0, f64::max),
            })
            .collect();
        let levels = raw_sinks.iter().map(|s| (s.name.clone(), s.level.clone())).collect();
        Some(Sample {
            graph: Graph { default_sink, sinks, streams, cards },
            outputs,
            cache,
            levels,
        })
    }
}

pub fn spawn(reports: Sender<Input>) -> Option<Handle> {
    let (jobs_tx, jobs_rx) = mpsc::channel();
    let (wake, thread_wake) = Wake::pair().ok()?;
    let worker = std::thread::Builder::new()
        .name("fleetpods-audio".into())
        .spawn(move || run(jobs_rx, reports, thread_wake))
        .ok()?;
    Some(Handle { jobs: jobs_tx, wake, thread: Some(worker) })
}

// Field order enforces PulseAudio drop order: operations and monitor streams
// drop before the contexts they borrow.
struct PipeWireSession {
    query: Option<Query>,
    profile_op: Option<ProfileOp>,
    stream_meters: StreamMeters,
    pulse: Pulse,
}

impl PipeWireSession {
    fn open(mainloop: &Mainloop, dirty: &Arc<AtomicBool>) -> Option<Self> {
        let mut context = Context::new(mainloop, "FleetPods")?;
        let mut sinks = SinkContext::new(mainloop)?;
        if !sinks.connect() {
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
            stream_meters: StreamMeters::default(),
            pulse: Pulse { context, sinks },
        })
    }
}

struct WorkerState {
    cached: HashMap<u32, StreamIdentity>,
    soft_mutes: TemporaryMutes,
    pw_cli: PwCliWriter,
    output_start: OutputStartWorker,
}

fn run(jobs: Receiver<Job>, reports: Sender<Input>, wake: Wake) {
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
    let mut st = WorkerState {
        cached: HashMap::new(),
        soft_mutes: TemporaryMutes::default(),
        pw_cli: PwCliWriter::open(),
        output_start: OutputStartWorker::default(),
    };
    let (mut subscribed, mut server_up) = (false, true);
    let (mut last, mut last_outputs, mut media_trace) =
        (None::<Graph>, Vec::<Output>::new(), MediaTrace::default());
    let mut refreshed = Instant::now();

    loop {
        wake.drain();
        match drain(&jobs, &mut pw, &mut st, &reports) {
            None => break,
            Some(true) => dirty.store(true, Ordering::Relaxed),
            Some(false) => {}
        }
        match (pw.pulse.context.get_state(), pw.pulse.sinks.state()) {
            (State::Ready, libpulse_sys::pa_context_state_t::Ready) => {
                server_up = true;
                if !subscribed {
                    let _ = pw.pulse.context.subscribe(
                        InterestMaskSet::SINK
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
            | (
                _,
                libpulse_sys::pa_context_state_t::Failed
                | libpulse_sys::pa_context_state_t::Terminated,
            ) => {
                if std::mem::take(&mut server_up) {
                    let _ = reports.send(Input::AudioLost);
                }
                subscribed = false;
                st.soft_mutes.release_all();
                st.pw_cli.reset();
                st.cached.clear();
                last_outputs.clear();
                last = None;
                media_trace = MediaTrace::default();
                if let Some(next) = PipeWireSession::open(&mainloop, &dirty) {
                    pw = next;
                    dirty.store(true, Ordering::Relaxed);
                } else {
                    pw.query = None;
                    pw.profile_op = None;
                    pw.stream_meters.clear();
                    let mut pfd =
                        [libc::pollfd { fd: wake.raw(), events: libc::POLLIN, revents: 0 }];
                    unsafe { libc::poll(pfd.as_mut_ptr(), 1, 1_000) };
                    continue;
                }
            }
            _ => {}
        }
        if pw.query.as_ref().is_some_and(Query::ready) {
            if let Some(mut sample) = pw.query.take().and_then(Query::finish) {
                media_trace.observe(&sample);
                if last_outputs != sample.outputs {
                    for o in &sample.outputs {
                        if o.address.is_some() && !last_outputs.contains(o) {
                            eprintln!(
                                "fleetpodsd: audio output state sink={:?} state={:?}",
                                o.name, o.state
                            );
                        }
                    }
                    last_outputs.clone_from(&sample.outputs);
                    let _ = reports.send(Input::Outputs(sample.outputs));
                }
                st.cached = sample.cache;
                st.soft_mutes.observe(&st.cached);
                st.soft_mutes.clean_up(&st.cached, st.soft_mutes.now(), |id, m| {
                    st.pw_cli.set_soft_mute(id, m)
                });
                for s in &mut sample.graph.streams {
                    s.temporarily_muted =
                        st.soft_mutes.held.get(&s.generation).is_some_and(|h| h.confirmed);
                }
                if pw.pulse.sinks.state() == libpulse_sys::pa_context_state_t::Ready {
                    pw.stream_meters.reconcile(&sample.graph, pw.pulse.sinks.raw);
                }
                if last.as_ref() != Some(&sample.graph) {
                    last = Some(sample.graph.clone());
                    let _ = reports.send(Input::Audio(sample.graph));
                }
            }
        }
        if pw.pulse.sinks.state() == libpulse_sys::pa_context_state_t::Ready {
            if let Some(audible) = pw.stream_meters.poll() {
                let _ = reports.send(Input::AudibleStreams(audible));
            }
        }
        if refreshed.elapsed() >= Duration::from_secs(1) {
            refreshed = Instant::now();
            dirty.store(true, Ordering::Relaxed);
        }
        if pw.query.is_none()
            && pw.pulse.context.get_state() == State::Ready
            && pw.pulse.sinks.state() == libpulse_sys::pa_context_state_t::Ready
            && dirty.swap(false, Ordering::Relaxed)
        {
            pw.query = Some(Query::start(&pw.pulse.context, pw.pulse.sinks.raw));
        }
        if matches!(mainloop.iterate(true), IterateResult::Quit(_) | IterateResult::Err(_)) {
            break;
        }
    }
    drop(st.output_start);
    drop(pw);
    st.soft_mutes.release_all();
    drop(st.pw_cli);
    let until = Instant::now() + Duration::from_secs(7);
    while !st.soft_mutes.held.is_empty() && Instant::now() < until {
        st.soft_mutes.clean_up(&st.cached, st.soft_mutes.now(), soft_mute_once);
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

fn drain(
    jobs: &Receiver<Job>,
    pw: &mut PipeWireSession,
    st: &mut WorkerState,
    reports: &Sender<Input>,
) -> Option<bool> {
    let mut needs_refresh = false;
    loop {
        match jobs.try_recv() {
            Ok(Job::Stop) | Err(mpsc::TryRecvError::Disconnected) => return None,
            Ok(Job::Ops(ops)) => {
                needs_refresh |= ops.iter().any(|op| !matches!(op, Op::RecheckAudio));
                apply(pw, st, reports, &ops);
            }
            Err(mpsc::TryRecvError::Empty) => return Some(needs_refresh),
        }
    }
}

fn apply(pw: &mut PipeWireSession, st: &mut WorkerState, reports: &Sender<Input>, ops: &[Op]) {
    let ctx = &mut pw.pulse.context;
    if ctx.get_state() != State::Ready {
        for op in ops {
            match op {
                Op::Restore(s) => {
                    st.soft_mutes.release(StreamTarget { id: s.id, generation: s.generation })
                }
                Op::RecheckAudio => pw.stream_meters.recheck(),
                _ => {}
            }
        }
        return;
    }
    for op in ops {
        if let Op::Default(name) = op {
            let _ = ctx.set_default_sink(name, |_| {});
        }
    }
    let mut intro = ctx.introspect();
    for op in ops {
        match op {
            Op::StartOutput { id, name } => {
                st.output_start.launch(*id, name.clone(), reports.clone())
            }
            Op::Default(_) => {}
            Op::Mute(s) => {
                if s.generation != 0
                    && st.cached.get(&s.id).is_some_and(|c| c.generation == s.generation)
                {
                    if let Some(obj) = st.cached.get(&s.id).and_then(|c| c.object_id) {
                        st.soft_mutes.hold(*s, obj, |id, m| st.pw_cli.set_soft_mute(id, m));
                    }
                }
            }
            Op::Move { sink, stream } => {
                if st.cached.get(&stream.id).is_some_and(|c| c.generation == stream.generation) {
                    let _ = intro.move_sink_input_by_name(stream.id, sink, None);
                }
            }
            Op::Suspend(name) => {
                let _ = intro.suspend_sink_by_name(name, true, None);
                let _ = intro.suspend_sink_by_name(name, false, None);
            }
            Op::DefaultSource(name) => {
                let shown = name.clone();
                let _ = ctx.set_default_source(name, move |ok| {
                    if !ok {
                        eprintln!("fleetpodsd: default source {shown} was not selected");
                    }
                });
            }
            Op::Profile { id, card, name } => {
                let (id, reports, card_name) = (*id, reports.clone(), card.clone());
                pw.profile_op = Some(intro.set_card_profile_by_name(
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
            Op::Restore(s) => {
                st.soft_mutes.release(StreamTarget { id: s.id, generation: s.generation });
                st.soft_mutes.clean_up(&st.cached, st.soft_mutes.now(), |id, m| {
                    st.pw_cli.set_soft_mute(id, m)
                });
            }
            Op::RecheckAudio => pw.stream_meters.recheck(),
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
    let id = object_id.to_string();
    eprintln!("fleetpodsd: media command source=fleetpods node={object_id} soft_mute={muted} sent");
    match run_pw_cli(&["set-param", &id, "Props", value], 500, 5) {
        Some(ok) => {
            eprintln!("fleetpodsd: media command node={object_id} soft_mute={muted} success={ok}");
            ok
        }
        None => {
            eprintln!("fleetpodsd: media command node={object_id} soft_mute={muted} spawn_failed");
            false
        }
    }
}

struct PwCli {
    child: Child,
    stdin: Option<ChildStdin>,
}

impl Drop for PwCli {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Default)]
struct PwCliWriter(Option<PwCli>);

impl PwCliWriter {
    fn spawn() -> Option<PwCli> {
        let mut child = Command::new("pw-cli")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdin = child.stdin.take()?;
        Some(PwCli { child, stdin: Some(stdin) })
    }

    fn open() -> Self {
        Self(Self::spawn())
    }

    fn reset(&mut self) {
        self.0 = None;
        self.0 = Self::spawn();
    }

    fn set_soft_mute(&mut self, object_id: u32, muted: bool) -> bool {
        use std::io::Write;
        let line = format!("set-param {object_id} Props {{ softMute: {muted} }}\n");
        let sent = self.0.as_mut().is_some_and(|cli| {
            matches!(cli.child.try_wait(), Ok(None))
                && cli
                    .stdin
                    .as_mut()
                    .is_some_and(|s| s.write_all(line.as_bytes()).and_then(|()| s.flush()).is_ok())
        });
        if !sent {
            self.reset();
        }
        soft_mute_once(object_id, muted)
    }
}

#[derive(Default)]
struct OutputStartWorker(Vec<JoinHandle<()>>);

impl OutputStartWorker {
    fn launch(&mut self, id: u64, name: String, reports: Sender<Input>) {
        self.0.retain(|t| !t.is_finished());
        let failed = reports.clone();
        match std::thread::Builder::new().name("fleetpods-output-start".into()).spawn(move || {
            let ok = match run_pw_cli(&["send-command", &name, "Start", "{}"], 1_000, 10) {
                Some(ok) => {
                    eprintln!("fleetpodsd: PipeWire output Start completed (ok={ok})");
                    ok
                }
                None => {
                    eprintln!("fleetpodsd: could not start PipeWire output command for {name}");
                    false
                }
            };
            let _ = reports.send(Input::OutputStarted { id, ok });
        }) {
            Ok(t) => self.0.push(t),
            Err(_) => {
                eprintln!("fleetpodsd: could not launch PipeWire output worker");
                let _ = failed.send(Input::OutputStarted { id, ok: false });
            }
        }
    }
}

impl Drop for OutputStartWorker {
    fn drop(&mut self) {
        for t in self.0.drain(..) {
            let _ = t.join();
        }
    }
}

struct Pulse {
    context: Context,
    sinks: SinkContext,
}

struct SinkContext {
    raw: *mut libpulse_sys::pa_context,
}

impl SinkContext {
    fn new(mainloop: &Mainloop) -> Option<Self> {
        let raw = unsafe {
            libpulse_sys::pa_context_new(mainloop.get_api().as_ref(), c"FleetPods sinks".as_ptr())
        };
        (!raw.is_null()).then_some(Self { raw })
    }

    fn connect(&mut self) -> bool {
        unsafe {
            libpulse_sys::pa_context_connect(
                self.raw,
                std::ptr::null(),
                libpulse_sys::PA_CONTEXT_NOFLAGS,
                std::ptr::null(),
            ) >= 0
        }
    }

    fn state(&self) -> libpulse_sys::pa_context_state_t {
        unsafe { libpulse_sys::pa_context_get_state(self.raw) }
    }
}

impl Drop for SinkContext {
    fn drop(&mut self) {
        unsafe {
            libpulse_sys::pa_context_disconnect(self.raw);
            libpulse_sys::pa_context_unref(self.raw);
        }
    }
}

impl SinkList {
    fn start(raw: *mut libpulse_sys::pa_context, picture: &Arc<Mutex<Picture>>) -> Option<Self> {
        let watch = Box::into_raw(Box::new(Arc::clone(picture)));
        let op = unsafe {
            libpulse_sys::pa_context_get_sink_info_list(raw, Some(on_sink), watch.cast())
        };
        if op.is_null() {
            drop(unsafe { Box::from_raw(watch) });
            if let Ok(mut p) = picture.lock() {
                p.sinks.complete();
            }
            return None;
        }
        Some(Self { op, userdata: watch })
    }
}

extern "C" fn on_sink(
    _: *mut libpulse_sys::pa_context,
    info: *const libpulse_sys::pa_sink_info,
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

fn read_sink(info: *const libpulse_sys::pa_sink_info) -> Option<RawSink> {
    if info.is_null() {
        return None;
    }
    const {
        assert!(std::mem::size_of::<libpulse_sys::pa_sink_state_t>() == std::mem::size_of::<i32>());
    }
    let state = SinkState::from_raw(unsafe {
        info.cast::<u8>()
            .add(std::mem::offset_of!(libpulse_sys::pa_sink_info, state))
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
    let level = SinkLevel {
        mute: unsafe { (*info).mute } != 0,
        volume_percent: volume.values[..usize::from(volume.channels).min(volume.values.len())]
            .iter()
            .map(|v| f64::from(*v) * 100.0 / f64::from(Volume::NORMAL.0))
            .collect(),
    };
    Some(RawSink {
        index: unsafe { (*info).index },
        name,
        address,
        profile: prop(props, c"api.bluez5.profile"),
        state,
        level,
    })
}

fn prop(list: *mut libpulse_sys::pa_proplist, key: &CStr) -> Option<String> {
    if list.is_null() {
        return None;
    }
    let v = unsafe { libpulse_sys::pa_proplist_gets(list, key.as_ptr()) };
    (!v.is_null()).then(|| unsafe { CStr::from_ptr(v) }.to_str().ok().map(str::to_string)).flatten()
}

fn raw_stream(info: &SinkInputInfo) -> RawStream {
    RawStream {
        id: info.index,
        object_id: info.proplist.get_str("object.id").and_then(|t| t.parse().ok()),
        generation: info
            .proplist
            .get_str("object.serial")
            .and_then(|t| t.parse().ok())
            .unwrap_or(0),
        sink_index: info.sink,
        role: info.proplist.get_str("media.role").unwrap_or_default(),
        node: info
            .proplist
            .get_str("application.name")
            .or_else(|| info.proplist.get_str("node.name"))
            .unwrap_or_default(),
        mute: info.mute,
        volume: VolumeLinear::from(info.volume.avg()).0,
        corked: info.corked,
        pinned: ["node.dont-reconnect", "node.dont-move"]
            .iter()
            .any(|k| info.proplist.get_str(k).is_some_and(|v| v == "true")),
    }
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
            assert_eq!(sink.level, SinkLevel { mute: true, volume_percent: vec![50.0, 100.0] });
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
}
