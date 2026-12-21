use super::Sandbox;
use dbus::arg::Variant;
use dbus::blocking::Connection;
use dbus::channel::Channel;
use dbus::message::{MatchRule, Message, MessageType};
use fleetpods::linux::bluez::{self, Notice, VerifiedMessage};
use fleetpods::linux::players;
use fleetpods::step::Input;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
struct PrivateBus {
    child: Child,
    address: String,
    _sandbox: Sandbox,
}
impl PrivateBus {
    fn start(tag: &str) -> Self {
        let sandbox = Sandbox::new(tag);
        let addr_arg = format!("--address=unix:tmpdir={}", sandbox.runtime.display());
        let args = ["--session", "--nopidfile", "--nofork", &addr_arg, "--print-address=1"];
        let mut child = Command::new("dbus-daemon")
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-daemon");
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
        let address = line.trim().to_string();
        assert!(address.starts_with("unix:"));
        Self { child, address, _sandbox: sandbox }
    }
    fn open(address: &str) -> Connection {
        let mut ch = Channel::open_private(address).expect("open dbus");
        ch.register().expect("register dbus");
        Connection::from(ch)
    }
}
impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
fn wait_msg(rx: &mpsc::Receiver<Input>, mut pred: impl FnMut(Input) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
        if rx.recv_timeout(rem).is_ok_and(&mut pred) {
            return;
        }
    }
    panic!("timed out waiting for D-Bus event");
}
#[test]
fn players_discovers_tracks_and_controls_mock_mpris_over_real_dbus() {
    const SVC: &str = "org.mpris.MediaPlayer2.fleetpodstest";
    let bus = PrivateBus::start("dbus-mpris");
    let (mock_addr, calls) = (bus.address.clone(), Arc::new(Mutex::new(Vec::new())));
    let calls_bg = Arc::clone(&calls);
    let ((ready_tx, ready_rx), (cmd_tx, cmd_rx)) = (mpsc::channel(), mpsc::channel());
    let mock = std::thread::spawn(move || {
        let conn = PrivateBus::open(&mock_addr);
        conn.request_name(SVC, false, true, false).unwrap();
        let _ = ready_tx.send(());
        let send = |m: Message| {
            let _ = conn.channel().send(m);
            conn.channel().flush();
        };
        let (mut status, deadline) = ("Playing", Instant::now() + Duration::from_secs(5));
        while Instant::now() < deadline {
            match cmd_rx.try_recv() {
                Ok("stop") => break,
                Ok(next) => {
                    status = next;
                    let props = HashMap::from([("PlaybackStatus", Variant(status))]);
                    let sig = Message::new_signal(
                        "/org/mpris/MediaPlayer2",
                        "org.freedesktop.DBus.Properties",
                        "PropertiesChanged",
                    )
                    .unwrap()
                    .append3(
                        "org.mpris.MediaPlayer2.Player",
                        props,
                        Vec::<&str>::new(),
                    );
                    send(sig);
                }
                Err(_) => {}
            }
            let _ = conn.channel().read_write(Some(Duration::from_millis(10)));
            while let Some(msg) = conn.channel().pop_message() {
                if msg.msg_type() != MessageType::MethodCall {
                    continue;
                }
                let member = msg.member().map(|m| m.to_string()).unwrap_or_default();
                let mut reply = msg.method_return();
                if member == "Get" {
                    reply = reply.append1(Variant(status));
                } else if matches!(member.as_str(), "Pause" | "Play") {
                    calls_bg.lock().unwrap().push(member);
                }
                send(reply);
            }
        }
    });
    ready_rx.recv_timeout(Duration::from_secs(2)).expect("mock ready");
    let (tx, rx) = mpsc::channel();
    let mut handle = players::spawn_on_address(bus.address.clone(), tx.into()).expect("spawn");
    wait_msg(
        &rx,
        |i| matches!(i, Input::Players(l) if l.iter().any(|p| p.service == SVC && p.playing)),
    );
    for (cmd, want) in [("Paused", Some(false)), ("Stopped", None)] {
        cmd_tx.send(cmd).unwrap();
        wait_msg(
            &rx,
            |i| matches!(i, Input::Player { service, playing } if service == SVC && playing == want),
        );
    }
    for action in ["Pause", "Play"] {
        handle.send((action, vec![SVC.into()]));
    }
    super::wait_until(Duration::from_secs(2), || {
        calls.lock().unwrap().as_slice() == ["Pause", "Play"]
    });
    handle.stop();
    let _ = cmd_tx.send("stop");
    mock.join().unwrap();
}
#[test]
fn bluez_verified_message_rejects_spoofed_unicast_signal_on_real_dbus() {
    let bus = PrivateBus::start("dbus-spoof");
    let open = || PrivateBus::open(&bus.address);
    let (daemon, legit, attacker) = (open(), open(), open());
    let (daemon_u, legit_u) = (daemon.unique_name().to_string(), legit.unique_name().to_string());
    let rule = MatchRule::new_signal("org.freedesktop.login1.Manager", "PrepareForSleep");
    daemon.add_match_no_cb(&rule.match_str()).unwrap();
    for sender in [&attacker, &legit] {
        let mut sig = Message::new_signal(
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "PrepareForSleep",
        )
        .unwrap()
        .append1(true);
        sig.set_destination(Some(daemon_u.clone().into()));
        sender.channel().send(sig).unwrap();
        sender.channel().flush();
    }
    let (mut rejected, mut accepted, deadline) =
        (false, false, Instant::now() + Duration::from_secs(2));
    while Instant::now() < deadline && !(rejected && accepted) {
        let _ = daemon.channel().read_write(Some(Duration::from_millis(20)));
        while let Some(msg) = daemon.channel().pop_message() {
            if msg.member().as_deref() != Some("PrepareForSleep") {
                continue;
            }
            let from = msg.sender().map(|s| s.to_string());
            let verified = VerifiedMessage::verify(msg, Some(&legit_u), Some(&legit_u), |_| false);
            if from.as_deref() == Some(&attacker.unique_name()) {
                assert!(verified.is_none());
                rejected = true;
            } else if from.as_deref() == Some(&legit_u) {
                assert!(matches!(bluez::interpret(verified.unwrap()), Some(Notice::Sleep(true))));
                accepted = true;
            }
        }
    }
    assert!(rejected && accepted);
}
