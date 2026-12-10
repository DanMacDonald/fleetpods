use std::collections::BTreeMap;

use super::crypto::{fresh_within, FleetKeys, Reader, ROSTER_DOMAIN};
use super::presence::SKEW_MS;
use crate::types::{Address, Clock, MonoMs, UnixMs};

pub const VERSION: u8 = 7;
pub const FLAGGED: u8 = 8;
pub const LEGACY: u8 = 6;
pub const LIFETIME_MS: u64 = 15_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum RosterFlag {
    #[default]
    Plain = 0,
    Pending = 1,
    AudioIdle = 2,
    Intent = 3,
}

impl RosterFlag {
    pub const fn is_pending(self) -> bool {
        matches!(self, Self::Pending)
    }
    pub const fn is_audio_idle(self) -> bool {
        matches!(self, Self::AudioIdle)
    }
    pub const fn is_intent(self) -> bool {
        matches!(self, Self::Intent)
    }
}

pub struct Snapshot {
    pub reporter: Address,
    pub session: [u8; 16],
    pub sequence: u64,
    pub sent: UnixMs,
    pub accessory: Address,
    pub peers: Vec<Address>,
    pub audio_source: Option<Address>,
    pub last_use: UnixMs,
    pub flag: RosterFlag,
}

pub fn advertise(s: &Snapshot, keys: &FleetKeys) -> Option<Vec<u8>> {
    if !valid_snapshot(s) {
        return None;
    }
    let mut body = Vec::with_capacity(72);
    body.extend(s.reporter.bytes());
    body.extend(s.session);
    body.extend(s.sequence.to_be_bytes());
    body.extend(s.sent.0.to_be_bytes());
    body.extend(s.accessory.bytes());
    body.push(s.peers.len() as u8);
    for slot in 0..2 {
        body.extend(s.peers.get(slot).map_or([0; 6], |p| p.bytes()));
    }
    body.extend(s.audio_source.map_or([0; 6], |a| a.bytes()));
    body.extend(s.last_use.0.to_be_bytes());
    let version = if s.flag == RosterFlag::Plain {
        VERSION
    } else {
        body.push(s.flag as u8);
        FLAGGED
    };
    keys.seal(version, ROSTER_DOMAIN, &body)
}

pub fn read(packet: &[u8], keys: &FleetKeys) -> Option<Snapshot> {
    let &version = packet.first()?;
    let body_len = match version {
        LEGACY => 63,
        VERSION => 71,
        FLAGGED => 72,
        _ => return None,
    };
    let body = keys.open_fixed(version, body_len, ROSTER_DOMAIN, packet)?;
    let mut r = Reader::new(&body);
    let reporter = r.addr()?;
    let session = r.take::<16>()?;
    let sequence = r.u64()?;
    let sent = r.unix()?;
    let accessory = r.addr()?;
    let count = r.u8()? as usize;
    if count > 2 {
        return None;
    }
    let mut peers = Vec::with_capacity(count);
    for slot in 0..2 {
        let bytes = r.take::<6>()?;
        if slot < count {
            peers.push(Address::new(bytes)?);
        } else if bytes != [0; 6] {
            return None;
        }
    }
    let audio_source = r.opt_addr()?;
    let last_use = if version == LEGACY { UnixMs(0) } else { r.unix()? };
    let flag = if version == FLAGGED {
        match r.u8()? {
            1 => RosterFlag::Pending,
            2 => RosterFlag::AudioIdle,
            3 => RosterFlag::Intent,
            _ => return None,
        }
    } else {
        RosterFlag::Plain
    };
    let snapshot = Snapshot {
        reporter,
        session,
        sequence,
        sent,
        accessory,
        peers,
        audio_source,
        last_use,
        flag,
    };
    valid_snapshot(&snapshot).then_some(snapshot)
}

pub fn fresh(sent: UnixMs, now: UnixMs) -> bool {
    fresh_within(sent, now, SKEW_MS, LIFETIME_MS, false)
}

