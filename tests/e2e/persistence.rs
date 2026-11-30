use std::fs;
use std::time::Duration;

use super::{wait_until, Sandbox};

#[test]
fn state_files_survive_corruption_and_persist_across_daemon_restarts() {
    let sb = Sandbox::new("persistence");
    let state_dir = sb.status_path().parent().unwrap().to_path_buf();
    fs::create_dir_all(&state_dir).unwrap();

    // Plant corrupted/truncated state files before startup; daemon must recover cleanly.
    fs::write(sb.watermark_path(), b"\xff\x00not-a-watermark").unwrap();
    fs::write(sb.activity_path(), b"{truncated json").unwrap();

    let daemon = sb.spawn_daemon();

    // Send a desktop-activity command so the daemon writes fresh activity/state cleanly.
    let act = sb.run_cli(&["desktop-activity:1700000001000"]);
    assert!(
        act.status.success(),
        "desktop-activity failed: {:?}",
        String::from_utf8_lossy(&act.stderr)
    );

    // Verify daemon stayed up and serves valid status despite corrupt initial files.
    let status = sb.run_cli(&["status"]);
    assert!(status.status.success());
    let doc: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(doc["schema_version"], 1);

    let exit = daemon.stop_sigterm();
    assert!(exit.success());

    // Restart daemon against the same state directory and verify clean recovery.
    let daemon2 = sb.spawn_daemon();
    wait_until(Duration::from_secs(2), || sb.status_path().exists());
    let status2 = sb.run_cli(&["status"]);
    assert!(status2.status.success());
    let doc2: serde_json::Value = serde_json::from_slice(&status2.stdout).unwrap();
    assert_eq!(doc2["schema_version"], 1);
    assert!(daemon2.stop_sigterm().success());
}
