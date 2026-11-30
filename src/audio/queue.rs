use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use super::mic::{MAX_QUEUE_SAMPLES, PRIME_MS};

const _: () = assert!(MAX_QUEUE_SAMPLES.is_power_of_two());

struct QueueInner {
    slots: Box<[UnsafeCell<f32>]>,
    written: AtomicU32,
    read: AtomicU32,
    prefill: AtomicU32,
    primed: AtomicBool,
}

// Sound because QueueInner is private and accessed exclusively through the
// unique, non-Clone MicProducer (writer of `written` and unread slots) and
// MicConsumer (writer of `read`/`prefill`/`primed` and reader of written slots).
unsafe impl Send for QueueInner {}
unsafe impl Sync for QueueInner {}

impl QueueInner {
    fn new() -> Self {
        let mut slots = Vec::with_capacity(MAX_QUEUE_SAMPLES as usize);
        slots.resize_with(MAX_QUEUE_SAMPLES as usize, || UnsafeCell::new(0.0));
        Self {
            slots: slots.into_boxed_slice(),
            written: AtomicU32::new(0),
            read: AtomicU32::new(0),
            prefill: AtomicU32::new(0),
            primed: AtomicBool::new(false),
        }
    }
}

pub struct MicProducer {
    inner: Arc<QueueInner>,
    _not_sync: PhantomData<*const ()>,
}

// Moving the sole producer handle across threads is safe; sharing `&MicProducer` is not.
unsafe impl Send for MicProducer {}

pub struct MicConsumer {
    inner: Arc<QueueInner>,
    _not_sync: PhantomData<*const ()>,
}

// Moving the sole consumer handle across threads is safe; sharing `&MicConsumer` is not.
unsafe impl Send for MicConsumer {}

pub fn spsc() -> (MicProducer, MicConsumer) {
    let inner = Arc::new(QueueInner::new());
    (
        MicProducer { inner: Arc::clone(&inner), _not_sync: PhantomData },
        MicConsumer { inner, _not_sync: PhantomData },
    )
}

impl MicProducer {
    pub fn push(&mut self, samples: &[f32]) -> bool {
        let Ok(count) = u32::try_from(samples.len()) else {
            return false;
        };
        let end = self.inner.written.load(Ordering::Relaxed);
        let used = end.wrapping_sub(self.inner.read.load(Ordering::Acquire));
        if count > MAX_QUEUE_SAMPLES.saturating_sub(used) {
            return false;
        }
        let mask = MAX_QUEUE_SAMPLES - 1;
        for (index, sample) in samples.iter().enumerate() {
            let slot = end.wrapping_add(index as u32) & mask;
            unsafe { *self.inner.slots[slot as usize].get() = *sample };
        }
        self.inner.written.store(end.wrapping_add(count), Ordering::Release);
        true
    }
}

impl MicConsumer {
    pub fn prime(&mut self, rate: u32) {
        let samples = u64::from(rate) * u64::from(PRIME_MS) / 1_000;
        let prefill = u32::try_from(samples).unwrap_or(u32::MAX).min(MAX_QUEUE_SAMPLES / 2);
        self.inner.prefill.store(prefill, Ordering::Relaxed);
        self.inner.primed.store(false, Ordering::Relaxed);
    }

    pub fn discard(&mut self) {
        let end = self.inner.written.load(Ordering::Acquire);
        self.inner.read.store(end, Ordering::Release);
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
        for index in 0..copied {
            let slot = start.wrapping_add(index) & mask;
            out[index as usize] = unsafe { *self.inner.slots[slot as usize].get() };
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

impl MicPath {
    pub fn new() -> Self {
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

impl Default for MicPath {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reserve_holds_playback_and_an_underrun_rebuilds_it() {
        let (mut producer, mut consumer) = spsc();
        consumer.prime(64_000);
        assert_eq!(consumer.inner.prefill.load(Ordering::Relaxed), 12_800);
        assert!(producer.push(&vec![0.5; 100]));
        let mut out = [1.0; 16];
        assert_eq!(consumer.pop(&mut out), 0);
        assert_eq!(out, [0.0; 16]);
        assert!(producer.push(&vec![0.25; 12_800]));
        let mut heard = vec![0.0; 100];
        assert_eq!(consumer.pop(&mut heard), 100);
        assert!(heard.iter().all(|sample| *sample == 0.5));
        let mut rest = vec![1.0; 20_000];
        let copied = consumer.pop(&mut rest);
        assert!(copied < rest.len() as u32);
        assert!(rest[..copied as usize].iter().all(|sample| *sample == 0.25));
        assert!(rest[copied as usize..].iter().all(|sample| *sample == 0.0));
        let mut again = [1.0; 8];
        assert_eq!(consumer.pop(&mut again), 0);
        assert_eq!(again, [0.0; 8]);
        assert!(producer.push(&vec![0.75; 100]));
        assert_eq!(consumer.pop(&mut again), 0);
        assert_eq!(again, [0.0; 8]);
    }

    #[test]
    fn a_full_queue_refuses_the_block() {
        let (mut producer, mut consumer) = spsc();
        consumer.prime(8_000);
        assert!(producer.push(&vec![1.0; MAX_QUEUE_SAMPLES as usize]));
        assert!(!producer.push(&[1.0]));
        consumer.discard();
        assert!(producer.push(&[0.5]));
    }
}
