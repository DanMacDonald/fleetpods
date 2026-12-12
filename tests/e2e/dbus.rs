use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use dbus::arg::Variant;
use dbus::blocking::Connection;
use dbus::channel::Channel;
use dbus::message::{MatchRule, Message};
use fleetpods::linux::bluez::{self, Notice, VerifiedMessage};
use fleetpods::linux::players;
use fleetpods::step::Input;

use super::Sandbox;

struct PrivateBus {
    child: Child,
    address: String,
    _sandbox: Sandbox,
}

impl PrivateBus {
    fn start(tag: &str) -> Self {
        let sandbox = Sandbox::new(tag);
        let mut child = Command::new("dbus-daemon")
            .args([
                "--session",
                "--nopidfile",
                "--nofork",
                &format!("--address=unix:tmpdir={}", sandbox.runtime.display()),
                "--print-address=1",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn private dbus-daemon");
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
        let address = line.trim().to_string();
        assert!(address.starts_with("unix:"));
        Self { child, address, _sandbox: sandbox }
    }

    fn connect(&self) -> Connection {
        let mut ch = Channel::open_private(&self.address).expect("open private dbus");
        ch.register().expect("register private dbus");
        Connection::from(ch)
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn players_discovers_tracks_and_controls_mock_mpris_over_real_dbus() {
    let bus = PrivateBus::start("dbus-mpris");
    let svc = "org.mpris.MediaPlayer2.fleetpodstest";
    let (mock_addr, calls, playback) = (
        bus.address.clone(),
        Arc::new(Mutex::new(Vec::<String>::new())),
        Arc::new(Mutex::new("Playing".to_string())),
    );
    let (calls_bg, playback_bg) = (Arc::clone(&calls), Arc::clone(&playback));
    let (ready_tx, ready_rx) = mpsc::channel();
    let (cmd_tx, cmd_rx) = mpsc::channel::<&'static str>();

    let mock_thread = std::thread::spawn(move || {
        let mut ch = Channel::open_private(&mock_addr).unwrap();
        ch.register().unwrap();
        let conn = Connection::from(ch);
        conn.request_name(svc, false, true, false).unwrap();
        let _ = ready_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match cmd_rx.try_recv() {
                Ok("stop") => break,
                Ok(status) => {
                    *playback_bg.lock().unwrap() = status.into();
                    let changed = HashMap::from([(
                        "PlaybackStatus".to_string(),
                        Variant(status.to_string()),
                    )]);
                    let sig = Message::new_signal(
                        "/org/mpris/MediaPlayer2",
                        "org.freedesktop.DBus.Properties",
                        "PropertiesChanged",
                    )
                    .unwrap()
                    .append3(
                        "org.mpris.MediaPlayer2.Player",
                        changed,
                        Vec::<String>::new(),
                    );
                    let _ = conn.channel().send(sig);
                    conn.channel().flush();
                }
                Err(_) => {}
            }
            let _ = conn.channel().read_write(Some(Duration::from_millis(10)));
            while let Some(msg) = conn.channel().pop_message() {
                if msg.msg_type() != dbus::message::MessageType::MethodCall {
                    continue;
                }
                let member = msg.member().map(|m| m.to_string()).unwrap_or_default();
                let reply = match member.as_str() {
                    "Get" => {
                        msg.method_return().append1(Variant(playback_bg.lock().unwrap().clone()))
                    }
                    "Pause" | "Play" => {
                        calls_bg.lock().unwrap().push(member);
                        msg.method_return()
                    }
                    _ => msg.method_return(),
                };
                let _ = conn.channel().send(reply);
                conn.channel().flush();
            }
        }
    });

    ready_rx.recv_timeout(Duration::from_secs(2)).expect("mock MPRIS ready");
    let (tx, rx) = mpsc::channel();
    let mut handle = players::spawn_on_address(bus.address.clone(), tx).expect("spawn players");

    let wait_msg = |pred: fn(Input) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for D-Bus event");
            if rx.recv_timeout(rem).is_ok_and(pred) {
                return;
            }
        }
    };

    wait_msg(
        |i| matches!(i, Input::Players(l) if l.iter().any(|p| p.service == "org.mpris.MediaPlayer2.fleetpodstest" && p.playing)),
    );
    cmd_tx.send("Paused").unwrap();
    wait_msg(
        |i| matches!(i, Input::Player { service, playing: Some(false) } if service == "org.mpris.MediaPlayer2.fleetpodstest"),
    );
    cmd_tx.send("Stopped").unwrap();
    wait_msg(
        |i| matches!(i, Input::Player { service, playing: None } if service == "org.mpris.MediaPlayer2.fleetpodstest"),
    );

    handle.send(("Pause", vec![svc.into()]));
    handle.send(("Play", vec![svc.into()]));
    super::wait_until(Duration::from_secs(2), || {
        calls.lock().unwrap().as_slice() == ["Pause", "Play"]
    });

    handle.stop();
    let _ = cmd_tx.send("stop");
    mock_thread.join().unwrap();
}

#[test]
fn bluez_verified_message_rejects_spoofed_unicast_signal_on_real_dbus() {
    let bus = PrivateBus::start("dbus-spoof");
    let (daemon_conn, legit, attacker) = (bus.connect(), bus.connect(), bus.connect());
    let (daemon_u, legit_u) =
        (daemon_conn.unique_name().to_string(), legit.unique_name().to_string());
    daemon_conn
        .add_match_no_cb(
            &MatchRule::new_signal("org.freedesktop.login1.Manager", "PrepareForSleep").match_str(),
        )
        .unwrap();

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

    let (mut rejected_spoof, mut accepted_genuine) = (false, false);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !(rejected_spoof && accepted_genuine) {
        let _ = daemon_conn.channel().read_write(Some(Duration::from_millis(20)));
        while let Some(msg) = daemon_conn.channel().pop_message() {
            if msg.member().as_deref() != Some("PrepareForSleep") {
                continue;
            }
            let from = msg.sender().map(|s| s.to_string());
            let verified = VerifiedMessage::verify(msg, Some(&legit_u), Some(&legit_u), |_| false);
            if from.as_deref() == Some(&attacker.unique_name()) {
                assert!(verified.is_none());
                rejected_spoof = true;
            } else if from.as_deref() == Some(&legit_u) {
                assert!(matches!(bluez::interpret(verified.unwrap()), Some(Notice::Sleep(true))));
                accepted_genuine = true;
            }
        }
    }
    assert!(rejected_spoof && accepted_genuine);
}
