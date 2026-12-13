use std::fmt::Debug;
use std::hash::Hash;

use fleetpods::audio::route::{Card, Graph, LiveStream, Sink};
use fleetpods::pods::link::Connection;
use fleetpods::types::{Address, MonoMs};
use stateright::{Checker, Model};

macro_rules! prop {
    ($name:expr, |$s:ident| $body:expr $(,)?) => {
        stateright::Property::<Self>::always($name, |_, $s| $body)
    };
}

macro_rules! suite_tests {
    ($name:expr, $model:ident, [$(($bug:expr, $prop:expr $(,)?)),* $(,)?]) => {
        #[test]
        fn production() {
            crate::suite::verify($name, $model(Bug::None));
        }

        #[test]
        fn replays() {
            crate::suite::replay($name, [$(($bug, $prop, $model($bug))),*]);
        }
    };
}

mod apple_reconnect;
mod audio_recovery;
mod bluez_adv;
mod fleet_authority;
mod fleet_handoff;
mod fleet_roster;
mod pods_lifecycle;
mod session_ownership;
mod stem_pause_handoff;
mod suspend_wake;

pub fn addr(bytes: [u8; 6]) -> Address {
    Address::new(bytes).unwrap()
}

pub fn host(n: u8) -> Address {
    addr([n * 0x10, 0, 0, 0, 0, n])
}

pub fn accessory() -> Address {
    addr([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01])
}

pub fn ready_conn(now: MonoMs) -> Connection {
    let mut c = Connection::default();
    let _ = c.claim(now);
    let gen = c.generation;
    c.bluez = Some(true);
    c.note_socket(true, gen);
    assert!(c.mark_ready(gen));
    c
}

pub fn pods_graph(
    pods_sink: &str,
    speakers: &str,
    profile: &str,
    default_on_pods: bool,
    has_pods: bool,
    include_speakers: bool,
    stream: Option<LiveStream>,
) -> Graph {
    let acc = accessory();
    let mut sinks = Vec::new();
    if include_speakers {
        sinks.push(Sink { name: speakers.into(), address: None, profile: None });
    }
    if has_pods {
        sinks.push(Sink {
            name: pods_sink.into(),
            address: Some(acc),
            profile: Some(profile.into()),
        });
    }
    Graph {
        default_sink: if default_on_pods { pods_sink } else { speakers }.into(),
        sinks,
        streams: stream.into_iter().collect(),
        cards: has_pods
            .then(|| Card {
                name: "bluez_card.AA_BB_CC_DD_EE_01".into(),
                address: Some(acc),
                profiles: vec![profile.into()],
                active: Some(profile.into()),
            })
            .into_iter()
            .collect(),
    }
}

fn threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

pub fn verify<M>(name: &str, model: M)
where
    M: Model + Send + Sync + 'static,
    M::State: Clone + Debug + Eq + Hash + Send + Sync,
    M::Action: Clone + Debug + Eq + Hash + Send + Sync,
{
    let checker = model.checker().threads(threads()).spawn_bfs().join();
    checker.assert_properties();
    eprintln!(
        "{name}: verified {} unique states ({} total)",
        checker.unique_state_count(),
        checker.state_count()
    );
}

pub fn replay<M, B>(name: &str, cases: impl IntoIterator<Item = (B, &'static str, M)>)
where
    M: Model + Send + Sync + 'static,
    M::State: Clone + Debug + Eq + Hash + Send + Sync,
    M::Action: Clone + Debug + Eq + Hash + Send + Sync,
    B: Debug,
{
    for (bug, prop, model) in cases {
        let checker = model.checker().threads(threads()).spawn_bfs().join();
        let path = checker
            .discovery(prop)
            .unwrap_or_else(|| panic!("expected counterexample for {bug:?} on {prop:?}"));
        eprintln!("{name} negative test {bug:?}: caught in {} steps", path.into_actions().len());
    }
}
