mod dbus;
mod ipc;
mod persistence;
mod seqpacket;
use fleetpods::linux::paths::{SOCKET_NAME, STATUS_DIR, STATUS_FILE};
use serde_json::Value;
use std::fs;
use std::os::unix::{fs::PermissionsExt, net::UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
static COUNTER: AtomicU64 = AtomicU64::new(1);
pub struct Sandbox {
    root: PathBuf,
    pub runtime: PathBuf,
    pub state: PathBuf,
    pub config: PathBuf,
}
impl Sandbox {
    pub fn new(tag: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("e2e-{tag}-{}-{id}", std::process::id()));
        let (runtime, state, config) = (root.join("run"), root.join("state"), root.join("config"));
        for dir in [&root, &runtime, &state, &config] {
            fs::create_dir_all(dir).expect("create sandbox dir");
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
        }
        Self { root, runtime, state, config }
    }
    pub fn socket_path(&self) -> PathBuf {
        self.runtime.join(SOCKET_NAME)
    }
    pub fn status_path(&self) -> PathBuf {
        self.state.join(STATUS_DIR).join(STATUS_FILE)
    }
    pub fn state_file(&self, name: &str) -> PathBuf {
        self.state.join(STATUS_DIR).join(name)
    }
    fn env(&self, cmd: &mut Command) {
        cmd.env("XDG_RUNTIME_DIR", &self.runtime)
            .env("XDG_STATE_HOME", &self.state)
            .env("XDG_CONFIG_HOME", &self.config)
            .env("HOME", &self.root);
    }
    pub fn daemon_cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_fleetpodsd"));
        self.env(&mut c);
        c.env("DBUS_SESSION_BUS_ADDRESS", "")
            .env("DBUS_SYSTEM_BUS_ADDRESS", "")
            .env("PULSE_SERVER", "/nonexistent")
            .env("PIPEWIRE_REMOTE", "nonexistent");
        c
    }
    pub fn spawn_daemon(&self) -> DaemonChild {
        let child =
            self.daemon_cmd().stdout(Stdio::null()).stderr(Stdio::piped()).spawn().expect("spawn");
        let daemon = DaemonChild { child: Some(child) };
        wait_until(Duration::from_secs(3), || {
            self.socket_path().exists()
                && self.status_path().exists()
                && UnixStream::connect(self.socket_path()).is_ok()
        });
        daemon
    }
    pub fn run_cli(&self, args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_fleetpods"));
        self.env(&mut c);
        c.args(args).output().expect("run fleetpods CLI")
    }
    pub fn wait_status(&self, mut pred: impl FnMut(&Value) -> bool) -> Value {
        poll_until(Duration::from_secs(2), || {
            fs::read_to_string(self.status_path())
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .filter(|v| pred(v))
        })
        .expect("status condition not met")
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
    pub fn stop_sigterm(mut self) -> ExitStatus {
        let mut child = self.child.take().expect("daemon running");
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
        poll_until(Duration::from_secs(3), || child.try_wait().ok().flatten())
            .expect("daemon did not exit")
    }
}
impl Drop for DaemonChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
            if poll_until(Duration::from_secs(1), || child.try_wait().ok().flatten()).is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}
pub fn poll_until<T>(timeout: Duration, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(v) = f() {
            return Some(v);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    None
}
pub fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) {
    poll_until(timeout, || pred().then_some(()))
        .unwrap_or_else(|| panic!("condition not met within {timeout:?}"));
}
pub fn mode_of(path: &Path) -> u32 {
    fs::metadata(path).expect("stat").permissions().mode() & 0o777
}