fn valid_snapshot(s: &Snapshot) -> bool {
    let flag_ok = match s.flag {
        RosterFlag::Plain => true,
        RosterFlag::Pending => s.peers.len() == 2 && s.audio_source.is_none(),
        RosterFlag::AudioIdle => s.audio_source.is_some(),
        RosterFlag::Intent => s.audio_source != Some(s.reporter),
    };
    flag_ok
        && s.reporter != s.accessory
        && s.sequence != 0
        && s.sent.0 != 0
        && s.last_use.0 <= s.sent.0
        && s.peers.len() <= 2
        && (s.peers.is_empty() || s.peers.contains(&s.reporter))
        && s.peers.iter().all(|p| *p != s.accessory)
        && (s.peers.len() < 2 || s.peers[0] != s.peers[1])
        && s.audio_source.is_none_or(|src| s.peers.contains(&src))
}

pub fn complete_solo_list(
    listed: &[Address],
    local: Address,
    reporter: Option<Address>,
    report: &[Address],
) -> Vec<Address> {
    if listed.len() != 1 || listed[0] != local {
        return listed.to_vec();
    }
    let Some(reporter) = reporter.filter(|r| *r != local) else { return listed.to_vec() };
    if report.contains(&reporter) && report.iter().all(|p| *p == local || *p == reporter) {
        return if report.contains(&local) { report.to_vec() } else { vec![reporter, local] };
    }
    listed.to_vec()
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RosterReport {
    pub reporter_address: Address,
    pub accessory: Address,
    pub seq: u64,
    pub at: MonoMs,
    pub sent: UnixMs,
    pub peers: Vec<Address>,
    pub audio_source: Option<Address>,
    pub flag: RosterFlag,
    pub air_session: [u8; 16],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ingest {
    Stored,
    Replay,
    Mismatched,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct AirMark {
    session: [u8; 16],
    seq: u64,
    sent: UnixMs,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Peers {
    reports: Vec<RosterReport>,
    air_seen: BTreeMap<Address, AirMark>,
}

impl Peers {
    pub fn fresh(&self, now: Clock, accessory: Address) -> Option<&RosterReport> {
        let mut latest_by_reporter: Vec<&RosterReport> = Vec::new();
        for report in self.reports.iter().rev() {
            if report.accessory != accessory || !fresh(report.sent, now.unix) {
                continue;
            }
            if !latest_by_reporter
                .iter()
                .any(|seen| seen.reporter_address == report.reporter_address)
            {
                latest_by_reporter.push(report);
            }
        }
        latest_by_reporter
            .iter()
            .copied()
            .find(|r| !r.peers.is_empty())
            .or_else(|| latest_by_reporter.first().copied())
    }
    pub fn fresh_from(
        &self,
        now: Clock,
        accessory: Address,
        reporter: Address,
    ) -> Option<&RosterReport> {
        self.reports.iter().rev().find(|r| {
            r.accessory == accessory && r.reporter_address == reporter && fresh(r.sent, now.unix)
        })
    }
    pub fn invalidate(&mut self) {
        self.reports.clear();
    }
    pub(crate) fn forget(&mut self, address: Address) {
        self.reports.retain(|r| r.reporter_address != address);
    }
    pub fn ingest_air(&mut self, report: RosterReport, configured: Option<Address>) -> Ingest {
        if report.seq == 0 || report.sent.0 == 0 {
            return Ingest::Replay;
        }
        if self.air_seen.get(&report.reporter_address).is_some_and(|old| {
            report.sent <= old.sent || (report.air_session == old.session && report.seq <= old.seq)
        }) {
            return Ingest::Replay;
        }
        self.air_seen.insert(
            report.reporter_address,
            AirMark { session: report.air_session, seq: report.seq, sent: report.sent },
        );
        if configured.is_some_and(|a| a != report.accessory) {
            return Ingest::Mismatched;
        }
        self.store_air(report);
        Ingest::Stored
    }
    pub(crate) fn store_air(&mut self, report: RosterReport) {
        let reporter = report.reporter_address;
        if self.reports.iter().filter(|r| r.reporter_address == reporter).count() >= 4 {
            if let Some(i) = self.reports.iter().position(|r| r.reporter_address == reporter) {
                self.reports.remove(i);
            }
        }
        self.reports.push(report);
    }
    pub fn export_air(&self) -> Vec<u8> {
        let mut out = String::from("v1\n");
        for (a, m) in &self.air_seen {
            out.push_str(&format!(
                "{} {} {} {}\n",
                a.display(),
                crate::types::hex16(&m.session),
                m.seq,
                m.sent.0
            ));
        }
        out.into_bytes()
    }
    pub fn import_air(&mut self, bytes: &[u8]) {
        let Ok(text) = std::str::from_utf8(bytes) else { return };
        let mut lines = text.lines();
        if lines.next() != Some("v1") {
            return;
        }
        self.air_seen.clear();
        let parse = |line: &str| -> Option<(Address, AirMark)> {
            let [a, h, seq, sent]: [&str; 4] =
                line.split_whitespace().collect::<Vec<_>>().try_into().ok()?;
            Some((
                Address::parse(a)?,
                AirMark {
                    session: crate::types::parse_hex16(h)?,
                    seq: seq.parse().ok()?,
                    sent: UnixMs(sent.parse().ok()?),
                },
            ))
        };
        self.air_seen.extend(lines.filter_map(parse));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(b: u8) -> Address {
        Address::new([b, 0, 0, 0, 0, 1]).unwrap()
    }
    fn sample(flag: RosterFlag) -> Snapshot {
        let pending = flag.is_pending();
        Snapshot {
            reporter: addr(1),
            session: [9; 16],
            sequence: 4,
            sent: UnixMs(1_700_000_000_000),
            accessory: addr(3),
            peers: if pending { vec![addr(1), addr(2)] } else { vec![addr(1)] },
            audio_source: if pending { None } else { Some(addr(1)) },
            last_use: UnixMs(1_700_000_000_000),
            flag,
        }
    }
    fn report(seq: u64, sent: u64, accessory: Address) -> RosterReport {
        RosterReport {
            reporter_address: Address::parse("22:22:22:22:22:22").unwrap(),
            accessory,
            seq,
            at: MonoMs(0),
            sent: UnixMs(sent),
            peers: vec![Address::parse("22:22:22:22:22:22").unwrap()],
            audio_source: None,
            flag: RosterFlag::AudioIdle,
            air_session: [1; 16],
        }
    }

    #[test]
    fn roster_aead_tampering_flag_invariants_and_replay_guards() {
        let (keys, other) = (
            FleetKeys { id: [3; 16], key: [0x11; 32] },
            FleetKeys { id: [3; 16], key: [0x22; 32] },
        );
        let frame = advertise(&sample(RosterFlag::AudioIdle), &keys).unwrap();
        assert_eq!((frame[0], frame.len()), (FLAGGED, 101));
        let got = read(&frame, &keys).unwrap();
        assert_eq!((got.reporter, got.sequence, got.flag), (addr(1), 4, RosterFlag::AudioIdle));
        assert!(read(&frame, &other).is_none());
        let mut bad = frame.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(read(&bad, &keys).is_none());
        assert_eq!(
            read(&advertise(&sample(RosterFlag::Pending), &keys).unwrap(), &keys).unwrap().flag,
            RosterFlag::Pending
        );

        let mut intent = sample(RosterFlag::Plain);
        (intent.peers, intent.audio_source, intent.flag) =
            (vec![addr(1), addr(2)], Some(addr(2)), RosterFlag::Intent);
        assert_eq!(
            read(&advertise(&intent, &keys).unwrap(), &keys).unwrap().flag,
            RosterFlag::Intent
        );
        intent.audio_source = Some(addr(1));
        assert!(advertise(&intent, &keys).is_none());

        let mut plain = sample(RosterFlag::Plain);
        plain.audio_source = None;
        let pf = advertise(&plain, &keys).unwrap();
        assert_eq!((pf[0], pf.len()), (VERSION, 100));
        plain.sequence = 0;
        assert!(advertise(&plain, &keys).is_none());
        (plain.sequence, plain.peers) = (4, vec![addr(2)]);
        assert!(advertise(&plain, &keys).is_none());

        let (pods, foreign) = (
            Address::parse("AA:AA:AA:AA:AA:AA").unwrap(),
            Address::parse("BB:BB:BB:BB:BB:BB").unwrap(),
        );
        let mut peers = Peers::default();
        assert_eq!(peers.ingest_air(report(1, 5_000, pods), Some(pods)), Ingest::Stored);
        assert_eq!(peers.ingest_air(report(1, 5_000, pods), Some(pods)), Ingest::Replay);
        assert_eq!(peers.ingest_air(report(2, 6_000, foreign), Some(pods)), Ingest::Mismatched);
        assert!(peers.fresh(Clock::new(0, 5_000 + 14_999), pods).is_some());
        assert!(peers.fresh(Clock::new(90_000, 5_000 + 15_000), pods).is_none());
        for seq in 3..=12 {
            assert_eq!(
                peers.ingest_air(report(seq, 6_000 + seq * 100, pods), Some(pods)),
                Ingest::Stored
            );
        }
        assert_eq!((peers.reports.len(), peers.reports[0].seq), (4, 9));
        let future = report(20, 60_000, pods);
        let rep = future.reporter_address;
        assert_eq!(peers.ingest_air(future, Some(pods)), Ingest::Stored);
        assert!(
            peers.fresh(Clock::new(0, 1_000), pods).is_none()
                && peers.fresh_from(Clock::new(0, 1_000), pods, rep).is_none()
        );
        peers.invalidate();
        assert!(peers.fresh(Clock::new(0, 6_200), pods).is_none());
    }

    #[test]
    fn disconnected_third_peer_empty_roster_does_not_shadow_connected_peer() {
        let mut peers = Peers::default();
        let pods = addr(10);
        let mbp = addr(1);
        let gram = addr(2);
        let iphone = addr(9);

        let connected = RosterReport {
            reporter_address: mbp,
            accessory: pods,
            seq: 1,
            at: MonoMs(0),
            sent: UnixMs(10_000),
            peers: vec![iphone, mbp],
            audio_source: Some(mbp),
            flag: RosterFlag::AudioIdle,
            air_session: [1; 16],
        };
        let empty_gram = RosterReport {
            reporter_address: gram,
            accessory: pods,
            seq: 1,
            at: MonoMs(0),
            sent: UnixMs(12_000),
            peers: vec![],
            audio_source: None,
            flag: RosterFlag::Plain,
            air_session: [2; 16],
        };
        assert_eq!(peers.ingest_air(connected, Some(pods)), Ingest::Stored);
        assert_eq!(peers.ingest_air(empty_gram, Some(pods)), Ingest::Stored);

        // Disconnected third peer's empty roster must not overwrite mbp's connected roster.
        let chosen = peers.fresh(Clock::new(0, 13_000), pods).unwrap();
        assert_eq!(chosen.reporter_address, mbp);
        assert_eq!(chosen.peers, vec![iphone, mbp]);

        // Once mbp itself reports disconnected, fresh() immediately clears to empty.
        let mbp_disconnected = RosterReport {
            reporter_address: mbp,
            accessory: pods,
            seq: 2,
            at: MonoMs(0),
            sent: UnixMs(14_000),
            peers: vec![],
            audio_source: None,
            flag: RosterFlag::Plain,
            air_session: [1; 16],
        };
        assert_eq!(peers.ingest_air(mbp_disconnected, Some(pods)), Ingest::Stored);
        let chosen = peers.fresh(Clock::new(0, 15_000), pods).unwrap();
        assert_eq!(chosen.reporter_address, mbp);
        assert!(chosen.peers.is_empty());
    }
}
