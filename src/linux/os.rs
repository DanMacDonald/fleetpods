use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rand::RngCore;

use crate::types::MonoMs;

static STOP: AtomicBool = AtomicBool::new(false);

pub fn stop_requested() -> bool {
    STOP.load(Ordering::Relaxed)
}

extern "C" fn on_signal(_sig: i32) {
    STOP.store(true, Ordering::Relaxed);
}

pub fn install_stop_signals() {
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }
}

pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return "localhost".into();
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).trim().into()
}

pub fn xdg_dir(var: &str, home_sub: &str) -> Option<PathBuf> {
    std::env::var_os(var).filter(|v| !v.is_empty()).map(PathBuf::from).or_else(|| {
        std::env::var_os("HOME").filter(|v| !v.is_empty()).map(|h| PathBuf::from(h).join(home_sub))
    })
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

pub fn write_private_atomic(
    path: &Path,
    bytes: &[u8],
    tmp_ext: &str,
    sync: bool,
) -> io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
        let perms = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        if sync {
            perms?;
        }
    }
    let tmp = path.with_extension(tmp_ext);
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    let write_res = (|| -> io::Result<()> {
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(bytes)?;
        if sync {
            file.sync_all()?;
        }
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    drop(file);
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if sync {
        sync_parent_dir(path)?;
    }
    Ok(())
}

fn sync_parent_dir(path: &Path) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
        fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

pub fn poll_in_or_wake(fd: i32, wake: Option<i32>, timeout_ms: i32) -> io::Result<bool> {
    let mut fds = [
        libc::pollfd { fd, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: wake.unwrap_or(-1), events: libc::POLLIN, revents: 0 },
    ];
    let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        return if err.kind() == io::ErrorKind::Interrupted { Ok(false) } else { Err(err) };
    }
    Ok(fds[0].revents != 0)
}

pub struct Wake(OwnedFd);

impl Wake {
    pub fn pair() -> io::Result<(Wake, Wake)> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok((Wake(owned.try_clone()?), Wake(owned)))
    }
    pub fn poke(&self) {
        let one = 1u64.to_ne_bytes();
        unsafe { libc::write(self.0.as_raw_fd(), one.as_ptr().cast(), one.len()) };
    }
    pub fn drain(&self) {
        let mut buf = [0u8; 8];
        while unsafe { libc::read(self.0.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
    }
    pub fn raw(&self) -> RawFd {
        self.0.as_raw_fd()
    }
    pub fn wait(&self, timeout_ms: i32) {
        let mut pfd = [libc::pollfd { fd: self.raw(), events: libc::POLLIN, revents: 0 }];
        unsafe { libc::poll(pfd.as_mut_ptr(), 1, timeout_ms) };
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

pub struct Worker<J> {
    jobs: Sender<Option<J>>,
    wake: Wake,
    thread: Option<JoinHandle<()>>,
}

impl<J: Send + 'static> Worker<J> {
    pub fn spawn(
        name: &str,
        run: impl FnOnce(Receiver<Option<J>>, Wake) + Send + 'static,
    ) -> Option<Self> {
        let (jobs, rx) = mpsc::channel();
        let (wake, thread_wake) = Wake::pair().ok()?;
        let thread = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || run(rx, thread_wake))
            .ok()?;
        Some(Self { jobs, wake, thread: Some(thread) })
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

        // Unreadable parent directory (0o300) cannot be opened for fsync; error must propagate.
        let unreadable = dir.join("unreadable");
        fs::create_dir_all(&unreadable).unwrap();
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o300)).unwrap();
        let err = sync_parent_dir(&unreadable.join("revocations.bin"));
        // Restore permissions before asserting so cleanup always succeeds (and skip only if root).
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o700)).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            assert!(err.is_err(), "parent directory open/sync error must propagate");
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
