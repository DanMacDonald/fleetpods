use std::collections::{BTreeMap, HashMap};
use std::ffi::CStr;
use std::os::raw::{c_ulong, c_void};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use libpulse_binding::callbacks::ListResult;
use libpulse_binding::context::introspect::{CardInfo, ServerInfo, SinkInputInfo};
use libpulse_binding::context::subscribe::InterestMaskSet;
use libpulse_binding::context::{Context, FlagSet as ContextFlagSet, State};
use libpulse_binding::mainloop::standard::Mainloop;
use libpulse_binding::operation::Operation;
use libpulse_binding::volume::{Volume, VolumeLinear};

use crate::audio::health::{Output, SinkState};
use crate::audio::play::{AudibleStream, StreamSnap};
use crate::audio::route::{Card, Graph, LiveStream, Sink, StreamTarget};
use crate::linux::wake::Wake;
use crate::retry::{Delay, Limit, Policy, Requests, Task};
use crate::step::Input;
use crate::types::{Address, Generation, MonoMs};

pub enum Op {
    StartOutput { id: u64, name: String },
    Mute(StreamTarget),
    Default(String),
    Move { sink: String, stream: StreamTarget },
    Restore(StreamSnap),
    Suspend(String),
    DefaultSource(String),
    Profile { id: crate::pods::lifecycle::RequestId, card: String, name: String },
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
        if ops.is_empty() {
            return;
        }
        let _ = self.jobs.send(Job::Ops(ops));
        self.wake.poke();
    }

    pub fn stop(&mut self) {
        let _ = self.jobs.send(Job::Stop);
        self.wake.poke();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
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
    origin: std::time::Instant,
}

impl Default for TemporaryMutes {
    fn default() -> Self {
        Self {
            held: BTreeMap::new(),
            requests: Requests::default(),
            origin: std::time::Instant::now(),
        }
    }
}

#[cfg(feature = "formal")]
pub mod formal_mutes {
    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    pub struct MutesMachine {
        inner: TemporaryMutes,
    }

    impl MutesMachine {
        pub fn new() -> Self {
            Self { inner: TemporaryMutes::default() }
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
            let map: HashMap<u32, StreamIdentity> = live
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
            let map: HashMap<u32, StreamIdentity> = live
                .iter()
                .map(|&(id, generation, object_id)| (id, StreamIdentity { generation, object_id }))
                .collect();
            self.inner.clean_up(&map, now, set);
        }

        pub fn is_confirmed(&self, generation: u64) -> bool {
            self.inner.held.get(&generation).is_some_and(|held| held.confirmed)
        }

        pub fn held_count(&self) -> usize {
            self.inner.held.len()
        }

        pub fn is_empty(&self) -> bool {
            self.inner.held.is_empty()
        }
    }

    impl Default for MutesMachine {
        fn default() -> Self {
            Self::new()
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
                    request_timeout_ms: None, // The command itself has a bounded timeout.
                    confirmation_timeout_ms: None,
                })
            });
        }
    }

    fn release_all(&mut self) {
        let targets: Vec<_> =
            self.held.keys().map(|&generation| StreamTarget { id: 0, generation }).collect();
        for target in targets {
            self.release(target);
        }
    }

    fn confirmed(&self, stream: &LiveStream) -> bool {
        self.held.get(&stream.generation).is_some_and(|held| held.confirmed)
    }

    fn observe(&mut self, cached: &HashMap<u32, StreamIdentity>) {
        self.held.retain(|&generation, held| {
            cached.values().any(|stream| {
                stream.generation == generation && stream.object_id == Some(held.object_id)
            })
        });
    }

    fn clean_up(
        &mut self,
        cached: &HashMap<u32, StreamIdentity>,
        now: MonoMs,
        mut set: impl FnMut(u32, bool) -> bool,
    ) {
        self.held.retain(|&generation, held| {
            let Some(release) = &mut held.release else { return true };
            if !cached.values().any(|stream| {
                stream.generation == generation && stream.object_id == Some(held.object_id)
            }) {
                return true;
            }
            let Some(id) = release.launch(&mut self.requests, Generation(generation), now) else {
                return true;
            };
            let ok = set(held.object_id, false);
            release.reply(id, ok, now);
            !ok
        });
    }
}

/// Peak-level monitor for uncorked PipeWire playback streams.
///
/// Apps without MPRIS (such as Ladybird, games, or calls) can keep uncorked
/// streams open outputting silence, and short sound effects briefly uncork.
/// A 25 Hz `PA_STREAM_PEAK_DETECT` monitor per eligible stream requires
/// sustained non-zero audio before reporting playback, and holds through brief
/// silent pauses between speech or tracks.
const PEAK_SAMPLE_RATE_HZ: u32 = 25;
const PEAK_THRESHOLD: f32 = 0.001;
const AUDIO_SUSTAIN_MS: u64 = 750;
const AUDIO_RECHECK_MS: u64 = 120;
const AUDIO_RECHECK_WINDOW_MS: u64 = 500;
const AUDIO_GAP_MS: u64 = 160;
const AUDIO_SILENCE_HOLD_MS: u64 = 2_000;
const STARTUP_PROBE_MS: u64 = 1_500;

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
    fn new(startup_until: Option<MonoMs>, temporarily_muted: bool) -> Self {
        Self { startup_until, temporarily_muted, ..Self::default() }
    }

    fn observe_peak(&mut self, peak: f32, now: MonoMs) {
        if self.startup_until.is_some_and(|until| now > until) {
            self.startup_until = None;
        }
        if self.recheck_until.is_some_and(|until| now > until) {
            self.recheck_until = None;
        }
        if peak >= PEAK_THRESHOLD {
            let start = match (self.burst_since, self.last_sound) {
                (Some(start), Some(last)) if now.saturating_since(last) <= AUDIO_GAP_MS => start,
                _ => now,
            };
            self.burst_since = Some(start);
            self.last_sound = Some(now);
            if !self.audible {
                let rechecking = self.recheck_until.is_some_and(|until| now <= until);
                let needed = if rechecking { AUDIO_RECHECK_MS } else { AUDIO_SUSTAIN_MS };
                if now.saturating_since(start) >= needed {
                    self.audible = true;
                    self.initial =
                        rechecking || self.startup_until.is_some_and(|until| now <= until);
                    self.startup_until = None;
                    self.recheck_until = None;
                }
            }
        } else {
            self.tick(now);
        }
    }

    fn tick(&mut self, now: MonoMs) {
        if self.startup_until.is_some_and(|until| now > until) {
            self.startup_until = None;
        }
        if self.recheck_until.is_some_and(|until| now > until) {
            self.recheck_until = None;
        }
        if self.audible {
            if self.temporarily_muted {
                self.last_sound = Some(now);
            } else if self
                .last_sound
                .is_some_and(|last| now.saturating_since(last) >= AUDIO_SILENCE_HOLD_MS)
            {
                self.audible = false;
                self.initial = false;
                self.burst_since = None;
                self.last_sound = None;
            }
        } else if self.last_sound.is_some_and(|last| now.saturating_since(last) > AUDIO_GAP_MS) {
            self.burst_since = None;
            self.last_sound = None;
        }
    }

    fn begin_recheck(&mut self, now: MonoMs) {
        if self.audible {
            self.audible = false;
            self.initial = false;
            self.burst_since = None;
            self.last_sound = None;
            self.recheck_until = Some(now.saturating_add(AUDIO_RECHECK_WINDOW_MS));
        }
    }
}

