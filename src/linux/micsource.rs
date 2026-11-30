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
    // Accessed solely by the serialized PipeWire RT `on_process` (`fill`) callback
    // while `mic_source_run` is active, and returned after `pw_stream_destroy`.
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
        let name = CString::new(SOURCE_NAME).ok();
        let description = CString::new(description).or_else(|_| CString::new("AirPods")).ok();
        let address = CString::new(address.display()).ok();
        let (Some(name), Some(description), Some(address)) = (name, description, address) else {
            return Err(consumer);
        };
        let mut consumer_slot = Some(consumer);
        let spawned = std::thread::Builder::new().name("fleetpods-mic".into()).spawn({
            let consumer = consumer_slot.take().unwrap();
            move || {
                let hooks = Hooks {
                    fill: Some(fill),
                    streaming: Some(on_streaming),
                    muted: Some(on_muted),
                    format_ok: Some(on_format),
                };
                let ctx = Box::into_raw(Box::new(MicContext {
                    path,
                    consumer: UnsafeCell::new(consumer),
                }));
                unsafe {
                    mic_source_run(
                        name.as_ptr(),
                        description.as_ptr(),
                        address.as_ptr(),
                        rate,
                        ctx.cast::<c_void>(),
                        &hooks,
                        flag.as_ptr(),
                    );
                    Box::from_raw(ctx).consumer.into_inner()
                }
            }
        });
        match spawned {
            Ok(thread) => Ok(Self { stop, thread: Some(thread) }),
            Err(_) => {
                // `spawn` only fails before moving into a thread; if spawn itself fails
                // on a constrained OS, return a fresh detached error without leaking.
                let (_, fallback) = crate::audio::queue::spsc();
                Err(consumer_slot.unwrap_or(fallback))
            }
        }
    }

    pub fn stop(mut self) -> Option<MicConsumer> {
        self.halt()
    }

    fn halt(&mut self) -> Option<MicConsumer> {
        self.stop.store(1, Ordering::Release);
        self.thread.take().and_then(|thread| thread.join().ok())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.halt();
    }
}

extern "C" fn on_streaming(user: *mut c_void, on: i32) {
    if user.is_null() {
        return;
    }
    let ctx = unsafe { &*(user as *const MicContext) };
    ctx.path.streaming.store(on != 0, Ordering::Relaxed);
}

extern "C" fn on_muted(user: *mut c_void, on: i32) {
    if user.is_null() {
        return;
    }
    let ctx = unsafe { &*(user as *const MicContext) };
    ctx.path.muted.store(on != 0, Ordering::Relaxed);
}

extern "C" fn on_format(user: *mut c_void, ok: i32) {
    if user.is_null() {
        return;
    }
    let ctx = unsafe { &*(user as *const MicContext) };
    let was = ctx.path.format_ok.swap(ok != 0, Ordering::Relaxed);
    if ok != 0 && !was {
        ctx.path.discard.store(true, Ordering::Relaxed);
    }
}

extern "C" fn fill(user: *mut c_void, samples: *mut f32, count: i32) {
    if user.is_null() || samples.is_null() || count <= 0 {
        return;
    }
    let ctx = unsafe { &*(user as *const MicContext) };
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
