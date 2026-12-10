use fleetpods::fleet::members::{Fleet, GroupKey, Member};
use fleetpods::fleet::presence::{self, FleetKeys};
use fleetpods::fleet::roster::{self as roster_air, RosterFlag, Snapshot};
use fleetpods::fleet::route::{self as route_air, Answer, Kind, Phase};
use fleetpods::panel::ipc::Command;
use fleetpods::step::{Effect, Input};
use fleetpods::types::{Address, Clock, FleetId, UnixMs};
use fleetpods::Daemon;

use crate::support::{accessory, World};

#[test]
fn a29_the_panel_and_observer_drive_the_daemon_unchanged() {
    let mut w = World::pair();
    w.set_case(false);
    assert!(w.command("gram", "status").contains("\"schema_version\":1"));
    assert_eq!(w.command("gram", "activity").trim(), "accepted");
    assert_eq!(w.play("gram").trim(), "accepted");
    w.command("gram", "noise:anc");
    w.command("gram", "ear:both");
    w.run_for(12_000);
    w.invite("gram", "xps");
    w.run_for(12_000);
    w.submit("xps", "gram", "111111");
    w.run_for(12_000);
    assert!(w.status("xps")["fleet"]["code_attempt"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(w.phase("xps"), "incoming");
    assert_eq!(w.status("gram")["schema_version"], 1);
}

#[test]
fn a30_roster_and_route_run_both_directions() {
    let keys = FleetKeys { id: [3; 16], key: [0x11; 32] };
    let host = |m| Address::new([m, 2, 3, 4, 5, 6]).unwrap();
    let fleet = Fleet {
        id: FleetId::new([3; 16]),
        key: GroupKey::new([0x11; 32]),
        members: vec![
            Member { address: host(1), label: "gram".into() },
            Member { address: host(2), label: "xps".into() },
        ],
        removed: Default::default(),
    };
    let pods = Address::parse("A0:00:00:00:00:03").unwrap();
    let phone = Address::parse("28:02:2E:BF:7F:7D").unwrap();
    let aired = Clock::new(7_000, 1_700_000_006_000);

    for (req_b, help_b) in [(1u8, 2u8), (2, 1)] {
        let mut req = make_daemon(&fleet, pods, host(req_b), "requester", false);
        let mut help = make_daemon(&fleet, pods, host(help_b), "helper", true);
        let (hp, h_sess, h_at) = aired_presence(&mut help, &keys, host(req_b), aired);
        let (rp, _, r_at) = aired_presence(&mut req, &keys, host(help_b), aired);
        let at = if h_at.mono.0 > r_at.mono.0 { h_at } else { r_at };
        req.step(Input::Advertisement(hp), at);
        help.step(Input::Advertisement(rp), at);
        let roster = Snapshot {
            reporter: host(help_b),
            session: h_sess,
            sequence: 1,
            sent: at.unix,
            accessory: pods,
            peers: vec![host(help_b), phone],
            audio_source: Some(phone),
            last_use: UnixMs(at.unix.0 - 1),
            flag: RosterFlag::AudioIdle,
        };
        req.step(Input::Advertisement(roster_air::advertise(&roster, &keys).unwrap()), at);
        assert_eq!(req.status_value(at)["fleet"]["roster"]["peers"].as_array().unwrap().len(), 2);
        assert_eq!(req.handle(Command::Activity, at).as_deref(), Some("accepted\n"));
        let r_clock = Clock::new(at.mono.0 + 500, at.unix.0 + 500);
        let request =
            route_air::read(advertised_route(&req.step(Input::Tick, r_clock).effects), &keys)
                .unwrap();
        assert_eq!(request.kind, Kind::Request);
        let a_clock = Clock::new(r_clock.mono.0 + 500, r_clock.unix.0 + 500);
        let reply = help
            .step(Input::Advertisement(route_air::advertise(&request, &keys).unwrap()), a_clock);
        let admission = route_air::read(advertised_route(&reply.effects), &keys).unwrap();
        assert_eq!(admission.result, Answer::Ok);
        req.step(Input::Advertisement(route_air::advertise(&admission, &keys).unwrap()), a_clock);
        assert_ne!(req.routing().phase, Phase::WaitingAdmission);
    }
}

fn aired_presence(
    d: &mut Daemon,
    keys: &FleetKeys,
    listener: Address,
    mut at: Clock,
) -> (Vec<u8>, [u8; 16], Clock) {
    for _ in 0..20 {
        if let Some(bytes) = d.step(Input::Tick, at).effects.into_iter().find_map(|e| match e {
            Effect::Advertise(f) if f.first() == Some(&presence::SEALED_SESSION) => Some(f),
            _ => None,
        }) {
            let sight = presence::observe(&bytes, Some(listener), at.unix, Some(keys)).unwrap();
            return (bytes, sight.session.expect("routing session"), at);
        }
        at = Clock::new(at.mono.0 + 500, at.unix.0 + 500);
    }
    panic!("a sealed presence")
}

fn make_daemon(fleet: &Fleet, pods: Address, local: Address, name: &str, seat: bool) -> Daemon {
    let mut d = Daemon::new(name);
    d.set_local_address(Some(local));
    d.select_accessory(Some(pods));
    d.restore_fleet(fleet.clone());
    if seat {
        let now = Clock::new(1_000, 1_700_000_000_000);
        d.handle(Command::Connect, now);
        let gen = d.connection().generation;
        d.step(Input::ControlSocket { up: true, generation: gen }, now);
        for packet in [
            accessory::handshake_ack(),
            accessory::features_ack(),
            accessory::sample_battery(),
            accessory::sample_ears(),
        ] {
            d.step(Input::Accessory { generation: gen, packet }, now);
        }
    }
    d
}

fn advertised_route(effects: &[Effect]) -> &[u8] {
    effects
        .iter()
        .find_map(|e| match e {
            Effect::Advertise(b) if b.first() == Some(&route_air::VERSION) => Some(b.as_slice()),
            _ => None,
        })
        .expect("a routing advertisement")
}

#[test]
fn a31_disagreement_keeps_provenance_and_one_snapshot() {
    let mut w = World::pair();
    w.set_case(true);
    w.play("gram");
    w.settle();
    w.remote_playing("iphone");
    w.settle();
    let s = w.status("gram");
    assert_eq!(
        (&s["reported_ownership"], &s["audio_source_local"], &s["audio_owner"]["holder"]),
        (&0.into(), &0.into(), &"remote".into())
    );
    assert!(
        s["ownership_updated_ms"].as_u64().unwrap_or(0) > 0
            && s["source_updated_ms"].as_u64().unwrap_or(0) > 0
    );
    assert_eq!(w.holder("xps"), "remote");
    let again = w.status("gram");
    assert_eq!(
        (&again["audio_owner"], &again["reported_ownership"]),
        (&s["audio_owner"], &s["reported_ownership"])
    );
}

#[test]
fn a32_only_the_current_operation_moves() {
    let mut w = World::single();
    w.set_case(true);
    w.command("gram", "connect");
    w.fail_connect("gram");
    w.settle();
    assert_eq!(w.stage("gram"), "retrying");
    w.command("gram", "handoff:release");
    w.settle();
    w.command("gram", "connect");
    w.fail_connect("gram");
    w.settle();
    assert_eq!((w.stage("gram").as_str(), w.connect_attempts("gram")), ("retrying", 1));
    assert_eq!(w.status("gram")["control_connection"]["recovering"], true);
}
