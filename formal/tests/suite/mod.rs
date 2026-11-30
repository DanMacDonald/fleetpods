use std::fmt::Debug;
use std::hash::Hash;

use fleetpods::types::Address;
use stateright::{Checker, Model};

macro_rules! prop {
    ($name:expr, |$s:ident| $body:expr $(,)?) => {
        stateright::Property::<Self>::always($name, |_, $s| $body)
    };
}

mod audio_recovery;
mod bluez_adv;
mod fleet_handoff;
mod pods_lifecycle;
mod session_ownership;
mod suspend_wake;

pub fn addr(bytes: [u8; 6]) -> Address {
    Address::new(bytes).unwrap()
}

pub fn accessory() -> Address {
    addr([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01])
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
