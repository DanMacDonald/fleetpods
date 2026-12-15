use super::beacon::RosterSection;
use super::crypto::fresh_within;
use super::presence::SKEW_MS;
use crate::types::{Address, Clock, MonoMs, UnixMs};
use std::collections::BTreeMap;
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
    pub fn from_u8(v: u8) -> Option<Self> {
        [Self::Plain, Self::Pending, Self::AudioIdle, Self::Intent].get(usize::from(v)).copied()
    }
}
pub fn fresh(sent: UnixMs, now: UnixMs) -> bool {
    fresh_within(sent, now, SKEW_MS, LIFETIME_MS, false)
}
pub(crate) fn valid_roster(rep: Address, seq: u64, sent: UnixMs, r: &RosterSection) -> bool {
    let flag_ok = match r.flag {
        RosterFlag::Plain => true,
        RosterFlag::Pending => r.peers.len() == 2 && r.audio_source.is_none(),
        RosterFlag::AudioIdle => r.audio_source.is_some(),
        RosterFlag::Intent => r.audio_source != Some(rep),
    };
    flag_ok
        && rep != r.accessory
        && seq != 0
        && sent.0 != 0
        && r.last_use.0 <= sent.0
        && r.peers.len() <= 2
        && (r.peers.is_empty() || r.peers.contains(&rep))
        && !r.peers.contains(&r.accessory)
        && (r.peers.len() < 2 || r.peers[0] != r.peers[1])
        && r.audio_source.is_none_or(|src| r.peers.contains(&src))
}
pub fn complete_solo_list(
    listed: &[Address],
    local: Address,
    rep: Option<Address>,
    r: &[Address],
) -> Vec<Address> {
    if listed == [local] {
        if let Some(rep) = rep.filter(|&x| x != local && r.contains(&x)) {
            if r.iter().all(|&p| p == local || p == rep) {
                return if r.contains(&local) { r.to_vec() } else { vec![rep, local] };
            }
        }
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
struct AirMark {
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
    pub fn fresh_from(&self, now: Clock, acc: Address, rep: Address) -> Option<&RosterReport> {
        self.latest.get(&rep).filter(|r| r.accessory == acc && fresh(r.sent, now.unix))
    }
    pub fn invalidate(&mut self) {
        self.latest.clear();
    }
    pub(crate) fn forget(&mut self, address: Address) {
        self.latest.remove(&address);
    }
    pub(crate) fn accept_beacon(
        &mut self,
        rep: Address,
        sess: [u8; 16],
        seq: u64,
        sent: UnixMs,
    ) -> Option<bool> {
        ret!(
            seq == 0
                || sent.0 == 0
                || self.air_seen.get(&rep).is_some_and(|old| {
                    sent < old.sent
                        || if sess == old.session { seq <= old.seq } else { sent == old.sent }
                }),
            None
        );
        Some(
            self.air_seen
                .insert(rep, AirMark { session: sess, seq, sent })
                .is_none_or(|o| o.session != sess),
        )
    }
    pub(crate) fn store_matching(&mut self, report: RosterReport, cfg: Option<Address>) -> Ingest {
        ret!(cfg.is_some_and(|a| a != report.accessory), Ingest::Mismatched);
        self.latest.insert(report.reporter_address, report);
        Ingest::Stored
    }
    pub fn ingest_air(&mut self, r: RosterReport, configured: Option<Address>) -> Ingest {
        ret!(
            self.accept_beacon(r.reporter_address, r.air_session, r.seq, r.sent).is_none(),
            Ingest::Replay
        );
        self.store_matching(r, configured)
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
        ret!(lines.next() != Some("v1"), false);
        let Some(parsed) = lines
            .filter(|l| !l.trim().is_empty())
            .map(|line| {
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
            })
            .collect::<Option<BTreeMap<_, _>>>()
        else {
            return false;
        };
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
    fn sample(flag: RosterFlag) -> RosterSection {
        RosterSection {
            accessory: addr(3),
            peers: if flag == RosterFlag::Pending { vec![addr(1), addr(2)] } else { vec![addr(1)] },
            audio_source: (flag != RosterFlag::Pending).then_some(addr(1)),
            last_use: UnixMs(1_700_000_000_000),
            flag,
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn make_report(
        rep: Address,
        acc: Address,
        seq: u64,
        sent: u64,
        peers: Vec<Address>,
        src: Option<Address>,
        flag: RosterFlag,
        sess: u8,
    ) -> RosterReport {
        RosterReport {
            reporter_address: rep,
            accessory: acc,
            seq,
            at: MonoMs(0),
            sent: UnixMs(sent),
            peers,
            audio_source: src,
            flag,
            air_session: [sess; 16],
        }
    }
    #[test]
    fn roster_flag_invariants_and_replay_guards() {
        let sent = UnixMs(1_700_000_000_000);
        assert!(valid_roster(addr(1), 4, sent, &sample(RosterFlag::AudioIdle)));
        assert!(valid_roster(addr(1), 4, sent, &sample(RosterFlag::Pending)));
        let mut intent = sample(RosterFlag::Intent);
        (intent.peers, intent.audio_source) = (vec![addr(1), addr(2)], Some(addr(2)));
        assert!(valid_roster(addr(1), 4, sent, &intent));
        intent.audio_source = Some(addr(1));
        assert!(!valid_roster(addr(1), 4, sent, &intent));
        let mut plain = sample(RosterFlag::Plain);
        plain.audio_source = None;
        assert!(valid_roster(addr(1), 4, sent, &plain) && !valid_roster(addr(1), 0, sent, &plain));
        plain.peers = vec![addr(2)];
        assert!(!valid_roster(addr(1), 4, sent, &plain));
        let (rep, pods, foreign, mut peers) = (addr(2), addr(10), addr(11), Peers::default());
        let r = |seq, sent, acc| {
            make_report(rep, acc, seq, sent, vec![rep], None, RosterFlag::AudioIdle, 1)
        };
        assert_eq!(peers.ingest_air(r(1, 5_000, pods), Some(pods)), Ingest::Stored);
        assert_eq!(peers.ingest_air(r(1, 5_000, pods), Some(pods)), Ingest::Replay);
        assert_eq!(peers.ingest_air(r(2, 6_000, foreign), Some(pods)), Ingest::Mismatched);
        assert!(peers.fresh(Clock::new(0, 19_999), pods).is_some());
        assert!(peers.fresh(Clock::new(90_000, 20_000), pods).is_none());
        for seq in 3..=12 {
            assert_eq!(
                peers.ingest_air(r(seq, 6_000 + seq * 100, pods), Some(pods)),
                Ingest::Stored
            );
        }
        assert_eq!(
            (peers.latest.len(), peers.latest.values().next().map(|r| r.seq)),
            (1, Some(12))
        );
        assert_eq!(peers.ingest_air(r(20, 60_000, pods), Some(pods)), Ingest::Stored);
        assert!(
            peers.fresh(Clock::new(0, 1_000), pods).is_none()
                && peers.fresh_from(Clock::new(0, 1_000), pods, rep).is_none()
        );
        peers.invalidate();
        assert!(peers.fresh(Clock::new(0, 6_200), pods).is_none());
    }
    #[test]
    fn disconnected_third_peer_empty_roster_does_not_shadow_connected_peer() {
        let (mut peers, pods, mbp, gram, iphone) =
            (Peers::default(), addr(10), addr(1), addr(2), addr(9));
        let r = |rep, seq, sent, list, src, flag, sess| {
            make_report(rep, pods, seq, sent, list, src, flag, sess)
        };
        assert_eq!(
            peers.ingest_air(
                r(mbp, 1, 10_000, vec![iphone, mbp], Some(mbp), RosterFlag::AudioIdle, 1),
                Some(pods)
            ),
            Ingest::Stored
        );
        assert_eq!(
            peers.ingest_air(r(gram, 1, 12_000, vec![], None, RosterFlag::Plain, 2), Some(pods)),
            Ingest::Stored
        );
        let chosen = peers.fresh(Clock::new(0, 13_000), pods).unwrap();
        assert_eq!((chosen.reporter_address, chosen.peers.as_slice()), (mbp, &[iphone, mbp][..]));
        assert_eq!(
            peers.ingest_air(r(mbp, 2, 14_000, vec![], None, RosterFlag::Plain, 1), Some(pods)),
            Ingest::Stored
        );
        let chosen = peers.fresh(Clock::new(0, 15_000), pods).unwrap();
        assert!(chosen.reporter_address == mbp && chosen.peers.is_empty());
    }
}
