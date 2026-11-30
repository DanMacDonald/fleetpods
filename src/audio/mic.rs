use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use crate::types::{Model, MonoMs};

pub const MAX_QUEUE_SAMPLES: u32 = 65_536;
const _: () = assert!(MAX_QUEUE_SAMPLES.is_power_of_two());
pub const PRIME_MS: u32 = 200;
pub const RESTART_BUDGET: u8 = 2;
pub const STALL_MS: u64 = 2_000;
pub const SOURCE_NAME: &str = "fleetpods.hires-microphone";
pub const MIC_GAIN: f32 = 2.5;

const AUDIO_PREFIX: [u8; 8] = [0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x01, 0x00];
const AUDIO_HEADER: usize = 22;
const FRAME_HEADER: usize = 5;

pub fn amplify(samples: &mut [f32]) {
    for s in samples {
        *s = (*s * MIC_GAIN).clamp(-1.0, 1.0);
    }
}

pub fn start_command() -> Vec<u8> {
    vec![
        0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x00, 0x00, 0x09, 0x00, 0x00, 0x01, 0x82, 0x00, 0x00,
        0x00, 0x04, 0x96, 0x00,
    ]
}

pub fn stop_command() -> Vec<u8> {
    vec![0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x00, 0x00, 0x02, 0x00, 0x03, 0x01]
}

pub fn audio_units(packet: &[u8]) -> Option<Result<Vec<&[u8]>, ()>> {
    if !packet.starts_with(&AUDIO_PREFIX) {
        return None;
    }
    if packet.len() <= AUDIO_HEADER {
        return Some(Err(()));
    }
    let (mut offset, mut units) = (AUDIO_HEADER, Vec::new());
    while offset < packet.len() {
        if packet.len() - offset < FRAME_HEADER {
            return Some(Err(()));
        }
        let len = packet[offset + 4] as usize;
        offset += FRAME_HEADER;
        if len == 0 || len > packet.len() - offset {
            return Some(Err(()));
        }
        units.push(&packet[offset..offset + len]);
        offset += len;
    }
    Some(Ok(units))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub model: Model,
    pub audio_specific_config: [u8; 4],
    pub coding_hz: u32,
    pub delivery_hz: u32,
    pub samples_per_frame: u32,
}

impl Format {
    pub fn prime_samples(self) -> u32 {
        self.delivery_hz / 1000 * PRIME_MS
    }
}

