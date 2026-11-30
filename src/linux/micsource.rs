use std::cell::UnsafeCell;
use std::ffi::{c_void, CString};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

use crate::audio::mic::SOURCE_NAME;
use crate::audio::queue::{MicConsumer, MicPath};
use crate::types::Address;

#[repr(C)]
struct Hooks {
    fill: Option<extern "C" fn(*mut c_void, *mut f32, i32)>,
    streaming: Option<extern "C" fn(*mut c_void, i32)>,
    muted: Option<extern "C" fn(*mut c_void, i32)>,
    format_ok: Option<extern "C" fn(*mut c_void, i32)>,
}

extern "C" {
    fn mic_source_run(
        name: *const i8,
        description: *const i8,
        address: *const i8,
        rate: u32,
        user: *mut c_void,
        hooks: *const Hooks,
        stop: *mut i32,
    );
}

struct MicContext {
    path: Arc<MicPath>,
    consumer: UnsafeCell<MicConsumer>,
}

pub struct Running {
    stop: Arc<AtomicI32>,
    thread: Option<JoinHandle<MicConsumer>>,
}

impl Running {
    pub fn start(
        path: Arc<MicPath>,
        consumer: MicConsumer,
        address: Address,
        rate: u32,
        description: String,
    ) -> Result<Self, MicConsumer> {
        let stop = Arc::new(AtomicI32::new(0));
        let flag = Arc::clone(&stop);
        let (Some(name), Some(desc), Some(addr)) = (
            CString::new(SOURCE_NAME).ok(),
            CString::new(description).or_else(|_| CString::new("AirPods")).ok(),
            CString::new(address.display()).ok(),
        ) else {
            return Err(consumer);
        };
        let spawned = std::thread::Builder::new().name("fleetpods-mic".into()).spawn(move || {
            let hooks = Hooks {
                fill: Some(fill),
                streaming: Some(on_streaming),
                muted: Some(on_muted),
                format_ok: Some(on_format),
            };
            let ctx =
                Box::into_raw(Box::new(MicContext { path, consumer: UnsafeCell::new(consumer) }));
            unsafe {
                mic_source_run(
                    name.as_ptr(),
                    desc.as_ptr(),
                    addr.as_ptr(),
                    rate,
                    ctx.cast(),
                    &hooks,
                    flag.as_ptr(),
                );
                Box::from_raw(ctx).consumer.into_inner()
            }
        });
        match spawned {
            Ok(thread) => Ok(Self { stop, thread: Some(thread) }),
            Err(_) => Err(crate::audio::queue::spsc().1),
        }
    }

    pub fn stop(mut self) -> Option<MicConsumer> {
        self.halt()
    }

    fn halt(&mut self) -> Option<MicConsumer> {
        self.stop.store(1, Ordering::Release);
        self.thread.take().and_then(|t| t.join().ok())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.halt();
    }
}

extern "C" fn on_streaming(user: *mut c_void, on: i32) {
    if !user.is_null() {
        unsafe { &*user.cast::<MicContext>() }.path.streaming.store(on != 0, Ordering::Relaxed);
    }
}

extern "C" fn on_muted(user: *mut c_void, on: i32) {
    if !user.is_null() {
        unsafe { &*user.cast::<MicContext>() }.path.muted.store(on != 0, Ordering::Relaxed);
    }
}

extern "C" fn on_format(user: *mut c_void, ok: i32) {
    if user.is_null() {
        return;
    }
    let ctx = unsafe { &*user.cast::<MicContext>() };
    let was = ctx.path.format_ok.swap(ok != 0, Ordering::Relaxed);
    if ok != 0 && !was {
        ctx.path.discard.store(true, Ordering::Relaxed);
    }
}

extern "C" fn fill(user: *mut c_void, samples: *mut f32, count: i32) {
    if user.is_null() || samples.is_null() || count <= 0 {
        return;
    }
    let ctx = unsafe { &*user.cast::<MicContext>() };
    let consumer = unsafe { &mut *ctx.consumer.get() };
    let out = unsafe { std::slice::from_raw_parts_mut(samples, count as usize) };
    if ctx.path.discard.swap(false, Ordering::Relaxed) {
        consumer.discard();
        let rate = ctx.path.rate.load(Ordering::Relaxed);
        consumer.prime(if rate == 0 { 64_000 } else { rate });
    }
    let playing = ctx.path.delivering.load(Ordering::Relaxed)
        && ctx.path.streaming.load(Ordering::Relaxed)
        && ctx.path.format_ok.load(Ordering::Relaxed)
        && !ctx.path.muted.load(Ordering::Relaxed);
    if playing {
        let copied = consumer.pop(out);
        ctx.path
            .missing
            .fetch_add((count as u64).saturating_sub(u64::from(copied)), Ordering::Relaxed);
    } else {
        consumer.discard();
        out.fill(0.0);
    }
}
