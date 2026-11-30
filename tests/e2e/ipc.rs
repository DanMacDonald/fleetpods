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

    // Socket and status.json must be strictly 0600 inside 0700 state dir, with no leftover .tmp.
    assert_eq!(mode_of(&sb.socket_path()), 0o600, "socket must be 0600");
    assert_eq!(mode_of(&sb.status_path()), 0o600, "status.json must be 0600");
    assert_eq!(mode_of(sb.status_path().parent().unwrap()), 0o700, "status dir must be 0700");
    assert!(
        !sb.status_path().with_extension("json.tmp").exists(),
        "atomic rename must leave no tmp"
    );

    // `fleetpods status` returns valid schema v1 JSON matching status.json.
    let out = sb.run_cli(&["status"]);
    assert!(
        out.status.success(),
        "fleetpods status failed: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let cli_json: Value = serde_json::from_slice(&out.stdout).expect("valid status JSON from CLI");
    assert_eq!(cli_json["schema_version"], 1);
    assert_eq!(cli_json["ear_detection_behavior"], 0);

    // Send a state-mutating CLI command and confirm both CLI status and atomic status.json update.
    let ear = sb.run_cli(&["ear:both"]);
    assert!(
        ear.status.success(),
        "fleetpods ear:both failed: {:?}",
        String::from_utf8_lossy(&ear.stderr)
    );
    wait_until(Duration::from_secs(2), || {
        fs::read_to_string(sb.status_path())
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .is_some_and(|doc| doc["ear_detection_behavior"] == 1)
    });

    // Fragmented raw UnixStream write (byte-by-byte) must still parse and reply cleanly.
    let mut stream = UnixStream::connect(sb.socket_path()).expect("connect raw socket");
    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    for byte in b"status\n" {
        stream.write_all(&[*byte]).expect("write single byte");
    }
    let mut reply = String::new();
    stream.read_to_string(&mut reply).expect("read fragmented reply");
    let frag_json: Value =
        serde_json::from_str(&reply).expect("valid JSON from fragmented command");
    assert_eq!(frag_json["ear_detection_behavior"], 1);

    // Oversized payload beyond MAX_BYTES must be rejected cleanly without hanging or crashing daemon.
    let mut big = UnixStream::connect(sb.socket_path()).expect("connect oversized socket");
    big.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let payload = vec![b'a'; MAX_BYTES + 256];
    let _ = big.write_all(&payload);
    let _ = big.shutdown(std::net::Shutdown::Write);
    let mut sink = Vec::new();
    let _ = big.read_to_end(&mut sink);
    assert!(sink.is_empty(), "oversized command must not produce a reply");

    // Daemon must still be healthy after oversized input.
    let after = sb.run_cli(&["status"]);
    assert!(after.status.success(), "daemon must survive oversized command");

    // Second daemon must refuse to steal a live socket.
    let dup = Command::new(env!("CARGO_BIN_EXE_fleetpodsd"))
        .env("XDG_RUNTIME_DIR", &sb.runtime)
        .env("XDG_STATE_HOME", &sb.state)
        .env("DBUS_SESSION_BUS_ADDRESS", "")
        .env("DBUS_SYSTEM_BUS_ADDRESS", "")
        .env("PULSE_SERVER", "/nonexistent")
        .output()
        .expect("spawn duplicate daemon");
    assert!(!dup.status.success(), "second daemon must refuse live socket");
    let stderr = String::from_utf8_lossy(&dup.stderr);
    assert!(
        stderr.contains("another daemon already owns"),
        "unexpected duplicate-daemon error: {stderr}"
    );

    // Clean SIGTERM teardown removes both socket and status.json and exits 0.
    let exit = daemon.stop_sigterm();
    assert!(exit.success(), "fleetpodsd should exit cleanly on SIGTERM, got {exit:?}");
    assert!(!sb.socket_path().exists(), "SIGTERM teardown must remove socket");
    assert!(!sb.status_path().exists(), "SIGTERM teardown must remove status.json");
}

#[test]
fn daemon_replaces_stale_socket_and_rejects_unsafe_runtime_dirs() {
    let sb = Sandbox::new("ipc-stale");
    // Plant a dead/stale socket file (nobody listening).
    fs::write(sb.socket_path(), b"stale").expect("plant stale socket file");
    assert!(sb.socket_path().exists());

    let daemon = sb.spawn_daemon();
    let out = sb.run_cli(&["status"]);
    assert!(out.status.success(), "daemon must replace stale socket");
    let exit = daemon.stop_sigterm();
    assert!(exit.success());

    // Refuse /tmp as XDG_RUNTIME_DIR.
    let tmp_out = Command::new(env!("CARGO_BIN_EXE_fleetpodsd"))
        .env("XDG_RUNTIME_DIR", "/tmp")
        .env("XDG_STATE_HOME", &sb.state)
        .stdout(Stdio::null())
        .output()
        .expect("run daemon with /tmp runtime dir");
    assert!(!tmp_out.status.success(), "daemon must refuse /tmp XDG_RUNTIME_DIR");

    // Refuse group/world-writable XDG_RUNTIME_DIR.
    let unsafe_dir = sb.runtime.join("shared");
    fs::create_dir_all(&unsafe_dir).unwrap();
    fs::set_permissions(&unsafe_dir, fs::Permissions::from_mode(0o777)).unwrap();
    let shared_out = Command::new(env!("CARGO_BIN_EXE_fleetpodsd"))
        .env("XDG_RUNTIME_DIR", &unsafe_dir)
        .env("XDG_STATE_HOME", &sb.state)
        .stdout(Stdio::null())
        .output()
        .expect("run daemon with 0777 runtime dir");
    assert!(!shared_out.status.success(), "daemon must refuse 0777 XDG_RUNTIME_DIR");
}
