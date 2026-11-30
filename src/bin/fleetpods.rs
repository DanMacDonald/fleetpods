use std::env;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use fleetpods::linux::paths::SOCKET_NAME;
use fleetpods::panel::ipc;
use fleetpods::types::Address;

fn die(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(1);
}

fn main() {
    let mut args = env::args();
    let argv0 = args.next().unwrap_or_else(|| "fleetpods".to_string());
    let name = PathBuf::from(&argv0)
        .file_name()
        .and_then(|t| t.to_str())
        .unwrap_or("fleetpods")
        .to_string();
    let Some(cmd) = args.next() else {
        usage(&name);
        std::process::exit(1);
    };
    if matches!(cmd.as_str(), "--help" | "-h") {
        usage(&name);
        return;
    }
    if matches!(cmd.as_str(), "--version" | "-V") {
        println!("{name} {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    let rest: Vec<String> = args.collect();
    let rest_str: Vec<&str> = rest.iter().map(String::as_str).collect();
    let (command, wire) = match (cmd.as_str(), rest_str.as_slice()) {
        ("fleet", ["remove", addr]) => {
            let Some(address) = Address::parse(addr) else {
                die(&format!("Usage: {name} fleet remove <Bluetooth address>"));
            };
            let wire = format!(
                "fleet:{}\n",
                serde_json::json!({"action": "remove", "address": address.display()})
            );
            (cmd, wire)
        }
        ("fleet", ["remove", ..]) => {
            die(&format!("Usage: {name} fleet remove <Bluetooth address>"))
        }
        ("fleet", ["reset"]) => ("fleet-reset".to_string(), "fleet-reset".to_string()),
        ("audio", ["reset"]) => ("audio-reset".to_string(), "audio-reset".to_string()),
        ("select", [addr]) => {
            let Some(address) = Address::parse(addr) else {
                die(&format!("Usage: {name} select <Bluetooth address>"));
            };
            let s = format!("select:{}", address.display());
            (s.clone(), s)
        }
        ("select", _) => die(&format!("Usage: {name} select <Bluetooth address>")),
        ("fleet", []) => {
            let mut line = String::new();
            if io::stdin().read_line(&mut line).is_err()
                || !line.ends_with('\n')
                || line.len() > ipc::MAX_BYTES
            {
                die("Fleet expects one JSON line on stdin");
            }
            (cmd, format!("fleet:{line}"))
        }
        (_, []) => {
            let mut wire = cmd.clone();
            if cmd.starts_with("desktop-activity:") || cmd.starts_with("desktop-idle:") {
                wire.push('\n');
            }
            (cmd, wire)
        }
        _ => {
            usage(&name);
            std::process::exit(1);
        }
    };

    let Some(runtime) = env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) else {
        die("XDG_RUNTIME_DIR is unset; cannot locate the daemon socket");
    };
    let path = PathBuf::from(runtime).join(SOCKET_NAME);
    let mut stream = UnixStream::connect(&path).unwrap_or_else(|_| {
        die(&format!(
            "Could not connect to FleetPods daemon at {} (is it running?)",
            path.display()
        ))
    });
    if stream.write_all(wire.as_bytes()).is_err() {
        die("Could not write to the daemon socket");
    }
    if !ipc::cli_waits(&command) {
        return;
    }
    let timeout = if matches!(command.as_str(), "fleet-reset" | "fleet") { 120 } else { 1 };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(timeout)));
    let (mut buf, mut tmp) = (Vec::new(), [0u8; 4096]);
    loop {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
        if buf.len() > ipc::MAX_BYTES {
            break;
        }
    }
    if buf.is_empty() {
        die(&format!("Timed out waiting for a reply to {command}"));
    }
    if buf.starts_with(b"error:") {
        let _ = io::stderr().write_all(&buf);
        std::process::exit(1);
    }
    let _ = io::stdout().write_all(&buf);
}

fn usage(name: &str) {
    eprintln!(
        "\
Usage: {name} <command>
Commands:
  fleet               Read a fleet request as JSON from stdin
  fleet reset         Reset this machine's fleet; preserve AirPods pairing
  fleet remove ADDR   Remove one member from this machine's saved fleet
  status              Print one-line JSON status snapshot to stdout
  audio reset         Reopen the local AirPods audio output; preserve pairing
  noise:off           Request noise control off
  noise:anc           Request active noise cancellation
  noise:transparency  Request transparency
  noise:adaptive      Request adaptive noise control
  ear:off             Disable ear-detection pause
  ear:one             Pause when either bud is removed
  ear:both            Pause only when both buds are removed
  ca:on               Request conversation awareness on
  ca:off              Request conversation awareness off
  select ADDR         Make the named known AirPods pair the selected pair
  connect             Request the local seat
  reconnect-peer      Request the Apple-device reconnect
  activity            Submit fresh desktop activity
  desktop-activity:UNIX_MS    Report the original desktop resume time
  handoff:release     Release local audio ownership
  adaptive:N          Request adaptive level 0-100
  onebud:on           Request one-bud noise cancellation on
  onebud:off          Request one-bud noise cancellation off"
    );
}
