use crate::types::{Address, MonoMs, NoiseMode};

pub const SETUP_BUDGET_MS: u64 = 25_000;
pub const HANDSHAKE_WAIT_MS: u64 = 2_000;
pub const NOTIFY_WAIT_MS: u64 = 22_000;

const HANDSHAKE: &[u8] = &[0, 0, 4, 0, 1, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0];
const FEATURES: &[u8] = &[4, 0, 4, 0, 0x4d, 0, 0xd7, 0, 0, 0, 0, 0, 0, 0];
const NOTIFICATIONS: &[u8] = &[4, 0, 4, 0, 0x0f, 0, 0xff, 0xff, 0xff, 0xff];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outgoing {
    Handshake,
    Features,
    Notifications,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FollowUp {
    Features,
    Notifications,
}

impl FollowUp {
    pub fn bytes(self) -> &'static [u8] {
        match self {
            Self::Features => FEATURES,
            Self::Notifications => NOTIFICATIONS,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Observation {
    Bud { bud: Bud, level: u8, charging: bool, place: Option<Place> },
    HeadWear { primary: Option<bool>, secondary: Option<bool> },
    CaseBattery { level: u8, charging: bool },
    Ownership(bool),
    Source { local: bool, kind: u8, remote: Option<Address> },
    Noise(NoiseMode),
    Identity { name: String, model: String },
    Keys { irk: [u8; 16], encryption: [u8; 16] },
    PodPeers { peers: Vec<Address>, owner: Option<Address> },
    PeerName { address: Address, label: String },
    PeerPlaying { address: Address, playing: bool },
    PriorityAcknowledged,
    PeerReconnect(Address),
    Ready,
}

pub fn classify_outgoing(bytes: &[u8]) -> Option<Outgoing> {
    if bytes.starts_with(HANDSHAKE) {
        Some(Outgoing::Handshake)
    } else if bytes.starts_with(FEATURES) {
        Some(Outgoing::Features)
    } else if bytes.starts_with(NOTIFICATIONS) {
        Some(Outgoing::Notifications)
    } else {
        None
    }
}

pub fn request_keys() -> &'static [u8] {
    &[4, 0, 4, 0, 0x30, 0, 5, 0]
}

fn setting(id: u8, value: u8) -> Vec<u8> {
    vec![4, 0, 4, 0, 9, 0, id, value, 0, 0, 0]
}

pub fn noise_mode(mode: NoiseMode) -> Vec<u8> {
    setting(0x0d, mode.wire() as u8 + 1)
}
pub fn conversation(enabled: bool) -> Vec<u8> {
    setting(0x28, if enabled { 1 } else { 2 })
}
pub fn ownership(claim: bool) -> Vec<u8> {
    setting(0x06, u8::from(claim))
}
pub fn one_bud(enabled: bool) -> Vec<u8> {
    setting(0x1b, if enabled { 1 } else { 2 })
}
pub fn adaptive_level(level: u8) -> Vec<u8> {
    setting(0x2e, level.min(100))
}

pub fn priority(first: Address, second: Option<Address>) -> Option<Vec<u8>> {
    if second == Some(first) {
        return None;
    }
    let mut pkt = vec![4, 0, 4, 0, 0x14, 0, if second.is_some() { 2 } else { 1 }];
    pkt.extend(first.bytes().into_iter().rev());
    if let Some(s) = second {
        pkt.extend(s.bytes().into_iter().rev());
    }
    Some(pkt)
}

pub fn priority_acknowledged(packet: &[u8]) -> bool {
    packet == [4, 0, 4, 0, 0x40, 0, 0x14, 0, 0, 0, 0, 0]
}

pub fn peer_reconnect(packet: &[u8]) -> Option<Address> {
    if packet.len() < 12 || !packet.starts_with(&[4, 0, 4, 0, 0x11, 0]) {
        return None;
    }
    let marker = b"omarchyReconnect";
    let at = packet.windows(marker.len()).position(|w| w == marker)?;
    (packet.get(at + marker.len()) == Some(&1))
        .then(|| Address::new([packet[11], packet[10], packet[9], packet[8], packet[7], packet[6]]))
        .flatten()
}

pub fn reconnect_request(peer: Address, local: Address) -> Option<Vec<u8>> {
    if peer == local {
        return None;
    }
    let push_key = |out: &mut Vec<u8>, text: &str| {
        let b = text.as_bytes();
        let len = u8::try_from(b.len()).ok().filter(|l| (1..=32).contains(l))?;
        out.push(0x40 + len);
        out.extend_from_slice(b);
        Some(())
    };
    let mut body = vec![0x01, 0xe7];
    for (k, v) in [
        ("localscore", &[0x30, 0x64][..]),
        ("reason", b"\x48Hijackv2"),
        ("audioRoutingScore", &[0x31, 0x2d, 0x01]),
        ("audioRoutingSetOwnershipToFalse", &[0x01]),
        ("remotescore", &[0xa5]),
    ] {
        push_key(&mut body, k)?;
        body.extend_from_slice(v);
    }
    push_key(&mut body, "btAddress")?;
    push_key(&mut body, &local.display())?;
    push_key(&mut body, "omarchyReconnect")?;
    body.push(0x01);
    let mut pkt = vec![4, 0, 4, 0, 0x10, 0];
    pkt.extend(peer.bytes().into_iter().rev());
    pkt.extend(u16::try_from(body.len()).ok()?.to_le_bytes());
    pkt.extend(body);
    Some(pkt)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum Phase {
    #[default]
    Connecting,
    Handshake,
    Features,
    Notifications,
    Live,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Bud {
    Left,
    Right,
    Headset,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Place {
    InEar,
    Out,
    InCase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Half {
    bud: Bud,
    level: u8,
    charging: bool,
    place: Option<Place>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Setup {
    phase: Phase,
    deadline: Option<MonoMs>,
    primary: Option<Bud>,
    secondary: Option<Bud>,
    pending_ears: Option<(u8, u8)>,
    saw_battery: bool,
    saw_ears: bool,
    saw_roster: bool,
    halves: [Option<Half>; 2],
}

impl Setup {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stage(&self) -> super::link::Stage {
        use super::link::Stage;
        match self.phase {
            Phase::Connecting => Stage::Connecting,
            Phase::Handshake => Stage::Handshake,
            Phase::Features => Stage::Features,
            Phase::Notifications | Phase::Live => Stage::Notifications,
        }
    }

    pub fn deadline(&self) -> Option<MonoMs> {
        self.deadline
    }

    fn enter(&mut self, phase: Phase, now: MonoMs) {
        self.phase = phase;
        self.deadline = match phase {
            Phase::Connecting | Phase::Features => Some(now.saturating_add(SETUP_BUDGET_MS)),
            Phase::Handshake => Some(now.saturating_add(HANDSHAKE_WAIT_MS)),
            Phase::Notifications => Some(now.saturating_add(NOTIFY_WAIT_MS)),
            Phase::Live => self.deadline,
        };
    }

    pub fn connect(&mut self, not_before: MonoMs) {
        *self = Self::default();
        self.enter(Phase::Connecting, not_before);
    }

    pub fn start(&mut self, now: MonoMs) -> &'static [u8] {
        *self = Self::default();
        self.enter(Phase::Handshake, now);
        HANDSHAKE
    }

    pub fn observe(
        &mut self,
        p: &[u8],
        local: Option<Address>,
        setup_time: Option<MonoMs>,
    ) -> (Option<FollowUp>, Vec<Observation>) {
        if let Some(now) = setup_time {
            if p.starts_with(&[1, 0, 4, 0])
                && self.phase == Phase::Handshake
                && (p.len() < 6 || p[4..6] == [0, 0])
            {
                self.enter(Phase::Features, now);
                return (Some(FollowUp::Features), Vec::new());
            }
            if p.starts_with(&[4, 0, 4, 0, 0x2b, 0]) && self.phase == Phase::Features {
                self.enter(Phase::Notifications, now);
                return (Some(FollowUp::Notifications), Vec::new());
            }
        }
        let mut events = Vec::new();
        if let Some(r) = super::peer::parse(p) {
            if let Some(label) = r.name {
                events.push(Observation::PeerName { address: r.sender, label });
            }
            if let Some(playing) = r.playing {
                events.push(Observation::PeerPlaying { address: r.sender, playing });
            }
        }
        if priority_acknowledged(p) {
            events.push(Observation::PriorityAcknowledged);
        }
        if let Some(peer) = peer_reconnect(p) {
            events.push(Observation::PeerReconnect(peer));
        }
        self.parse_report(p, local, &mut events);
        if self.saw_battery
            && (self.saw_ears || self.saw_roster)
            && self.phase == Phase::Notifications
        {
            if let Some(now) = setup_time {
                self.enter(Phase::Live, now);
                events.push(Observation::Ready);
            }
        }
        (None, events)
    }

    fn parse_report(&mut self, p: &[u8], local: Option<Address>, events: &mut Vec<Observation>) {
        if !p.starts_with(&[4, 0, 4, 0]) || p.len() < 7 {
            return;
        }
        match p[4] {
            0x04 if p[5] == 0 => self.apply_battery(p, events),
            0x06 if p[5] == 0 && p.len() == 8 => self.apply_ears(p[6], p[7], events),
            0x09 if p[5] == 0 && p.len() == 11 && p[6] == 0x06 && matches!(p[7], 0 | 1) => {
                events.push(Observation::Ownership(p[7] == 1));
            }
            0x09 if p[5] == 0 && p.len() == 11 && p[6] == 0x0d => {
                if let Some(mode) = NoiseMode::from_wire(i64::from(p[7]) - 1) {
                    events.push(Observation::Noise(mode));
                }
            }
            0x0e if p[5] == 0 && p.len() == 13 && p[12] <= 2 => {
                if let Some(address) = Address::new([p[11], p[10], p[9], p[8], p[7], p[6]]) {
                    let mine = local == Some(address);
                    events.push(Observation::Source {
                        local: mine,
                        kind: p[12],
                        remote: (!mine).then_some(address),
                    });
                }
            }
            0x1d if p.len() >= 11 => {
                let mut pos = 11;
                if let (Some(name), Some(model), Some(_)) =
                    (c_string(p, &mut pos), c_string(p, &mut pos), c_string(p, &mut pos))
                {
                    events.push(Observation::Identity { name, model });
                }
            }
            0x2e if p[5] == 0 => {
                if let Some((peers, owner)) = connected_roster(p) {
                    if matches!(self.phase, Phase::Notifications | Phase::Live) {
                        self.saw_roster = true;
                    }
                    events.push(Observation::PodPeers { peers, owner });
                }
            }
            0x31 if p[5] == 0 && p[6] == 2 && p.len() >= 47 => {
                let tlv = |at: usize, tag: u8| -> Option<[u8; 16]> {
                    (p.get(at) == Some(&tag) && u16::from_be_bytes([p[at + 1], p[at + 2]]) == 16)
                        .then(|| p[at + 4..at + 20].try_into().ok())
                        .flatten()
                };
                if let (Some(irk), Some(encryption)) = (tlv(7, 1), tlv(27, 4)) {
                    events.push(Observation::Keys { irk, encryption });
                }
            }
            _ => {}
        }
    }

    fn apply_battery(&mut self, p: &[u8], events: &mut Vec<Observation>) {
        let count = p[6] as usize;
        if count > 3 || p.len() != 7 + 5 * count {
            return;
        }
        let mut cells = Vec::with_capacity(count);
        for i in 0..count {
            let o = 7 + 5 * i;
            if p[o + 1] != 1 || p[o + 4] != 1 || p[o + 2] > 100 {
                return;
            }
            let bud = match p[o] {
                1 => Some(Bud::Headset),
                2 => Some(Bud::Right),
                4 => Some(Bud::Left),
                8 => None,
                _ => return,
            };
            if p[o + 3] != 4 {
                cells.push((bud, p[o + 2], p[o + 3] == 1));
            }
        }
        self.saw_battery = true;
        let buds: Vec<Bud> = cells.iter().filter_map(|(b, _, _)| *b).collect();
        (self.primary, self.secondary) = (buds.first().copied(), buds.get(1).copied());
        for (bud, level, charging) in cells {
            let Some(bud) = bud else {
                events.push(Observation::CaseBattery { level, charging });
                continue;
            };
            let place = self.halves.iter().flatten().find(|h| h.bud == bud).and_then(|h| h.place);
            if let Some(i) = self
                .halves
                .iter()
                .position(|s| s.is_some_and(|h| h.bud == bud))
                .or_else(|| self.halves.iter().position(|s| s.is_none()))
            {
                self.halves[i] = Some(Half { bud, level, charging, place });
            }
            events.push(Observation::Bud { bud, level, charging, place });
        }
        if let Some((p, s)) = self.pending_ears.take() {
            self.apply_ears(p, s, events);
        }
    }

    fn apply_ears(&mut self, primary: u8, secondary: u8, events: &mut Vec<Observation>) {
        let Some(primary_bud) = self.primary else {
            self.pending_ears = Some((primary, secondary));
            return;
        };
        self.saw_ears = true;
        if primary_bud == Bud::Headset {
            let worn = |b| (b <= 1).then_some(b == 0);
            events
                .push(Observation::HeadWear { primary: worn(primary), secondary: worn(secondary) });
            return;
        }
        if let Some(secondary_bud) = self.secondary {
            let moved = |bud, byte| {
                let place = place_of(byte);
                self.halves
                    .iter()
                    .flatten()
                    .find(|h| h.bud == bud)
                    .and_then(|h| h.place)
                    .is_some_and(|old| place.is_some_and(|new| new != old)) as u8
            };
            if moved(secondary_bud, primary) + moved(primary_bud, secondary)
                < moved(primary_bud, primary) + moved(secondary_bud, secondary)
            {
                eprintln!("fleetpodsd: ear report reads as a primary/secondary role swap");
                (self.primary, self.secondary) = (Some(secondary_bud), Some(primary_bud));
                return self.apply_ears(primary, secondary, events);
            }
        }
        self.place(primary_bud, primary, events);
        if let Some(bud) = self.secondary {
            self.place(bud, secondary, events);
        }
    }

    fn place(&mut self, bud: Bud, byte: u8, events: &mut Vec<Observation>) {
        let place = place_of(byte);
        let Some(Some(half)) = self.halves.iter_mut().find(|h| h.is_some_and(|h| h.bud == bud))
        else {
            return;
        };
        half.place = place;
        events.push(Observation::Bud { bud, level: half.level, charging: half.charging, place });
    }
}

fn place_of(b: u8) -> Option<Place> {
    match b {
        0 => Some(Place::InEar),
        1 => Some(Place::Out),
        2 => Some(Place::InCase),
        _ => None,
    }
}

fn connected_roster(p: &[u8]) -> Option<(Vec<Address>, Option<Address>)> {
    let count = *p.get(8)? as usize;
    if p.len() != 9 + count * 8 {
        return None;
    }
    let (mut seen, mut connected, mut owners) = (Vec::with_capacity(count), Vec::new(), Vec::new());
    for i in 0..count {
        let at = 9 + i * 8;
        let bytes: [u8; 6] = p.get(at..at + 6)?.try_into().ok()?;
        if bytes == [0; 6] || bytes[0] & 1 != 0 || seen.contains(&bytes) {
            return None;
        }
        seen.push(bytes);
        if p.get(at + 6) == Some(&2) {
            let addr = Address::new(bytes)?;
            connected.push(addr);
            if p[at + 7] & 0x02 != 0 {
                owners.push(addr);
            }
        }
    }
    Some((connected, (owners.len() == 1).then(|| owners[0])))
}

fn c_string(p: &[u8], pos: &mut usize) -> Option<String> {
    if *pos > p.len() {
        return None;
    }
    let start = *pos;
    while *pos < p.len() && p[*pos] != 0 {
        *pos += 1;
    }
    let text = String::from_utf8(p[start..*pos].to_vec()).ok()?;
    if *pos < p.len() {
        *pos += 1;
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aap_parsers_reject_truncated_and_malformed_frames() {
        let mut battery = [4, 0, 4, 0, 4, 0, 3, 2, 1, 80, 5, 1, 4, 1, 79, 5, 1, 8, 1, 52, 2, 1];
        assert!(!Setup::new().observe(&battery, None, Some(MonoMs(0))).1.is_empty());
        battery[8] = 0;
        assert!(Setup::new().observe(&battery, None, Some(MonoMs(0))).1.is_empty());

        let first = Address::parse("02:00:00:00:00:01").unwrap();
        let second = Address::parse("02:00:00:00:00:02").unwrap();
        let mut roster = vec![4, 0, 4, 0, 0x2e, 0, 1, 2, 2];
        roster.extend(first.bytes());
        roster.extend([2, 3]);
        roster.extend(second.bytes());
        roster.extend([2, 1]);
        assert!(matches!(
            Setup::new().observe(&roster, None, Some(MonoMs(0))).1[..],
            [Observation::PodPeers { owner: Some(o), .. }] if o == first
        ));
        roster.pop();
        assert!(Setup::new().observe(&roster, None, Some(MonoMs(0))).1.is_empty());

        let mut keys = vec![4, 0, 4, 0, 0x31, 0, 2, 1, 0, 0x10, 0];
        keys.extend_from_slice(&[0x11; 16]);
        keys.extend_from_slice(&[4, 0, 0x10, 0]);
        keys.extend_from_slice(&[0x22; 16]);
        assert!(matches!(
            Setup::new().observe(&keys, None, Some(MonoMs(0))).1[..],
            [Observation::Keys { irk, encryption }] if irk == [0x11; 16] && encryption == [0x22; 16]
        ));
        keys.pop();
        assert!(Setup::new().observe(&keys, None, Some(MonoMs(0))).1.is_empty());
        assert!(priority(first, Some(first)).is_none());
        assert!(reconnect_request(first, first).is_none());
    }
}
