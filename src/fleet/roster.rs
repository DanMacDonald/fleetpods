use std::collections::BTreeMap;

use super::crypto::fresh_within;
use super::presence::SKEW_MS;
use crate::types::{Address, Clock, MonoMs, UnixMs};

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

pub fn fresh(sent: UnixMs, now: UnixMs) -> bool {
    fresh_within(sent, now, SKEW_MS, LIFETIME_MS, false)
}

pub(crate) fn valid_snapshot(s: &Snapshot) -> bool {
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
    latest: BTreeMap<Address, RosterReport>,
    air_seen: BTreeMap<Address, AirMark>,
}

impl Peers {
    pub fn fresh(&self, now: Clock, accessory: Address) -> Option<&RosterReport> {
        self.latest
            .values()
            .filter(|r| r.accessory == accessory && fresh(r.sent, now.unix))
            .max_by_key(|r| (!r.peers.is_empty(), r.sent, r.at, r.seq))
    }
    pub fn fresh_from(
        &self,
        now: Clock,
        accessory: Address,
        reporter: Address,
    ) -> Option<&RosterReport> {
        self.latest.get(&reporter).filter(|r| r.accessory == accessory && fresh(r.sent, now.unix))
    }
    pub fn invalidate(&mut self) {
        self.latest.clear();
    }
    pub(crate) fn forget(&mut self, address: Address) {
        self.latest.remove(&address);
    }
    pub fn ingest_air(&mut self, report: RosterReport, configured: Option<Address>) -> Ingest {
        if report.seq == 0 || report.sent.0 == 0 {
            return Ingest::Replay;
        }
        if self.air_seen.get(&report.reporter_address).is_some_and(|old| {
            report.sent < old.sent
                || if report.air_session == old.session {
                    report.seq <= old.seq
                } else {
                    report.sent == old.sent
                }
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
        self.latest.insert(report.reporter_address, report);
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
    pub fn import_air(&mut self, bytes: &[u8]) -> bool {
        let Ok(text) = std::str::from_utf8(bytes) else { return false };
        let mut lines = text.lines();
        if lines.next() != Some("v1") {
            return false;
        }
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
        let mut parsed = BTreeMap::new();
        for line in lines {
            if line.trim().is_empty() {
                continue;
            }
            let Some((addr, mark)) = parse(line) else {
                return false;
            };
            parsed.insert(addr, mark);
        }
        self.air_seen = parsed;
        true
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
    fn roster_flag_invariants_and_replay_guards() {
        assert!(valid_snapshot(&sample(RosterFlag::AudioIdle)));
        assert!(valid_snapshot(&sample(RosterFlag::Pending)));

        let mut intent = sample(RosterFlag::Plain);
        (intent.peers, intent.audio_source, intent.flag) =
            (vec![addr(1), addr(2)], Some(addr(2)), RosterFlag::Intent);
        assert!(valid_snapshot(&intent));
        intent.audio_source = Some(addr(1));
        assert!(!valid_snapshot(&intent));

        let mut plain = sample(RosterFlag::Plain);
        plain.audio_source = None;
        assert!(valid_snapshot(&plain));
        plain.sequence = 0;
        assert!(!valid_snapshot(&plain));
        (plain.sequence, plain.peers) = (4, vec![addr(2)]);
        assert!(!valid_snapshot(&plain));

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
        assert_eq!(
            (peers.latest.len(), peers.latest.values().next().map(|r| r.seq)),
            (1, Some(12))
        );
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
        let (pods, mbp, gram, iphone) = (addr(10), addr(1), addr(2), addr(9));
        let make = |reporter, seq, sent, list: Vec<Address>, src, flag, sess| RosterReport {
            reporter_address: reporter,
            accessory: pods,
            seq,
            at: MonoMs(0),
            sent: UnixMs(sent),
            peers: list,
            audio_source: src,
            flag,
            air_session: [sess; 16],
        };
        assert_eq!(
            peers.ingest_air(
                make(mbp, 1, 10_000, vec![iphone, mbp], Some(mbp), RosterFlag::AudioIdle, 1),
                Some(pods),
            ),
            Ingest::Stored
        );
        assert_eq!(
            peers
                .ingest_air(make(gram, 1, 12_000, vec![], None, RosterFlag::Plain, 2), Some(pods),),
            Ingest::Stored
        );

        let chosen = peers.fresh(Clock::new(0, 13_000), pods).unwrap();
        assert_eq!((chosen.reporter_address, chosen.peers.as_slice()), (mbp, &[iphone, mbp][..]));

        assert_eq!(
            peers.ingest_air(make(mbp, 2, 14_000, vec![], None, RosterFlag::Plain, 1), Some(pods),),
            Ingest::Stored
        );
        let chosen = peers.fresh(Clock::new(0, 15_000), pods).unwrap();
        assert_eq!(chosen.reporter_address, mbp);
        assert!(chosen.peers.is_empty());
    }
}
