use std::fmt;

use zeroize::Zeroize;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Address([u8; 6]);

impl Address {
    pub fn new(bytes: [u8; 6]) -> Option<Self> {
        (bytes != [0; 6]).then_some(Self(bytes))
    }
    pub fn bytes(self) -> [u8; 6] {
        self.0
    }
    pub fn parse(text: &str) -> Option<Self> {
        let sep = if text.contains(':') {
            ':'
        } else if text.contains('-') {
            '-'
        } else {
            return None;
        };
        let mut bytes = [0u8; 6];
        let mut parts = text.split(sep);
        for slot in &mut bytes {
            let part = parts.next()?;
            if part.len() != 2 {
                return None;
            }
            *slot = u8::from_str_radix(part, 16).ok()?;
        }
        parts.next().is_none().then(|| Self::new(bytes)).flatten()
    }
    pub fn display(self) -> String {
        let b = self.0;
        format!("{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}", b[0], b[1], b[2], b[3], b[4], b[5])
    }
}

impl fmt::Debug for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display())
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display())
    }
}

pub fn valid_name(name: &str) -> bool {
    (1..=80).contains(&name.chars().count()) && name.chars().all(|ch| !ch.is_control())
}

#[derive(Clone, PartialEq, Eq, Zeroize)]
pub struct Code([u8; 6]);

