use crate::types::MonoMs;
use rand::RngCore;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SendError, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
static STOP: AtomicBool = AtomicBool::new(false);
pub fn stop_requested() -> bool {
    STOP.load(Ordering::Relaxed)
}
extern "C" fn on_signal(_: i32) {
    STOP.store(true, Ordering::Relaxed);
}
pub fn install_stop_signals() {
    let h = on_signal as *const () as libc::sighandler_t;
    unsafe {
        libc::signal(libc::SIGTERM, h);
        libc::signal(libc::SIGINT, h);
    }
}
pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    ret!(unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0, "localhost".into());
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).trim().into()
}
pub fn xdg_dir(var: &str, home_sub: &str) -> Option<PathBuf> {
    let env = |k| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    env(var).or_else(|| env("HOME").map(|h| h.join(home_sub)))
}
pub fn boot_us() -> i64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) } != 0 {
        panic!("cannot read Linux boot clock: {}", io::Error::last_os_error());
    }
    ts.tv_sec * 1_000_000 + ts.tv_nsec / 1_000
}
pub fn random_array<const N: usize>() -> Option<[u8; N]> {
    let mut buf = [0u8; N];
    random_bytes(&mut buf).ok().map(|()| buf)
}
pub fn random_bytes(buf: &mut [u8]) -> io::Result<()> {
    rand::rngs::OsRng.try_fill_bytes(buf).map_err(io::Error::other)
}
pub fn write_private_atomic(path: &Path, bytes: &[u8], ext: &str, sync: bool) -> io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
        let perms = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        if sync {
            perms?;
        }
    }
    let tmp = path.with_extension(ext);
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    let res = (|| -> io::Result<()> {
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
        f.write_all(bytes)?;
        if sync {
            f.sync_all()?;
        }
        Ok(())
    })();
    drop(f);
    if let Err(err) = res.and_then(|()| fs::rename(&tmp, path)) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if sync {
        sync_parent_dir(path)?;
    }
    Ok(())
}
fn sync_parent_dir(path: &Path) -> io::Result<()> {
    let Some(d) = path.parent() else { return Ok(()) };
    fs::File::open(if d.as_os_str().is_empty() { Path::new(".") } else { d })?.sync_all()
}
pub fn poll_in_or_wake(fd: i32, wake: Option<i32>, timeout_ms: i32) -> io::Result<bool> {
    let mut fds = [
        libc::pollfd { fd, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: wake.unwrap_or(-1), events: libc::POLLIN, revents: 0 },
    ];
    if unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) } < 0 {
        let err = io::Error::last_os_error();
        return if err.kind() == io::ErrorKind::Interrupted { Ok(false) } else { Err(err) };
    }
    Ok(fds[0].revents != 0)
}
pub struct Wake(OwnedFd);
impl Wake {
    pub fn pair() -> io::Result<(Wake, Wake)> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        ret!(fd < 0, Err(io::Error::last_os_error()));
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok((Wake(owned.try_clone()?), Wake(owned)))
    }
    pub fn poke(&self) {
        unsafe { libc::write(self.raw(), 1u64.to_ne_bytes().as_ptr().cast(), 8) };
    }
    pub fn drain(&self) {
        let mut buf = [0u8; 8];
        while unsafe { libc::read(self.raw(), buf.as_mut_ptr().cast(), 8) } > 0 {}
    }
    pub fn raw(&self) -> RawFd {
        self.0.as_raw_fd()
    }
    pub fn wait(&self, timeout_ms: i32) {
        let _ = poll_in_or_wake(self.raw(), None, timeout_ms);
    }
}
pub fn remaining_ms(until: Instant, now: Instant) -> i32 {
    until.saturating_duration_since(now).as_millis().clamp(1, i32::MAX as u128) as i32
}
pub fn wait_retry<J>(
    jobs: &Receiver<Option<J>>,
    wake: &Wake,
    delay: Duration,
    mut on_job: impl FnMut(J),
) -> bool {
    let deadline = Instant::now() + delay;
    loop {
        loop {
            match jobs.try_recv() {
                Ok(Some(job)) => on_job(job),
                Ok(None) | Err(mpsc::TryRecvError::Disconnected) => return false,
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        let now = Instant::now();
        ret!(now >= deadline, true);
        wake.wait(remaining_ms(deadline, now));
        wake.drain();
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct MonoOrigin(Instant);
impl Default for MonoOrigin {
    fn default() -> Self {
        Self(Instant::now())
    }
}
impl MonoOrigin {
    pub(crate) fn ms(self) -> MonoMs {
        MonoMs(self.0.elapsed().as_millis() as u64)
    }
    pub(crate) fn monotonic(self, now: Instant) -> MonoMs {
        MonoMs(now.saturating_duration_since(self.0).as_millis() as u64)
    }
    pub(crate) fn instant(self, at: MonoMs) -> Instant {
        self.0 + Duration::from_millis(at.0)
    }
}
pub struct WakingSender<T> {
    tx: Sender<T>,
    wake: Option<Arc<Wake>>,
}
impl<T> Clone for WakingSender<T> {
    fn clone(&self) -> Self {
        Self { tx: self.tx.clone(), wake: self.wake.clone() }
    }
}
impl<T> From<Sender<T>> for WakingSender<T> {
    fn from(tx: Sender<T>) -> Self {
        Self { tx, wake: None }
    }
}
impl<T> WakingSender<T> {
    pub fn send(&self, value: T) -> Result<(), SendError<T>> {
        self.tx.send(value)?;
        if let Some(w) = &self.wake {
            w.poke();
        }
        Ok(())
    }
}
pub fn waking_channel<T>() -> (WakingSender<T>, Receiver<T>, Option<Wake>) {
    let (tx, rx) = mpsc::channel();
    let (w_tx, w_rx) = Wake::pair().map_or((None, None), |(r, w)| (Some(Arc::new(w)), Some(r)));
    (WakingSender { tx, wake: w_tx }, rx, w_rx)
}
pub struct Worker<J> {
    jobs: Sender<Option<J>>,
    wake: Wake,
    thread: Option<JoinHandle<()>>,
}
impl<J: Send + 'static> Worker<J> {
    pub fn spawn(
        name: &str,
        f: impl FnOnce(Receiver<Option<J>>, Wake) + Send + 'static,
    ) -> Option<Self> {
        let ((jobs, rx), (wake, tw)) = (mpsc::channel(), Wake::pair().ok()?);
        let t = std::thread::Builder::new().name(name.into()).spawn(move || f(rx, tw)).ok()?;
        Some(Self { jobs, wake, thread: Some(t) })
    }
    pub fn send(&self, job: J) {
        let _ = self.jobs.send(Some(job));
        self.wake.poke();
    }
}
impl<J> Worker<J> {
    pub fn signal_stop(&self) {
        let _ = self.jobs.send(None);
        self.wake.poke();
    }
    pub fn stop(&mut self) {
        self.signal_stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
impl<J> Drop for Worker<J> {
    fn drop(&mut self) {
        self.stop();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn write_private_atomic_syncs_and_sync_parent_dir_propagates_errors() {
        let dir =
            std::env::temp_dir().join(format!("fleetpods-os-sync-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("revocations.bin");
        write_private_atomic(&file, b"ok", "rev.tmp", true).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"ok");
        let unreadable = dir.join("unreadable");
        fs::create_dir_all(&unreadable).unwrap();
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o300)).unwrap();
        let err = sync_parent_dir(&unreadable.join("revocations.bin"));
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o700)).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            assert!(err.is_err());
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