struct PeakSink {
    max_peak: AtomicU32,
    saw_sample: AtomicBool,
}

impl PeakSink {
    fn new() -> Self {
        Self { max_peak: AtomicU32::new(0), saw_sample: AtomicBool::new(false) }
    }

    fn record(&self, peak: f32) {
        let mut current = self.max_peak.load(Ordering::Relaxed);
        while peak > f32::from_bits(current) {
            match self.max_peak.compare_exchange_weak(
                current,
                peak.to_bits(),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
        self.saw_sample.store(true, Ordering::Release);
    }

    fn take(&self) -> Option<f32> {
        if !self.saw_sample.swap(false, Ordering::AcqRel) {
            return None;
        }
        Some(f32::from_bits(self.max_peak.swap(0, Ordering::Relaxed)))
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
            let proplist = libpulse_sys::pa_proplist_new();
            if !proplist.is_null() {
                libpulse_sys::pa_proplist_sets(
                    proplist,
                    c"application.id".as_ptr(),
                    c"org.fleetpods.daemon".as_ptr(),
                );
                libpulse_sys::pa_proplist_sets(
                    proplist,
                    c"node.passive".as_ptr(),
                    c"true".as_ptr(),
                );
            }
            let raw = libpulse_sys::pa_stream_new_with_proplist(
                context,
                c"FleetPods Peak Monitor".as_ptr(),
                &spec,
                std::ptr::null(),
                proplist,
            );
            if !proplist.is_null() {
                libpulse_sys::pa_proplist_free(proplist);
            }
            if raw.is_null() {
                return None;
            }
            if libpulse_sys::pa_stream_set_monitor_stream(raw, sink_input_id) < 0 {
                libpulse_sys::pa_stream_unref(raw);
                return None;
            }
            let sink = Box::into_raw(Box::new(PeakSink::new()));
            libpulse_sys::pa_stream_set_read_callback(
                raw,
                Some(on_peak_read),
                sink.cast::<c_void>(),
            );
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

    fn take_peak(&self) -> Option<f32> {
        unsafe { (&*self.sink).take() }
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

extern "C" fn on_peak_read(
    stream: *mut libpulse_sys::pa_stream,
    _nbytes: usize,
    userdata: *mut c_void,
) {
    if stream.is_null() || userdata.is_null() {
        return;
    }
    let mut data: *const c_void = std::ptr::null();
    let mut len: usize = 0;
    if unsafe { libpulse_sys::pa_stream_peek(stream, &mut data, &mut len) } < 0 {
        return;
    }
    if !data.is_null() && len >= std::mem::size_of::<f32>() {
        let count = len / std::mem::size_of::<f32>();
        let mut max_abs: f32 = 0.0;
        let bytes = data.cast::<u8>();
        for i in 0..count {
            let sample =
                unsafe { bytes.add(i * std::mem::size_of::<f32>()).cast::<f32>().read_unaligned() };
            if sample.is_finite() {
                max_abs = max_abs.max(sample.abs());
            }
        }
        let sink = unsafe { &*userdata.cast::<PeakSink>() };
        sink.record(max_abs);
    }
    if len > 0 {
        unsafe {
            libpulse_sys::pa_stream_drop(stream);
        }
    }
}

fn monitorable_stream(stream: &LiveStream) -> bool {
    if stream.corked || stream.mute {
        return false;
    }
    if stream.pinned || stream.node.contains("omarchy_speaker_tuning") {
        return false;
    }
    let role = stream.role.to_ascii_lowercase();
    if role == "event" || role == "notification" {
        return false;
    }
    let node = stream.node.to_ascii_lowercase();
    !matches!(node.as_str(), "paplay" | "pw-play" | "canberra-gtk-play" | "libcanberra")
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
    origin: std::time::Instant,
}

impl Default for StreamMeters {
    fn default() -> Self {
        Self {
            primed: false,
            meters: HashMap::new(),
            published: Vec::new(),
            origin: std::time::Instant::now(),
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
        self.reconcile_at(graph, now, |target| PeakStream::open(context, target.id).map(Some));
    }

    fn reconcile_at(
        &mut self,
        graph: &Graph,
        now: MonoMs,
        mut open: impl FnMut(StreamTarget) -> Option<Option<PeakStream>>,
    ) {
        let initial_graph = !self.primed;
        self.primed = true;
        let startup_until = initial_graph.then(|| now.saturating_add(STARTUP_PROBE_MS));
        let mut live: HashMap<StreamTarget, (&str, bool)> = HashMap::new();
        for stream in &graph.streams {
            if monitorable_stream(stream) {
                live.insert(
                    StreamTarget { id: stream.id, generation: stream.generation },
                    (&stream.node, stream.temporarily_muted),
                );
            }
        }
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
        for (target, (node, temporarily_muted)) in live {
            if let Some(entry) = self.meters.get_mut(&target) {
                entry.state.temporarily_muted = temporarily_muted;
            } else if let Some(stream) = open(target) {
                self.meters.insert(
                    target,
                    MeterEntry {
                        node: node.to_string(),
                        state: MeterState::new(startup_until, temporarily_muted),
                        stream,
                    },
                );
            }
        }
    }

    fn recheck(&mut self) {
        let now = self.now();
        self.recheck_at(now);
    }

    fn recheck_at(&mut self, now: MonoMs) {
        for entry in self.meters.values_mut() {
            entry.state.begin_recheck(now);
        }
        self.published.clear();
    }

    fn poll(&mut self) -> Option<Vec<AudibleStream>> {
        let now = self.now();
        self.poll_at(now)
    }

    fn poll_at(&mut self, now: MonoMs) -> Option<Vec<AudibleStream>> {
        for (target, entry) in &mut self.meters {
            let was = entry.state.audible;
            if let Some(peak) = entry.stream.as_ref().and_then(PeakStream::take_peak) {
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
        self.collect_change()
    }

    fn collect_change(&mut self) -> Option<Vec<AudibleStream>> {
        let mut current: Vec<AudibleStream> = self
            .meters
            .iter()
            .filter(|(_, entry)| entry.state.audible)
            .map(|(target, entry)| AudibleStream { target: *target, initial: entry.state.initial })
            .collect();
        current.sort_by_key(|stream| stream.target);
        if current == self.published {
            return None;
        }
        self.published.clone_from(&current);
        Some(current)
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
    // Pulse's slider scale, per channel (100% = PA_VOLUME_NORM), not linear gain.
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
            let previous = self.levels.get(name);
            if previous != Some(level) {
                eprintln!("fleetpodsd: media output source=pulse sink={name:?} previous={previous:?} observed={level:?}");
            }
        }
        for name in self.levels.keys().filter(|name| !sample.levels.contains_key(*name)) {
            eprintln!("fleetpodsd: media output source=pulse sink={name:?} removed");
        }
        self.levels.clone_from(&sample.levels);
        let mut streams = HashMap::new();
        for stream in &sample.graph.streams {
            let key = (stream.id, stream.generation);
            let previous = self.streams.get(&key);
            if previous != Some(stream) {
                eprintln!("fleetpodsd: media stream source=pulse previous={previous:?} observed={stream:?}");
            }
            streams.insert(key, stream.clone());
        }
        for (id, generation) in self.streams.keys().filter(|key| !streams.contains_key(*key)) {
            eprintln!(
                "fleetpodsd: media stream source=pulse id={id} generation={generation} removed"
            );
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

struct RawCard {
    name: String,
    address: Option<Address>,
    profiles: Vec<String>,
    active: Option<String>,
}

enum Fetch<T> {
    Pending(T),
    Done(T),
    Failed,
}

impl<T> Fetch<T> {
    fn pending(value: T) -> Self {
        Self::Pending(value)
    }

    fn finished(&self) -> bool {
        !matches!(self, Self::Pending(_))
    }

    fn as_done(&self) -> Option<&T> {
        match self {
            Self::Done(value) => Some(value),
            Self::Pending(_) | Self::Failed => None,
        }
    }

    fn complete(&mut self) {
        if let Self::Pending(value) = std::mem::replace(self, Self::Failed) {
            *self = Self::Done(value);
        }
    }

    fn fail(&mut self) {
        *self = Self::Failed;
    }

    fn mut_pending(&mut self) -> Option<&mut T> {
        match self {
            Self::Pending(value) => Some(value),
            Self::Done(_) | Self::Failed => None,
        }
    }
}

struct Picture {
    default_sink: Fetch<String>,
    sinks: Fetch<Vec<RawSink>>,
    streams: Fetch<Vec<RawStream>>,
    cards: Fetch<Vec<RawCard>>,
}

impl Picture {
    fn fresh() -> Self {
        Self {
            default_sink: Fetch::pending(String::new()),
            sinks: Fetch::pending(Vec::new()),
            streams: Fetch::pending(Vec::new()),
            cards: Fetch::pending(Vec::new()),
        }
    }

    fn ready(&self) -> bool {
        self.sinks.finished()
            && self.streams.finished()
            && self.default_sink.finished()
            && self.cards.finished()
    }
}

type StreamQuery = Operation<dyn FnMut(ListResult<&SinkInputInfo>)>;
type ServerQuery = Operation<dyn FnMut(&ServerInfo)>;
type CardQuery = Operation<dyn FnMut(ListResult<&CardInfo>)>;
type ProfileOp = Operation<dyn FnMut(bool)>;

struct Query {
    picture: Arc<Mutex<Picture>>,
    _sinks: Option<SinkList>,
    _streams: StreamQuery,
    _server: ServerQuery,
    _cards: CardQuery,
}

struct SinkList {
    op: *mut libpulse_sys::pa_operation,
    userdata: *mut SinkWatch,
}

struct SinkWatch {
    picture: Arc<Mutex<Picture>>,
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
        let picture = Arc::new(Mutex::new(Picture::fresh()));
        let sinks = Arc::clone(&picture);
        let streams = Arc::clone(&picture);
        let server = Arc::clone(&picture);
        let cards = Arc::clone(&picture);
        let sink_op = SinkList::start(raw, &sinks);
        let stream_op = context.introspect().get_sink_input_info_list(move |item| {
            let Ok(mut picture) = streams.lock() else {
                return;
            };
            match item {
                ListResult::Item(info) => {
                    if let Some(list) = picture.streams.mut_pending() {
                        list.push(raw_stream(info));
                    }
                }
                ListResult::End => picture.streams.complete(),
                ListResult::Error => picture.streams.fail(),
            }
        });
        let card_op = context.introspect().get_card_info_list(move |item| {
            let Ok(mut picture) = cards.lock() else {
                return;
            };
            match item {
                ListResult::Item(info) => {
                    if let Some(name) = info.name.as_deref() {
                        if let Some(list) = picture.cards.mut_pending() {
                            list.push(RawCard {
                                name: name.to_string(),
                                address: info
                                    .proplist
                                    .get_str("api.bluez5.address")
                                    .as_deref()
                                    .and_then(Address::parse),
                                profiles: info
                                    .profiles
                                    .iter()
                                    .filter(|profile| profile.available)
                                    .filter_map(|profile| {
                                        profile.name.as_deref().map(str::to_string)
                                    })
                                    .collect(),
                                active: info.active_profile.as_ref().and_then(|profile| {
                                    profile.name.as_deref().map(str::to_string)
                                }),
                            });
                        }
                    }
                }
                ListResult::End | ListResult::Error => picture.cards.complete(),
            }
        });
        let server_op = context.introspect().get_server_info(move |info| {
            if let Ok(mut picture) = server.lock() {
                if let Some(name) = info.default_sink_name.as_deref() {
                    if let Some(slot) = picture.default_sink.mut_pending() {
                        *slot = name.to_string();
                    }
                }
                picture.default_sink.complete();
            }
        });
        Self { picture, _sinks: sink_op, _streams: stream_op, _server: server_op, _cards: card_op }
    }

    fn ready(&self) -> bool {
        self.picture.lock().ok().is_some_and(|picture| picture.ready())
    }

    fn finish(self) -> Option<Sample> {
        let picture = self.picture.lock().ok()?;
        let raw_sinks = picture.sinks.as_done()?;
        let raw_streams = picture.streams.as_done()?;
        let default_sink = picture.default_sink.as_done()?.clone();
        let raw_cards = picture.cards.as_done()?;
        let names: HashMap<u32, String> =
            raw_sinks.iter().map(|sink| (sink.index, sink.name.clone())).collect();
        let mut cache = HashMap::new();
        let streams = raw_streams
            .iter()
            .filter_map(|stream| {
                cache.insert(
                    stream.id,
                    StreamIdentity { generation: stream.generation, object_id: stream.object_id },
                );
                let sink = names.get(&stream.sink_index)?.clone();
                Some(LiveStream {
                    id: stream.id,
                    generation: stream.generation,
                    sink,
                    role: stream.role.clone(),
                    node: stream.node.clone(),
                    mute: stream.mute,
                    temporarily_muted: false,
                    volume: stream.volume,
                    corked: stream.corked,
                    pinned: stream.pinned,
                })
            })
            .collect();
        let sinks = raw_sinks
            .iter()
            .map(|sink| Sink {
                name: sink.name.clone(),
                address: sink.address,
                profile: sink.profile.clone(),
            })
            .collect();
        let cards = raw_cards
            .iter()
            .map(|card| Card {
                name: card.name.clone(),
                address: card.address,
                profiles: card.profiles.clone(),
                active: card.active.clone(),
            })
            .collect();
        Some(Sample {
            graph: Graph { default_sink, sinks, streams, cards },
            outputs: raw_sinks
                .iter()
                .map(|sink| Output {
                    name: sink.name.clone(),
                    index: sink.index,
                    address: sink.address,
                    profile: sink.profile.clone(),
                    state: sink.state,
                    muted: sink.level.mute,
                    volume_percent: sink.level.volume_percent.iter().copied().fold(0.0, f64::max),
                })
                .collect(),
            cache,
            levels: raw_sinks.iter().map(|sink| (sink.name.clone(), sink.level.clone())).collect(),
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

/// Field order enforces PulseAudio drop order: operations and monitor streams
/// are cancelled and disconnected before the contexts they borrow drop.
struct PipeWireSession {
    query: Option<Query>,
    profile_op: Option<ProfileOp>,
    stream_meters: StreamMeters,
    pulse: Pulse,
}

impl PipeWireSession {
    fn open(mainloop: &Mainloop, dirty: &Arc<AtomicBool>) -> Option<Self> {
        let mut pulse = open(mainloop)?;
        arm_subscribe(&mut pulse.context, dirty);
        Some(Self { query: None, profile_op: None, stream_meters: StreamMeters::default(), pulse })
    }
}

fn run(jobs: Receiver<Job>, reports: Sender<Input>, wake: Wake) {
    let Some(mut mainloop) = Mainloop::new() else {
        eprintln!("fleetpodsd: PipeWire mainloop could not start");
        return;
    };
    let wake_fd = wake.raw() as usize;
    mainloop.set_poll_func((poll_with_wake, wake_fd as *mut c_void));
    let dirty = Arc::new(AtomicBool::new(true));
    let Some(mut pw) = PipeWireSession::open(&mainloop, &dirty) else {
        eprintln!("fleetpodsd: PipeWire is not available");
        return;
    };
    let mut pw_cli = PwCliWriter::open();
    let mut output_start = OutputStartWorker::default();
    let mut subscribed = false;
    let mut server_up = true;
    let mut cached: HashMap<u32, StreamIdentity> = HashMap::new();
    let mut soft_mutes = TemporaryMutes::default();
    let mut last: Option<Graph> = None;
    let mut last_outputs: Vec<Output> = Vec::new();
    let mut refreshed = std::time::Instant::now();
    let mut media_trace = MediaTrace::default();

    loop {
        wake.drain();
        match drain(
            &jobs,
            &mut pw,
            &cached,
            &reports,
            &mut soft_mutes,
            &mut pw_cli,
            &mut output_start,
        ) {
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
                if server_up {
                    server_up = false;
                    let _ = reports.send(Input::AudioLost);
                }
                subscribed = false;
                soft_mutes.release_all();
                pw_cli.reset();
                cached.clear();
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
                    let mut waiting =
                        [libc::pollfd { fd: wake.raw(), events: libc::POLLIN, revents: 0 }];
                    unsafe { libc::poll(waiting.as_mut_ptr(), 1, 1_000) };
                    continue;
                }
            }
            _ => {}
        }
        if pw.query.as_ref().is_some_and(|query| query.ready()) {
            if let Some(mut sample) = pw.query.take().and_then(Query::finish) {
                media_trace.observe(&sample);
                if last_outputs != sample.outputs {
                    for output in &sample.outputs {
                        if output.address.is_some() && !last_outputs.contains(output) {
                            eprintln!(
                                "fleetpodsd: audio output state sink={:?} state={:?}",
                                output.name, output.state
                            );
                        }
                    }
                    last_outputs.clone_from(&sample.outputs);
                    let _ = reports.send(Input::Outputs(sample.outputs));
                }
                cached = sample.cache;
                soft_mutes.observe(&cached);
                soft_mutes.clean_up(&cached, soft_mutes.now(), |id, muted| {
                    pw_cli.set_soft_mute(id, muted)
                });
                for stream in &mut sample.graph.streams {
                    stream.temporarily_muted = soft_mutes.confirmed(stream);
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
        if refreshed.elapsed() >= std::time::Duration::from_secs(1) {
            refreshed = std::time::Instant::now();
            dirty.store(true, Ordering::Relaxed);
        }
        if pw.query.is_none()
            && pw.pulse.context.get_state() == State::Ready
            && pw.pulse.sinks.state() == libpulse_sys::pa_context_state_t::Ready
            && dirty.swap(false, Ordering::Relaxed)
        {
            pw.query = Some(Query::start(&pw.pulse.context, pw.pulse.sinks.raw));
        }
        if matches!(
            mainloop.iterate(true),
            libpulse_binding::mainloop::standard::IterateResult::Quit(_)
                | libpulse_binding::mainloop::standard::IterateResult::Err(_)
        ) {
            break;
        }
    }
    drop(output_start);
    drop(pw);
    soft_mutes.release_all();
    // Drop the fast pw-cli writer before bounded release cleanup so no
    // buffered mute can land after the final unmute commands.
    drop(pw_cli);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(7);
    while !soft_mutes.held.is_empty() && std::time::Instant::now() < until {
        soft_mutes.clean_up(&cached, soft_mutes.now(), soft_mute_once);
        if !soft_mutes.held.is_empty() {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    if !soft_mutes.held.is_empty() {
        eprintln!(
            "fleetpodsd: {} temporary stream mutes could not be released before shutdown",
            soft_mutes.held.len()
        );
    }
}

extern "C" fn poll_with_wake(
    ufds: *mut libc::pollfd,
    nfds: c_ulong,
    timeout: i32,
    data: *mut c_void,
) -> i32 {
    let wake = data as usize as i32;
    let count = nfds as usize;
    let mut fds = Vec::with_capacity(count + 1);
    if !ufds.is_null() && count > 0 {
        fds.extend_from_slice(unsafe { std::slice::from_raw_parts(ufds, count) });
    }
    fds.push(libc::pollfd { fd: wake, events: libc::POLLIN, revents: 0 });
    let timeout = if timeout < 0 { 1_000 } else { timeout.min(1_000) };
    let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
    if !ufds.is_null() && count > 0 {
        unsafe { std::ptr::copy_nonoverlapping(fds.as_ptr(), ufds, count) };
    }
    result
}

fn drain(
    jobs: &Receiver<Job>,
    pw: &mut PipeWireSession,
    cached: &HashMap<u32, StreamIdentity>,
    reports: &Sender<Input>,
    soft_mutes: &mut TemporaryMutes,
    pw_cli: &mut PwCliWriter,
    output_start: &mut OutputStartWorker,
) -> Option<bool> {
    let mut needs_refresh = false;
    loop {
        match jobs.try_recv() {
            Ok(Job::Stop) | Err(mpsc::TryRecvError::Disconnected) => return None,
            Ok(Job::Ops(ops)) => {
                needs_refresh |= ops.iter().any(|op| !matches!(op, Op::RecheckAudio));
                apply(
                    &mut pw.pulse.context,
                    cached,
                    reports,
                    &mut pw.profile_op,
                    soft_mutes,
                    &mut pw.stream_meters,
                    pw_cli,
                    output_start,
                    &ops,
                );
            }
            Err(mpsc::TryRecvError::Empty) => return Some(needs_refresh),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply(
    context: &mut Context,
    cached: &HashMap<u32, StreamIdentity>,
    reports: &Sender<Input>,
    profile_op: &mut Option<ProfileOp>,
    soft_mutes: &mut TemporaryMutes,
    stream_meters: &mut StreamMeters,
    pw_cli: &mut PwCliWriter,
    output_start: &mut OutputStartWorker,
    ops: &[Op],
) {
    if context.get_state() != State::Ready {
        for op in ops {
            match op {
                Op::Restore(snap) => {
                    soft_mutes.release(StreamTarget { id: snap.id, generation: snap.generation });
                }
                Op::RecheckAudio => stream_meters.recheck(),
                _ => {}
            }
        }
        return;
    }
    for op in ops {
        if let Op::Default(name) = op {
            let _ = context.set_default_sink(name, |_| {});
        }
    }
    let mut intro = context.introspect();
    for op in ops {
        match op {
            Op::StartOutput { id, name } => output_start.launch(*id, name.clone(), reports.clone()),
            Op::Default(_) => {}
            Op::Mute(stream) => {
                if stream.generation != 0 && generation_ok(cached, stream) {
                    if let Some(object_id) = cached.get(&stream.id).and_then(|s| s.object_id) {
                        soft_mutes
                            .hold(*stream, object_id, |id, muted| pw_cli.set_soft_mute(id, muted));
                    }
                }
            }
            Op::Move { sink, stream } => {
                if generation_ok(cached, stream) {
                    let _ = intro.move_sink_input_by_name(stream.id, sink, None);
                }
            }
            Op::Suspend(name) => {
                let _ = intro.suspend_sink_by_name(name, true, None);
                let _ = intro.suspend_sink_by_name(name, false, None);
            }
            Op::DefaultSource(name) => {
                let shown = name.clone();
                let _ = context.set_default_source(name, move |ok| {
                    if !ok {
                        eprintln!("fleetpodsd: default source {shown} was not selected");
                    }
                });
            }
            Op::Profile { id, card, name } => {
                let id = *id;
                let reports = reports.clone();
                let card_name = card.clone();
                *profile_op = Some(intro.set_card_profile_by_name(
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
                let reports = reports.clone();
                let card_name = card.clone();
                let restart = *restart;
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
            Op::Restore(snap) => {
                soft_mutes.release(StreamTarget { id: snap.id, generation: snap.generation });
                soft_mutes.clean_up(cached, soft_mutes.now(), |id, muted| {
                    pw_cli.set_soft_mute(id, muted)
                });
            }
            Op::RecheckAudio => {
                stream_meters.recheck();
            }
        }
    }
}

fn soft_mute_once(object_id: u32, muted: bool) -> bool {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let value = if muted { "{ softMute: true }" } else { "{ softMute: false }" };
    eprintln!("fleetpodsd: media command source=fleetpods node={object_id} soft_mute={muted} sent");
    let Ok(mut child) = Command::new("pw-cli")
        .args(["set-param", &object_id.to_string(), "Props", value])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        eprintln!("fleetpodsd: media command node={object_id} soft_mute={muted} spawn_failed");
        return false;
    };
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                eprintln!(
                    "fleetpodsd: media command node={object_id} soft_mute={muted} success={}",
                    status.success()
                );
                return status.success();
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                eprintln!("fleetpodsd: temporary stream mute failed for node {object_id}");
                return false;
            }
        }
    }
}

struct PwCli {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
}

impl Drop for PwCli {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Default)]
struct PwCliWriter {
    open: Option<PwCli>,
}

impl PwCliWriter {
    fn open() -> Self {
        Self { open: spawn_pw_cli() }
    }

    fn reset(&mut self) {
        self.open = None;
        self.open = spawn_pw_cli();
    }

    fn send(&mut self, line: &str) {
        use std::io::Write;
        if let Some(cli) = self.open.as_mut() {
            if matches!(cli.child.try_wait(), Ok(None)) {
                if let Some(stdin) = cli.stdin.as_mut() {
                    if stdin.write_all(line.as_bytes()).and_then(|()| stdin.flush()).is_ok() {
                        return;
                    }
                }
            }
        }
        self.reset();
    }

    fn set_soft_mute(&mut self, object_id: u32, muted: bool) -> bool {
        let line = format!("set-param {object_id} Props {{ softMute: {muted} }}\n");
        self.send(&line);
        soft_mute_once(object_id, muted)
    }
}

fn spawn_pw_cli() -> Option<PwCli> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("pw-cli")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdin = child.stdin.take()?;
    Some(PwCli { child, stdin: Some(stdin) })
}

fn generation_ok(cached: &HashMap<u32, StreamIdentity>, stream: &StreamTarget) -> bool {
    cached.get(&stream.id).is_some_and(|saved| saved.generation == stream.generation)
}

#[derive(Default)]
struct OutputStartWorker {
    threads: Vec<JoinHandle<()>>,
}

impl OutputStartWorker {
    fn launch(&mut self, id: u64, name: String, reports: Sender<Input>) {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};
        self.threads.retain(|thread| !thread.is_finished());
        let failed = reports.clone();
        let result =
            std::thread::Builder::new().name("fleetpods-output-start".into()).spawn(move || {
                let child = Command::new("pw-cli")
                    .args(["send-command", &name, "Start", "{}"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
                let Ok(mut child) = child else {
                    eprintln!("fleetpodsd: could not start PipeWire output command for {name}");
                    let _ = reports.send(Input::OutputStarted { id, ok: false });
                    return;
                };
                let deadline = Instant::now() + Duration::from_secs(1);
                loop {
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            eprintln!(
                                "fleetpodsd: PipeWire output Start completed (ok={})",
                                status.success()
                            );
                            let _ = reports.send(Input::OutputStarted { id, ok: status.success() });
                            return;
                        }
                        Ok(None) if Instant::now() < deadline => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        _ => {
                            let _ = child.kill();
                            let _ = child.wait();
                            eprintln!("fleetpodsd: PipeWire output Start failed or timed out");
                            let _ = reports.send(Input::OutputStarted { id, ok: false });
                            return;
                        }
                    }
                }
            });
        match result {
            Ok(thread) => self.threads.push(thread),
            Err(_) => {
                eprintln!("fleetpodsd: could not launch PipeWire output worker");
                let _ = failed.send(Input::OutputStarted { id, ok: false });
            }
        }
    }
}

impl Drop for OutputStartWorker {
    fn drop(&mut self) {
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

struct Pulse {
    context: Context,
    sinks: SinkContext,
}

// Sink inspection uses the C API to tolerate PipeWire's transient sink states.
// Own that connection directly; the Rust binding's private layout is not an API.
// Both contexts use the worker's mainloop and are dropped before that mainloop.
struct SinkContext {
    raw: *mut libpulse_sys::pa_context,
}

impl SinkContext {
    fn new(mainloop: &Mainloop) -> Option<Self> {
        let raw = unsafe {
            libpulse_sys::pa_context_new(mainloop.get_api().as_ref(), c"FleetPods sinks".as_ptr())
        };
        if raw.is_null() {
            return None;
        }
        Some(Self { raw })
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

fn open(mainloop: &Mainloop) -> Option<Pulse> {
    let mut context = Context::new(mainloop, "FleetPods")?;
    let mut sinks = SinkContext::new(mainloop)?;
    if !sinks.connect() {
        return None;
    }
    context.connect(None, ContextFlagSet::NOFLAGS, None).ok()?;
    Some(Pulse { context, sinks })
}

fn arm_subscribe(context: &mut Context, dirty: &Arc<AtomicBool>) {
    let flag = Arc::clone(dirty);
    context.set_subscribe_callback(Some(Box::new(move |_, _, _| {
        flag.store(true, Ordering::Relaxed);
    })));
}

impl SinkList {
    fn start(raw: *mut libpulse_sys::pa_context, picture: &Arc<Mutex<Picture>>) -> Option<Self> {
        let watch = Box::into_raw(Box::new(SinkWatch { picture: Arc::clone(picture) }));
        let op = unsafe {
            libpulse_sys::pa_context_get_sink_info_list(raw, Some(on_sink), watch.cast::<c_void>())
        };
        if op.is_null() {
            drop(unsafe { Box::from_raw(watch) });
            if let Ok(mut picture) = picture.lock() {
                picture.sinks.complete();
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
    let watch = unsafe { &*userdata.cast::<SinkWatch>() };
    if eol != 0 {
        if let Ok(mut picture) = watch.picture.lock() {
            picture.sinks.complete();
        }
        return;
    }
    if let Some(sink) = read_sink(info) {
        if let Ok(mut picture) = watch.picture.lock() {
            if let Some(list) = picture.sinks.mut_pending() {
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
    let name = unsafe { (*info).name };
    if name.is_null() {
        return None;
    }
    let name = unsafe { CStr::from_ptr(name) }.to_string_lossy().into_owned();
    let index = unsafe { (*info).index };
    let props = unsafe { (*info).proplist };
    let address = prop(props, c"api.bluez5.address")
        .or_else(|| prop(props, c"device.string"))
        .as_deref()
        .and_then(Address::parse);
    let profile = prop(props, c"api.bluez5.profile");
    let volume = unsafe { (*info).volume };
    let level = SinkLevel {
        mute: unsafe { (*info).mute } != 0,
        volume_percent: volume.values[..usize::from(volume.channels).min(volume.values.len())]
            .iter()
            .map(|value| f64::from(*value) * 100.0 / f64::from(Volume::NORMAL.0))
            .collect(),
    };
    Some(RawSink { index, name, address, profile, state, level })
}

fn prop(list: *mut libpulse_sys::pa_proplist, key: &CStr) -> Option<String> {
    if list.is_null() {
        return None;
    }
    let value = unsafe { libpulse_sys::pa_proplist_gets(list, key.as_ptr()) };
    if value.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(value) }.to_str().ok().map(str::to_string)
}

fn raw_stream(info: &SinkInputInfo) -> RawStream {
    let role = info.proplist.get_str("media.role").unwrap_or_default();
    let node = info
        .proplist
        .get_str("application.name")
        .or_else(|| info.proplist.get_str("node.name"))
        .unwrap_or_default();
    let generation =
        info.proplist.get_str("object.serial").and_then(|text| text.parse().ok()).unwrap_or(0);
    RawStream {
        id: info.index,
        object_id: info.proplist.get_str("object.id").and_then(|text| text.parse().ok()),
        generation,
        sink_index: info.sink,
        role,
        node,
        mute: info.mute,
        volume: VolumeLinear::from(info.volume.avg()).0,
        corked: info.corked,
        pinned: ["node.dont-reconnect", "node.dont-move"]
            .iter()
            .any(|key| info.proplist.get_str(key).is_some_and(|value| value == "true")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mute_target() -> StreamTarget {
        StreamTarget { id: 7, generation: 70 }
    }

    fn mute_inventory() -> HashMap<u32, StreamIdentity> {
        HashMap::from([(7, StreamIdentity { generation: 70, object_id: Some(17) })])
    }

    #[test]
    fn unconfirmed_mute_is_owned_and_a_one_shot_release_retries_until_success() {
        let mut mutes = TemporaryMutes::default();
        let cached = mute_inventory();
        let mut node_muted = false;
        mutes.hold(mute_target(), 17, |_, muted| {
            node_muted = muted; // The fast writer succeeded, but confirmation failed.
            false
        });
        assert!(node_muted);
        assert_eq!(mutes.held.len(), 1);
        assert!(!mutes.held[&70].confirmed);
        mutes.release(mute_target()); // The cancelled route never sends another request.
        let mut calls = 0;
        for now in [0, 100, 350, 1_350, 6_350, 11_350, 16_350] {
            mutes.clean_up(&cached, MonoMs(now), |node, muted| {
                assert_eq!(node, 17);
                assert!(!muted);
                calls += 1;
                false
            });
            assert_eq!(mutes.held.len(), 1, "cleanup failure cannot abandon our mute");
        }
        assert_eq!(calls, 7, "required cleanup does not exhaust after five failures");
        mutes.clean_up(&cached, MonoMs(16_351), |_, _| panic!("backoff must hold"));
        mutes.clean_up(&cached, MonoMs(21_350), |_, muted| {
            node_muted = muted;
            true
        });
        assert!(!node_muted);
        assert!(mutes.held.is_empty());
    }

    #[test]
    fn renewed_hold_cancels_release_without_repeated_release_resetting_backoff() {
        let mut mutes = TemporaryMutes::default();
        let cached = mute_inventory();
        mutes.hold(mute_target(), 17, |_, _| true);
        mutes.release(mute_target());
        mutes.clean_up(&cached, MonoMs(0), |_, _| false);
        mutes.release(mute_target());
        mutes.clean_up(&cached, MonoMs(99), |_, _| panic!("duplicate release reset backoff"));
        mutes.hold(mute_target(), 17, |_, muted| muted);
        mutes.clean_up(&cached, MonoMs(1_000), |_, _| panic!("new hold cancelled old cleanup"));
        mutes.release(mute_target());
        mutes.clean_up(&cached, MonoMs(1_000), |_, muted| !muted);
        assert!(mutes.held.is_empty());
    }

    #[test]
    fn cleanup_waits_for_inventory_and_never_unmutes_a_recycled_node() {
        for survives in [false, true] {
            let mut mutes = TemporaryMutes::default();
            mutes.hold(mute_target(), 17, |_, _| true);
            mutes.release_all();
            mutes.clean_up(&HashMap::new(), MonoMs(0), |_, _| panic!("no live inventory"));
            assert_eq!(mutes.held.len(), 1);
            let mut current = mute_inventory();
            if !survives {
                current.get_mut(&7).unwrap().generation = 71;
            }
            mutes.observe(&current);
            let mut releases = 0;
            mutes.clean_up(&current, MonoMs(1_000), |_, muted| {
                assert!(survives, "the replacement shares an ID, not mute ownership");
                assert!(!muted);
                releases += 1;
                true
            });
            assert_eq!(releases, usize::from(survives));
            assert!(mutes.held.is_empty());
        }
    }

    #[test]
    fn release_received_while_pulse_is_down_is_not_lost() {
        let mainloop = Mainloop::new().unwrap();
        let mut context = Context::new(&mainloop, "mute-test").unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut mutes = TemporaryMutes::default();
        let mut meters = StreamMeters::default();
        let mut pw_cli = PwCliWriter::default();
        let mut output_start = OutputStartWorker::default();
        mutes.hold(mute_target(), 17, |_, _| true);
        apply(
            &mut context,
            &HashMap::new(),
            &tx,
            &mut None,
            &mut mutes,
            &mut meters,
            &mut pw_cli,
            &mut output_start,
            &[Op::Restore(StreamSnap { id: 7, generation: 70, mute: false, volume: 1.0 })],
        );
        let current = mute_inventory();
        mutes.observe(&current);
        mutes.clean_up(&current, MonoMs(0), |_, muted| !muted);
        assert!(mutes.held.is_empty());
    }

    #[test]
    fn a_changed_pulse_index_keeps_the_same_native_mute_owner() {
        let mut mutes = TemporaryMutes::default();
        mutes.hold(mute_target(), 17, |_, _| true);
        let current = HashMap::from([(8, StreamIdentity { generation: 70, object_id: Some(17) })]);
        mutes.observe(&current);
        mutes.release(StreamTarget { id: 8, generation: 70 });
        mutes.clean_up(&current, MonoMs(0), |node, muted| {
            assert_eq!(node, 17);
            !muted
        });
        assert!(mutes.held.is_empty());
    }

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

    #[test]
    fn a_gain_above_unity_survives_the_pulse_volume_curve() {
        let volume = Volume::from(VolumeLinear(1.4));
        let back = VolumeLinear::from(volume).0;
        assert!((back - 1.4).abs() < 0.02);
    }

    fn live_stream(id: u32, generation: u64, node: &str) -> LiveStream {
        LiveStream {
            id,
            generation,
            sink: "pods".into(),
            role: String::new(),
            node: node.into(),
            mute: false,
            temporarily_muted: false,
            volume: 1.0,
            corked: false,
            pinned: false,
        }
    }

    fn graph_with(streams: Vec<LiveStream>) -> Graph {
        Graph { default_sink: "pods".into(), sinks: Vec::new(), streams, cards: Vec::new() }
    }

    #[test]
    fn peak_meter_filters_silence_and_short_beeps_and_holds_brief_pauses() {
        let mut meter = MeterState::new(None, false);
        // Silent uncorked stream never becomes audible.
        for t in (0..=2_000).step_by(40) {
            meter.observe_peak(0.0, MonoMs(t));
            assert!(!meter.audible);
        }
        // A 520 ms notification sound (e.g. Slack ping) is shorter than AUDIO_SUSTAIN_MS.
        for t in (2_100..=2_620).step_by(40) {
            meter.observe_peak(0.5, MonoMs(t));
            assert!(!meter.audible);
        }
        meter.observe_peak(0.0, MonoMs(2_800));
        assert!(!meter.audible);
        // Sustained audio becomes audible at AUDIO_SUSTAIN_MS.
        for t in (3_000..3_750).step_by(40) {
            meter.observe_peak(0.4, MonoMs(t));
            assert!(!meter.audible);
        }
        meter.observe_peak(0.4, MonoMs(3_750));
        assert!(meter.audible);
        assert!(!meter.initial);
        // A 1.5 s silent gap between sentences stays audible.
        meter.observe_peak(0.0, MonoMs(5_250));
        assert!(meter.audible);
        meter.observe_peak(0.3, MonoMs(5_350));
        assert!(meter.audible);
        // Continuous silence past AUDIO_SILENCE_HOLD_MS clears audibility.
        meter.observe_peak(0.0, MonoMs(7_349));
        assert!(meter.audible);
        meter.observe_peak(0.0, MonoMs(7_350));
        assert!(!meter.audible);
    }

    #[test]
    fn startup_probe_tags_already_playing_streams_as_initial_but_not_later_plays() {
        let mut playing_at_start = MeterState::new(Some(MonoMs(STARTUP_PROBE_MS)), false);
        for t in (0..=800).step_by(40) {
            playing_at_start.observe_peak(0.4, MonoMs(t));
        }
        assert!(playing_at_start.audible);
        assert!(playing_at_start.initial, "already-playing stream at startup must not claim");
        // After going silent and restarting, it becomes a fresh play.
        playing_at_start.observe_peak(0.0, MonoMs(2_800));
        assert!(!playing_at_start.audible);
        for t in (3_000..=3_800).step_by(40) {
            playing_at_start.observe_peak(0.4, MonoMs(t));
        }
        assert!(playing_at_start.audible);
        assert!(!playing_at_start.initial);

        // An uncorked silent tab present at startup that starts playing later is fresh.
        let mut silent_at_start = MeterState::new(Some(MonoMs(STARTUP_PROBE_MS)), false);
        silent_at_start.observe_peak(0.0, MonoMs(2_000));
        for t in (5_000..=5_800).step_by(40) {
            silent_at_start.observe_peak(0.4, MonoMs(t));
        }
        assert!(silent_at_start.audible);
        assert!(!silent_at_start.initial);
    }

    #[test]
    fn temporary_soft_mute_freezes_silence_expiration_and_cork_or_removal_drops_immediately() {
        let mut meters = StreamMeters::default();
        let target = StreamTarget { id: 33, generation: 33 };
        // Prime with an empty graph so the next stream is not a startup stream.
        meters.reconcile_at(&graph_with(Vec::new()), MonoMs(0), |_| Some(None));
        // A transient PeakStream::open failure skips insertion and retries on the next graph.
        meters
            .reconcile_at(&graph_with(vec![live_stream(33, 33, "Ladybird")]), MonoMs(50), |_| None);
        assert!(!meters.meters.contains_key(&target));
        meters.reconcile_at(
            &graph_with(vec![live_stream(33, 33, "Ladybird")]),
            MonoMs(100),
            |_| Some(None),
        );
        for t in (100..=860).step_by(40) {
            meters.meters.get_mut(&target).unwrap().state.observe_peak(0.5, MonoMs(t));
        }
        assert_eq!(
            meters.poll_at(MonoMs(860)),
            Some(vec![AudibleStream { target, initial: false }])
        );

        // FleetPods soft-mutes the stream during a takeover; silence must not drop it.
        let mut soft_muted = live_stream(33, 33, "Ladybird");
        soft_muted.temporarily_muted = true;
        meters.reconcile_at(&graph_with(vec![soft_muted]), MonoMs(900), |_| Some(None));
        meters.meters.get_mut(&target).unwrap().state.observe_peak(0.0, MonoMs(5_000));
        assert_eq!(meters.poll_at(MonoMs(5_000)), None, "softMute must hold audibility");
        assert!(meters.meters[&target].state.audible);

        // Corking drops the stream from audible immediately, without waiting for silence hold.
        let mut corked = live_stream(33, 33, "Ladybird");
        corked.corked = true;
        meters.reconcile_at(&graph_with(vec![corked]), MonoMs(5_100), |_| Some(None));
        assert_eq!(meters.poll_at(MonoMs(5_100)), Some(Vec::new()));
    }

    #[test]
    fn recheck_drops_silent_mpris_stream_and_quickly_reconfirms_active_non_mpris_stream() {
        let mut meters = StreamMeters::default();
        let brave = StreamTarget { id: 10, generation: 10 };
        let ladybird = StreamTarget { id: 20, generation: 20 };
        meters.reconcile_at(&graph_with(Vec::new()), MonoMs(0), |_| Some(None));
        meters.reconcile_at(
            &graph_with(vec![live_stream(10, 10, "Brave"), live_stream(20, 20, "Ladybird")]),
            MonoMs(100),
            |_| Some(None),
        );
        for t in (100..=860).step_by(40) {
            meters.meters.get_mut(&brave).unwrap().state.observe_peak(0.4, MonoMs(t));
            meters.meters.get_mut(&ladybird).unwrap().state.observe_peak(0.4, MonoMs(t));
        }
        assert_eq!(
            meters.poll_at(MonoMs(860)),
            Some(vec![
                AudibleStream { target: brave, initial: false },
                AudibleStream { target: ladybird, initial: false },
            ])
        );

        // Brave pauses via MPRIS: recheck clears cached silence holds.
        meters.recheck_at(MonoMs(1_000));
        // Brave now outputs 0.0; Ladybird keeps playing.
        for t in (1_040..=1_160).step_by(40) {
            meters.meters.get_mut(&brave).unwrap().state.observe_peak(0.0, MonoMs(t));
            meters.meters.get_mut(&ladybird).unwrap().state.observe_peak(0.4, MonoMs(t));
        }
        assert_eq!(
            meters.poll_at(MonoMs(1_160)),
            Some(vec![AudibleStream { target: ladybird, initial: true }]),
            "only the still-playing non-MPRIS stream re-confirms, tagged initial"
        );
        // Once the recheck window expires, later audio on Brave is treated as fresh.
        meters.meters.get_mut(&brave).unwrap().state.observe_peak(0.0, MonoMs(2_000));
        for t in (3_000..=3_800).step_by(40) {
            meters.meters.get_mut(&brave).unwrap().state.observe_peak(0.4, MonoMs(t));
        }
        assert!(meters.meters[&brave].state.audible);
        assert!(!meters.meters[&brave].state.initial);
    }

    #[test]
    fn monitorable_stream_excludes_notifications_muted_corked_pinned_and_speaker_tuning() {
        assert!(monitorable_stream(&live_stream(1, 1, "Ladybird")));
        assert!(!monitorable_stream(&live_stream(8, 8, "paplay")));
        assert!(!monitorable_stream(&live_stream(9, 9, "pw-play")));
        assert!(!monitorable_stream(&live_stream(10, 10, "canberra-gtk-play")));
        let mut event = live_stream(2, 2, "paplay");
        event.role = "event".into();
        assert!(!monitorable_stream(&event));
        let mut notif = live_stream(3, 3, "notify");
        notif.role = "Notification".into();
        assert!(!monitorable_stream(&notif));
        let mut muted = live_stream(4, 4, "Ladybird");
        muted.mute = true;
        assert!(!monitorable_stream(&muted));
        let mut corked = live_stream(5, 5, "Ladybird");
        corked.corked = true;
        assert!(!monitorable_stream(&corked));
        let mut pinned = live_stream(6, 6, "Ladybird");
        pinned.pinned = true;
        assert!(!monitorable_stream(&pinned));
        assert!(!monitorable_stream(&live_stream(7, 7, "omarchy_speaker_tuning_output")));
    }
}
