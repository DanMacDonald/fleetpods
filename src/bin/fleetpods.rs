use std::env;
use std::io::{self, BufRead, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use fleetpods::linux::paths::SOCKET_NAME;
use fleetpods::panel::ipc;
use fleetpods::types::Address;
use zeroize::Zeroizing;

fn die(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(1);
}

fn read_passphrase(prompt: &str) -> Zeroizing<String> {
    let tty = std::fs::OpenOptions::new().read(true).write(true).open("/dev/tty");
    if let Ok(mut file) = tty {
        let fd = file.as_raw_fd();
        let mut old: libc::termios = unsafe { std::mem::zeroed() };
        let echoed = unsafe { libc::tcgetattr(fd, &mut old) == 0 };
        if echoed {
            let mut hidden = old;
            hidden.c_lflag &= !libc::ECHO;
            let _ = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &hidden) };
        }
        let _ = write!(file, "{prompt}");
        let _ = file.flush();
        let mut line = Zeroizing::new(String::new());
        let res = io::BufReader::new(&file).read_line(&mut line);
        if echoed {
            let _ = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &old) };
            let _ = writeln!(file);
        }
        if res.is_err() {
            die("Could not read passphrase");
        }
        trim_newline(&mut line);
        return line;
    }
    let mut line = Zeroizing::new(String::new());
    if io::stdin().read_line(&mut line).is_err() {
        die("Could not read passphrase from stdin");
    }
    trim_newline(&mut line);
    line
}

fn trim_newline(s: &mut Zeroizing<String>) {
    while s.ends_with(['\n', '\r']) {
        s.pop();
    }
}

fn push_json_str(out: &mut Zeroizing<String>, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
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
    let (command, wire): (String, Zeroizing<String>) = match (cmd.as_str(), rest_str.as_slice()) {
        ("fleet", ["remove", addr]) | ("fleet", ["remove", addr, "--change-passphrase"]) => {
            let Some(address) = Address::parse(addr) else {
                die(&format!(
                    "Usage: {name} fleet remove <Bluetooth address> [--change-passphrase]"
                ));
            };
            let change = rest_str.len() == 3;
            let passphrase = read_passphrase("Fleet passphrase: ");
            let mut wire = Zeroizing::new(format!(
                "fleet:{{\"action\":\"remove\",\"address\":\"{}\",\"passphrase\":",
                address.display()
            ));
            push_json_str(&mut wire, passphrase.as_str());
            if change {
                let new_pw = read_passphrase("New fleet passphrase: ");
                let confirm = read_passphrase("Confirm new passphrase: ");
                if new_pw.as_str() != confirm.as_str() {
                    die("Passphrases do not match");
                }
                wire.push_str(",\"new_passphrase\":");
                push_json_str(&mut wire, new_pw.as_str());
            }
            wire.push_str("}\n");
            (cmd, wire)
        }
        ("fleet", ["remove", ..]) => {
            die(&format!("Usage: {name} fleet remove <Bluetooth address> [--change-passphrase]"))
        }
        ("fleet", ["admin", "unlock"]) | ("fleet", ["admin", "unlock", "--session"]) => {
            let stay_signed_in = rest_str.len() == 2;
            let passphrase = read_passphrase("Fleet passphrase: ");
            let mut wire = Zeroizing::new(format!(
                "fleet:{{\"action\":\"admin_unlock\",\"stay_signed_in\":{stay_signed_in},\"passphrase\":"
            ));
            push_json_str(&mut wire, passphrase.as_str());
            wire.push_str("}\n");
            (cmd, wire)
        }
        ("fleet", ["admin", "lock"]) => {
            (cmd, Zeroizing::new("fleet:{\"action\":\"admin_lock\"}\n".to_string()))
        }
        ("fleet", ["admin", "passwd"]) => {
            let passphrase = read_passphrase("Current fleet passphrase: ");
            let new_pw = read_passphrase("New fleet passphrase: ");
            let confirm = read_passphrase("Confirm new passphrase: ");
            if new_pw.as_str() != confirm.as_str() {
                die("Passphrases do not match");
            }
            let mut wire = Zeroizing::new(
                "fleet:{\"action\":\"change_passphrase\",\"passphrase\":".to_string(),
            );
            push_json_str(&mut wire, passphrase.as_str());
            wire.push_str(",\"new_passphrase\":");
            push_json_str(&mut wire, new_pw.as_str());
            wire.push_str("}\n");
            (cmd, wire)
        }
        ("fleet", ["admin", ..]) => {
            die(&format!("Usage: {name} fleet admin <unlock [--session]|lock|passwd>"))
        }
        ("fleet", ["reset"]) => {
            ("fleet-reset".to_string(), Zeroizing::new("fleet-reset".to_string()))
        }
        ("audio", ["reset"]) => {
            ("audio-reset".to_string(), Zeroizing::new("audio-reset".to_string()))
        }
        ("select", [addr]) => {
            let Some(address) = Address::parse(addr) else {
                die(&format!("Usage: {name} select <Bluetooth address>"));
            };
            let s = format!("select:{}", address.display());
            (s.clone(), Zeroizing::new(s))
        }
        ("select", _) => die(&format!("Usage: {name} select <Bluetooth address>")),
        ("fleet", []) => {
            let mut line = Zeroizing::new(String::new());
            if io::stdin().read_line(&mut line).is_err()
                || !line.ends_with('\n')
                || line.len() > ipc::MAX_BYTES
            {
                die("Fleet expects one JSON line on stdin");
            }
            (cmd, Zeroizing::new(format!("fleet:{}", line.as_str())))
        }
        (_, []) => {
            let mut wire = cmd.clone();
            if cmd.starts_with("desktop-activity:") || cmd.starts_with("desktop-idle:") {
                wire.push('\n');
            }
            (cmd, Zeroizing::new(wire))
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
    drop(wire);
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
  fleet                        Read a fleet request as JSON from stdin
  fleet reset                  Reset this machine's fleet; preserve AirPods pairing
  fleet remove ADDR            Remove a member and rotate fleet keys (prompts for passphrase)
  fleet admin unlock [--session]  Sign in as fleet admin (prompts for passphrase)
  fleet admin lock             Sign out of fleet admin on this machine
  fleet admin passwd           Change fleet passphrase and rotate fleet keys
  status                       Print one-line JSON status snapshot to stdout
  audio reset                  Reopen the local AirPods audio output; preserve pairing
  noise:off                    Request noise control off
  noise:anc                    Request active noise cancellation
  noise:transparency           Request transparency
  noise:adaptive               Request adaptive noise control
  ear:off                      Disable ear-detection pause
  ear:one                      Pause when either bud is removed
  ear:both                     Pause only when both buds are removed
  ca:on                        Request conversation awareness on
  ca:off                       Request conversation awareness off
  select ADDR                  Make the named known AirPods pair the selected pair
  connect                      Request the local seat
  reconnect-peer               Request the Apple-device reconnect
  activity                     Submit fresh desktop activity
  desktop-activity:UNIX_MS     Report the original desktop resume time
  handoff:release              Release local audio ownership
  adaptive:N                   Request adaptive level 0-100
  onebud:on                    Request one-bud noise cancellation on
  onebud:off                   Request one-bud noise cancellation off"
    );
}
