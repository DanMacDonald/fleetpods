use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::Duration;

use fleetpods::panel::ipc::MAX_BYTES;
use serde_json::Value;

use super::{mode_of, wait_until, Sandbox};

#[test]
fn daemon_socket_permissions_cli_round_trip_and_sigterm_teardown() {
    let sb = Sandbox::new("ipc-lifecycle");
    let daemon = sb.spawn_daemon();
    assert!(daemon.pid() > 0);
    assert_eq!(mode_of(&sb.socket_path()), 0o600);
    assert_eq!(mode_of(&sb.status_path()), 0o600);
    assert_eq!(mode_of(sb.status_path().parent().unwrap()), 0o700);
    wait_until(Duration::from_secs(1), || !sb.status_path().with_extension("json.tmp").exists());

    let out = sb.run_cli(&["status"]);
    assert!(out.status.success());
    let cli_json: Value = serde_json::from_slice(&out.stdout).expect("valid status JSON");
    assert_eq!(
        (&cli_json["schema_version"], &cli_json["ear_detection_behavior"]),
        (&1.into(), &0.into())
    );

    assert!(sb.run_cli(&["ear:both"]).status.success());
    wait_until(Duration::from_secs(2), || {
        fs::read_to_string(sb.status_path())
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .is_some_and(|d| d["ear_detection_behavior"] == 1)
    });

    let mut stream = UnixStream::connect(sb.socket_path()).expect("connect");
    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    for b in b"status\n" {
        stream.write_all(&[*b]).unwrap();
    }
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&reply).unwrap()["ear_detection_behavior"], 1);

    let mut big = UnixStream::connect(sb.socket_path()).expect("connect oversized");
    big.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let _ = big.write_all(&vec![b'a'; MAX_BYTES + 256]);
    let _ = big.shutdown(std::net::Shutdown::Write);
    let mut sink = Vec::new();
    let _ = big.read_to_end(&mut sink);
    assert!(sink.is_empty());
    assert!(sb.run_cli(&["status"]).status.success());

    let dup = sb.daemon_cmd().output().expect("spawn duplicate");
    assert!(!dup.status.success());
    assert!(String::from_utf8_lossy(&dup.stderr).contains("another daemon already owns"));

    assert!(daemon.stop_sigterm().success());
    assert!(!sb.socket_path().exists() && !sb.status_path().exists());
}

#[test]
fn daemon_replaces_stale_socket_and_rejects_unsafe_runtime_dirs() {
    let sb = Sandbox::new("ipc-stale");
    fs::write(sb.socket_path(), b"stale").unwrap();
    let daemon = sb.spawn_daemon();
    assert!(sb.run_cli(&["status"]).status.success());
    assert!(daemon.stop_sigterm().success());

    let unsafe_dir = sb.runtime.join("shared");
    fs::create_dir_all(&unsafe_dir).unwrap();
    fs::set_permissions(&unsafe_dir, fs::Permissions::from_mode(0o777)).unwrap();
    for bad in [std::path::Path::new("/tmp"), unsafe_dir.as_path()] {
        let out = Command::new(env!("CARGO_BIN_EXE_fleetpodsd"))
            .env("XDG_RUNTIME_DIR", bad)
            .env("XDG_STATE_HOME", &sb.state)
            .stdout(Stdio::null())
            .output()
            .expect("spawn with unsafe runtime dir");
        assert!(!out.status.success(), "must refuse {bad:?}");
    }
}
