//! Unified encrypted fleet state beacon (`VERSION = 11`).
//!
//! Combines liveness (replacing `Presence` for enrolled hosts), seat/audio `Roster`,
//! `Activity` preference, compact `PodState`, broadcast revalidation `Challenge`,
//! and piggybacked pairwise X25519 `ProofEntry` tags into a single persistent BLE 5
//! extended advertisement (`<= 230B` `ServiceData`).
use super::crypto::{fresh_within, FleetKeys, Reader};
use super::pod_state;
use super::presence::{FRESH_MS, SKEW_MS};
use super::roster::{self, RosterFlag, Snapshot as RosterSnapshot};
use crate::types::{Address, UnixMs};

pub const VERSION: u8 = 11;
pub const DOMAIN: &[u8] = b"fleetpods-beacon-v1";
pub const MAX_BEACON_BYTES: usize = 230;
pub const MAX_PROOFS: usize = 8;

const ENVELOPE_OVERHEAD: usize = 1 + 12 + 16; // version + ChaCha20 nonce + Poly1305 tag
const HEADER_LEN: usize = 8 + 6 + 16 + 8 + 2; // 40B
const ROSTER_LEN: usize = 6 + 1 + 12 + 6 + 8; // 33B
const ACTIVITY_LEN: usize = 6 + 6 + 8; // 20B
const POD_STATE_LEN: usize = 6 + pod_state::COMPACT_STATE_LEN; // 30B
const CHALLENGE_LEN: usize = 1 + 16 + 4; // 21B
const PROOF_ENTRY_LEN: usize = 1 + 1 + 16; // 18B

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

impl RosterSection {
    pub fn into_snapshot(
        self,
        reporter: Address,
        session: [u8; 16],
        sequence: u64,
        sent: UnixMs,
    ) -> RosterSnapshot {
        RosterSnapshot {
            reporter,
            session,
            sequence,
            sent,
            accessory: self.accessory,
            peers: self.peers,
            audio_source: self.audio_source,
            last_use: self.last_use,
            flag: self.flag,
        }
    }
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

/// How many 18-byte proof entries fit within `MAX_BEACON_BYTES` alongside the selected sections.
pub fn max_proofs_for(
    has_roster: bool,
    has_activity: bool,
    has_pod_state: bool,
    has_challenge: bool,
) -> usize {
    let base = ENVELOPE_OVERHEAD
        + HEADER_LEN
        + usize::from(has_roster) * ROSTER_LEN
        + usize::from(has_activity) * ACTIVITY_LEN
        + usize::from(has_pod_state) * POD_STATE_LEN
        + usize::from(has_challenge) * CHALLENGE_LEN;
    let remaining = MAX_BEACON_BYTES.saturating_sub(base + 1); // +1 for proof count byte
    (remaining / PROOF_ENTRY_LEN).min(MAX_PROOFS)
}

impl FleetBeacon {
    pub fn encode(&self, keys: &FleetKeys) -> Option<Vec<u8>> {
        if self.sent.0 == 0
            || self.session == [0; 16]
            || self.seq == 0
            || self.proofs.len() > MAX_PROOFS
        {
            return None;
        }
        let mut flags: u16 = 0;
        if let Some(r) = &self.roster {
            let snap = r.clone().into_snapshot(self.reporter, self.session, self.seq, self.sent);
            if !roster::valid_snapshot(&snap) {
                return None;
            }
            flags |= FLAG_ROSTER | ((r.flag as u16) << ROSTER_FLAG_SHIFT);
        }
        if let Some(a) = &self.activity {
            if a.at.0 == 0
                || a.at.0 > self.sent.0.saturating_add(SKEW_MS)
                || self.reporter == a.accessory
                || a.owner == a.accessory
            {
                return None;
            }
            flags |= FLAG_ACTIVITY;
        }
        if let Some(p) = &self.pod_state {
            if self.reporter == p.accessory {
                return None;
            }
            flags |= FLAG_POD_STATE;
        }
        if let Some(c) = &self.challenge {
            if c.id == 0 {
                return None;
            }
            flags |= FLAG_CHALLENGE;
        }
        if !self.proofs.is_empty() {
            if self.proofs.iter().any(|p| p.target_idx >= 32 || p.challenge_id == 0) {
                return None;
            }
            flags |= FLAG_PROOFS;
        }

        let body_len = HEADER_LEN
            + usize::from(self.roster.is_some()) * ROSTER_LEN
            + usize::from(self.activity.is_some()) * ACTIVITY_LEN
            + usize::from(self.pod_state.is_some()) * POD_STATE_LEN
            + usize::from(self.challenge.is_some()) * CHALLENGE_LEN
            + if self.proofs.is_empty() { 0 } else { 1 + self.proofs.len() * PROOF_ENTRY_LEN };
        if ENVELOPE_OVERHEAD + body_len > MAX_BEACON_BYTES {
            return None;
        }

        let mut body = Vec::with_capacity(body_len);
        body.extend(self.sent.0.to_be_bytes());
        body.extend(self.reporter.bytes());
        body.extend(self.session);
        body.extend(self.seq.to_be_bytes());
        body.extend(flags.to_be_bytes());

        if let Some(r) = &self.roster {
            body.extend(r.accessory.bytes());
            body.push(r.peers.len() as u8);
            for slot in 0..2 {
                body.extend(r.peers.get(slot).map_or([0; 6], |p| p.bytes()));
            }
            body.extend(r.audio_source.map_or([0; 6], |a| a.bytes()));
            body.extend(r.last_use.0.to_be_bytes());
        }
        if let Some(a) = &self.activity {
            body.extend(a.accessory.bytes());
            body.extend(a.owner.bytes());
            body.extend(a.at.0.to_be_bytes());
        }
        if let Some(p) = &self.pod_state {
            body.extend(p.accessory.bytes());
            p.state.encode_compact(self.sent, &mut body);
        }
        if let Some(c) = &self.challenge {
            body.push(c.id);
            body.extend(c.nonce);
            body.extend(c.confirmed_mask.to_be_bytes());
        }
        if !self.proofs.is_empty() {
            body.push(self.proofs.len() as u8);
            for p in &self.proofs {
                body.push(p.target_idx);
                body.push(p.challenge_id);
                body.extend(p.tag);
            }
        }
        debug_assert_eq!(body.len(), body_len);
        let sealed = keys.seal(VERSION, DOMAIN, &body)?;
        (sealed.len() <= MAX_BEACON_BYTES).then_some(sealed)
    }

