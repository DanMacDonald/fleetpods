use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use super::{wait_until, Sandbox};

fn find_js_runtime() -> Option<(&'static str, Vec<&'static str>)> {
    if Command::new("deno").arg("--version").output().is_ok_and(|o| o.status.success()) {
        return Some(("deno", vec!["eval"]));
    }
    if Command::new("node").arg("--version").output().is_ok_and(|o| o.status.success()) {
        return Some(("node", vec!["-e"]));
    }
    None
}

#[test]
fn real_daemon_status_json_parses_through_plugin_model_js() {
    let sb = Sandbox::new("status-contract");
    let _daemon = sb.spawn_daemon();

    // Mutate ear behavior via real CLI so status.json carries non-default state too.
    assert!(sb.run_cli(&["ear:both"]).status.success());
    wait_until(Duration::from_secs(2), || {
        fs::read_to_string(sb.status_path())
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .is_some_and(|v| v["ear_detection_behavior"] == 1)
    });

    let status_text = fs::read_to_string(sb.status_path()).expect("read status.json");
    let parsed: serde_json::Value = serde_json::from_str(&status_text).expect("valid JSON");
    assert_eq!(parsed["schema_version"], 1);
    assert_eq!(parsed["ear_detection_behavior"], 1);
    assert!(parsed.get("control_connection").is_some());
    assert!(parsed.get("fleet").is_some());

    let model_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("plugin/Model.js");
    assert!(model_path.exists(), "plugin/Model.js must exist");

    let Some((runtime, base_args)) = find_js_runtime() else {
        eprintln!("status_contract: neither deno nor node found on PATH; skipping JS eval");
        return;
    };

    // Feed the exact status.json written by fleetpodsd into plugin/Model.js::parseStatus.
    let script = if runtime == "deno" {
        r#"
        const modelSrc = Deno.readTextFileSync(Deno.args[0]);
        const statusText = Deno.readTextFileSync(Deno.args[1]);
        const Model = new Function(modelSrc + "; return { parseStatus, defaultStatus, EAR_PAUSE_BOTH_OUT }")();
        const st = Model.parseStatus(statusText);
        if (!st || st.unsupportedSchema) throw new Error("unexpected schema rejection");
        if (st.earDetectionBehavior !== Model.EAR_PAUSE_BOTH_OUT) {
          throw new Error("expected earDetectionBehavior=" + Model.EAR_PAUSE_BOTH_OUT + ", got " + st.earDetectionBehavior);
        }
        console.log(JSON.stringify({ ok: true, earDetectionBehavior: st.earDetectionBehavior, connected: st.connected }));
        "#
    } else {
        r#"
        const fs = require("fs");
        const modelSrc = fs.readFileSync(process.argv[1], "utf8");
        const statusText = fs.readFileSync(process.argv[2], "utf8");
        const Model = new Function(modelSrc + "; return { parseStatus, defaultStatus, EAR_PAUSE_BOTH_OUT }")();
        const st = Model.parseStatus(statusText);
        if (!st || st.unsupportedSchema) throw new Error("unexpected schema rejection");
        if (st.earDetectionBehavior !== Model.EAR_PAUSE_BOTH_OUT) {
          throw new Error("expected earDetectionBehavior=" + Model.EAR_PAUSE_BOTH_OUT + ", got " + st.earDetectionBehavior);
        }
        console.log(JSON.stringify({ ok: true, earDetectionBehavior: st.earDetectionBehavior, connected: st.connected }));
        "#
    };

    let mut cmd = Command::new(runtime);
    cmd.args(&base_args).arg(script).arg(&model_path).arg(sb.status_path());
    let output = cmd.output().expect("run JS runtime");
    assert!(
        output.status.success(),
        "plugin/Model.js::parseStatus rejected real fleetpodsd status.json:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
