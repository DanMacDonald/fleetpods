use std::fs;
use std::time::Duration;

use super::{wait_until, Sandbox};

#[test]
fn state_files_survive_corruption_and_persist_across_daemon_restarts() {
    let sb = Sandbox::new("persistence");
    fs::create_dir_all(sb.status_path().parent().unwrap()).unwrap();
    fs::write(sb.state_file("roster.watermark"), b"\xff\x00not-a-watermark").unwrap();
    fs::write(sb.state_file("activity.preference"), b"{truncated json").unwrap();

    let daemon = sb.spawn_daemon();
    assert!(sb.run_cli(&["desktop-activity:1700000001000"]).status.success());
    let s1 = sb.run_cli(&["status"]);
    assert!(s1.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&s1.stdout).unwrap()["schema_version"],
        1
    );
    assert!(daemon.stop_sigterm().success());

    let daemon2 = sb.spawn_daemon();
    wait_until(Duration::from_secs(2), || sb.status_path().exists());
    let s2 = sb.run_cli(&["status"]);
    assert!(s2.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&s2.stdout).unwrap()["schema_version"],
        1
    );
    assert!(daemon2.stop_sigterm().success());
}
