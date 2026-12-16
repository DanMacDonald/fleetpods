use super::crypto::{fresh_within, FleetKeys, Reader};
use super::pod_state;
use super::presence::{FRESH_MS, SKEW_MS};
use super::roster::{self, RosterFlag};
use crate::types::{Address, UnixMs};
pub const VERSION: u8 = 11;
pub const DOMAIN: &[u8] = b"fleetpods-beacon-v1";
pub const MAX_BEACON_BYTES: usize = 180;
pub const MAX_DECODE_BEACON_BYTES: usize = 230;
pub const MAX_PROOFS: usize = 8;
const FLAG_ROSTER: u16 = 1 << 0;
const FLAG_ACTIVITY: u16 = 1 << 1;
const FLAG_POD_STATE: u16 = 1 << 2;
const FLAG_CHALLENGE: u16 = 1 << 3;
const FLAG_PROOFS: u16 = 1 << 4;
const ROSTER_FLAG_SHIFT: u32 = 5;
const ROSTER_FLAG_MASK: u16 = 0b11 << ROSTER_FLAG_SHIFT;
const ALLOWED_FLAGS: u16 =
    FLAG_ROSTER | FLAG_ACTIVITY | FLAG_POD_STATE | FLAG_CHALLENGE | FLAG_PROOFS | ROSTER_FLAG_MASK;
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RosterSection {
    pub accessory: Address,
    pub peers: Vec<Address>,
    pub audio_source: Option<Address>,
    pub last_use: UnixMs,
    pub flag: RosterFlag,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActivitySection {
    pub accessory: Address,
    pub owner: Address,
    pub at: UnixMs,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PodStateSection {
    pub accessory: Address,
    pub(crate) state: pod_state::State,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChallengeSection {
    pub id: u8,
    pub nonce: [u8; 16],
    pub confirmed_mask: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProofEntry {
    pub target_idx: u8,
    pub challenge_id: u8,
    pub tag: [u8; 16],
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FleetBeacon {
    pub sent: UnixMs,
    pub reporter: Address,
    pub session: [u8; 16],
    pub seq: u64,
    pub roster: Option<RosterSection>,
    pub activity: Option<ActivitySection>,
    pub pod_state: Option<PodStateSection>,
    pub challenge: Option<ChallengeSection>,
    pub proofs: Vec<ProofEntry>,
}
fn valid_activity(rep: Address, sent: UnixMs, now: Option<UnixMs>, a: &ActivitySection) -> bool {
    a.at.0 != 0
        && a.at.0 <= sent.0.saturating_add(SKEW_MS)
        && now.is_none_or(|n| a.at.0 <= n.0.saturating_add(SKEW_MS))
        && rep != a.accessory
        && a.owner != a.accessory
}
pub const fn max_proofs_for(
    roster: bool,
    activity: bool,
    pod_state: bool,
    challenge: bool,
) -> usize {
    let base = 69
        + if roster { 33 } else { 0 }
        + if activity { 20 } else { 0 }
        + if pod_state { 6 + pod_state::COMPACT_STATE_LEN } else { 0 }
        + if challenge { 21 } else { 0 };
    let fit = MAX_BEACON_BYTES.saturating_sub(base + 1) / 18;
    if fit < MAX_PROOFS {
        fit
    } else {
        MAX_PROOFS
    }
}
impl FleetBeacon {
    pub fn encode(&self, keys: &FleetKeys) -> Option<Vec<u8>> {
        ret!(
            self.sent.0 == 0
                || self.session == [0; 16]
                || self.seq == 0
                || self.proofs.len() > MAX_PROOFS,
            None
        );
        let (mut flags, mut tail) = (0u16, Vec::with_capacity(MAX_BEACON_BYTES));
        if let Some(r) = &self.roster {
            ret!(!roster::valid_roster(self.reporter, self.seq, self.sent, r), None);
            flags |= FLAG_ROSTER | ((r.flag as u16) << ROSTER_FLAG_SHIFT);
            tail.extend(r.accessory.bytes());
            tail.push(r.peers.len() as u8);
            for slot in 0..2 {
                tail.extend(r.peers.get(slot).map_or([0; 6], |p| p.bytes()));
            }
            tail.extend(r.audio_source.map_or([0; 6], Address::bytes));
            tail.extend(r.last_use.0.to_be_bytes());
        }
        if let Some(a) = &self.activity {
            ret!(!valid_activity(self.reporter, self.sent, None, a), None);
            flags |= FLAG_ACTIVITY;
            tail.extend(a.accessory.bytes());
            tail.extend(a.owner.bytes());
            tail.extend(a.at.0.to_be_bytes());
        }
        if let Some(p) = &self.pod_state {
            ret!(self.reporter == p.accessory, None);
            flags |= FLAG_POD_STATE;
            tail.extend(p.accessory.bytes());
            p.state.encode_compact(self.sent, &mut tail);
        }
        if let Some(c) = &self.challenge {
            ret!(c.id == 0, None);
            flags |= FLAG_CHALLENGE;
            tail.push(c.id);
            tail.extend(c.nonce);
            tail.extend(c.confirmed_mask.to_be_bytes());
        }
        if !self.proofs.is_empty() {
            ret!(self.proofs.iter().any(|p| p.target_idx >= 32 || p.challenge_id == 0), None);
            flags |= FLAG_PROOFS;
            tail.push(self.proofs.len() as u8);
            for p in &self.proofs {
                tail.extend([p.target_idx, p.challenge_id]);
                tail.extend(p.tag);
            }
        }
        ret!(69 + tail.len() > MAX_BEACON_BYTES, None);
        let body = [
            &self.sent.0.to_be_bytes()[..],
            &self.reporter.bytes(),
            &self.session,
            &self.seq.to_be_bytes(),
            &flags.to_be_bytes(),
            &tail,
        ]
        .concat();
        keys.seal(VERSION, DOMAIN, &body).filter(|s| s.len() <= MAX_BEACON_BYTES)
    }
    pub fn decode(
        bytes: &[u8],
        keys: &FleetKeys,
        local: Option<Address>,
        now: UnixMs,
    ) -> Option<Self> {
        ret!(bytes.first() != Some(&VERSION) || bytes.len() > MAX_DECODE_BEACON_BYTES, None);
        let body = keys.open(VERSION, DOMAIN, &bytes[1..])?;
        let mut r = Reader::new(&body);
        let (sent, reporter, session, seq, flags) =
            (r.unix()?, r.addr()?, r.take::<16>()?, r.u64()?, r.u16()?);
        let rbits = ((flags & ROSTER_FLAG_MASK) >> ROSTER_FLAG_SHIFT) as u8;
        ret!(
            !fresh_within(sent, now, SKEW_MS, FRESH_MS, true)
                || local == Some(reporter)
                || session == [0; 16]
                || seq == 0
                || (flags & !ALLOWED_FLAGS) != 0
                || ((flags & FLAG_ROSTER) == 0 && rbits != 0),
            None
        );
        let roster = if (flags & FLAG_ROSTER) != 0 {
            let (accessory, count) = (r.addr()?, usize::from(r.u8()?));
            let mut peers = (count <= 2).then(|| Vec::with_capacity(count))?;
            for slot in 0..2 {
                let raw = r.take::<6>()?;
                if slot < count {
                    peers.push(Address::new(raw)?);
                } else {
                    ret!(raw != [0; 6], None);
                }
            }
            let s = RosterSection {
                accessory,
                peers,
                audio_source: r.opt_addr()?,
                last_use: r.unix()?,
                flag: RosterFlag::from_u8(rbits)?,
            };
            Some(roster::valid_roster(reporter, seq, sent, &s).then_some(s)?)
        } else {
            None
        };
        let activity = if (flags & FLAG_ACTIVITY) != 0 {
            let s = ActivitySection { accessory: r.addr()?, owner: r.addr()?, at: r.unix()? };
            Some(valid_activity(reporter, sent, Some(now), &s).then_some(s)?)
        } else {
            None
        };
        let pod_state = if (flags & FLAG_POD_STATE) != 0 {
            let accessory = r.addr().filter(|&a| reporter != a)?;
            Some(PodStateSection {
                accessory,
                state: pod_state::State::decode_compact(&mut r, sent, now)?,
            })
        } else {
            None
        };
        let challenge = if (flags & FLAG_CHALLENGE) != 0 {
            let id = r.u8().filter(|&id| id != 0)?;
            Some(ChallengeSection { id, nonce: r.take::<16>()?, confirmed_mask: r.u32()? })
        } else {
            None
        };
        let proofs = if (flags & FLAG_PROOFS) != 0 {
            let count = usize::from(r.u8()?);
            (1..=MAX_PROOFS).contains(&count).then(|| {
                r.read_vec(count, |r| {
                    let (target_idx, challenge_id, tag) = (r.u8()?, r.u8()?, r.take::<16>()?);
                    (target_idx < 32 && challenge_id != 0).then_some(ProofEntry {
                        target_idx,
                        challenge_id,
                        tag,
                    })
                })
            })??
        } else {
            Vec::new()
        };
        r.finish().then_some(Self {
            sent,
            reporter,
            session,
            seq,
            roster,
            activity,
            pod_state,
            challenge,
            proofs,
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::pods::reports::Accessory;
    use crate::types::{Battery, Clock, Evidence, LidState, MonoMs};
    fn addr(n: u8) -> Address {
        Address::new([0x22, 0, 0, 0, 0, n]).unwrap()
    }
    fn keys() -> FleetKeys {
        FleetKeys { id: [0x33; 16], key: [0x77; 32] }
    }
    fn base(sent: UnixMs, session: u8, seq: u64) -> FleetBeacon {
        FleetBeacon {
            sent,
            reporter: addr(1),
            session: [session; 16],
            seq,
            roster: None,
            activity: None,
            pod_state: None,
            challenge: None,
            proofs: Vec::new(),
        }
    }
    #[test]
    fn full_playing_host_beacon_fits_budget_and_round_trips() {
        let now = Clock::new(10_000, 1_700_000_010_000);
        let mut acc = Accessory::default();
        acc.note_battery(false, Battery::new(85, false).unwrap(), MonoMs(9_500));
        acc.note_placement(false, Some(true), Some(false), MonoMs(9_500));
        acc.note_battery(true, Battery::new(80, true).unwrap(), MonoMs(9_000));
        acc.note_placement(true, Some(false), Some(true), MonoMs(9_000));
        acc.case_battery = Evidence::fresh(Battery::new(60, false).unwrap(), MonoMs(8_000));
        acc.lid = Evidence::fresh(LidState::Open, MonoMs(7_000));
        let mut beacon = base(now.unix, 0xAA, 42);
        beacon.roster = Some(RosterSection {
            accessory: addr(9),
            peers: vec![addr(1), addr(2)],
            audio_source: Some(addr(1)),
            last_use: UnixMs(now.unix.0 - 500),
            flag: RosterFlag::AudioIdle,
        });
        beacon.activity = Some(ActivitySection {
            accessory: addr(9),
            owner: addr(1),
            at: UnixMs(now.unix.0 - 2_000),
        });
        beacon.pod_state = Some(PodStateSection {
            accessory: addr(9),
            state: pod_state::State::capture(&acc, now),
        });
        beacon.challenge =
            Some(ChallengeSection { id: 7, nonce: [0x55; 16], confirmed_mask: 0b0110 });
        let wire = beacon.encode(&keys()).unwrap();
        assert_eq!(wire.len(), 173);
        assert!(wire.len() <= MAX_BEACON_BYTES);
        assert_eq!(
            (
                max_proofs_for(true, true, true, true),
                max_proofs_for(true, true, false, true),
                max_proofs_for(false, false, false, true),
            ),
            (0, 2, 4)
        );
        let mut with_proofs = beacon.clone();
        with_proofs.pod_state = None;
        with_proofs.proofs = vec![
            ProofEntry { target_idx: 1, challenge_id: 3, tag: [0x11; 16] },
            ProofEntry { target_idx: 2, challenge_id: 9, tag: [0x22; 16] },
        ];
        let proof_wire = with_proofs.encode(&keys()).unwrap();
        assert_eq!(proof_wire.len(), 180);
        assert_eq!(
            FleetBeacon::decode(&proof_wire, &keys(), Some(addr(2)), now.unix).unwrap(),
            with_proofs
        );
        let mut decoded = FleetBeacon::decode(&wire, &keys(), Some(addr(2)), now.unix).unwrap();
        let (dp, bp) = (decoded.pod_state.take().unwrap(), beacon.pod_state.take().unwrap());
        assert_eq!((decoded, dp.accessory), (beacon, bp.accessory));
        let proj = dp.state.project(&Accessory::default(), false, now).0;
        assert_eq!(
            (proj.left.known(), proj.right.known(), proj.case_battery.known()),
            (acc.left.known(), acc.right.known(), acc.case_battery.known())
        );
        assert_eq!(proj.left_placement.known().and_then(|p| p.in_ear), Some(true));
        assert_eq!(proj.right_placement.known().and_then(|p| p.in_case), Some(true));
        assert_eq!(proj.lid.known(), Some(&LidState::Open));
        assert!(FleetBeacon::decode(&wire, &keys(), Some(addr(1)), now.unix).is_none());
        let other = FleetKeys { id: [0x33; 16], key: [0x88; 32] };
        assert!(FleetBeacon::decode(&wire, &other, Some(addr(2)), now.unix).is_none());
        let mut tampered = wire.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(FleetBeacon::decode(&tampered, &keys(), Some(addr(2)), now.unix).is_none());
        assert!(FleetBeacon::decode(
            &wire,
            &keys(),
            Some(addr(2)),
            UnixMs(now.unix.0 + FRESH_MS + 1)
        )
        .is_none());
    }
    #[test]
    fn paused_beacon_carries_only_challenge_and_proofs_within_hardware_limit() {
        let now = UnixMs(1_700_000_010_000);
        let mut beacon = base(now, 0xBB, 1);
        beacon.challenge = Some(ChallengeSection { id: 1, nonce: [0x44; 16], confirmed_mask: 0 });
        beacon.proofs =
            (1..=4).map(|i| ProofEntry { target_idx: i, challenge_id: i, tag: [i; 16] }).collect();
        let wire = beacon.encode(&keys()).unwrap();
        assert_eq!(wire.len(), 163);
        assert!(wire.len() <= MAX_BEACON_BYTES);
        let decoded = FleetBeacon::decode(&wire, &keys(), Some(addr(2)), now).unwrap();
        assert_eq!(decoded, beacon);
        assert!(
            decoded.roster.is_none() && decoded.activity.is_none() && decoded.pod_state.is_none()
        );
    }
    #[test]
    fn rejects_invalid_flags_and_trailing_bytes() {
        let now = UnixMs(1_700_000_010_000);
        let try_flags = |flags: u16, extra: &[u8]| {
            let body = [
                &now.0.to_be_bytes()[..],
                &addr(1).bytes(),
                &[1u8; 16],
                &1u64.to_be_bytes(),
                &flags.to_be_bytes(),
                extra,
            ]
            .concat();
            FleetBeacon::decode(
                &keys().seal(VERSION, DOMAIN, &body).unwrap(),
                &keys(),
                Some(addr(2)),
                now,
            )
        };
        assert!(try_flags(1 << 7, &[]).is_none());
        assert!(try_flags(1 << ROSTER_FLAG_SHIFT, &[]).is_none());
        assert!(try_flags(0, &[0xFF]).is_none());
    }
}
