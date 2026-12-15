use crate::audio::mic::{self, MicConsumer, MicPath, SOURCE_NAME};
use crate::types::Address;
use std::cell::UnsafeCell;
use std::ffi::{c_char, c_void, CString};
use std::sync::{
    atomic::{AtomicI32, Ordering},
    Arc,
};
use std::thread::JoinHandle;
#[repr(C)]
struct Hooks {
    fill: Option<extern "C" fn(*mut c_void, *mut f32, i32)>,
    streaming: Option<extern "C" fn(*mut c_void, i32)>,
    muted: Option<extern "C" fn(*mut c_void, i32)>,
    format_ok: Option<extern "C" fn(*mut c_void, i32)>,
}
extern "C" {
    fn mic_source_run(
        n: *const c_char,
        d: *const c_char,
        a: *const c_char,
        r: u32,
        u: *mut c_void,
        h: *const Hooks,
        s: *mut i32,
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
        c: MicConsumer,
        a: Address,
        rate: u32,
        d: String,
    ) -> Result<Self, MicConsumer> {
        let stop = Arc::new(AtomicI32::new(0));
        let flag = Arc::clone(&stop);
        let (Some(name), Some(desc), Some(addr)) = (
            CString::new(SOURCE_NAME).ok(),
            CString::new(d).or_else(|_| CString::new("AirPods")).ok(),
            CString::new(a.display()).ok(),
        ) else {
            return Err(c);
        };
        let spawned = std::thread::Builder::new().name("fleetpods-mic".into()).spawn(move || {
            let hooks = Hooks {
                fill: Some(fill),
                streaming: Some(on_streaming),
                muted: Some(on_muted),
                format_ok: Some(on_format),
            };
            let ctx = Box::into_raw(Box::new(MicContext { path, consumer: UnsafeCell::new(c) }));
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
        spawned.map(|t| Self { stop, thread: Some(t) }).map_err(|_| mic::spsc().1)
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
fn with_ctx(user: *mut c_void, f: impl FnOnce(&MicContext)) {
    if !user.is_null() {
        f(unsafe { &*user.cast::<MicContext>() });
    }
}
extern "C" fn on_streaming(u: *mut c_void, on: i32) {
    with_ctx(u, |c| c.path.streaming.store(on != 0, Ordering::Relaxed));
}
extern "C" fn on_muted(u: *mut c_void, on: i32) {
    with_ctx(u, |c| c.path.muted.store(on != 0, Ordering::Relaxed));
}
extern "C" fn on_format(u: *mut c_void, ok: i32) {
    with_ctx(u, |c| {
        if ok != 0 && !c.path.format_ok.swap(true, Ordering::Relaxed) {
            c.path.discard.store(true, Ordering::Relaxed);
        } else if ok == 0 {
            c.path.format_ok.store(false, Ordering::Relaxed);
        }
    });
}
extern "C" fn fill(user: *mut c_void, samples: *mut f32, count: i32) {
    ret!(samples.is_null() || count <= 0);
    with_ctx(user, |ctx| {
        let consumer = unsafe { &mut *ctx.consumer.get() };
        let out = unsafe { std::slice::from_raw_parts_mut(samples, count as usize) };
        let p = &ctx.path;
        if p.discard.swap(false, Ordering::Relaxed) {
            consumer.discard();
            let rate = p.rate.load(Ordering::Relaxed);
            consumer.prime(if rate == 0 { 64_000 } else { rate });
        }
        if p.delivering.load(Ordering::Relaxed)
            && p.streaming.load(Ordering::Relaxed)
            && p.format_ok.load(Ordering::Relaxed)
            && !p.muted.load(Ordering::Relaxed)
        {
            let n = consumer.pop(out);
            p.missing.fetch_add((count as u64).saturating_sub(u64::from(n)), Ordering::Relaxed);
        } else {
            consumer.discard();
            out.fill(0.0);
        }
    });
}
