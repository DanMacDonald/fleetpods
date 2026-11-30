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
        let stdout = child.stdout.take().expect("dbus-daemon stdout");
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).expect("read dbus address");
        let address = line.trim().to_string();
        assert!(address.starts_with("unix:"), "unexpected dbus address: {address:?}");
        Self { child, address, _sandbox: sandbox }
    }

    fn connect(&self) -> Connection {
        let mut channel = Channel::open_private(&self.address).expect("open private dbus");
        channel.register().expect("register private dbus");
        Connection::from(channel)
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
    let service_name = "org.mpris.MediaPlayer2.fleetpodstest";

    // Run a real MPRIS player responder on a background thread on the private bus.
    let mock_addr = bus.address.clone();
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let calls_bg = Arc::clone(&calls);
    let playback = Arc::new(Mutex::new("Playing".to_string()));
    let playback_bg = Arc::clone(&playback);
    let (ready_tx, ready_rx) = mpsc::channel();
    let (cmd_tx, cmd_rx) = mpsc::channel::<&'static str>();

    let mock_thread = std::thread::spawn(move || {
        let mut channel = Channel::open_private(&mock_addr).expect("mock open");
        channel.register().expect("mock register");
        let conn = Connection::from(channel);
        conn.request_name(service_name, false, true, false).expect("request MPRIS name");
        let _ = ready_tx.send(());

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    "stop" => break,
                    status => {
                        *playback_bg.lock().unwrap() = status.to_string();
                        let mut changed: HashMap<String, Variant<String>> = HashMap::new();
                        changed.insert("PlaybackStatus".into(), Variant(status.to_string()));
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
                }
            }
            let _ = conn.channel().read_write(Some(Duration::from_millis(10)));
            while let Some(msg) = conn.channel().pop_message() {
                if msg.msg_type() != dbus::message::MessageType::MethodCall {
                    continue;
                }
                let member = msg.member().map(|m| m.to_string()).unwrap_or_default();
                let reply = match member.as_str() {
                    "Get" => {
                        let status = playback_bg.lock().unwrap().clone();
                        msg.method_return().append1(Variant(status))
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

    let (reports_tx, reports_rx) = mpsc::channel();
    let mut handle =
        players::spawn_on_address(bus.address.clone(), reports_tx).expect("spawn players worker");

    // 1. Startup snapshot must discover our mock MPRIS player as Playing.
    let initial = recv_players(&reports_rx, Duration::from_secs(2), |list| {
        list.iter().any(|p| p.service == service_name && p.playing)
    });
    assert!(initial.iter().any(|p| p.service == service_name && p.playing));

    // 2. Real D-Bus PropertiesChanged ("Paused") must propagate to Input::Player.
    cmd_tx.send("Paused").unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for Input::Player(Paused)");
        if let Ok(Input::Player { service, playing }) = reports_rx.recv_timeout(remaining) {
            if service == service_name && playing == Some(false) {
                break;
            }
        }
    }

    // 3. Real Pause and Play commands must be delivered over D-Bus to the mock player.
    handle.pause(vec![service_name.to_string()]);
    handle.play(vec![service_name.to_string()]);

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if calls.lock().unwrap().as_slice() == ["Pause", "Play"] {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "expected Pause+Play D-Bus calls, saw {:?}",
            calls.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    handle.stop();
    let _ = cmd_tx.send("stop");
    mock_thread.join().unwrap();
}

#[test]
fn bluez_verified_message_rejects_spoofed_unicast_signal_on_real_dbus() {
    let bus = PrivateBus::start("dbus-spoof");
    let daemon_conn = bus.connect();
    let legit_owner = bus.connect();
    let attacker = bus.connect();

    let daemon_unique = daemon_conn.unique_name().to_string();
    let bluez_unique = legit_owner.unique_name().to_string();
    let login1_unique = legit_owner.unique_name().to_string();

    // Listen on daemon_conn for any PropertiesChanged or PrepareForSleep signals.
    let rule = MatchRule::new_signal("org.freedesktop.login1.Manager", "PrepareForSleep");
    daemon_conn.add_match_no_cb(&rule.match_str()).expect("add match");

    // Attacker sends a unicast spoofed PrepareForSleep directly to daemon_conn.
    let mut spoofed = Message::new_signal(
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
        "PrepareForSleep",
    )
    .unwrap()
    .append1(true);
    spoofed.set_destination(Some(daemon_unique.clone().into()));
    attacker.channel().send(spoofed).expect("send spoofed");
    attacker.channel().flush();

    // Legit owner sends a genuine PrepareForSleep.
    let mut genuine = Message::new_signal(
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
        "PrepareForSleep",
    )
    .unwrap()
    .append1(true);
    genuine.set_destination(Some(daemon_unique.into()));
    legit_owner.channel().send(genuine).expect("send genuine");
    legit_owner.channel().flush();

    let mut rejected_spoof = false;
    let mut accepted_genuine = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !(rejected_spoof && accepted_genuine) {
        let _ = daemon_conn.channel().read_write(Some(Duration::from_millis(20)));
        while let Some(msg) = daemon_conn.channel().pop_message() {
            if msg.member().as_deref() != Some("PrepareForSleep") {
                continue;
            }
            let sender = msg.sender().map(|s| s.to_string());
            let verified =
                VerifiedMessage::verify(msg, Some(&bluez_unique), Some(&login1_unique), |_| false);
            if sender.as_deref() == Some(&attacker.unique_name()) {
                assert!(verified.is_none(), "spoofed unicast PrepareForSleep must be rejected");
                rejected_spoof = true;
            } else if sender.as_deref() == Some(&login1_unique) {
                let verified = verified.expect("genuine PrepareForSleep must pass verify");
                assert!(matches!(bluez::interpret(verified), Some(Notice::Sleep(true))));
                accepted_genuine = true;
            }
        }
    }
    assert!(rejected_spoof, "never received attacker unicast signal");
    assert!(accepted_genuine, "never received genuine signal");
}

fn recv_players(
    rx: &mpsc::Receiver<Input>,
    timeout: Duration,
    mut pred: impl FnMut(&[fleetpods::audio::play::PlayerSeen]) -> bool,
) -> Vec<fleetpods::audio::play::PlayerSeen> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for expected Input::Players");
        if let Ok(Input::Players(list)) = rx.recv_timeout(remaining) {
            if pred(&list) {
                return list;
            }
        }
    }
}
