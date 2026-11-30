use std::env;
use std::fs;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::thread::available_parallelism;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some((cmd, rest)) = args.split_first() else {
        usage();
        return ExitCode::from(2);
    };
    match cmd.as_str() {
        "--help" | "-h" => {
            usage();
            ExitCode::SUCCESS
        }
        "test" => accept(rest),
        "test-unit" => run_cargo(&["test", "-p", "fleetpods", "--lib", "--bins", "--"], rest),
        "e2e" => run_cargo(&["test", "-p", "fleetpods", "--test", "e2e", "--"], rest),
        "verify" => run_cargo(
            &[
                "test",
                "-p",
                "formal",
                "--profile",
                "formal",
                "--test",
                "models",
                "--",
                "--nocapture",
            ],
            rest,
        ),
        "lint" => lint(),
        "list" => {
            for i in 1..=32 {
                println!("a{i:02}");
            }
            ExitCode::SUCCESS
        }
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
    const SRC_RULES: &[(&[&str], Option<&str>, &str)] = &[
        (
            &["todo!(", "unimplemented!(", "dbg!("],
            None,
            "debug/placeholder macro in production code — fix: implement or remove it",
        ),
        (
            &["#[cfg(test)]"],
            None,
            "#[cfg(test)] backdoor in production code — fix: test through public API or #[cfg(feature = \"formal\")]",
        ),
        (
            &["pa_sink_state_t"],
            Some("src/linux/pipewire.rs"),
            "raw pa_sink_state_t outside pipewire.rs — fix: use SinkState::from_raw",
        ),
        (
            &["Command::new(\"pw-cli\")"],
            Some("src/linux/pipewire.rs"),
            "direct pw-cli spawn — fix: route through PipeWireSession / run_pw_cli",
        ),
        (
            &[".accessory.ownership ="],
            None,
            "direct ownership write bypasses source retirement — fix: call Accessory::note_ownership",
        ),
        (
            &["Input::Radio", "b\"pf1"],
            None,
            "unauthenticated postcard channel — fix: use authenticated fleet::crypto AEAD",
        ),
    ];
    walk(Path::new("src"), None, Some("rs"), &mut |rel, src| {
        let prod = &src[..src.find("\n#[cfg(test)]").unwrap_or(src.len())];
        for (idx, line) in prod.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            for &(needles, exempt, msg) in SRC_RULES {
                if exempt.is_some_and(|e| rel.ends_with(e)) {
                    continue;
                }
                if needles.iter().any(|n| trimmed.contains(n)) {
                    violations.push(format!("{rel}:{}: {msg}", idx + 1));
                }
            }
        }
    });
    let mut qml_files = Vec::new();
    walk(Path::new("plugin"), Some("artwork"), None, &mut |rel, src| {
        if rel.ends_with(".qml") {
            qml_files.push(rel.to_string());
        }
        for (idx, line) in src.lines().enumerate() {
            if line.contains("PixelPods") {
                violations.push(format!(
                    "{rel}:{}: references deleted PixelPods — fix: use MeshArtwork",
                    idx + 1
                ));
            }
        }
    });
    if let Some(qmllint) = ["/usr/lib/qt6/bin/qmllint", "qmllint"]
        .into_iter()
        .find(|p| Command::new(p).arg("--version").output().is_ok())
    {
        if let Ok(out) =
            Command::new(qmllint).arg("-I").arg("plugin/tests/imports").args(&qml_files).output()
        {
            for line in String::from_utf8_lossy(&out.stderr)
                .lines()
                .chain(String::from_utf8_lossy(&out.stdout).lines())
            {
                if line.contains("[syntax]") {
                    violations.push(format!("QML syntax error: {line} — fix: split QML declarations onto separate lines"));
                }
            }
        }
    }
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

fn walk(dir: &Path, skip_dir: Option<&str>, ext: Option<&str>, f: &mut impl FnMut(&str, &str)) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if skip_dir.is_none_or(|s| path.file_name().and_then(|n| n.to_str()) != Some(s)) {
                walk(&path, skip_dir, ext, f);
            }
            continue;
        }
        if ext.is_some_and(|e| path.extension().and_then(|x| x.to_str()) != Some(e)) {
            continue;
        }
        if let Ok(src) = fs::read_to_string(&path) {
            f(&path.to_string_lossy(), &src);
        }
    }
}

fn accept(args: &[String]) -> ExitCode {
    let base = ["test", "-p", "fleetpods", "--features", "accept", "--test", "accept", "--"];
    let list = cargo().args(base).arg("--list").output();
    match list {
        Ok(out) if out.status.success() => {
            let listed = String::from_utf8_lossy(&out.stdout);
            let missing: Vec<String> = (1..=32)
                .map(|i| format!("a{i:02}"))
                .filter(|id| !listed.contains(&format!("::{id}_")))
                .collect();
            if !missing.is_empty() {
                eprintln!("acceptance suite is missing: {}", missing.join(" "));
                return ExitCode::from(1);
            }
        }
        Ok(out) => {
            eprintln!(
                "acceptance suite is missing: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
            return ExitCode::from(1);
        }
        Err(err) => {
            eprintln!("acceptance suite is missing: {err}");
            return ExitCode::from(1);
        }
    }
    let mut extra: Vec<String> = args.iter().filter(|a| a.as_str() != "--").cloned().collect();
    if !extra.iter().any(|a| a.starts_with("--test-threads")) {
        let threads = env::var("FLEETPODS_TEST_THREADS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or_else(|| available_parallelism().map_or(1, |n| n.get()));
        eprintln!("acceptance: {threads} threads");
        extra.insert(0, format!("--test-threads={threads}"));
    }
    run_cargo(&base, &extra)
}

fn cargo() -> Command {
    Command::new(env::var("CARGO").unwrap_or_else(|_| "cargo".to_string()))
}

fn run_cargo(base: &[&str], args: &[String]) -> ExitCode {
    let mut cmd = cargo();
    cmd.args(base).args(args.iter().filter(|a| a.as_str() != "--"));
    match cmd.status() {
        Ok(s) if s.success() => ExitCode::SUCCESS,
        Ok(_) => ExitCode::from(1),
        Err(err) => {
            eprintln!("could not run cargo: {err}");
            ExitCode::from(1)
        }
    }
}
