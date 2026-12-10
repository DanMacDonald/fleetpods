use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use super::{wait_until, Sandbox};

#[test]
fn real_daemon_status_json_parses_through_plugin_model_js() {
    let sb = Sandbox::new("status-contract");
    let _daemon = sb.spawn_daemon();
    assert!(sb.run_cli(&["ear:both"]).status.success());
    wait_until(Duration::from_secs(2), || {
        fs::read_to_string(sb.status_path())
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .is_some_and(|v| v["ear_detection_behavior"] == 1)
    });

    let parsed: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(sb.status_path()).unwrap()).unwrap();
    assert_eq!(
        (&parsed["schema_version"], &parsed["ear_detection_behavior"]),
        (&1.into(), &1.into())
    );
    assert!(parsed.get("control_connection").is_some() && parsed.get("fleet").is_some());

    let model_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("plugin/Model.js");
    let Some((rt, arg)) = [("deno", "eval"), ("node", "-e")].into_iter().find(|(bin, _)| {
        Command::new(bin).arg("--version").output().is_ok_and(|o| o.status.success())
    }) else {
        return;
    };

    let script = r#"
      const read = typeof Deno !== "undefined" ? (p) => Deno.readTextFileSync(p) : (p) => require("fs").readFileSync(p, "utf8");
      const [m, s] = typeof Deno !== "undefined" ? Deno.args : process.argv.slice(1);
      const Model = new Function(read(m) + "; return { parseStatus, bluetoothConfigWarning, EAR_PAUSE_BOTH_OUT }")();
      const st = Model.parseStatus(read(s));
      if (!st || st.unsupportedSchema || st.earDetectionBehavior !== Model.EAR_PAUSE_BOTH_OUT) throw new Error("contract mismatch");
      if (!st.bluetoothConfig || st.bluetoothConfig.bleAdvertisingBlocked !== false) throw new Error("missing bluetoothConfig");
      if (Model.bluetoothConfigWarning(Object.assign({}, st, { daemonReachable: true })) !== "") throw new Error("unexpected warning");
      const privWarn = Model.bluetoothConfigWarning({ daemonReachable: true, bluetoothConfig: { bleAdvertisingBlocked: true, privacyMode: "device", appleVendorId: true } });
      if (!privWarn.includes("Privacy = device")) throw new Error("missing privacy warning: " + privWarn);
      const vidWarn = Model.bluetoothConfigWarning({ daemonReachable: true, bluetoothConfig: { bleAdvertisingBlocked: false, privacyMode: "", appleVendorId: false } });
      if (!vidWarn.includes("004C")) throw new Error("missing vendor warning: " + vidWarn);
    "#;
    let out = Command::new(rt)
        .args([arg, script])
        .arg(&model_path)
        .arg(sb.status_path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "Model.js rejected status.json: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}
