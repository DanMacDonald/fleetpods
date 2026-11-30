use crate::types::{
    Address, Battery, EarBehavior, Evidence, Lid, LidState, Model, MonoMs, NoiseMode,
};

pub const REPORT_TTL_MS: u64 = 120_000;
const PAIRING_TTL_MS: u64 = 3_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    Inactive,
    Call,
    Media,
    Other(u8),
}

impl SourceKind {
    pub const fn from_wire(raw: u8) -> Self {
        match raw {
            0 => Self::Inactive,
            1 => Self::Call,
            2 => Self::Media,
            other => Self::Other(other),
        }
    }
    pub const fn wire(self) -> u8 {
        match self {
            Self::Inactive => 0,
            Self::Call => 1,
            Self::Media => 2,
            Self::Other(raw) => raw,
        }
    }
    pub const fn is_playing(self) -> bool {
        !matches!(self, Self::Inactive)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceReport {
    pub local: bool,
    pub kind: SourceKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pod {
    pub battery: Battery,
    pub in_ear: Option<bool>,
    pub in_case: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    pub in_ear: Option<bool>,
    pub in_case: Option<bool>,
}

#[derive(Clone, Copy, Debug)]
enum HeadWear {
    Advertised(bool),
    Control { primary: Option<bool>, secondary: Option<bool> },
}

#[derive(Clone, Debug, Default)]
pub struct Accessory {
    pub name: String,
    pub model: Model,
    pub sku: String,
    pub ownership: Evidence<bool>,
    pub source: Evidence<SourceReport>,
    pub remote_address: Evidence<Address>,
    pub left: Evidence<Pod>,
    pub right: Evidence<Pod>,
    pub left_placement: Evidence<Placement>,
    pub right_placement: Evidence<Placement>,
    pub case_battery: Evidence<Battery>,
    pub headset: Evidence<Battery>,
    head_worn: Evidence<HeadWear>,
    pub lid: Lid,
    pub noise: Evidence<NoiseMode>,
    pub adaptive: Evidence<u8>,
    pub conversation: Evidence<bool>,
    pub one_bud: Evidence<bool>,
    pub ear: Evidence<EarBehavior>,
    pub ear_reported: bool,
    pub advertised_at: Option<MonoMs>,
    pub pairing_at: Option<MonoMs>,
    pub ble_connection: Option<u8>,
    pub bluez_connected: bool,
}

impl Accessory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_identity(&mut self, name: impl Into<String>, sku: &str) {
        self.name = name.into();
        self.sku = sku.to_string();
        self.model = Model::from_sku(sku);
    }

    pub fn drop_control_reports(&mut self) {
        self.ownership = Evidence::Unknown;
        self.source = Evidence::Unknown;
        self.remote_address = Evidence::Unknown;
        if self.control_head_wear() {
            self.head_worn = Evidence::Unknown;
        }
        if self.wear_state() == (None, None) {
            self.ear_reported = false;
        }
    }

    pub fn note_ownership(&mut self, local: bool, at: MonoMs) {
        if self.source.known().is_some_and(|s| s.local != local) {
            self.source = Evidence::Unknown;
        }
        self.ownership = Evidence::fresh(local, at);
    }

    pub fn note_source(&mut self, local: bool, kind: u8, at: MonoMs) {
        self.source =
            Evidence::fresh(SourceReport { local, kind: SourceKind::from_wire(kind) }, at);
    }

    pub fn note_remote_address(&mut self, address: Address, at: MonoMs) {
        self.remote_address = Evidence::fresh(address, at);
    }

    pub fn note_pod(&mut self, right: bool, mut pod: Pod, at: MonoMs) {
        let pl = if right { &self.right_placement } else { &self.left_placement };
        pod.in_ear = pod.in_ear.or(pl.known().and_then(|p| p.in_ear));
        let slot = if right { &mut self.right } else { &mut self.left };
        if let Some(prev) = slot.known() {
            pod.in_ear = pod.in_ear.or(prev.in_ear);
        }
        *slot = Evidence::fresh(pod, at);
        self.note_placement(right, pod.in_ear, pod.in_case, at);
    }

    pub fn note_placement(
        &mut self,
        right: bool,
        in_ear: Option<bool>,
        in_case: Option<bool>,
        at: MonoMs,
    ) {
        let slot = if right { &mut self.right_placement } else { &mut self.left_placement };
        *slot = Evidence::fresh(Placement { in_ear, in_case }, at);
        if in_ear.is_some() {
            self.ear_reported = true;
        }
    }

    pub fn note_case(&mut self, b: Battery, at: MonoMs) {
        self.case_battery = Evidence::fresh(b, at);
    }
    pub fn note_headset(&mut self, b: Battery, at: MonoMs) {
        self.headset = Evidence::fresh(b, at);
    }
    pub fn note_lid(&mut self, state: LidState, at: MonoMs) {
        self.lid.observe(state, at);
    }
    pub fn note_noise(&mut self, mode: NoiseMode, at: MonoMs) {
        self.noise = Evidence::fresh(mode, at);
    }
    pub fn note_model(&mut self, model: Model) {
        if model != Model::Unknown {
            self.model = model;
        }
    }
    pub fn note_advertisement(&mut self, at: MonoMs, connection: u8) {
        self.advertised_at = Some(at);
        self.ble_connection = Some(connection);
    }

    pub fn note_head_worn(&mut self, worn: bool, at: MonoMs) {
        if !self.control_head_wear() {
            self.head_worn = Evidence::fresh(HeadWear::Advertised(worn), at);
            self.ear_reported = true;
        }
    }

    pub fn note_control_head_wear(
        &mut self,
        primary: Option<bool>,
        secondary: Option<bool>,
        at: MonoMs,
    ) {
        self.head_worn = Evidence::fresh(HeadWear::Control { primary, secondary }, at);
        self.ear_reported = true;
    }

    fn head_wear_state(&self) -> Option<(Option<bool>, Option<bool>)> {
        match self.head_worn.as_fresh()? {
            HeadWear::Advertised(w) => Some((Some(*w), Some(*w))),
            HeadWear::Control { primary, secondary } => Some((
                *primary,
                if self.model == Model::AirPodsMax2 { *secondary } else { *primary },
            )),
        }
    }

    fn control_head_wear(&self) -> bool {
        matches!(self.head_worn.as_fresh(), Some(HeadWear::Control { .. }))
    }

    pub fn head_worn(&self) -> Option<bool> {
        let (p, s) = self.head_wear_state()?;
        any_worn(p, s)
    }

    pub fn wear_state(&self) -> (Option<bool>, Option<bool>) {
        if let Some(w) = self.head_wear_state() {
            return w;
        }
        if self.model.is_headset() {
            return (None, None);
        }
        (
            self.left_placement.as_fresh().and_then(|p| p.in_ear),
            self.right_placement.as_fresh().and_then(|p| p.in_ear),
        )
    }

    pub fn wearing(&self) -> Option<bool> {
        let (p, s) = self.wear_state();
        any_worn(p, s)
    }

    pub fn connection_available(&self, now: MonoMs) -> bool {
        !self.stowed()
            && ((!self.model.is_headset() && self.lid.latest.as_fresh() == Some(&LidState::Open))
                || self.playback_available(now))
    }

    pub fn playback_available(&self, now: MonoMs) -> bool {
        let recent = |at| now.saturating_since(at) <= 10_000;
        if self.model == Model::AirPodsMax2 {
            return self.head_worn.at().is_some_and(recent) && self.head_worn() == Some(true);
        }
        if self.model.is_headset() {
            return self.advertised_at.is_some_and(recent);
        }
        [&self.left_placement, &self.right_placement].into_iter().any(|p| {
            p.at().is_some_and(recent)
                && p.as_fresh().is_some_and(|p| p.in_ear == Some(true) || p.in_case == Some(false))
        })
    }

    pub fn playback_blocked(&self) -> bool {
        self.stowed()
            || self.both_docked()
            || if self.model == Model::AirPodsMax2 {
                self.head_worn() != Some(true)
            } else {
                self.wearing() == Some(false)
            }
    }

    pub fn stowed(&self) -> bool {
        let docked = |p: &Evidence<Placement>| {
            p.known().is_some_and(|p| p.in_case == Some(true) && p.in_ear != Some(true))
        };
        !self.model.is_headset()
            && self.lid.last_known == Some(LidState::Closed)
            && docked(&self.left_placement)
            && docked(&self.right_placement)
    }

    pub fn both_docked(&self) -> bool {
        let docked = |p: &Evidence<Placement>| {
            p.as_fresh().is_some_and(|p| p.in_case == Some(true) && p.in_ear != Some(true))
        };
        !self.model.is_headset() && docked(&self.left_placement) && docked(&self.right_placement)
    }

    pub fn expire(&mut self, now: MonoMs, linked: bool) {
        self.lid.latest.expire_in_place(now, REPORT_TTL_MS);
        if self.pairing_at.is_some_and(|at| now.saturating_since(at) >= PAIRING_TTL_MS) {
            self.pairing_at = None;
        }
        if !linked || !self.control_head_wear() {
            self.head_worn.expire_in_place(now, REPORT_TTL_MS);
        }
        if linked {
            return;
        }
        self.ownership.expire_in_place(now, REPORT_TTL_MS);
        self.source.expire_in_place(now, REPORT_TTL_MS);
        self.remote_address.expire_in_place(now, REPORT_TTL_MS);
        self.left.expire_in_place(now, REPORT_TTL_MS);
        self.right.expire_in_place(now, REPORT_TTL_MS);
        self.left_placement.expire_in_place(now, REPORT_TTL_MS);
        self.right_placement.expire_in_place(now, REPORT_TTL_MS);
        if self.wear_state() == (None, None) {
            self.ear_reported = false;
        }
        self.case_battery.expire_in_place(now, REPORT_TTL_MS);
        self.headset.expire_in_place(now, REPORT_TTL_MS);
        self.noise.expire_in_place(now, REPORT_TTL_MS);
        self.adaptive.expire_in_place(now, REPORT_TTL_MS);
        self.conversation.expire_in_place(now, REPORT_TTL_MS);
        self.one_bud.expire_in_place(now, REPORT_TTL_MS);
        self.ear.expire_in_place(now, REPORT_TTL_MS);
    }
}

fn any_worn(p: Option<bool>, s: Option<bool>) -> Option<bool> {
    match (p, s) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PairPrefs {
    pub ear: EarBehavior,
    pub noise: Option<NoiseMode>,
    pub adaptive: Option<u8>,
    pub conversation: Option<bool>,
    pub one_bud: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Config {
    pub accessory: Option<Address>,
    pub ear: EarBehavior,
    pub noise: Option<NoiseMode>,
    pub adaptive: Option<u8>,
    pub conversation: Option<bool>,
    pub one_bud: Option<bool>,
    pub saved_prefs: std::collections::BTreeMap<Address, PairPrefs>,
}

impl Config {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn live_prefs(&self) -> PairPrefs {
        PairPrefs {
            ear: self.ear,
            noise: self.noise,
            adaptive: self.adaptive,
            conversation: self.conversation,
            one_bud: self.one_bud,
        }
    }
    pub fn apply_prefs(&mut self, p: PairPrefs) {
        (self.ear, self.noise, self.adaptive, self.conversation, self.one_bud) =
            (p.ear, p.noise, p.adaptive, p.conversation, p.one_bud);
    }
}
