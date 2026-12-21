use crate::audio::play::PlayerSeen;
use crate::linux::bluez::{self, Props};
use crate::linux::os::{poll_in_or_wake, wait_retry, Wake, WakingSender, Worker};
use crate::step::Input;
use dbus::blocking::stdintf::org_freedesktop_dbus::Properties;
use dbus::{blocking::Connection, message::Message};
use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;
pub type Handle = Worker<(&'static str, Vec<String>)>;
type Players = HashMap<String, (String, bool)>;
const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
const MPRIS_PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";
fn spawn_with(
    rep: WakingSender<Input>,
    f: impl Fn() -> Option<Connection> + Send + 'static,
) -> Option<Handle> {
    Worker::spawn("fleetpods-mpris", move |jobs, wake| loop {
        if f().is_some_and(|bus| run(bus, &jobs, &rep, &wake))
            || !wait_retry(&jobs, &wake, Duration::from_secs(2), |_| {})
        {
            break;
        }
    })
}
pub fn spawn(reports: WakingSender<Input>) -> Option<Handle> {
    spawn_with(reports, || bluez::open_bus(dbus::channel::BusType::Session).ok())
}
pub fn spawn_on_address(addr: String, reports: WakingSender<Input>) -> Option<Handle> {
    spawn_with(reports, move || {
        let mut ch = dbus::channel::Channel::open_private(&addr).ok()?;
        ch.register().ok()?;
        Some(bluez::finish_bus(ch))
    })
}
fn run(
    bus: Connection,
    jobs: &Receiver<Option<(&'static str, Vec<String>)>>,
    rep: &WakingSender<Input>,
    wake: &Wake,
) -> bool {
    for r in [
        "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0namespace='org.mpris.MediaPlayer2'",
        "type='signal',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',path='/org/mpris/MediaPlayer2',arg0='org.mpris.MediaPlayer2.Player'",
    ] {
        ret!(bus.add_match_no_cb(r).is_err(), false);
    }
    let mut players = HashMap::new();
    if let Some(seen) = startup(&bus, &mut players) {
        let _ = rep.send(Input::Players(seen));
    }
    let fd = bus.channel().watch().fd;
    loop {
        loop {
            match jobs.try_recv() {
                Ok(None) | Err(mpsc::TryRecvError::Disconnected) => return true,
                Ok(Some((m, names))) => names.into_iter().for_each(|svc| {
                    let p = bus.with_proxy(&svc, MPRIS_PATH, Duration::from_millis(200));
                    let _ = p.method_call::<(), _, _, _>(MPRIS_PLAYER, m, ());
                }),
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        let ready = poll_in_or_wake(fd, Some(wake.raw()), -1).unwrap_or(false);
        wake.drain();
        if ready {
            ret!(bus.channel().read_write(Some(Duration::ZERO)).is_err(), false);
            while let Some(msg) = bus.channel().pop_message() {
                apply(&bus, rep, &mut players, msg);
            }
        }
    }
}
fn startup(bus: &Connection, players: &mut Players) -> Option<Vec<PlayerSeen>> {
    let (names,): (Vec<String>,) = bus
        .with_proxy("org.freedesktop.DBus", "/org/freedesktop/DBus", Duration::from_millis(200))
        .method_call("org.freedesktop.DBus", "ListNames", ())
        .ok()?;
    let mut seen: Vec<_> = names
        .into_iter()
        .filter(|n| n.starts_with(MPRIS_PREFIX))
        .filter_map(|service| {
            let (owner, playing) =
                bluez::name_owner(bus, &service, 80).zip(status(bus, &service))?;
            players.insert(owner, (service.clone(), playing));
            Some(PlayerSeen { service, playing })
        })
        .collect();
    seen.sort_by(|l, r| l.service.cmp(&r.service));
    Some(seen)
}
fn apply(bus: &Connection, rep: &WakingSender<Input>, players: &mut Players, msg: Message) {
    match (msg.interface().as_deref(), msg.member().as_deref()) {
        (Some("org.freedesktop.DBus"), Some("NameOwnerChanged")) => {
            let Ok((service, _, new)) = msg.read3::<String, String, String>() else { return };
            ret!(!service.starts_with(MPRIS_PREFIX));
            if new.is_empty() {
                let n = players.len();
                players.retain(|_, (s, _)| *s != service);
                if players.len() < n {
                    let _ = rep.send(Input::Player { service, playing: None });
                }
            } else if let Some(playing) = status(bus, &service) {
                players.insert(new, (service.clone(), playing));
                let _ = rep.send(Input::Player { service, playing: Some(playing) });
            }
        }
        (Some("org.freedesktop.DBus.Properties"), Some("PropertiesChanged")) => {
            let Some((service, was)) = msg.sender().and_then(|s| players.get_mut(&*s)) else {
                return;
            };
            let Ok((pi, changed)) = msg.read2::<String, Props>() else { return };
            ret!(pi != MPRIS_PLAYER);
            let playing = match changed.get("PlaybackStatus").and_then(|v| v.0.as_str()) {
                Some("Playing") => Some(true),
                Some("Paused") => Some(false),
                Some("Stopped") => None,
                _ => return,
            };
            if playing != Some(*was) {
                *was = playing == Some(true);
                let _ = rep.send(Input::Player { service: service.clone(), playing });
            }
        }
        _ => {}
    }
}
fn status(bus: &Connection, name: &str) -> Option<bool> {
    bus.with_proxy(name, MPRIS_PATH, Duration::from_millis(80))
        .get::<String>(MPRIS_PLAYER, "PlaybackStatus")
        .ok()
        .map(|v| v == "Playing")
}
