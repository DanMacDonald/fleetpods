use std::env;
use std::fs;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::thread::available_parallelism;

const SCENARIOS: [&str; 32] = [
    "a01", "a02", "a03", "a04", "a05", "a06", "a07", "a08", "a09", "a10", "a11", "a12", "a13",
    "a14", "a15", "a16", "a17", "a18", "a19", "a20", "a21", "a22", "a23", "a24", "a25", "a26",
    "a27", "a28", "a29", "a30", "a31", "a32",
];

fn main() -> ExitCode {
    let mut args: Vec<String> = env::args().skip(1).collect();
    let command = args.first().cloned().unwrap_or_default();
    if command.is_empty() || command == "--help" || command == "-h" {
        usage();
        return if command.is_empty() { ExitCode::from(2) } else { ExitCode::SUCCESS };
    }
    args.remove(0);
    match command.as_str() {
        "test" => accept(&args),
        "test-unit" => unit(&args),
        "e2e" => e2e(&args),
        "verify" => verify(&args),
        "lint" => lint(),
        "list" => list(),
        other => {
            eprintln!("unknown command {other}");
            usage();
            ExitCode::from(2)
        }
    }
}

fn usage() {
    eprintln!(
        "\
Usage: cargo xtask <command>

  test [filter...]   Run acceptance scenarios in parallel.
  test-unit          Run the library unit tests.
  e2e [filter...]    Run real-boundary E2E tests (IPC, D-Bus, seqpacket, status contract).
  verify [filter...] Run formal state-machine verification models.
  lint               Check structural Poteto-mode invariants across src/ and plugin/.
  list               Show the acceptance scenario ids."
    );
}

fn lint() -> ExitCode {
    let mut violations = Vec::new();
    lint_tree(Path::new("src"), &mut violations);
    lint_plugin(Path::new("plugin"), &mut violations);
    if violations.is_empty() {
        eprintln!("xtask lint: all structural invariants passed");
        ExitCode::SUCCESS
    } else {
        for v in &violations {
            eprintln!("LINT FAIL: {v}");
        }
        ExitCode::from(1)
    }
}

fn lint_tree(dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            lint_tree(&path, out);
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let rel = path.to_string_lossy();
        let Ok(src) = fs::read_to_string(&path) else { continue };
        let prod_end = src.find("\n#[cfg(test)]").unwrap_or(src.len());
        let prod = &src[..prod_end];
        for (idx, line) in prod.lines().enumerate() {
            let ln = idx + 1;
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            if trimmed.contains("todo!(")
                || trimmed.contains("unimplemented!(")
                || trimmed.contains("dbg!(")
            {
                out.push(format!("{rel}:{ln}: debug/placeholder macro in production code — fix: implement or remove it"));
            }
            if trimmed.contains("#[cfg(test)]") {
                out.push(format!("{rel}:{ln}: #[cfg(test)] backdoor in production code — fix: test through public API or #[cfg(feature = \"formal\")]"));
            }
            if trimmed.contains("pa_sink_state_t") && !rel.ends_with("src/linux/pipewire.rs") {
                out.push(format!("{rel}:{ln}: raw pa_sink_state_t outside pipewire.rs — fix: use SinkState::from_raw"));
            }
            if trimmed.contains("Command::new(\"pw-cli\")")
                && !rel.ends_with("src/linux/pipewire.rs")
            {
                out.push(format!("{rel}:{ln}: direct pw-cli spawn — fix: route through PipeWireSession / run_pw_cli"));
            }
            if trimmed.contains(".accessory.ownership =") {
                out.push(format!("{rel}:{ln}: direct ownership write bypasses source retirement — fix: call Accessory::note_ownership"));
            }
            if trimmed.contains("Input::Radio") || trimmed.contains("b\"pf1") {
                out.push(format!("{rel}:{ln}: unauthenticated postcard channel — fix: use authenticated fleet::crypto AEAD"));
            }
        }
    }
}

fn lint_plugin(dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().and_then(|n| n.to_str()) != Some("artwork") {
                lint_plugin(&path, out);
            }
            continue;
        }
        let rel = path.to_string_lossy();
        let Ok(src) = fs::read_to_string(&path) else { continue };
        for (idx, line) in src.lines().enumerate() {
            if line.contains("PixelPods") {
                out.push(format!(
                    "{rel}:{}: references deleted PixelPods — fix: use MeshArtwork",
                    idx + 1
                ));
            }
        }
    }
}

fn accept(args: &[String]) -> ExitCode {
    if let Err(missing) = scenarios_present() {
        eprintln!("acceptance suite is missing: {missing}");
        return ExitCode::from(1);
    }
    let args = passthrough(args);
    let mut cargo = cargo();
    cargo.args(["test", "-p", "fleetpods", "--features", "accept", "--test", "accept", "--"]);
    if !args.iter().any(|arg| arg.starts_with("--test-threads")) {
        let threads = thread_count();
        eprintln!("acceptance: {threads} threads");
        cargo.arg(format!("--test-threads={threads}"));
    }
    cargo.args(args);
    status(cargo)
}

fn unit(args: &[String]) -> ExitCode {
    let mut cargo = cargo();
    cargo.args(["test", "-p", "fleetpods", "--lib", "--bins", "--"]);
    cargo.args(passthrough(args));
    status(cargo)
}

fn e2e(args: &[String]) -> ExitCode {
    let mut cargo = cargo();
    cargo.args(["test", "-p", "fleetpods", "--test", "e2e", "--"]);
    cargo.args(passthrough(args));
    status(cargo)
}

fn verify(args: &[String]) -> ExitCode {
    let mut cargo = cargo();
    cargo.args([
        "test",
        "-p",
        "formal",
        "--profile",
        "formal",
        "--test",
        "models",
        "--",
        "--nocapture",
    ]);
    cargo.args(passthrough(args));
    status(cargo)
}

fn list() -> ExitCode {
    for id in SCENARIOS {
        println!("{id}");
    }
    ExitCode::SUCCESS
}

fn scenarios_present() -> Result<(), String> {
    let output = cargo()
        .args([
            "test",
            "-p",
            "fleetpods",
            "--features",
            "accept",
            "--test",
            "accept",
            "--",
            "--list",
        ])
        .output()
        .map_err(|err| err.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    let listed = String::from_utf8_lossy(&output.stdout);
    let missing: Vec<&str> =
        SCENARIOS.iter().copied().filter(|id| !listed.contains(&format!("::{id}_"))).collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(missing.join(" "))
    }
}

fn thread_count() -> usize {
    env::var("FLEETPODS_TEST_THREADS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| available_parallelism().map_or(1, |n| n.get()))
}

fn passthrough(args: &[String]) -> Vec<String> {
    args.iter().filter(|arg| arg.as_str() != "--").cloned().collect()
}

fn cargo() -> Command {
    Command::new(env::var("CARGO").unwrap_or_else(|_| "cargo".to_string()))
}

fn status(mut command: Command) -> ExitCode {
    match command.status() {
        Ok(status) if status.success() => ExitCode::SUCCESS,
        Ok(_) => ExitCode::from(1),
        Err(err) => {
            eprintln!("could not run cargo: {err}");
            ExitCode::from(1)
        }
    }
}