    pub fn decode(
        bytes: &[u8],
        keys: &FleetKeys,
        local: Option<Address>,
        now: UnixMs,
    ) -> Option<Self> {
        if bytes.first() != Some(&VERSION) || bytes.len() > MAX_BEACON_BYTES {
            return None;
        }
        let body = keys.open(VERSION, DOMAIN, &bytes[1..])?;
        let mut r = Reader::new(&body);
        let sent = r.unix()?;
        let reporter = r.addr()?;
        let session = r.take::<16>()?;
        let seq = r.u64()?;
        let flags = u16::from_be_bytes(r.take::<2>()?);

        if !fresh_within(sent, now, SKEW_MS, FRESH_MS, true)
            || local == Some(reporter)
            || session == [0; 16]
            || seq == 0
            || (flags & !ALLOWED_FLAGS) != 0
        {
            return None;
        }

        let has_roster = (flags & FLAG_ROSTER) != 0;
        let roster_flag_bits = (flags & ROSTER_FLAG_MASK) >> ROSTER_FLAG_SHIFT;
        if !has_roster && roster_flag_bits != 0 {
            return None;
        }
        let roster_flag = match roster_flag_bits {
            0 => RosterFlag::Plain,
            1 => RosterFlag::Pending,
            2 => RosterFlag::AudioIdle,
            3 => RosterFlag::Intent,
            _ => return None,
        };

        let roster = if has_roster {
            let accessory = r.addr()?;
            let count = usize::from(r.u8()?);
            if count > 2 {
                return None;
            }
            let mut peers = Vec::with_capacity(count);
            for slot in 0..2 {
                let raw = r.take::<6>()?;
                if slot < count {
                    peers.push(Address::new(raw)?);
                } else if raw != [0; 6] {
                    return None;
                }
            }
            let audio_source = r.opt_addr()?;
            let last_use = r.unix()?;
            let section =
                RosterSection { accessory, peers, audio_source, last_use, flag: roster_flag };
            let snap = section.clone().into_snapshot(reporter, session, seq, sent);
            if !roster::valid_snapshot(&snap) {
                return None;
            }
            Some(section)
        } else {
            None
        };

        let activity = if (flags & FLAG_ACTIVITY) != 0 {
            let accessory = r.addr()?;
            let owner = r.addr()?;
            let at = r.unix()?;
            if at.0 == 0
                || at.0 > sent.0.saturating_add(SKEW_MS)
                || at.0 > now.0.saturating_add(SKEW_MS)
                || reporter == accessory
                || owner == accessory
            {
                return None;
            }
            Some(ActivitySection { accessory, owner, at })
        } else {
            None
        };

        let pod_state = if (flags & FLAG_POD_STATE) != 0 {
            let accessory = r.addr()?;
            if reporter == accessory {
                return None;
            }
            let state = pod_state::State::decode_compact(&mut r, sent, now)?;
            Some(PodStateSection { accessory, state })
        } else {
            None
        };

        let challenge = if (flags & FLAG_CHALLENGE) != 0 {
            let id = r.u8()?;
            if id == 0 {
                return None;
            }
            let nonce = r.take::<16>()?;
            let confirmed_mask = u32::from_be_bytes(r.take::<4>()?);
            Some(ChallengeSection { id, nonce, confirmed_mask })
        } else {
            None
        };

        let proofs = if (flags & FLAG_PROOFS) != 0 {
            let count = usize::from(r.u8()?);
            if count == 0 || count > MAX_PROOFS {
                return None;
            }
            let mut list = Vec::with_capacity(count);
            for _ in 0..count {
                let target_idx = r.u8()?;
                let challenge_id = r.u8()?;
                let tag = r.take::<16>()?;
                if target_idx >= 32 || challenge_id == 0 {
                    return None;
                }
                list.push(ProofEntry { target_idx, challenge_id, tag });
            }
            list
        } else {
            Vec::new()
        };

        r.rest().is_empty().then_some(FleetBeacon {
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
    use crate::pods::reports::{Accessory, Pod};
    use crate::types::{Battery, Clock, LidState, MonoMs};

    fn addr(n: u8) -> Address {
        Address::new([0x22, 0x00, 0x00, 0x00, 0x00, n]).unwrap()
    }
    fn keys() -> FleetKeys {
        FleetKeys { id: [0x33; 16], key: [0x77; 32] }
    }

    #[test]
    fn full_playing_host_beacon_fits_budget_and_round_trips() {
        let now = Clock::new(10_000, 1_700_000_010_000);
        let mut acc = Accessory::default();
        acc.note_pod(
            false,
            Pod {
                battery: Battery::new(85, false).unwrap(),
                in_ear: Some(true),
                in_case: Some(false),
            },
            MonoMs(9_500),
        );
        acc.note_pod(
            true,
            Pod {
                battery: Battery::new(80, true).unwrap(),
                in_ear: Some(false),
                in_case: Some(true),
            },
            MonoMs(9_000),
        );
        acc.case_battery =
            crate::types::Evidence::fresh(Battery::new(60, false).unwrap(), MonoMs(8_000));
        acc.lid.observe(LidState::Open, MonoMs(7_000));

        let beacon = FleetBeacon {
            sent: now.unix,
            reporter: addr(1),
            session: [0xAA; 16],
            seq: 42,
            roster: Some(RosterSection {
                accessory: addr(9),
                peers: vec![addr(1), addr(2)],
                audio_source: Some(addr(1)),
                last_use: UnixMs(now.unix.0 - 500),
                flag: RosterFlag::AudioIdle,
            }),
            activity: Some(ActivitySection {
                accessory: addr(9),
                owner: addr(1),
                at: UnixMs(now.unix.0 - 2_000),
            }),
            pod_state: Some(PodStateSection {
                accessory: addr(9),
                state: pod_state::State::capture(&acc, now),
            }),
            challenge: Some(ChallengeSection { id: 7, nonce: [0x55; 16], confirmed_mask: 0b0110 }),
            proofs: vec![
                ProofEntry { target_idx: 1, challenge_id: 3, tag: [0x11; 16] },
                ProofEntry { target_idx: 2, challenge_id: 9, tag: [0x22; 16] },
            ],
        };

        let wire = beacon.encode(&keys()).unwrap();
        // Worst-case 3-node playing host with ALL 5 sections + 2 proofs is 210B!
        assert_eq!(wire.len(), 210);
        assert!(wire.len() <= MAX_BEACON_BYTES);
        assert_eq!(max_proofs_for(true, true, true, true), 3);
        assert_eq!(max_proofs_for(false, false, false, true), 7);

        let decoded = FleetBeacon::decode(&wire, &keys(), Some(addr(2)), now.unix).unwrap();
        assert_eq!(decoded.sent, beacon.sent);
        assert_eq!(decoded.reporter, beacon.reporter);
        assert_eq!(decoded.session, beacon.session);
        assert_eq!(decoded.seq, beacon.seq);
        assert_eq!(decoded.roster, beacon.roster);
        assert_eq!(decoded.activity, beacon.activity);
        assert_eq!(decoded.challenge, beacon.challenge);
        assert_eq!(decoded.proofs, beacon.proofs);
        let dp = decoded.pod_state.unwrap();
        let bp = beacon.pod_state.unwrap();
        assert_eq!(dp.accessory, bp.accessory);
        let projected_d = pod_state::Sharing::project(
            &pod_state::Packet {
                identity: pod_state::Identity {
                    reporter: addr(1),
                    accessory: addr(9),
                    session: [0xAA; 16],
                },
                sequence: 1,
                sent: now.unix,
                state: dp.state,
            },
            &Accessory::default(),
            false,
            now,
        )
        .0;
        assert_eq!(
            projected_d.left.known().map(|p| p.battery),
            acc.left.known().map(|p| p.battery)
        );
        assert_eq!(
            projected_d.right.known().map(|p| p.battery),
            acc.right.known().map(|p| p.battery)
        );
        assert_eq!(projected_d.left.known().and_then(|p| p.in_ear), Some(true));
        assert_eq!(projected_d.right.known().and_then(|p| p.in_case), Some(true));
        assert_eq!(projected_d.case_battery.known(), acc.case_battery.known());
        assert_eq!(projected_d.lid.latest.known(), Some(&LidState::Open));
        // Self-reflected beacon is ignored.
        assert!(FleetBeacon::decode(&wire, &keys(), Some(addr(1)), now.unix).is_none());
        // Wrong key fails.
        let other = FleetKeys { id: [0x33; 16], key: [0x88; 32] };
        assert!(FleetBeacon::decode(&wire, &other, Some(addr(2)), now.unix).is_none());
        // Tampered byte fails.
        let mut tampered = wire.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(FleetBeacon::decode(&tampered, &keys(), Some(addr(2)), now.unix).is_none());
        // Stale timestamp beyond FRESH_MS fails.
        assert!(FleetBeacon::decode(
            &wire,
            &keys(),
            Some(addr(2)),
            UnixMs(now.unix.0 + FRESH_MS + 1)
        )
        .is_none());
    }

    #[test]
    fn paused_beacon_carries_only_challenge_and_proofs_and_fits_8_node_fleet() {
        let now = UnixMs(1_700_000_010_000);
        let proofs: Vec<_> =
            (1..=7).map(|i| ProofEntry { target_idx: i, challenge_id: i, tag: [i; 16] }).collect();
        let beacon = FleetBeacon {
            sent: now,
            reporter: addr(1),
            session: [0xBB; 16],
            seq: 1,
            roster: None,
            activity: None,
            pod_state: None,
            challenge: Some(ChallengeSection { id: 1, nonce: [0x44; 16], confirmed_mask: 0 }),
            proofs,
        };
        let wire = beacon.encode(&keys()).unwrap();
        assert_eq!(wire.len(), 217);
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
        let mut body = Vec::new();
        body.extend(now.0.to_be_bytes());
        body.extend(addr(1).bytes());
        body.extend([1u8; 16]);
        body.extend(1u64.to_be_bytes());
        // Reserved flag bit set (bit 7).
        body.extend((1u16 << 7).to_be_bytes());
        let bad_flags = keys().seal(VERSION, DOMAIN, &body).unwrap();
        assert!(FleetBeacon::decode(&bad_flags, &keys(), Some(addr(2)), now).is_none());

        // RosterFlag bits set when FLAG_ROSTER is unset.
        let len = body.len();
        body[len - 2..].copy_from_slice(&(1u16 << ROSTER_FLAG_SHIFT).to_be_bytes());
        let bad_rflag = keys().seal(VERSION, DOMAIN, &body).unwrap();
        assert!(FleetBeacon::decode(&bad_rflag, &keys(), Some(addr(2)), now).is_none());

        // Trailing garbage byte rejected.
        body[len - 2..].copy_from_slice(&0u16.to_be_bytes());
        body.push(0xFF);
        let trailing = keys().seal(VERSION, DOMAIN, &body).unwrap();
        assert!(FleetBeacon::decode(&trailing, &keys(), Some(addr(2)), now).is_none());
    }
}
