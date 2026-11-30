use super::observe::Observation;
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
    setting(
        0x0d,
        match mode {
            NoiseMode::Off => 1,
            NoiseMode::Anc => 2,
            NoiseMode::Transparency => 3,
            NoiseMode::Adaptive => 4,
        },
    )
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
    push_key(&mut body, "localscore")?;
    body.extend_from_slice(&[0x30, 0x64]);
    push_key(&mut body, "reason")?;
    push_key(&mut body, "Hijackv2")?;
    push_key(&mut body, "audioRoutingScore")?;
    body.extend_from_slice(&[0x31, 0x2d, 0x01]);
    push_key(&mut body, "audioRoutingSetOwnershipToFalse")?;
    body.push(0x01);
    push_key(&mut body, "remotescore")?;
    body.push(0xa5);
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
        packet: &[u8],
        local: Option<Address>,
        setup_time: Option<MonoMs>,
    ) -> (Option<FollowUp>, Vec<Observation>) {
        if let Some(now) = setup_time {
            if packet.starts_with(&[1, 0, 4, 0])
                && self.phase == Phase::Handshake
                && (packet.len() < 6 || packet[4..6] == [0, 0])
            {
                self.enter(Phase::Features, now);
                return (Some(FollowUp::Features), Vec::new());
            }
            if packet.starts_with(&[4, 0, 4, 0, 0x2b, 0]) && self.phase == Phase::Features {
                self.enter(Phase::Notifications, now);
                return (Some(FollowUp::Notifications), Vec::new());
            }
        }
        let mut events = Vec::new();
        if let Some(report) = parse_report(packet) {
            self.note_report(report, local, &mut events);
        }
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

    fn note_report(
        &mut self,
        report: Report,
        local: Option<Address>,
        events: &mut Vec<Observation>,
    ) {
        match report {
            Report::Battery(cells) => {
                self.saw_battery = true;
                let buds: Vec<Bud> = cells
                    .iter()
                    .filter_map(|c| if let Part::Bud(b) = c.part { Some(b) } else { None })
                    .collect();
                self.primary = buds.first().copied();
                self.secondary = buds.get(1).copied();
                for cell in cells {
                    let Part::Bud(bud) = cell.part else {
                        events.push(Observation::CaseBattery {
                            level: cell.level,
                            charging: cell.charging,
                        });
                        continue;
                    };
                    let place =
                        self.halves.iter().flatten().find(|h| h.bud == bud).and_then(|h| h.place);
                    let half = Half { bud, level: cell.level, charging: cell.charging, place };
                    if let Some(i) = self
                        .halves
                        .iter()
                        .position(|s| s.is_some_and(|h| h.bud == bud))
                        .or_else(|| self.halves.iter().position(|s| s.is_none()))
                    {
                        self.halves[i] = Some(half);
                    }
                    events.push(Observation::Bud {
                        bud,
                        level: cell.level,
                        charging: cell.charging,
                        place,
                    });
                }
                if let Some((p, s)) = self.pending_ears.take() {
                    self.apply_ears(p, s, events);
                }
            }
            Report::Ears { primary, secondary } => self.apply_ears(primary, secondary, events),
            Report::Ownership(local) => events.push(Observation::Ownership(local)),
            Report::Source { address, kind } => {
                let mine = local == Some(address);
                events.push(Observation::Source {
                    local: mine,
                    kind,
                    remote: (!mine).then_some(address),
                });
            }
            Report::Noise(m) => events.push(Observation::Noise(m)),
            Report::Identity { name, model } => events.push(Observation::Identity { name, model }),
            Report::Keys { irk, encryption } => events.push(Observation::Keys { irk, encryption }),
            Report::PodPeers { peers, owner } => {
                if matches!(self.phase, Phase::Notifications | Phase::Live) {
                    self.saw_roster = true;
                }
                events.push(Observation::PodPeers { peers, owner });
            }
        }
    }

    fn apply_ears(&mut self, primary: u8, secondary: u8, events: &mut Vec<Observation>) {
        let Some(primary_bud) = self.primary else {
            self.pending_ears = Some((primary, secondary));
            return;
        };
        self.saw_ears = true;
        if primary_bud == Bud::Headset {
            let worn = |b| match b {
                0 => Some(true),
                1 => Some(false),
                _ => None,
            };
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
                self.primary = Some(secondary_bud);
                self.secondary = Some(primary_bud);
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Report {
    Battery(Vec<Cell>),
    Ears { primary: u8, secondary: u8 },
    Ownership(bool),
    Source { address: Address, kind: u8 },
    Noise(NoiseMode),
    Identity { name: String, model: String },
    Keys { irk: [u8; 16], encryption: [u8; 16] },
    PodPeers { peers: Vec<Address>, owner: Option<Address> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    part: Part,
    level: u8,
    charging: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Bud(Bud),
    Case,
}

pub fn parse_report(p: &[u8]) -> Option<Report> {
    if !p.starts_with(&[4, 0, 4, 0]) || p.len() < 7 {
        return None;
    }
    match p[4] {
        0x04 if p[5] == 0 => parse_battery(p).map(Report::Battery),
        0x06 if p[5] == 0 && p.len() == 8 => Some(Report::Ears { primary: p[6], secondary: p[7] }),
        0x09 if p[5] == 0 && p.len() == 11 && p[6] == 0x06 && matches!(p[7], 0 | 1) => {
            Some(Report::Ownership(p[7] == 1))
        }
        0x09 if p[5] == 0 && p.len() == 11 && p[6] == 0x0d => Some(Report::Noise(match p[7] {
            1 => NoiseMode::Off,
            2 => NoiseMode::Anc,
            3 => NoiseMode::Transparency,
            4 => NoiseMode::Adaptive,
            _ => return None,
        })),
        0x0e if p[5] == 0 && p.len() == 13 && p[12] <= 2 => Some(Report::Source {
            address: Address::new([p[11], p[10], p[9], p[8], p[7], p[6]])?,
            kind: p[12],
        }),
        0x1d if p.len() >= 11 => {
            let mut pos = 11;
            let name = c_string(p, &mut pos)?;
            let model = c_string(p, &mut pos)?;
            let _mfr = c_string(p, &mut pos)?;
            Some(Report::Identity { name, model })
        }
        0x2e if p[5] == 0 => {
            connected_roster(p).map(|(peers, owner)| Report::PodPeers { peers, owner })
        }
        0x31 if p[5] == 0 && p[6] == 2 && p.len() >= 47 => {
            let tlv = |at: usize, tag: u8| -> Option<[u8; 16]> {
                (p.get(at) == Some(&tag) && u16::from_be_bytes([p[at + 1], p[at + 2]]) == 16)
                    .then(|| p[at + 4..at + 20].try_into().ok())
                    .flatten()
            };
            Some(Report::Keys { irk: tlv(7, 1)?, encryption: tlv(27, 4)? })
        }
        _ => None,
    }
}

fn connected_roster(p: &[u8]) -> Option<(Vec<Address>, Option<Address>)> {
    if p.len() < 9 {
        return None;
    }
    let count = p[8] as usize;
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

fn parse_battery(p: &[u8]) -> Option<Vec<Cell>> {
    let count = p[6] as usize;
    if count > 3 || p.len() != 7 + 5 * count {
        return None;
    }
    let mut cells = Vec::with_capacity(count);
    for i in 0..count {
        let o = 7 + 5 * i;
        if p[o + 1] != 1 || p[o + 4] != 1 || p[o + 2] > 100 {
            return None;
        }
        let part = match p[o] {
            1 => Part::Bud(Bud::Headset),
            2 => Part::Bud(Bud::Right),
            4 => Part::Bud(Bud::Left),
            8 => Part::Case,
            _ => return None,
        };
        if p[o + 3] != 4 {
            cells.push(Cell { part, level: p[o + 2], charging: p[o + 3] == 1 });
        }
    }
    Some(cells)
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
        assert!(parse_report(&battery).is_some());
        battery[8] = 0;
        assert!(parse_report(&battery).is_none());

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
