use super::link::Stage;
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
        [FEATURES, NOTIFICATIONS][self as usize]
    }
}
#[derive(Clone, Debug, PartialEq)]
pub enum Observation {
    BudBattery { bud: Bud, level: u8, charging: bool },
    BudPlace { bud: Bud, place: Option<Place> },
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
    [
        (HANDSHAKE, Outgoing::Handshake),
        (FEATURES, Outgoing::Features),
        (NOTIFICATIONS, Outgoing::Notifications),
    ]
    .into_iter()
    .find_map(|(p, k)| bytes.starts_with(p).then_some(k))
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
pub fn conversation(on: bool) -> Vec<u8> {
    setting(0x28, if on { 1 } else { 2 })
}
pub fn ownership(claim: bool) -> Vec<u8> {
    setting(0x06, u8::from(claim))
}
pub fn one_bud(on: bool) -> Vec<u8> {
    setting(0x1b, if on { 1 } else { 2 })
}
pub fn adaptive_level(level: u8) -> Vec<u8> {
    setting(0x2e, level.min(100))
}
pub fn priority(first: Address, second: Option<Address>) -> Option<Vec<u8>> {
    ret!(second == Some(first), None);
    let mut pkt = vec![4, 0, 4, 0, 0x14, 0, if second.is_some() { 2 } else { 1 }];
    pkt.extend(first.bytes().into_iter().rev());
    if let Some(s) = second {
        pkt.extend(s.bytes().into_iter().rev());
    }
    Some(pkt)
}
pub fn reconnect_request(peer: Address, local: Address) -> Option<Vec<u8>> {
    ret!(peer == local, None);
    let mut body = vec![0x01, 0xe7];
    for (k, v) in [
        ("localscore", &[0x30, 0x64][..]),
        ("reason", b"\x48Hijackv2"),
        ("audioRoutingScore", &[0x31, 0x2d, 0x01]),
        ("audioRoutingSetOwnershipToFalse", &[0x01]),
        ("remotescore", &[0xa5]),
    ] {
        put_string(&mut body, k);
        body.extend_from_slice(v);
    }
    put_str_kv(&mut body, &[("btAddress", local.display().as_str())]);
    put_string(&mut body, "omarchyReconnect");
    body.push(0x01);
    Some(peer_envelope(peer, body))
}
#[derive(Debug, PartialEq, Eq)]
pub struct PeerReport {
    pub sender: Address,
    pub name: Option<String>,
    pub playing: Option<bool>,
}
pub fn parse_peer_relay(p: &[u8]) -> Option<PeerReport> {
    ret!(p.len() < 16 || p.len() > 2048 || !p.starts_with(&[4, 0, 4, 0, 0x11, 0]), None);
    let sender = rev_addr(&p[6..12]).filter(|a| a.bytes()[0] & 1 == 0)?;
    let len = usize::from(u16::from_le_bytes([p[12], p[13]]));
    ret!(p.len() != 14 + len || p[14] != 1, None);
    let fields = p[15].checked_sub(0xe0).filter(|n| *n <= 14)?;
    let mut body = &p[16..];
    let (mut name, mut app, mut streaming, mut dict) = (None, None, None, false);
    let mut keys = std::collections::BTreeSet::new();
    for _ in 0..fields {
        let key = relay_string(&mut body)?;
        ret!(!keys.insert(key), None);
        match key {
            "btName" => {
                name = Some(crate::devices::valid_label(relay_string(&mut body)?)?.to_owned())
            }
            "playingApp" => {
                let v = relay_string(&mut body)?;
                if v.starts_with("com.apple.inputmethod.") {
                    dict = true;
                } else if v != "Unknown" {
                    app = Some(!v.is_empty() && v != "NA");
                }
            }
            "hostStreamingState" => {
                streaming = match relay_string(&mut body)? {
                    "YES" => Some(true),
                    "NO" => Some(false),
                    _ => None,
                }
            }
            _ => match *body.first()? {
                0x40..=0x62 => {
                    relay_string(&mut body)?;
                }
                0x01..=0x04 | 0x08..=0x2f => {
                    take(&mut body, 1)?;
                }
                m @ 0x30..=0x33 => {
                    take(&mut body, 1 + (1 << (m - 0x30)))?;
                }
                _ => return None,
            },
        }
    }
    let playing = if dict {
        Some(false)
    } else if app == Some(true) || streaming == Some(true) {
        Some(true)
    } else {
        app.or(streaming)
    };
    body.is_empty().then_some(PeerReport { sender, name, playing })
}
fn take<'a>(body: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
    let (v, rest) = body.split_at_checked(len)?;
    *body = rest;
    Some(v)
}
fn relay_string<'a>(body: &mut &'a [u8]) -> Option<&'a str> {
    let len = match take(body, 1)?[0] {
        m @ 0x40..=0x60 => usize::from(m - 0x40),
        0x61 => usize::from(take(body, 1)?[0]),
        0x62 => usize::from(u16::from_le_bytes(take(body, 2)?.try_into().ok()?)),
        _ => return None,
    };
    std::str::from_utf8(take(body, len)?).ok()
}
fn put_string(body: &mut Vec<u8>, text: &str) {
    let b = text.as_bytes();
    if b.len() <= 32 {
        body.push(0x40 + b.len() as u8);
    } else {
        body.extend([0x61, b.len() as u8]);
    }
    body.extend(b);
}
fn put_str_kv(body: &mut Vec<u8>, pairs: &[(&str, &str)]) {
    for &(k, v) in pairs {
        put_string(body, k);
        put_string(body, v);
    }
}
fn peer_envelope(target: Address, body: Vec<u8>) -> Vec<u8> {
    let mut pkt = vec![4, 0, 4, 0, 0x10, 0];
    pkt.extend(target.bytes().into_iter().rev());
    pkt.extend((body.len() as u16).to_le_bytes());
    pkt.extend(body);
    pkt
}
fn host_label(host: &str) -> String {
    format!("Omarchy - {}", host.chars().filter(|c| !c.is_control()).take(48).collect::<String>())
}
pub fn media_information(local: Address, peer: Address, host: &str, playing: bool) -> Vec<u8> {
    let (label, addr, mut media) = (host_label(host), local.display(), vec![1, 0xe5]);
    put_str_kv(
        &mut media,
        &[
            ("playingApp", if playing { "Omarchy" } else { "NA" }),
            ("hostStreamingState", if playing { "YES" } else { "NO" }),
            ("btAddress", &addr),
            ("btName", &label),
        ],
    );
    put_string(&mut media, "otherDeviceAudioCategory");
    media.extend(if playing { &[0x31, 0x2d, 1][..] } else { &[0x30, 100][..] });
    peer_envelope(peer, media)
}
pub fn introduction(local: Address, peer: Address, host: &str, playing: bool) -> Vec<Vec<u8>> {
    ret!(local == peer, Vec::new());
    let (label, addr, mut join) = (host_label(host), local.display(), vec![1, 0xe5]);
    for (k, v) in [("idleTime", 8u8), ("newTipi", 1)] {
        put_string(&mut join, k);
        join.push(v);
    }
    put_str_kv(&mut join, &[("btAddress", &addr), ("btName", &label)]);
    put_string(&mut join, "nearbyAudioScore");
    join.push(0x0e);
    vec![media_information(local, peer, host, playing), peer_envelope(peer, join)]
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
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Setup {
    stage: Stage,
    deadline: Option<MonoMs>,
    primary: Option<Bud>,
    secondary: Option<Bud>,
    pending_ears: Option<(u8, u8)>,
    saw_battery: bool,
    saw_ears: bool,
    saw_roster: bool,
    places: [Option<Place>; 2],
}
impl Default for Setup {
    fn default() -> Self {
        Self {
            stage: Stage::Connecting,
            deadline: None,
            primary: None,
            secondary: None,
            pending_ears: None,
            saw_battery: false,
            saw_ears: false,
            saw_roster: false,
            places: [None; 2],
        }
    }
}
impl Setup {
    pub fn stage(&self) -> Stage {
        self.stage
    }
    pub fn deadline(&self) -> Option<MonoMs> {
        self.deadline
    }
    fn enter(&mut self, stage: Stage, now: MonoMs) {
        self.stage = stage;
        self.deadline = Some(
            now + match stage {
                Stage::Handshake => HANDSHAKE_WAIT_MS,
                Stage::Notifications => NOTIFY_WAIT_MS,
                _ => SETUP_BUDGET_MS,
            },
        );
    }
    pub fn connect(&mut self, not_before: MonoMs) {
        *self = Self::default();
        self.enter(Stage::Connecting, not_before);
    }
    pub fn start(&mut self, now: MonoMs) -> &'static [u8] {
        *self = Self::default();
        self.enter(Stage::Handshake, now);
        HANDSHAKE
    }
    pub fn observe(
        &mut self,
        p: &[u8],
        loc: Option<Address>,
        st: Option<MonoMs>,
    ) -> (Option<FollowUp>, Vec<Observation>) {
        if let Some(now) = st {
            if p.starts_with(&[1, 0, 4, 0])
                && self.stage == Stage::Handshake
                && (p.len() < 6 || p[4..6] == [0, 0])
            {
                self.enter(Stage::Features, now);
                return (Some(FollowUp::Features), Vec::new());
            }
            if p.starts_with(&[4, 0, 4, 0, 0x2b, 0]) && self.stage == Stage::Features {
                self.enter(Stage::Notifications, now);
                return (Some(FollowUp::Notifications), Vec::new());
            }
        }
        let mut events = Vec::new();
        if let Some(r) = parse_peer_relay(p) {
            if let Some(label) = r.name {
                events.push(Observation::PeerName { address: r.sender, label });
            }
            if let Some(playing) = r.playing {
                events.push(Observation::PeerPlaying { address: r.sender, playing });
            }
        }
        if p == [4, 0, 4, 0, 0x40, 0, 0x14, 0, 0, 0, 0, 0] {
            events.push(Observation::PriorityAcknowledged);
        }
        if p.len() >= 12 && p.starts_with(&[4, 0, 4, 0, 0x11, 0]) {
            let m = b"omarchyReconnect";
            if p.windows(m.len())
                .position(|w| w == m)
                .is_some_and(|at| p.get(at + m.len()) == Some(&1))
            {
                if let Some(peer) = rev_addr(&p[6..12]) {
                    events.push(Observation::PeerReconnect(peer));
                }
            }
        }
        self.parse_report(p, loc, &mut events);
        if self.saw_battery
            && (self.saw_ears || self.saw_roster)
            && self.stage == Stage::Notifications
            && st.is_some()
        {
            events.push(Observation::Ready);
        }
        (None, events)
    }
    fn parse_report(&mut self, p: &[u8], local: Option<Address>, events: &mut Vec<Observation>) {
        ret!(!p.starts_with(&[4, 0, 4, 0]) || p.len() < 7);
        match p[4] {
            0x04 if p[5] == 0 => self.apply_battery(p, events),
            0x06 if p[5] == 0 && p.len() == 8 => self.apply_ears(p[6], p[7], events),
            0x09 if p[5] == 0 && p.len() == 11 => match (p[6], p[7]) {
                (0x06, v @ (0 | 1)) => events.push(Observation::Ownership(v == 1)),
                (0x0d, v) => {
                    if let Some(m) = NoiseMode::from_wire(i64::from(v) - 1) {
                        events.push(Observation::Noise(m));
                    }
                }
                _ => {}
            },
            0x0e if p[5] == 0 && p.len() == 13 && p[12] <= 2 => {
                if let Some(addr) = rev_addr(&p[6..12]) {
                    let mine = local == Some(addr);
                    events.push(Observation::Source {
                        local: mine,
                        kind: p[12],
                        remote: (!mine).then_some(addr),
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
                    if self.stage == Stage::Notifications {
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
        ret!(count > 3 || p.len() != 7 + 5 * count);
        let mut cells = Vec::with_capacity(count);
        for i in 0..count {
            let o = 7 + 5 * i;
            ret!(p[o + 1] != 1 || p[o + 4] != 1 || p[o + 2] > 100);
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
            events.push(match bud {
                Some(bud) => Observation::BudBattery { bud, level, charging },
                None => Observation::CaseBattery { level, charging },
            });
        }
        if let Some((p, s)) = self.pending_ears.take() {
            self.apply_ears(p, s, events);
        }
    }
    fn apply_ears(&mut self, primary: u8, secondary: u8, events: &mut Vec<Observation>) {
        let Some(p_bud) = self.primary else {
            self.pending_ears = Some((primary, secondary));
            return;
        };
        self.saw_ears = true;
        if p_bud == Bud::Headset {
            let worn = |b| (b <= 1).then_some(b == 0);
            events
                .push(Observation::HeadWear { primary: worn(primary), secondary: worn(secondary) });
            return;
        }
        let idx = |b: Bud| usize::from(b == Bud::Right);
        if let Some(s_bud) = self.secondary {
            let moved = |b, byte| {
                self.places[idx(b)].is_some_and(|old| place_of(byte).is_some_and(|n| n != old))
                    as u8
            };
            if moved(s_bud, primary) + moved(p_bud, secondary)
                < moved(p_bud, primary) + moved(s_bud, secondary)
            {
                eprintln!("fleetpodsd: ear report reads as a primary/secondary role swap");
                (self.primary, self.secondary) = (Some(s_bud), Some(p_bud));
                return self.apply_ears(primary, secondary, events);
            }
        }
        for (bud, byte) in [(Some(p_bud), primary), (self.secondary, secondary)] {
            if let Some(bud) = bud.filter(|b| *b != Bud::Headset) {
                let place = place_of(byte);
                self.places[idx(bud)] = place;
                events.push(Observation::BudPlace { bud, place });
            }
        }
    }
}
fn rev_addr(b: &[u8]) -> Option<Address> {
    Address::new([b[5], b[4], b[3], b[2], b[1], b[0]])
}
fn place_of(b: u8) -> Option<Place> {
    [Place::InEar, Place::Out, Place::InCase].get(b as usize).copied()
}
fn connected_roster(p: &[u8]) -> Option<(Vec<Address>, Option<Address>)> {
    let count = *p.get(8)? as usize;
    ret!(p.len() != 9 + count * 8, None);
    let (mut seen, mut conn, mut owners) = (Vec::with_capacity(count), Vec::new(), Vec::new());
    for i in 0..count {
        let at = 9 + i * 8;
        let bytes: [u8; 6] = p.get(at..at + 6)?.try_into().ok()?;
        ret!(bytes == [0; 6] || bytes[0] & 1 != 0 || seen.contains(&bytes), None);
        seen.push(bytes);
        if p.get(at + 6) == Some(&2) {
            let addr = Address::new(bytes)?;
            conn.push(addr);
            if p[at + 7] & 0x02 != 0 {
                owners.push(addr);
            }
        }
    }
    Some((conn, (owners.len() == 1).then(|| owners[0])))
}
fn c_string(p: &[u8], pos: &mut usize) -> Option<String> {
    let rest = p.get(*pos..)?;
    let len = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
    *pos += len + usize::from(len < rest.len());
    String::from_utf8(rest[..len].to_vec()).ok()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aap_parsers_reject_truncated_and_malformed_frames() {
        let mut battery = [4, 0, 4, 0, 4, 0, 3, 2, 1, 80, 5, 1, 4, 1, 79, 5, 1, 8, 1, 52, 2, 1];
        assert!(!Setup::default().observe(&battery, None, Some(MonoMs(0))).1.is_empty());
        battery[8] = 0;
        assert!(Setup::default().observe(&battery, None, Some(MonoMs(0))).1.is_empty());
        let first = Address::parse("02:00:00:00:00:01").unwrap();
        let second = Address::parse("02:00:00:00:00:02").unwrap();
        let mut roster = vec![4, 0, 4, 0, 0x2e, 0, 1, 2, 2];
        for (a, f) in [(first, [2, 3]), (second, [2, 1])] {
            roster.extend(a.bytes());
            roster.extend(f);
        }
        assert!(matches!(
            Setup::default().observe(&roster, None, Some(MonoMs(0))).1[..],
            [Observation::PodPeers { owner: Some(o), .. }] if o == first
        ));
        roster.pop();
        assert!(Setup::default().observe(&roster, None, Some(MonoMs(0))).1.is_empty());
        let mut keys = vec![4, 0, 4, 0, 0x31, 0, 2, 1, 0, 0x10, 0];
        keys.extend_from_slice(&[0x11; 16]);
        keys.extend_from_slice(&[4, 0, 0x10, 0]);
        keys.extend_from_slice(&[0x22; 16]);
        assert!(matches!(
            Setup::default().observe(&keys, None, Some(MonoMs(0))).1[..],
            [Observation::Keys { irk, encryption }] if irk == [0x11; 16] && encryption == [0x22; 16]
        ));
        keys.pop();
        assert!(Setup::default().observe(&keys, None, Some(MonoMs(0))).1.is_empty());
        assert!(
            priority(first, Some(first)).is_none() && reconnect_request(first, first).is_none()
        );
    }
    #[test]
    fn relay_names_introductions_and_playback_bind_sender_and_reject_malformed_frames() {
        let name = |p: &[u8]| parse_peer_relay(p).and_then(|r| Some((r.sender, r.name?)));
        let sender = Address::parse("F0:2F:4B:14:DE:29").unwrap();
        let make = |body| {
            let mut pkt = peer_envelope(sender, body);
            pkt[4] = 0x11;
            pkt
        };
        let report = |label: &str| {
            let mut body = vec![1, 0xe3];
            put_string(&mut body, "newTipi");
            body.push(1);
            put_str_kv(&mut body, &[("btName", label)]);
            put_string(&mut body, "nearbyAudioScore");
            body.extend([0x31, 0x2d, 1]);
            make(body)
        };
        for label in
            ["MacBook Pro", "Dan’s iPhone", "A MacBook Pro name longer than thirty two bytes"]
        {
            let pkt = report(label);
            assert_eq!(name(&pkt), Some((sender, label.into())));
            for end in 0..pkt.len() {
                assert!(name(&pkt[..end]).is_none());
            }
            let mut bad = pkt.clone();
            bad.push(0);
            assert!(name(&bad).is_none());
            bad = pkt;
            bad[15] += 1;
            assert!(name(&bad).is_none());
        }
        for label in ["", "Unknown", "Apple device", "F0:2F:4B:14:DE:29", "bad\nname"] {
            assert!(name(&report(label)).is_none());
        }
        let local = Address::parse("A8:72:4D:0C:7C:EE").unwrap();
        assert!(introduction(local, local, "xps", false).is_empty());
        for mut pkt in introduction(local, sender, "xps", false) {
            assert_eq!(pkt[4], 0x10);
            pkt[4] = 0x11;
            pkt[6..12].copy_from_slice(&local.bytes().into_iter().rev().collect::<Vec<_>>());
            assert_eq!(name(&pkt), Some((local, "Omarchy - xps".into())));
        }
        for (app, stream, expected) in [
            ("NA", "NO", false),
            ("NA", "YES", true),
            ("", "YES", true),
            ("com.brave.Browser", "NO", true),
            ("Unknown", "YES", true),
            ("com.apple.inputmethod.ironwood", "YES", false),
        ] {
            let mut body = vec![1, 0xe2];
            put_str_kv(&mut body, &[("playingApp", app), ("hostStreamingState", stream)]);
            let pkt = make(body);
            assert_eq!(
                parse_peer_relay(&pkt),
                Some(PeerReport { sender, name: None, playing: Some(expected) })
            );
            for end in 0..pkt.len() {
                assert!(parse_peer_relay(&pkt[..end]).is_none());
            }
            let mut dup = pkt;
            dup[15] = 0xe3;
            put_str_kv(&mut dup, &[("playingApp", "NA")]);
            let len = (dup.len() - 14) as u16;
            dup[12..14].copy_from_slice(&len.to_le_bytes());
            assert!(parse_peer_relay(&dup).is_none());
        }
    }
}
