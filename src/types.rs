use std::{fmt, ops::Add};
use zeroize::{Zeroize, ZeroizeOnDrop};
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
        let sep = [':', '-'].into_iter().find(|&c| text.contains(c))?;
        let (mut bytes, mut parts) = ([0u8; 6], text.split(sep));
        for slot in &mut bytes {
            *slot = u8::from_str_radix(parts.next().filter(|p| p.len() == 2)?, 16).ok()?;
        }
        parts.next().is_none().then(|| Self::new(bytes)).flatten()
    }
    pub fn display(self) -> String {
        self.to_string()
    }
}
impl fmt::Debug for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = self.0;
        write!(f, "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}", b[0], b[1], b[2], b[3], b[4], b[5])
    }
}
pub fn valid_name(name: &str) -> bool {
    (1..=80).contains(&name.chars().count()) && name.chars().all(|ch| !ch.is_control())
}
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct Code([u8; 6]);
impl Code {
    pub fn parse(text: &str) -> Option<Self> {
        let b = text.as_bytes();
        (b.len() == 6 && b.iter().all(u8::is_ascii_digit))
            .then(|| b.try_into().ok().map(Self))
            .flatten()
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
                return Ok(Self::from_u32(n % 1_000_000).unwrap());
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
impl Add<u64> for MonoMs {
    type Output = Self;
    fn add(self, ms: u64) -> Self {
        self.saturating_add(ms)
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
        UnixMs(if at.0 >= self.mono.0 {
            self.unix.0.saturating_add(at.0 - self.mono.0)
        } else {
            self.unix.0.saturating_sub(self.mono.0 - at.0)
        })
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Evidence<T> {
    #[default]
    Unknown,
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
    pub fn fresh_at(&self, now: MonoMs, ttl_ms: u64) -> Option<&T> {
        match self {
            Self::Fresh { value, at } if now.saturating_since(*at) <= ttl_ms => Some(value),
            _ => None,
        }
    }
    pub fn known(&self) -> Option<&T> {
        match self {
            Self::Fresh { value, .. } | Self::Stale { value, .. } => Some(value),
            Self::Unknown => None,
        }
    }
    pub fn at(&self) -> Option<MonoMs> {
        match self {
            Self::Fresh { at, .. } | Self::Stale { at, .. } => Some(*at),
            Self::Unknown => None,
        }
    }
    pub fn expire(self, now: MonoMs, ttl_ms: u64) -> Self {
        match self {
            Self::Fresh { value, at } if now.saturating_since(at) > ttl_ms => {
                Self::Stale { value, at }
            }
            other => other,
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Generation(pub u64);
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
id16!(FleetId);
id16!(InvitationId);
pub fn parse_hex16(text: &str) -> Option<[u8; 16]> {
    ret!(text.len() != 32 || !text.is_ascii(), None);
    let mut out = [0u8; 16];
    for (slot, pair) in out.iter_mut().zip(text.as_bytes().chunks(2)) {
        *slot = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(out)
}
pub fn hex16(bytes: &[u8; 16]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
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
        usize::try_from(v).ok().and_then(|i| {
            [Self::Off, Self::Anc, Self::Transparency, Self::Adaptive].get(i).copied()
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
const HEADSET: u8 = 1;
const PRO: u8 = 2;
const NO_NC: u8 = 4;
const NO_OFF: u8 = 8;
const ADAPTIVE: u8 = 16;
const ONE_BUD: u8 = 32;
type ModelRow = (Model, u16, &'static [&'static str], &'static str, u8);
const MODELS: [ModelRow; 12] = {
    use Model::*;
    [
        (AirPods1, 0x0220, &["A1523", "A1722"], "AirPods", NO_NC),
        (AirPods2, 0x0f20, &["A2032", "A2031"], "AirPods (2nd generation)", NO_NC),
        (AirPods3, 0x1320, &["A2565", "A2564"], "AirPods (3rd generation)", NO_NC),
        (AirPodsPro, 0x0e20, &["A2084", "A2083"], "AirPods Pro", PRO | ONE_BUD),
        (
            AirPodsPro2Lightning,
            0x1420,
            &["A2931", "A2699", "A2698"],
            "AirPods Pro 2",
            PRO | ADAPTIVE | ONE_BUD,
        ),
        (
            AirPodsPro2Usbc,
            0x2420,
            &["A3047", "A3048", "A3049"],
            "AirPods Pro 2 (USB-C)",
            PRO | ADAPTIVE | ONE_BUD,
        ),
        (AirPodsMaxLightning, 0x0a20, &["A2096"], "AirPods Max", HEADSET),
        (AirPodsMaxUsbc, 0x1f20, &["A3184"], "AirPods Max (USB-C)", HEADSET),
        (AirPods4, 0x1920, &["A3053", "A3050", "A3054"], "AirPods 4", NO_NC),
        (AirPods4Anc, 0x1b20, &["A3056", "A3055", "A3057"], "AirPods 4", ADAPTIVE | ONE_BUD),
        (
            AirPodsPro3,
            0x2720,
            &["A3063", "A3064", "A3065"],
            "AirPods Pro 3",
            PRO | NO_OFF | ADAPTIVE | ONE_BUD,
        ),
        (AirPodsMax2, 0x2d20, &["A3454"], "AirPods Max 2", HEADSET | ADAPTIVE),
    ]
};
impl Model {
    fn spec(self) -> Option<&'static ModelRow> {
        MODELS.get((self as usize).wrapping_sub(1))
    }
    fn caps(self) -> u8 {
        self.spec().map_or(0, |s| s.4)
    }
    pub fn from_product(id: u16) -> Self {
        MODELS.iter().find(|s| s.1 == id).map_or(Self::Unknown, |s| s.0)
    }
    pub fn from_sku(sku: &str) -> Self {
        MODELS.iter().find(|s| s.2.contains(&sku)).map_or(Self::Unknown, |s| s.0)
    }
    pub fn wire(self) -> i32 {
        self as i32
    }
    pub fn display_name(self) -> &'static str {
        self.spec().map_or("", |s| s.3)
    }
    pub fn is_headset(self) -> bool {
        self.caps() & HEADSET != 0
    }
    pub fn is_pro_series(self) -> bool {
        self.caps() & PRO != 0
    }
    pub fn supports_noise_off(self) -> bool {
        self.caps() & NO_OFF == 0
    }
    pub fn supports_noise_control(self) -> bool {
        self.caps() & NO_NC == 0
    }
    pub fn supports_adaptive(self) -> bool {
        self.caps() & ADAPTIVE != 0
    }
    pub fn supports_conversation_awareness(self) -> bool {
        self.supports_adaptive()
    }
    pub fn supports_one_bud_anc(self) -> bool {
        self.caps() & ONE_BUD != 0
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
        assert!(Evidence::<u8>::Unknown.known().is_none());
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
