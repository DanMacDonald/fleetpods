use fleetpods::audio::route::{Card, Graph, LiveStream, Output};
use fleetpods::pods::link::Connection;
use fleetpods::types::{Address, MonoMs};
use stateright::{Checker, Model, Property};
use std::fmt::Debug;
use std::hash::Hash;
macro_rules! bugs {
    ($($v:ident),* $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        enum Bug { None, $($v),* }
    };
}
macro_rules! state {
    (viol $name:ident { $($tt:tt)* }) => {
        #[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
        struct $name { $($tt)* viol: u8 }
        impl crate::suite::Viol for $name { fn viol(&self) -> u8 { self.viol } }
    };
    ($(#[$a:meta])* $name:ident { $($tt:tt)* }) => {
        #[derive(Clone, Debug, Default, PartialEq, Eq, Hash)] $(#[$a])*
        struct $name { $($tt)* }
        impl crate::suite::Viol for $name {}
    };
}
macro_rules! acts {
    ($(#[$a:meta])* $name:ident { $($tt:tt)* }) => {
        #[derive(Clone, Debug, PartialEq, Eq, Hash)] $(#[$a])*
        enum $name { $($tt)* }
    };
}
macro_rules! push_if {
    ($out:expr $(,)?) => {};
    ($out:expr, $c:expr => [$($a:expr),* $(,)?] $(, $($rest:tt)*)?) => {
        if $c { $out.extend([$($a),*]); }
        push_if!($out $(, $($rest)*)?);
    };
    ($out:expr, $c:expr => $a:expr $(, $($rest:tt)*)?) => {
        if $c { $out.push($a); }
        push_if!($out $(, $($rest)*)?);
    };
}
macro_rules! prop {
    ($name:expr, |$s:ident| $body:expr $(,)?) => {
        stateright::Property::<crate::suite::Run<Self>>::always($name, |_, $s| $body)
    };
    ($name:expr, |$m:ident, $s:ident| $body:expr $(,)?) => {
        stateright::Property::<crate::suite::Run<Self>>::always($name, |m, $s| {
            let $m = m.0;
            $body
        })
    };
}
macro_rules! suite_tests {
    ($name:expr, [$($bug:ident => $i:expr),* $(,)?]) => {
        #[test]
        fn production() { crate::suite::verify($name, Bug::None); }
        #[test]
        fn replays() { crate::suite::replay($name, [$((P[$i], Bug::$bug)),*]); }
    };
    ($name:expr, $wrap:ident, $p:ident, [$($bug:ident => $i:expr),* $(,)?]) => {
        #[test]
        fn production() { crate::suite::verify($name, $wrap(Bug::None)); }
        #[test]
        fn replays() { crate::suite::replay($name, [$(($p[$i], $wrap(Bug::$bug))),*]); }
    };
}
mod apple_reconnect;
mod audio_recovery;
mod bluez_adv;
mod fleet_authority;
mod fleet_handoff;
mod fleet_roster;
mod mpris_ear_hold;
mod pods_lifecycle;
mod session_ownership;
mod stem_pause_handoff;
mod suspend_wake;
mod wear_telemetry;
pub type Props<T> = Vec<Property<Run<T>>>;
pub struct Run<T>(pub T);
pub trait Viol {
    fn viol(&self) -> u8 {
        0
    }
}
pub trait Spec: Copy + Send + Sync + 'static {
    type State: Clone + Debug + Default + Eq + Hash + Send + Sync + Viol + 'static;
    type Action: Clone + Debug + Eq + Hash + Send + Sync + 'static;
    const PROPS: &'static [&'static str] = &[];
    fn init(self) -> Vec<Self::State> {
        vec![Self::State::default()]
    }
    fn actions(self, s: &Self::State, out: &mut Vec<Self::Action>);
    fn step(self, s: &mut Self::State, act: Self::Action) -> Option<()>;
    fn extra_props(self) -> Props<Self> {
        Vec::new()
    }
}
impl<T: Spec> Model for Run<T> {
    type State = T::State;
    type Action = T::Action;
    fn init_states(&self) -> Vec<Self::State> {
        self.0.init()
    }
    fn actions(&self, s: &Self::State, out: &mut Vec<Self::Action>) {
        self.0.actions(s, out)
    }
    fn next_state(&self, s: &Self::State, act: Self::Action) -> Option<Self::State> {
        let mut next = s.clone();
        self.0.step(&mut next, act)?;
        Some(next)
    }
    fn properties(&self) -> Vec<Property<Self>> {
        fn bit<T: Spec, const B: u8>(_: &Run<T>, s: &T::State) -> bool {
            (s.viol() & (1 << B)) == 0
        }
        const FNS_LEN: usize = 8;
        let fns: [fn(&Self, &T::State) -> bool; FNS_LEN] = [
            bit::<T, 0>,
            bit::<T, 1>,
            bit::<T, 2>,
            bit::<T, 3>,
            bit::<T, 4>,
            bit::<T, 5>,
            bit::<T, 6>,
            bit::<T, 7>,
        ];
        T::PROPS
            .iter()
            .enumerate()
            .map(|(i, &n)| Property::always(n, fns[i]))
            .chain(self.0.extra_props())
            .collect()
    }
}
pub fn addr(bytes: [u8; 6]) -> Address {
    Address::new(bytes).unwrap()
}
pub fn host(n: u8) -> Address {
    addr([n * 0x10, 0, 0, 0, 0, n])
}
pub fn accessory() -> Address {
    addr([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01])
}
pub fn guard(cond: bool) -> Option<()> {
    cond.then_some(())
}
pub fn make_ready(c: &mut Connection) -> bool {
    let gen = c.generation;
    c.bluez = Some(true);
    c.note_socket(true, gen);
    c.mark_ready(gen)
}
pub fn drop_link(c: &mut Connection) {
    let gen = c.generation;
    c.note_socket(false, gen);
    c.bluez = Some(false);
}
pub fn ready_conn(now: MonoMs) -> Connection {
    let mut c = Connection::default();
    let _ = c.claim(now);
    assert!(make_ready(&mut c));
    c
}
pub fn pods_graph(
    [pods, spk, prof]: [&str; 3],
    [def, has, inc]: [bool; 3],
    stream: Option<LiveStream>,
) -> Graph {
    let (acc, mut sinks) = (accessory(), Vec::new());
    push_if!(sinks,
        inc => Output::simple(spk, None, None),
        has => Output::simple(pods, Some(acc), Some(prof.into())),
    );
    Graph {
        default_sink: if def { pods } else { spk }.into(),
        sinks,
        streams: stream.into_iter().collect(),
        cards: has
            .then(|| Card {
                name: "bluez_card.AA_BB_CC_DD_EE_01".into(),
                address: Some(acc),
                profiles: vec![prof.into()],
                active: Some(prof.into()),
            })
            .into_iter()
            .collect(),
    }
}
fn threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}
pub fn verify<T: Spec>(name: &str, spec: T) {
    let c = Run(spec).checker().threads(threads()).spawn_bfs().join();
    c.assert_properties();
    eprintln!("{name}: verified {} unique ({} total)", c.unique_state_count(), c.state_count());
}
pub fn replay<T: Spec + Debug>(name: &str, cases: impl IntoIterator<Item = (&'static str, T)>) {
    for (prop, spec) in cases {
        let c = Run(spec).checker().threads(threads()).spawn_bfs().join();
        let path = c
            .discovery(prop)
            .unwrap_or_else(|| panic!("expected counterexample for {spec:?} on {prop:?}"));
        eprintln!("{name} negative test {spec:?}: caught in {} steps", path.into_actions().len());
    }
}
