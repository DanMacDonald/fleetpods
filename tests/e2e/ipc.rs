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
    let disk = sb.wait_status(|d| d["ear_detection_behavior"] == 1);
    assert!(disk.get("control_connection").is_some() && disk.get("fleet").is_some());

    if let Some((rt, arg)) = [("deno", "eval"), ("node", "-e")].into_iter().find(|(bin, _)| {
        Command::new(bin).arg("--version").output().is_ok_and(|o| o.status.success())
    }) {
        let script = r#"
          const read = typeof Deno !== "undefined" ? (p) => Deno.readTextFileSync(p) : (p) => require("fs").readFileSync(p, "utf8");
          const [m, s] = typeof Deno !== "undefined" ? Deno.args : process.argv.slice(1);
          const Model = new Function(read(m) + "; return { parseStatus, bluetoothConfigWarning, EAR_PAUSE_BOTH_OUT }")();
          const st = Model.parseStatus(read(s));
          if (!st || st.unsupportedSchema || st.earDetectionBehavior !== Model.EAR_PAUSE_BOTH_OUT) throw new Error("contract mismatch");
          if (!st.bluetoothConfig || st.bluetoothConfig.bleAdvertisingBlocked !== false) throw new Error("missing bluetoothConfig");
          if (Model.bluetoothConfigWarning(Object.assign({}, st, { daemonReachable: true })) !== "") throw new Error("unexpected warning");
          if (!Model.bluetoothConfigWarning({ daemonReachable: true, bluetoothConfig: { bleAdvertisingBlocked: true, privacyMode: "device", appleVendorId: true } }).includes("Privacy = device")) throw new Error("missing privacy warning");
          if (!Model.bluetoothConfigWarning({ daemonReachable: true, bluetoothConfig: { bleAdvertisingBlocked: false, privacyMode: "", appleVendorId: false } }).includes("004C")) throw new Error("missing vendor warning");
        "#;
        let model_path =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("plugin/Model.js");
        let check = Command::new(rt)
            .args([arg, script])
            .arg(&model_path)
            .arg(sb.status_path())
            .output()
            .unwrap();
        assert!(
            check.status.success(),
            "Model.js rejected status.json: {}",
            String::from_utf8_lossy(&check.stderr)
        );
    }

    let mut stream = UnixStream::connect(sb.socket_path()).expect("connect");
    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    for b in b"desktop-activity:1000\n" {
        stream.write_all(&[*b]).unwrap();
    }
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    assert_eq!(reply, "ignored\n");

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
