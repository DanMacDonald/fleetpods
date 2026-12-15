use super::{wait_until, Sandbox};
use std::fs;
use std::time::Duration;
#[test]
fn state_files_survive_corruption_and_persist_across_daemon_restarts() {
    let sb = Sandbox::new("persistence");
    fs::create_dir_all(sb.status_path().parent().unwrap()).unwrap();
    fs::write(sb.state_file("roster.watermark"), b"\xff\x00not-a-watermark").unwrap();
    fs::write(sb.state_file("activity.preference"), b"{truncated json").unwrap();
    for first in [true, false] {
        let daemon = sb.spawn_daemon();
        if first {
            assert!(sb.run_cli(&["desktop-activity:1700000001000"]).status.success());
        } else {
            wait_until(Duration::from_secs(2), || sb.status_path().exists());
        }
        let out = sb.run_cli(&["status"]);
        assert!(out.status.success());
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["schema_version"],
            1
        );
        assert!(daemon.stop_sigterm().success());
    }
}
