use fleetpods::{linux::paths::SOCKET_NAME, panel::ipc, types::Address};
use std::io::{self, BufRead, Read, Write};
use std::os::{fd::AsRawFd, unix::net::UnixStream};
use std::path::{Path, PathBuf};
use std::{env, fmt::Write as _, time::Duration};
use zeroize::Zeroizing;
fn die(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(1);
}
fn read_pw(prompt: &str) -> Zeroizing<String> {
    let mut line = Zeroizing::new(String::new());
    if let Ok(mut file) = std::fs::OpenOptions::new().read(true).write(true).open("/dev/tty") {
        let (fd, mut old): (_, libc::termios) = (file.as_raw_fd(), unsafe { std::mem::zeroed() });
        let echoed = unsafe { libc::tcgetattr(fd, &mut old) == 0 };
        if echoed {
            let mut hidden = old;
            hidden.c_lflag &= !libc::ECHO;
            let _ = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &hidden) };
        }
        let _ = write!(file, "{prompt}").and_then(|_| file.flush());
        let res = io::BufReader::new(&file).read_line(&mut line);
        if echoed {
            let _ = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &old) };
            let _ = writeln!(file);
        }
        if res.is_err() {
            die("Could not read passphrase");
        }
    } else if io::stdin().read_line(&mut line).is_err() {
        die("Could not read passphrase from stdin");
    }
    let len = line.trim_end_matches(['\n', '\r']).len();
    line.truncate(len);
    line
}
fn read_new_pw() -> Zeroizing<String> {
    let pw = read_pw("New fleet passphrase: ");
    if pw != read_pw("Confirm new passphrase: ") {
        die("Passphrases do not match");
    }
    pw
}
fn fleet_json(act: &str, flag: Option<(&str, bool)>, fields: &[(&str, &str)]) -> Zeroizing<String> {
    let mut out = Zeroizing::new(format!("fleet:{{\"action\":\"{act}\""));
    if let Some((k, v)) = flag {
        let _ = write!(out, ",\"{k}\":{v}");
    }
    for &(k, v) in fields {
        let _ = write!(out, ",\"{k}\":\"");
        for ch in v.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => {
                    let _ = write!(out, "\\u{:04x}", c as u32);
                }
                c => out.push(c),
            }
        }
        out.push('"');
    }
    out.push_str("}\n");
    out
}
fn main() {
    let mut args = env::args();
    let argv0 = args.next().unwrap_or_default();
    let name = Path::new(&argv0).file_name().and_then(|t| t.to_str()).unwrap_or("fleetpods");
    let Some(cmd) = args.next() else {
        usage(name);
        std::process::exit(1);
    };
    match cmd.as_str() {
        "--help" | "-h" => return usage(name),
        "--version" | "-V" => return println!("{name} {}", env!("CARGO_PKG_VERSION")),
        _ => {}
    }
    let rest: Vec<String> = args.collect();
    let rs: Vec<&str> = rest.iter().map(String::as_str).collect();
    let (command, wire): (String, Zeroizing<String>) = match (cmd.as_str(), rs.as_slice()) {
        ("fleet", ["remove", addr]) | ("fleet", ["remove", addr, "--change-passphrase"])
            if Address::parse(addr).is_some() =>
        {
            let disp = Address::parse(addr).unwrap().display();
            let (pw, npw) = (read_pw("Fleet passphrase: "), (rs.len() == 3).then(read_new_pw));
            let mut fields = vec![("address", disp.as_str()), ("passphrase", pw.as_str())];
            if let Some(ref np) = npw {
                fields.push(("new_passphrase", np.as_str()));
            }
            (cmd, fleet_json("remove", None, &fields))
        }
        ("fleet", ["remove", ..]) => {
            die(&format!("Usage: {name} fleet remove <Bluetooth address> [--change-passphrase]"))
        }
        ("fleet", ["admin", "unlock"]) | ("fleet", ["admin", "unlock", "--session"]) => (
            cmd,
            fleet_json(
                "admin_unlock",
                Some(("stay_signed_in", rs.len() == 2)),
                &[("passphrase", &read_pw("Fleet passphrase: "))],
            ),
        ),
        ("fleet", ["admin", "lock"]) => (cmd, fleet_json("admin_lock", None, &[])),
        ("fleet", ["admin", "passwd"]) => {
            let (pw, npw) = (read_pw("Current fleet passphrase: "), read_new_pw());
            (
                cmd,
                fleet_json(
                    "change_passphrase",
                    None,
                    &[("passphrase", &pw), ("new_passphrase", &npw)],
                ),
            )
        }
        ("fleet", ["admin", ..]) => {
            die(&format!("Usage: {name} fleet admin <unlock [--session]|lock|passwd>"))
        }
        ("fleet", ["reset"]) => ("fleet-reset".into(), Zeroizing::new("fleet-reset".into())),
        ("audio", ["reset"]) => ("audio-reset".into(), Zeroizing::new("audio-reset".into())),
        ("select", [addr]) if Address::parse(addr).is_some() => {
            let s = format!("select:{}", Address::parse(addr).unwrap().display());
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
            usage(name);
            std::process::exit(1);
        }
    };
    let Some(rt) = env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) else {
        die("XDG_RUNTIME_DIR is unset; cannot locate the daemon socket");
    };
    let path = PathBuf::from(rt).join(SOCKET_NAME);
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
    let secs = if matches!(command.as_str(), "fleet-reset" | "fleet") { 120 } else { 1 };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(secs)));
    let (mut buf, mut tmp) = (Vec::new(), [0u8; 4096]);
    while buf.len() <= ipc::MAX_BYTES {
        match stream.read(&mut tmp) {
            Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            _ => break,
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
        "Usage: {name} <command>\nCommands:\n\
  fleet                        Read a fleet request as JSON from stdin\n\
  fleet reset                  Reset this machine's fleet; preserve AirPods pairing\n\
  fleet remove ADDR            Remove a member and rotate fleet keys (prompts for passphrase)\n\
  fleet admin unlock [--session]  Sign in as fleet admin (prompts for passphrase)\n\
  fleet admin lock             Sign out of fleet admin on this machine\n\
  fleet admin passwd           Change fleet passphrase and rotate fleet keys\n\
  status                       Print one-line JSON status snapshot to stdout\n\
  audio reset                  Reopen the local AirPods audio output; preserve pairing\n\
  noise:off|anc|transparency|adaptive   Request noise control mode\n\
  ear:off|one|both             Configure ear-detection pause\n\
  ca:on|off                    Request conversation awareness on/off\n\
  select ADDR                  Make the named known AirPods pair the selected pair\n\
  connect                      Request the local seat\n\
  reconnect-peer               Request the Apple-device reconnect\n\
  activity                     Submit fresh desktop activity\n\
  desktop-activity:UNIX_MS     Report the original desktop resume time\n\
  handoff:release              Release local audio ownership\n\
  adaptive:N                   Request adaptive level 0-100\n\
  onebud:on|off                Request one-bud noise cancellation on/off"
    );
}
