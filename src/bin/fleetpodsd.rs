use fleetpods::linux::{
    os,
    paths::{self, SessionPaths},
    session::Session,
};
use fleetpods::panel::ipc::{self, Incoming};
use fleetpods::types::Clock;
use std::io::{self, Read, Write};
use std::os::{
    fd::AsRawFd,
    unix::fs::PermissionsExt,
    unix::net::{UnixListener, UnixStream},
};
use std::{
    env, fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("Usage: fleetpodsd\n\nServe the FleetPods status file and command socket.");
        return;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("fleetpodsd {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let die = |err: String| -> ! {
        eprintln!("fleetpodsd: {err}");
        std::process::exit(1);
    };
    let paths = session_paths().unwrap_or_else(|e| die(e));
    let listener = bind_socket(&paths.socket).unwrap_or_else(|e| die(e.to_string()));
    os::install_stop_signals();
    let boot = Boot(os::boot_us(), std::cell::Cell::new(None));
    let mut session = Session::start(os::hostname());
    session.use_roster_file(&paths.status.with_file_name("roster.watermark"));
    let mut published = String::new();
    if let Err(err) = publish(&paths.status, &session.status(boot.clock()), &mut published) {
        let _ = fs::remove_file(&paths.socket);
        die(err.to_string());
    }
    eprintln!("fleetpodsd: watching BlueZ, the accessory, the keyring, and PipeWire");
    let mut sync = |s: &mut Session| {
        if let Err(err) = publish(&paths.status, &s.status(boot.clock()), &mut published) {
            eprintln!("fleetpodsd: {err}");
        }
    };
    while !os::stop_requested() {
        session.poll(boot.clock());
        sync(&mut session);
        match os::poll_in_or_wake(
            listener.as_raw_fd(),
            session.wake_fd(),
            session.next_wake_ms(boot.clock()),
        ) {
            Ok(false) => continue,
            Ok(true) => {}
            Err(err) => {
                eprintln!("fleetpodsd: {err}");
                break;
            }
        }
        let Ok((mut stream, _)) = listener.accept().map_err(|e| {
            if e.kind() != io::ErrorKind::WouldBlock {
                eprintln!("fleetpodsd: {e}");
            }
        }) else {
            continue;
        };
        if !same_user(&stream) {
            eprintln!("fleetpodsd: command socket connection from another user refused");
            continue;
        }
        if let Some(body) = read_command(&mut stream).and_then(|c| session.command(c, boot.clock()))
        {
            let _ = stream.write_all(body.as_bytes());
        }
        sync(&mut session);
    }
    session.shutdown();
    let _ = fs::remove_file(&paths.status);
    let _ = fs::remove_file(&paths.socket);
}
struct Boot(i64, std::cell::Cell<Option<i64>>);
impl Boot {
    fn clock(&self) -> Clock {
        let mono_us = os::boot_us() - self.0;
        let unix_us =
            SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_micros() as i64);
        let (mono, measured) = (mono_us / 1_000, (unix_us - mono_us + 500) / 1_000);
        let offset = match self.1.get() {
            Some(held) if (measured - held).abs() <= 20 => held,
            _ => measured,
        };
        self.1.set(Some(offset));
        Clock::new(mono as u64, (mono + offset).max(0) as u64)
    }
}
fn session_paths() -> Result<SessionPaths, String> {
    let rt = PathBuf::from(
        env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .ok_or_else(|| paths::PathError::RuntimeMissing.to_string())?,
    );
    let meta =
        fs::symlink_metadata(&rt).map_err(|_| paths::PathError::RuntimeMissing.to_string())?;
    let state = os::xdg_dir("XDG_STATE_HOME", ".local/state")
        .ok_or_else(|| paths::PathError::StateMissing.to_string())?;
    paths::resolve(&rt, &meta, &state).map_err(|e| e.to_string())
}
fn bind_socket(path: &Path) -> io::Result<UnixListener> {
    if path.exists() {
        if UnixStream::connect(path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("another daemon already owns {}", paths::SOCKET_NAME),
            ));
        }
        let _ = fs::remove_file(path);
    }
    let l = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    l.set_nonblocking(true)?;
    Ok(l)
}
fn publish(path: &Path, body: &str, previous: &mut String) -> io::Result<()> {
    if body != previous {
        os::write_private_atomic(path, body.as_bytes(), "json.tmp", false)?;
        *previous = body.to_string();
    }
    Ok(())
}
fn same_user(stream: &UnixStream) -> bool {
    let (mut cred, mut len) = (
        libc::ucred { pid: 0, uid: 0, gid: 0 },
        std::mem::size_of::<libc::ucred>() as libc::socklen_t,
    );
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            std::ptr::from_mut(&mut cred).cast(),
            &mut len,
        )
    };
    rc == 0 && cred.uid == unsafe { libc::geteuid() }
}
fn read_command(stream: &mut UnixStream) -> Option<ipc::Command> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
    let (mut buf, mut tmp) =
        (zeroize::Zeroizing::new(Vec::new()), zeroize::Zeroizing::new([0u8; 1024]));
    while buf.len() <= ipc::MAX_BYTES {
        match stream.read(&mut *tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                break
            }
            Err(_) => return None,
        }
        match ipc::push(&buf) {
            Incoming::NeedMore => {}
            Incoming::TooLarge => return None,
            Incoming::Ready(cmd) => return Some(cmd),
        }
    }
    None
}