pub fn format_for_sku(sku: &str) -> Option<Format> {
    let model = match sku {
        "A3063" | "A3064" | "A3065" => Model::AirPodsPro3,
        "A2698" => Model::AirPodsPro2Lightning,
        "A3454" => Model::AirPodsMax2,
        _ => return None,
    };
    Some(Format {
        model,
        audio_specific_config: [0xf8, 0xe6, 0x30, 0x00],
        coding_hz: 48_000,
        delivery_hz: 64_000,
        samples_per_frame: 480,
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Down,
    Idle,
    Capturing,
    NeedsReopen,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Motion {
    None,
    Start,
    Stop,
}

#[derive(Default)]
pub struct Microphone {
    pub phase: Phase,
    restarts: u8,
    started_at: Option<MonoMs>,
    last_packet: Option<MonoMs>,
    pub frames: u32,
    pub malformed: u32,
    pub max_gap_ms: u64,
}

impl Microphone {
    pub fn capturing(&self) -> bool {
        self.phase == Phase::Capturing
    }

    pub fn phase_wire(&self) -> &'static str {
        match self.phase {
            Phase::Down => "down",
            Phase::Idle => "idle",
            Phase::Capturing => "capturing",
            Phase::NeedsReopen => "needs_reopen",
        }
    }

    pub fn set_control_ready(&mut self, ready: bool) {
        if ready {
            if self.phase == Phase::Down {
                self.phase = Phase::Idle;
                self.restarts = 0;
            }
        } else {
            self.phase = Phase::Down;
            self.restarts = 0;
            self.started_at = None;
            self.last_packet = None;
        }
    }

    pub fn note_live(&mut self, live: bool) -> Motion {
        if self.phase == Phase::Down {
            return Motion::None;
        }
        if !live {
            let stop = self.phase == Phase::Capturing;
            self.phase = Phase::Idle;
            self.restarts = 0;
            self.started_at = None;
            self.last_packet = None;
            return if stop { Motion::Stop } else { Motion::None };
        }
        if self.phase != Phase::Idle {
            return Motion::None;
        }
        self.phase = Phase::Capturing;
        Motion::Start
    }

    pub fn stalled(&mut self) -> Phase {
        if self.phase == Phase::Capturing {
            if self.restarts < RESTART_BUDGET {
                self.restarts += 1;
            } else {
                self.phase = Phase::NeedsReopen;
            }
        }
        self.phase
    }

    pub fn arm(&mut self, now: MonoMs) {
        self.started_at = Some(now);
        self.last_packet = None;
    }

    pub fn quiet_for(&self, now: MonoMs) -> Option<u64> {
        Some(now.saturating_since(self.last_packet.or(self.started_at)?))
    }

    pub fn note_frames(&mut self, frames: u32, now: MonoMs) {
        if let Some(prev) = self.last_packet {
            self.max_gap_ms = self.max_gap_ms.max(now.saturating_since(prev));
        }
        self.last_packet = Some(now);
        self.frames = self.frames.saturating_add(frames);
    }

    pub fn note_malformed(&mut self) {
        self.malformed = self.malformed.saturating_add(1);
    }
}

struct QueueInner {
    slots: Box<[UnsafeCell<f32>]>,
    written: AtomicU32,
    read: AtomicU32,
    prefill: AtomicU32,
    primed: AtomicBool,
}

// Sound: QueueInner is private and accessed only via unique, non-Clone MicProducer/MicConsumer.
unsafe impl Send for QueueInner {}
unsafe impl Sync for QueueInner {}

pub struct MicProducer {
    inner: Arc<QueueInner>,
    _not_sync: PhantomData<*const ()>,
}
unsafe impl Send for MicProducer {}

pub struct MicConsumer {
    inner: Arc<QueueInner>,
    _not_sync: PhantomData<*const ()>,
}
unsafe impl Send for MicConsumer {}

pub fn spsc() -> (MicProducer, MicConsumer) {
    let mut slots = Vec::with_capacity(MAX_QUEUE_SAMPLES as usize);
    slots.resize_with(MAX_QUEUE_SAMPLES as usize, || UnsafeCell::new(0.0));
    let inner = Arc::new(QueueInner {
        slots: slots.into_boxed_slice(),
        written: AtomicU32::new(0),
        read: AtomicU32::new(0),
        prefill: AtomicU32::new(0),
        primed: AtomicBool::new(false),
    });
    (
        MicProducer { inner: Arc::clone(&inner), _not_sync: PhantomData },
        MicConsumer { inner, _not_sync: PhantomData },
    )
}

impl MicProducer {
    pub fn push(&mut self, samples: &[f32]) -> bool {
        let Ok(count) = u32::try_from(samples.len()) else { return false };
        let end = self.inner.written.load(Ordering::Relaxed);
        let used = end.wrapping_sub(self.inner.read.load(Ordering::Acquire));
        if count > MAX_QUEUE_SAMPLES.saturating_sub(used) {
            return false;
        }
        let mask = MAX_QUEUE_SAMPLES - 1;
        for (i, sample) in samples.iter().enumerate() {
            unsafe {
                *self.inner.slots[(end.wrapping_add(i as u32) & mask) as usize].get() = *sample
            };
        }
        self.inner.written.store(end.wrapping_add(count), Ordering::Release);
        true
    }
}

impl MicConsumer {
    pub fn prime(&mut self, rate: u32) {
        let prefill = u32::try_from(u64::from(rate) * u64::from(PRIME_MS) / 1_000)
            .unwrap_or(u32::MAX)
            .min(MAX_QUEUE_SAMPLES / 2);
        self.inner.prefill.store(prefill, Ordering::Relaxed);
        self.inner.primed.store(false, Ordering::Relaxed);
    }

    pub fn discard(&mut self) {
        self.inner.read.store(self.inner.written.load(Ordering::Acquire), Ordering::Release);
        self.inner.primed.store(false, Ordering::Relaxed);
    }

    pub fn pop(&mut self, out: &mut [f32]) -> u32 {
        let count = u32::try_from(out.len()).unwrap_or(u32::MAX);
        let start = self.inner.read.load(Ordering::Relaxed);
        let available = self.inner.written.load(Ordering::Acquire).wrapping_sub(start);
        if !self.inner.primed.load(Ordering::Relaxed)
            && available < self.inner.prefill.load(Ordering::Relaxed)
        {
            out.fill(0.0);
            return 0;
        }
        self.inner.primed.store(true, Ordering::Relaxed);
        let copied = count.min(available);
        let mask = MAX_QUEUE_SAMPLES - 1;
        for i in 0..copied {
            out[i as usize] =
                unsafe { *self.inner.slots[(start.wrapping_add(i) & mask) as usize].get() };
        }
        out[copied as usize..].fill(0.0);
        self.inner.read.store(start.wrapping_add(copied), Ordering::Release);
        if copied < count {
            self.inner.primed.store(false, Ordering::Relaxed);
        }
        copied
    }
}

pub struct MicPath {
    pub delivering: AtomicBool,
    pub streaming: AtomicBool,
    pub muted: AtomicBool,
    pub format_ok: AtomicBool,
    pub discard: AtomicBool,
    pub missing: AtomicU64,
    pub dropped: AtomicU64,
    pub decode_errors: AtomicU64,
    pub rate: AtomicU32,
}

impl Default for MicPath {
    fn default() -> Self {
        Self {
            delivering: AtomicBool::new(false),
            streaming: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            format_ok: AtomicBool::new(false),
            discard: AtomicBool::new(true),
            missing: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            decode_errors: AtomicU64::new(0),
            rate: AtomicU32::new(0),
        }
    }
}

extern "C" {
    fn eld_open(config: *const u8, config_len: i32, rate: i32) -> *mut u8;
    fn eld_decode(
        handle: *mut u8,
        data: *const u8,
        len: i32,
        out: *mut f32,
        out_cap: i32,
        expect_samples: i32,
        expect_rate: i32,
    ) -> i32;
    fn eld_close(handle: *mut u8);
}

pub struct Decoder {
    handle: *mut u8,
    samples: i32,
    rate: i32,
}
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn open(format: &Format) -> Option<Self> {
        let handle =
            unsafe { eld_open(format.audio_specific_config.as_ptr(), 4, format.coding_hz as i32) };
        (!handle.is_null()).then_some(Self {
            handle,
            samples: format.samples_per_frame as i32,
            rate: format.coding_hz as i32,
        })
    }

    pub fn decode(&mut self, unit: &[u8]) -> Option<Vec<f32>> {
        if unit.is_empty() || unit.len() > i32::MAX as usize {
            return None;
        }
        let mut out = vec![0.0; self.samples as usize];
        let count = unsafe {
            eld_decode(
                self.handle,
                unit.as_ptr(),
                unit.len() as i32,
                out.as_mut_ptr(),
                self.samples,
                self.samples,
                self.rate,
            )
        };
        (count == self.samples).then_some(out)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { eld_close(self.handle) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_skus_packet_bounds_peak_clamp_and_eld_decoder() {
        for (sku, model) in [
            ("A3064", Model::AirPodsPro3),
            ("A2698", Model::AirPodsPro2Lightning),
            ("A3454", Model::AirPodsMax2),
        ] {
            let f = format_for_sku(sku).unwrap();
            assert_eq!(
                (
                    f.model,
                    f.coding_hz,
                    f.delivery_hz,
                    f.samples_per_frame,
                    f.prime_samples(),
                    f.audio_specific_config
                ),
                (model, 48_000, 64_000, 480, 12_800, [0xf8, 0xe6, 0x30, 0x00])
            );
        }
        for unsupported in ["A2084", "A2096", "A3184", ""] {
            assert!(format_for_sku(unsupported).is_none());
        }
        let mut pkt = vec![0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x01, 0x00];
        pkt.extend(std::iter::repeat_n(0, 14));
        pkt.extend_from_slice(&[
            0x01, 0x00, 0x00, 0x00, 2, 0xaa, 0xbb, 0x02, 0x00, 0x00, 0x00, 1, 0xcc,
        ]);
        assert_eq!(audio_units(&pkt).unwrap().unwrap().len(), 2);
        assert_eq!(audio_units(&pkt[..pkt.len() - 1]), Some(Err(())));
        assert_eq!(audio_units(&start_command()), None);
        assert_eq!(audio_units(&[0x04, 0x00]), None);
        let mut samples = [0.2, -0.2, 0.5, -0.8];
        amplify(&mut samples);
        assert!(
            (samples[0] - 0.5).abs() < 1e-5
                && (samples[1] + 0.5).abs() < 1e-5
                && (samples[2], samples[3]) == (1.0, -1.0)
        );
        let mut decoder = Decoder::open(&format_for_sku("A3064").unwrap()).expect("aac decoder");
        assert!(decoder.decode(&[]).is_none());
    }
}