impl Drop for Code {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl Code {
    pub fn parse(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        if bytes.len() != 6 || !bytes.iter().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some(Self(bytes.try_into().ok()?))
    }
    pub fn from_u32(n: u32) -> Option<Self> {
        (n <= 999_999).then(|| Self::parse(&format!("{n:06}"))).flatten()
    }
    pub fn from_os() -> std::io::Result<Self> {
        let limit = u32::MAX - (u32::MAX % 1_000_000);
        loop {
            let mut buf = [0u8; 4];
            crate::linux::os::random_bytes(&mut buf)?;
            let n = u32::from_ne_bytes(buf);
            if n < limit {
                return Ok(Self::from_u32(n % 1_000_000).expect("remainder is in range"));
            }
        }
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
    pub fn display(&self) -> String {
        std::str::from_utf8(&self.0).unwrap_or("000000").to_string()
    }
}

impl fmt::Debug for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Code([redacted])")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MonoMs(pub u64);

impl MonoMs {
    pub fn saturating_add(self, ms: u64) -> Self {
        Self(self.0.saturating_add(ms))
    }
    pub fn saturating_since(self, earlier: Self) -> u64 {
        self.0.saturating_sub(earlier.0)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UnixMs(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Clock {
    pub mono: MonoMs,
    pub unix: UnixMs,
}

impl Clock {
    pub fn new(mono: u64, unix: u64) -> Self {
        Self { mono: MonoMs(mono), unix: UnixMs(unix) }
    }
    pub fn unix_at(self, at: MonoMs) -> UnixMs {
        if at.0 >= self.mono.0 {
            UnixMs(self.unix.0.saturating_add(at.0 - self.mono.0))
        } else {
            UnixMs(self.unix.0.saturating_sub(self.mono.0 - at.0))
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Evidence<T> {
    #[default]
    Unknown,
    Absent,
    Stale {
        value: T,
        at: MonoMs,
    },
    Fresh {
        value: T,
        at: MonoMs,
    },
}

impl<T> Evidence<T> {
    pub fn fresh(value: T, at: MonoMs) -> Self {
        Self::Fresh { value, at }
    }
    pub fn as_fresh(&self) -> Option<&T> {
        match self {
            Self::Fresh { value, .. } => Some(value),
            _ => None,
        }
    }
    pub fn known(&self) -> Option<&T> {
        match self {
            Self::Fresh { value, .. } | Self::Stale { value, .. } => Some(value),
            _ => None,
        }
    }
    pub fn at(&self) -> Option<MonoMs> {
        match self {
            Self::Fresh { at, .. } | Self::Stale { at, .. } => Some(*at),
            _ => None,
        }
    }
    pub fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }
    pub fn expire(self, now: MonoMs, ttl_ms: u64) -> Self {
        match self {
            Self::Fresh { value, at } if now.saturating_since(at) > ttl_ms => {
                Self::Stale { value, at }
            }
            other => other,
        }
    }
    pub fn expire_in_place(&mut self, now: MonoMs, ttl_ms: u64) {
        *self = std::mem::take(self).expire(now, ttl_ms);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Generation(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(pub u64);

macro_rules! id16 {
    ($name:ident) => {
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name([u8; 16]);
        impl $name {
            pub fn new(bytes: [u8; 16]) -> Self {
                Self(bytes)
            }
            pub fn parse_hex(text: &str) -> Option<Self> {
                parse_hex16(text).map(Self)
            }
            pub fn hex(self) -> String {
                hex16(&self.0)
            }
            pub fn bytes(self) -> [u8; 16] {
                self.0
            }
        }
        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({})", stringify!($name), self.hex())
            }
        }
    };
}

id16!(HostId);
id16!(FleetId);
id16!(InvitationId);

pub fn parse_hex16(text: &str) -> Option<[u8; 16]> {
    if text.len() != 32 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 16];
    for (slot, pair) in out.iter_mut().zip(text.as_bytes().chunks(2)) {
        let d = |b| match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        };
        *slot = (d(pair[0])? << 4) | d(pair[1])?;
    }
    Some(out)
}

pub fn hex16(bytes: &[u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoiseMode {
    Off = 0,
    Anc = 1,
    Transparency = 2,
    Adaptive = 3,
}

impl NoiseMode {
    pub fn from_wire(v: i64) -> Option<Self> {
        Some(match v {
            0 => Self::Off,
            1 => Self::Anc,
            2 => Self::Transparency,
            3 => Self::Adaptive,
            _ => return None,
        })
    }
    pub fn wire(self) -> i64 {
        self as i64
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EarBehavior {
    #[default]
    PauseOne = 0,
    PauseBoth = 1,
    Disabled = 2,
}

impl EarBehavior {
    pub fn from_wire(v: i64) -> Option<Self> {
        Some(match v {
            0 => Self::PauseOne,
            1 => Self::PauseBoth,
            2 => Self::Disabled,
            _ => return None,
        })
    }
    pub fn wire(self) -> i64 {
        self as i64
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Battery {
    level: u8,
    pub charging: bool,
}

impl Battery {
    pub fn new(level: u8, charging: bool) -> Option<Self> {
        (level <= 100).then_some(Self { level, charging })
    }
    pub fn level(self) -> u8 {
        self.level
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LidState {
    Open = 0,
    Closed = 1,
}

impl LidState {
    pub fn wire(self) -> i64 {
        self as i64
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lid {
    pub latest: Evidence<LidState>,
    pub last_known: Option<LidState>,
}

impl Lid {
    pub fn observe(&mut self, state: LidState, at: MonoMs) {
        self.latest = Evidence::fresh(state, at);
        self.last_known = Some(state);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(i32)]
pub enum Model {
    #[default]
    Unknown = 0,
    AirPods1 = 1,
    AirPods2 = 2,
    AirPods3 = 3,
    AirPodsPro = 4,
    AirPodsPro2Lightning = 5,
    AirPodsPro2Usbc = 6,
    AirPodsMaxLightning = 7,
    AirPodsMaxUsbc = 8,
    AirPods4 = 9,
    AirPods4Anc = 10,
    AirPodsPro3 = 11,
    AirPodsMax2 = 12,
}

impl Model {
    pub fn from_product(id: u16) -> Self {
        match id {
            0x0220 => Self::AirPods1,
            0x0f20 => Self::AirPods2,
            0x1320 => Self::AirPods3,
            0x1920 => Self::AirPods4,
            0x1b20 => Self::AirPods4Anc,
            0x0a20 => Self::AirPodsMaxLightning,
            0x1f20 => Self::AirPodsMaxUsbc,
            0x2d20 => Self::AirPodsMax2,
            0x0e20 => Self::AirPodsPro,
            0x1420 => Self::AirPodsPro2Lightning,
            0x2420 => Self::AirPodsPro2Usbc,
            0x2720 => Self::AirPodsPro3,
            _ => Self::Unknown,
        }
    }
    pub fn from_sku(sku: &str) -> Self {
        match sku {
            "A1523" | "A1722" => Self::AirPods1,
            "A2032" | "A2031" => Self::AirPods2,
            "A2084" | "A2083" => Self::AirPodsPro,
            "A2096" => Self::AirPodsMaxLightning,
            "A3184" => Self::AirPodsMaxUsbc,
            "A3454" => Self::AirPodsMax2,
            "A2565" | "A2564" => Self::AirPods3,
            "A3047" | "A3048" | "A3049" => Self::AirPodsPro2Usbc,
            "A2931" | "A2699" | "A2698" => Self::AirPodsPro2Lightning,
            "A3053" | "A3050" | "A3054" => Self::AirPods4,
            "A3056" | "A3055" | "A3057" => Self::AirPods4Anc,
            "A3063" | "A3064" | "A3065" => Self::AirPodsPro3,
            _ => Self::Unknown,
        }
    }
    pub fn wire(self) -> i32 {
        self as i32
    }
    pub fn display_name(self) -> &'static str {
        match self {
            Self::AirPods1 => "AirPods",
            Self::AirPods2 => "AirPods (2nd generation)",
            Self::AirPods3 => "AirPods (3rd generation)",
            Self::AirPods4 | Self::AirPods4Anc => "AirPods 4",
            Self::AirPodsPro => "AirPods Pro",
            Self::AirPodsPro2Lightning => "AirPods Pro 2",
            Self::AirPodsPro2Usbc => "AirPods Pro 2 (USB-C)",
            Self::AirPodsMaxLightning => "AirPods Max",
            Self::AirPodsMaxUsbc => "AirPods Max (USB-C)",
            Self::AirPodsMax2 => "AirPods Max 2",
            Self::AirPodsPro3 => "AirPods Pro 3",
            Self::Unknown => "",
        }
    }
    pub fn is_headset(self) -> bool {
        matches!(self, Self::AirPodsMaxLightning | Self::AirPodsMaxUsbc | Self::AirPodsMax2)
    }
    pub fn is_pro_series(self) -> bool {
        matches!(
            self,
            Self::AirPodsPro
                | Self::AirPodsPro2Lightning
                | Self::AirPodsPro2Usbc
                | Self::AirPodsPro3
        )
    }
    pub fn supports_noise_off(self) -> bool {
        self != Self::AirPodsPro3
    }
    pub fn supports_noise_control(self) -> bool {
        !matches!(self, Self::AirPods1 | Self::AirPods2 | Self::AirPods3 | Self::AirPods4)
    }
    fn h2_listening(self) -> bool {
        matches!(
            self,
            Self::AirPods4Anc
                | Self::AirPodsPro2Lightning
                | Self::AirPodsPro2Usbc
                | Self::AirPodsPro3
                | Self::AirPodsMax2
        )
    }
    pub fn supports_adaptive(self) -> bool {
        self.h2_listening()
    }
    pub fn supports_conversation_awareness(self) -> bool {
        self.h2_listening()
    }
    pub fn supports_one_bud_anc(self) -> bool {
        matches!(
            self,
            Self::AirPods4Anc
                | Self::AirPodsPro
                | Self::AirPodsPro2Lightning
                | Self::AirPodsPro2Usbc
                | Self::AirPodsPro3
        )
    }
    pub fn allows(self, mode: NoiseMode) -> bool {
        self.supports_noise_control()
            && match mode {
                NoiseMode::Off => self.supports_noise_off(),
                NoiseMode::Adaptive => self.supports_adaptive(),
                NoiseMode::Anc | NoiseMode::Transparency => true,
            }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayKind {
    Heartbeat,
    Reset,
    Play,
    Pause,
    Snapshot,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaybackEvent {
    pub kind: PlayKind,
    pub application: String,
    pub time: UnixMs,
    pub player: String,
    pub token: String,
    pub playing: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_parse_bounds_and_round_trips() {
        let parsed = Address::parse("aa-bb-cc-dd-ee-ff").unwrap();
        assert_eq!(parsed.display(), "AA:BB:CC:DD:EE:FF");
        assert_eq!(Address::parse(&parsed.display()), Some(parsed));
        assert!(Address::parse("00:00:00:00:00:00").is_none() && Address::parse("AA:BB").is_none());
        let code = Code::from_u32(42).unwrap();
        assert_eq!(code.display(), "000042");
        assert_eq!(Code::parse("000042").unwrap().display(), "000042");
        assert!(Code::parse("42").is_none() && Code::parse("00042a").is_none());
        let id = InvitationId::new([0x0a, 0x1b, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff]);
        assert_eq!(InvitationId::parse_hex(&id.hex()), Some(id));
        assert!(
            InvitationId::parse_hex("abc").is_none()
                && InvitationId::parse_hex(&"zz".repeat(16)).is_none()
        );
        assert!(Battery::new(101, false).is_none());
        assert_eq!(Battery::new(0, true).unwrap().level(), 0);
        let stale = Evidence::fresh(7u8, MonoMs(100)).expire(MonoMs(250), 100);
        assert_eq!(stale, Evidence::Stale { value: 7, at: MonoMs(100) });
        assert!(stale.as_fresh().is_none() && stale.known() == Some(&7));
        assert!(Evidence::<u8>::Unknown.is_unknown());
        let clock = Clock::new(1_000, 50_000);
        assert_eq!(
            (clock.unix_at(MonoMs(1_250)).0, clock.unix_at(MonoMs(900)).0),
            (50_250, 49_900)
        );
        assert_eq!((Model::from_sku("A3064"), Model::AirPodsPro3.wire()), (Model::AirPodsPro3, 11));
        assert!(
            !Model::AirPodsPro3.supports_noise_off()
                && Model::AirPodsPro3.supports_adaptive()
                && Model::AirPodsPro3.supports_one_bud_anc()
        );
        assert!(
            !Model::AirPodsMaxLightning.supports_one_bud_anc()
                && Model::AirPodsMaxLightning.is_headset()
        );
        assert!(
            !Model::AirPods1.supports_noise_control() && Model::Unknown.supports_noise_control()
        );
        assert_eq!(
            (Model::from_sku("A3066"), Model::from_product(0x2720), Model::from_product(0x2027)),
            (Model::Unknown, Model::AirPodsPro3, Model::Unknown)
        );
    }
}
