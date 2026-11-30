mod dbus;
mod ipc;
mod persistence;
mod seqpacket;
mod status_contract;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use fleetpods::linux::paths::{SOCKET_NAME, STATUS_DIR, STATUS_FILE};

static COUNTER: AtomicU64 = AtomicU64::new(1);

/// Isolated `0o700` runtime + state directory under `target/tmp` (never `/tmp`,
/// which `fleetpodsd` rightly refuses as unsafe). Cleaned up on drop.
pub struct Sandbox {
    root: PathBuf,
    pub runtime: PathBuf,
    pub state: PathBuf,
    pub config: PathBuf,
}

impl Sandbox {
    pub fn new(tag: &str) -> Self {
        let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = base.join(format!("e2e-{tag}-{}-{id}", std::process::id()));
        let runtime = root.join("run");
        let state = root.join("state");
        let config = root.join("config");
        for dir in [&root, &runtime, &state, &config] {
            fs::create_dir_all(dir).expect("create sandbox dir");
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                .expect("chmod 0700 sandbox dir");
        }
        Self { root, runtime, state, config }
    }

    pub fn socket_path(&self) -> PathBuf {
        self.runtime.join(SOCKET_NAME)
    }

    pub fn status_path(&self) -> PathBuf {
        self.state.join(STATUS_DIR).join(STATUS_FILE)
    }

    pub fn watermark_path(&self) -> PathBuf {
        self.state.join(STATUS_DIR).join("roster.watermark")
    }

    pub fn activity_path(&self) -> PathBuf {
        self.state.join(STATUS_DIR).join("activity.preference")
    }

    pub fn spawn_daemon(&self) -> DaemonChild {
        let child = Command::new(env!("CARGO_BIN_EXE_fleetpodsd"))
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("XDG_STATE_HOME", &self.state)
            .env("XDG_CONFIG_HOME", &self.config)
            .env("HOME", &self.root)
            // Keep isolated from host desktop services.
            .env("DBUS_SESSION_BUS_ADDRESS", "")
            .env("DBUS_SYSTEM_BUS_ADDRESS", "")
            .env("PULSE_SERVER", "/nonexistent")
            .env("PIPEWIRE_REMOTE", "nonexistent")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn fleetpodsd");

        let daemon = DaemonChild { child: Some(child) };
        wait_until(Duration::from_secs(3), || {
            self.socket_path().exists()
                && self.status_path().exists()
                && UnixStream::connect(self.socket_path()).is_ok()
        });
        daemon
    }

    pub fn run_cli(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_fleetpods"))
            .args(args)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("XDG_STATE_HOME", &self.state)
            .env("XDG_CONFIG_HOME", &self.config)
            .env("HOME", &self.root)
            .output()
            .expect("run fleetpods CLI")
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub struct DaemonChild {
    child: Option<Child>,
}

impl DaemonChild {
    pub fn pid(&self) -> u32 {
        self.child.as_ref().expect("daemon running").id()
    }

    pub fn stop_sigterm(mut self) -> std::process::ExitStatus {
        let mut child = self.child.take().expect("daemon running");
        unsafe {
            libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(status) = child.try_wait().expect("poll daemon exit") {
                return status;
            }
            assert!(Instant::now() < deadline, "fleetpodsd did not exit after SIGTERM");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for DaemonChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            unsafe {
                libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline {
                if child.try_wait().ok().flatten().is_some() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("condition not met within {timeout:?}");
}

pub fn mode_of(path: &Path) -> u32 {
    fs::metadata(path).expect("stat file").permissions().mode() & 0o777
}
