use std::collections::BTreeMap;

use super::roster_air::RosterFlag;
use crate::types::{Address, Clock, HostId, MonoMs, SessionId, UnixMs};

pub const DEFAULT_TTL_MS: u64 = 30_000;

pub fn complete_solo_list(
    listed: &[Address],
    local: Address,
    reporter: Option<Address>,
    report: &[Address],
) -> Vec<Address> {
    if listed.len() != 1 || listed[0] != local {
        return listed.to_vec();
    }
    let Some(reporter) = reporter.filter(|reporter| *reporter != local) else {
        return listed.to_vec();
    };
    if report.contains(&reporter) && report.iter().all(|peer| *peer == local || *peer == reporter) {
        return if report.contains(&local) { report.to_vec() } else { vec![reporter, local] };
    }
    listed.to_vec()
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RosterReport {
    pub reporter: HostId,
    pub reporter_address: Address,
    pub accessory: Address,
    pub session: SessionId,
    pub seq: u64,
    pub at: MonoMs,
    pub sent: UnixMs,
    pub peers: Vec<Address>,
    pub audio_source: Option<Address>,
    pub flag: RosterFlag,
    pub air_session: [u8; 16],
    pub last_use: UnixMs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ingest {
    Stored,
    Replay,
    Mismatched,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct AirMark {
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
    pub fn new() -> Self {
        Self::default()
    }

    fn cap_reports(&mut self, reporter: Address) {
        let total = self.reports.iter().filter(|r| r.reporter_address == reporter).count();
        let mut drop = total.saturating_sub(4);
        if drop > 0 {
            self.reports.retain(|r| {
                if drop > 0 && r.reporter_address == reporter {
                    drop -= 1;
                    return false;
                }
                true
            });
        }
    }

    pub fn fresh(&self, now: Clock, accessory: Address) -> Option<&RosterReport> {
        self.reports
            .iter()
            .rev()
            .find(|r| r.accessory == accessory && super::roster_air::fresh(r.sent, now.unix))
    }

    pub fn fresh_from(
        &self,
        now: Clock,
        accessory: Address,
        reporter: Address,
    ) -> Option<&RosterReport> {
        self.reports.iter().rev().find(|r| {
            r.accessory == accessory
                && r.reporter_address == reporter
                && super::roster_air::fresh(r.sent, now.unix)
        })
    }

    pub fn invalidate(&mut self) {
        self.reports.clear();
        self.air_seen.clear();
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
        let reporter = report.reporter_address;
        self.reports.push(report);
        self.cap_reports(reporter);
        Ingest::Stored
    }

    pub fn export_air(&self) -> Vec<u8> {
        let mut lines = vec!["v1".to_string()];
        let mut marks: Vec<_> = self.air_seen.iter().collect();
        marks.sort_by_key(|(a, _)| a.display());
        for (a, m) in marks {
            lines.push(format!(
                "{} {} {} {}",
                a.display(),
                crate::types::id::hex16(&m.session),
                m.seq,
                m.sent.0
            ));
        }
        format!("{}\n", lines.join("\n")).into_bytes()
    }

    pub fn has_air(&self) -> bool {
        !self.air_seen.is_empty()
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
                    session: crate::types::id::parse_hex16(h)?,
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

    fn report(seq: u64, sent: u64, accessory: Address) -> RosterReport {
        RosterReport {
            reporter: HostId::new([2; 16]),
            reporter_address: Address::parse("22:22:22:22:22:22").unwrap(),
            accessory,
            session: SessionId(7),
            seq,
            at: MonoMs(0),
            sent: UnixMs(sent),
            peers: vec![Address::parse("22:22:22:22:22:22").unwrap()],
            audio_source: None,
            flag: RosterFlag::AudioIdle,
            air_session: [1; 16],
            last_use: UnixMs(0),
        }
    }

    #[test]
    fn replays_and_the_wrong_accessory_do_not_become_a_roster() {
        let pods = Address::parse("AA:AA:AA:AA:AA:AA").unwrap();
        let other = Address::parse("BB:BB:BB:BB:BB:BB").unwrap();
        let mut peers = Peers::new();
        assert_eq!(peers.ingest_air(report(1, 5_000, pods), Some(pods)), Ingest::Stored);
        assert_eq!(peers.ingest_air(report(1, 5_000, pods), Some(pods)), Ingest::Replay);
        assert_eq!(peers.ingest_air(report(2, 6_000, other), Some(pods)), Ingest::Mismatched);
        let now = Clock::new(0, 5_000);
        assert!(peers.fresh(now, pods).is_some());
        assert!(peers.fresh(now, other).is_none());
        peers.invalidate();
        assert!(peers.fresh(now, pods).is_none());
    }

    #[test]
    fn old_reports_from_one_reporter_are_capped() {
        let pods = Address::parse("AA:AA:AA:AA:AA:AA").unwrap();
        let mut peers = Peers::new();
        for seq in 1..=12 {
            assert_eq!(
                peers.ingest_air(report(seq, 5_000 + seq * 100, pods), Some(pods)),
                Ingest::Stored
            );
        }
        assert_eq!(peers.reports.len(), 4);
        assert_eq!(peers.reports.first().unwrap().seq, 9);
        assert_eq!(peers.fresh(Clock::new(0, 6_200), pods).unwrap().seq, 12);
    }

    #[test]
    fn a_report_dated_in_the_future_is_never_fresh() {
        let pods = Address::parse("AA:AA:AA:AA:AA:AA").unwrap();
        let mut peers = Peers::new();
        let future = report(1, 60_000, pods);
        let reporter = future.reporter_address;
        assert_eq!(peers.ingest_air(future, Some(pods)), Ingest::Stored);
        let now = Clock::new(0, 1_000);
        assert!(peers.fresh(now, pods).is_none());
        assert!(peers.fresh_from(now, pods, reporter).is_none());
    }

    #[test]
    fn an_air_roster_expires_fifteen_seconds_after_its_timestamp() {
        let pods = Address::parse("AA:AA:AA:AA:AA:AA").unwrap();
        let mut peers = Peers::new();
        assert_eq!(peers.ingest_air(report(1, 5_000, pods), Some(pods)), Ingest::Stored);
        assert!(peers.fresh(Clock::new(0, 5_000 + 14_999), pods).is_some());
        assert!(peers.fresh(Clock::new(90_000, 5_000 + 15_000), pods).is_none());
    }
}
