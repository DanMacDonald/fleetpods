use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use dbus::blocking::stdintf::org_freedesktop_dbus::Properties;
use dbus::blocking::Connection;
use dbus::message::Message;

use crate::audio::play::PlayerSeen;
use crate::linux::bluez::{self, Props};
use crate::linux::os::{poll_in_or_wake, Wake, Worker};
use crate::step::Input;

pub type Handle = Worker<(&'static str, Vec<String>)>;

pub fn spawn(reports: Sender<Input>) -> Option<Handle> {
    Worker::spawn("fleetpods-mpris", move |jobs, wake| {
        if let Ok(bus) = bluez::open_bus(dbus::channel::BusType::Session) {
            run(bus, jobs, reports, wake);
        }
    })
}

pub fn spawn_on_address(address: String, reports: Sender<Input>) -> Option<Handle> {
    Worker::spawn("fleetpods-mpris", move |jobs, wake| {
        if let Ok(mut ch) = dbus::channel::Channel::open_private(&address) {
            if ch.register().is_ok() {
                run(bluez::finish_bus(ch), jobs, reports, wake);
            }
        }
    })
}

fn run(
    bus: Connection,
    jobs: Receiver<Option<(&'static str, Vec<String>)>>,
    reports: Sender<Input>,
    wake: Wake,
) {
    for rule in [
        "type='signal',interface='org.freedesktop.DBus',member='NameOwnerChanged'",
        "type='signal',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged'",
    ] {
        if bus.add_match_no_cb(rule).is_err() {
            return;
        }
    }
    let mut players = HashMap::new();
    if let Some(seen) = startup(&bus, &mut players) {
        let _ = reports.send(Input::Players(seen));
    }
    let fd = bus.channel().watch().fd;
    loop {
        if !drain_jobs(&jobs, &bus) {
            break;
        }
        let ready = poll_in_or_wake(fd, Some(wake.raw()), -1).unwrap_or(false);
        wake.drain();
        if !drain_jobs(&jobs, &bus) {
            break;
        }
        if !ready {
            continue;
        }
        if bus.channel().read_write(Some(Duration::ZERO)).is_err() {
            break;
        }
        while let Some(msg) = bus.channel().pop_message() {
            apply(&bus, &reports, &mut players, msg);
        }
    }
}

fn drain_jobs(jobs: &Receiver<Option<(&'static str, Vec<String>)>>, bus: &Connection) -> bool {
    loop {
        match jobs.try_recv() {
            Ok(None) | Err(mpsc::TryRecvError::Disconnected) => return false,
            Ok(Some((method, names))) => {
                for svc in names {
                    let proxy =
                        bus.with_proxy(&svc, "/org/mpris/MediaPlayer2", Duration::from_millis(200));
                    let _ = proxy.method_call::<(), _, _, _>(
                        "org.mpris.MediaPlayer2.Player",
                        method,
                        (),
                    );
                }
            }
            Err(mpsc::TryRecvError::Empty) => return true,
        }
    }
}

fn startup(
    bus: &Connection,
    players: &mut HashMap<String, (String, bool)>,
) -> Option<Vec<PlayerSeen>> {
    let (names,): (Vec<String>,) = bus
        .with_proxy("org.freedesktop.DBus", "/org/freedesktop/DBus", Duration::from_millis(200))
        .method_call("org.freedesktop.DBus", "ListNames", ())
        .ok()?;
    let mut seen = Vec::new();
    for service in names.into_iter().filter(|n| n.starts_with("org.mpris.MediaPlayer2.")) {
        let Some((owner, playing)) =
            bluez::name_owner(bus, &service, 80).zip(status(bus, &service))
        else {
            continue;
        };
        players.insert(owner, (service.clone(), playing));
        seen.push(PlayerSeen { service, playing });
    }
    seen.sort_by(|l, r| l.service.cmp(&r.service));
    Some(seen)
}

fn apply(
    bus: &Connection,
    reports: &Sender<Input>,
    players: &mut HashMap<String, (String, bool)>,
    msg: Message,
) {
    match (msg.interface().as_deref(), msg.member().as_deref()) {
        (Some("org.freedesktop.DBus"), Some("NameOwnerChanged")) => {
            let Ok((service, _old, new)) = msg.read3::<String, String, String>() else { return };
            if !service.starts_with("org.mpris.MediaPlayer2.") {
                return;
            }
            if new.is_empty() {
                if let Some(o) =
                    players.iter().find(|(_, (s, _))| s == &service).map(|(o, _)| o.clone())
                {
                    players.remove(&o);
                    let _ = reports.send(Input::Player { service, playing: None });
                }
            } else if let Some(playing) = status(bus, &service) {
                players.insert(new, (service.clone(), playing));
                let _ = reports.send(Input::Player { service, playing: Some(playing) });
            }
        }
        (Some("org.freedesktop.DBus.Properties"), Some("PropertiesChanged")) => {
            let Some(sender) = msg.sender() else { return };
            let Some((service, was)) = players.get_mut(&*sender) else { return };
            let Ok((pi, changed)) = msg.read2::<String, Props>() else { return };
            if pi != "org.mpris.MediaPlayer2.Player" {
                return;
            }
            let Some(state) = changed.get("PlaybackStatus").and_then(|v| v.0.as_str()) else {
                return;
            };
            let playing = match state {
                "Playing" => Some(true),
                "Paused" => Some(false),
                // A stopped item is gone, even if the player is still on the bus.
                "Stopped" => None,
                _ => return,
            };
            if playing != Some(*was) {
                *was = playing == Some(true);
                let _ = reports.send(Input::Player { service: service.clone(), playing });
            }
        }
        _ => {}
    }
}

fn status(bus: &Connection, name: &str) -> Option<bool> {
    bus.with_proxy(name, "/org/mpris/MediaPlayer2", Duration::from_millis(80))
        .get::<String>("org.mpris.MediaPlayer2.Player", "PlaybackStatus")
        .ok()
        .map(|v| v == "Playing")
}
