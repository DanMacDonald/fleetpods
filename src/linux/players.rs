use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

use dbus::arg::{RefArg, Variant};
use dbus::blocking::Connection;
use dbus::message::Message;

use crate::audio::play::PlayerSeen;
use crate::linux::wake::Wake;
use crate::step::Input;

enum Job {
    Stop,
    Call(&'static str, Vec<String>),
}

pub struct Handle {
    jobs: Sender<Job>,
    wake: Wake,
    thread: Option<JoinHandle<()>>,
}

impl Handle {
    fn dispatch(&self, method: &'static str, names: Vec<String>) {
        if !names.is_empty() {
            let _ = self.jobs.send(Job::Call(method, names));
            self.wake.poke();
        }
    }

    pub fn pause(&self, names: Vec<String>) {
        self.dispatch("Pause", names);
    }

    pub fn play(&self, names: Vec<String>) {
        self.dispatch("Play", names);
    }

    pub fn stop(&mut self) {
        let _ = self.jobs.send(Job::Stop);
        self.wake.poke();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Known {
    service: String,
    playing: bool,
}

pub fn spawn(reports: Sender<Input>) -> Option<Handle> {
    spawn_with(reports, || crate::linux::bluez::open_bus(dbus::channel::BusType::Session))
}

pub fn spawn_on_address(address: String, reports: Sender<Input>) -> Option<Handle> {
    spawn_with(reports, move || crate::linux::bluez::open_bus_address(&address))
}

fn spawn_with(
    reports: Sender<Input>,
    open: impl FnOnce() -> Result<Connection, String> + Send + 'static,
) -> Option<Handle> {
    let (jobs_tx, jobs_rx) = mpsc::channel();
    let (wake, thread_wake) = Wake::pair().ok()?;
    let thread = std::thread::Builder::new()
        .name("fleetpods-mpris".into())
        .spawn(move || {
            if let Ok(bus) = open() {
                run(bus, jobs_rx, reports, thread_wake);
            }
        })
        .ok()?;
    Some(Handle { jobs: jobs_tx, wake, thread: Some(thread) })
}

fn run(bus: Connection, jobs: Receiver<Job>, reports: Sender<Input>, wake: Wake) {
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
        let mut waiting = [
            libc::pollfd { fd: wake.raw(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd, events: libc::POLLIN, revents: 0 },
        ];
        let _ = unsafe { libc::poll(waiting.as_mut_ptr(), 2, -1) };
        wake.drain();
        if !drain_jobs(&jobs, &bus) {
            break;
        }
        if waiting[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) == 0 {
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

fn drain_jobs(jobs: &Receiver<Job>, bus: &Connection) -> bool {
    loop {
        match jobs.try_recv() {
            Ok(Job::Stop) | Err(mpsc::TryRecvError::Disconnected) => return false,
            Ok(Job::Call(method, names)) => {
                for svc in names {
                    let proxy =
                        bus.with_proxy(&svc, "/org/mpris/MediaPlayer2", Duration::from_millis(200));
                    eprintln!("fleetpodsd: media command source=fleetpods player={svc:?} method={method} sent");
                    match proxy.method_call::<(), _, _, _>(
                        "org.mpris.MediaPlayer2.Player",
                        method,
                        (),
                    ) {
                        Ok(()) => eprintln!(
                            "fleetpodsd: media command player={svc:?} method={method} accepted"
                        ),
                        Err(e) => eprintln!(
                            "fleetpodsd: media command player={svc:?} method={method} failed: {e}"
                        ),
                    }
                }
            }
            Err(mpsc::TryRecvError::Empty) => return true,
        }
    }
}

fn startup(bus: &Connection, players: &mut HashMap<String, Known>) -> Option<Vec<PlayerSeen>> {
    let proxy =
        bus.with_proxy("org.freedesktop.DBus", "/org/freedesktop/DBus", Duration::from_millis(200));
    let (names,): (Vec<String>,) =
        proxy.method_call("org.freedesktop.DBus", "ListNames", ()).ok()?;
    let mut seen = Vec::new();
    for name in names.into_iter().filter(|n| n.starts_with("org.mpris.MediaPlayer2.")) {
        let Some((owner, playing)) = name_owner(bus, &name).zip(status(bus, &name)) else {
            continue;
        };
        eprintln!("fleetpodsd: media snapshot source=mpris player={name:?} playing={playing}");
        players.insert(owner, Known { service: name.clone(), playing });
        seen.push(PlayerSeen { service: name, playing });
    }
    seen.sort_by(|l, r| l.service.cmp(&r.service));
    Some(seen)
}

fn apply(
    bus: &Connection,
    reports: &Sender<Input>,
    players: &mut HashMap<String, Known>,
    msg: Message,
) {
    let iface = msg.interface().map(|v| v.to_string()).unwrap_or_default();
    let member = msg.member().map(|v| v.to_string()).unwrap_or_default();
    if iface == "org.freedesktop.DBus" && member == "NameOwnerChanged" {
        let Ok((name, _old, new)) = msg.read3::<String, String, String>() else { return };
        if !name.starts_with("org.mpris.MediaPlayer2.") {
            return;
        }
        if new.is_empty() {
            if let Some(owner) =
                players.iter().find(|(_, k)| k.service == name).map(|(o, _)| o.clone())
            {
                players.remove(&owner);
                eprintln!("fleetpodsd: media event source=mpris player={name:?} removed");
                let _ = reports.send(Input::Player { service: name, playing: None });
            }
        } else if let Some(playing) = status(bus, &name) {
            eprintln!("fleetpodsd: media snapshot source=mpris player={name:?} playing={playing}");
            players.insert(new, Known { service: name.clone(), playing });
            let _ = reports.send(Input::Player { service: name, playing: Some(playing) });
        }
        return;
    }
    if iface != "org.freedesktop.DBus.Properties" || member != "PropertiesChanged" {
        return;
    }
    let Some(sender) = msg.sender().map(|s| s.to_string()) else { return };
    let Some(known) = players.get_mut(&sender) else { return };
    let Ok((pi, changed)) = msg.read2::<String, HashMap<String, Variant<Box<dyn RefArg>>>>() else {
        return;
    };
    if pi != "org.mpris.MediaPlayer2.Player" {
        return;
    }
    if let Some(vol) = changed.get("Volume").and_then(|v| v.0.as_f64()) {
        eprintln!("fleetpodsd: media event source=mpris player={:?} volume={vol}", known.service);
    }
    let Some(state) = changed.get("PlaybackStatus").and_then(|v| v.0.as_str()) else { return };
    eprintln!(
        "fleetpodsd: media event source=mpris player={:?} playback={state:?} previous_playing={}",
        known.service, known.playing
    );
    let playing = state == "Playing";
    if known.playing != playing {
        known.playing = playing;
        let _ =
            reports.send(Input::Player { service: known.service.clone(), playing: Some(playing) });
    }
}

fn name_owner(bus: &Connection, name: &str) -> Option<String> {
    bus.with_proxy("org.freedesktop.DBus", "/org/freedesktop/DBus", Duration::from_millis(80))
        .method_call::<(String,), _, _, _>("org.freedesktop.DBus", "GetNameOwner", (name,))
        .ok()
        .map(|(o,)| o)
}

fn status(bus: &Connection, name: &str) -> Option<bool> {
    bus.with_proxy(name, "/org/mpris/MediaPlayer2", Duration::from_millis(80))
        .method_call::<(Variant<String>,), _, _, _>(
            "org.freedesktop.DBus.Properties",
            "Get",
            ("org.mpris.MediaPlayer2.Player", "PlaybackStatus"),
        )
        .ok()
        .map(|(v,)| v.0 == "Playing")
}
