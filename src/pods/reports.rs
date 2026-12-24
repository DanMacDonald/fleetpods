use crate::pods::air::{BleLinkState, Frame};
use crate::types::{Address, Battery, EarBehavior, Evidence, LidState, Model, MonoMs, NoiseMode};
pub const REPORT_TTL_MS: u64 = 120_000;
pub const BLE_LINK_TTL_MS: u64 = 20_000;
const PAIRING_TTL_MS: u64 = 3_000;
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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
            Self::Other(r) => r,
        }
    }
    pub const fn is_playing(self) -> bool {
        !matches!(self, Self::Inactive)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SourceReport {
    pub local: bool,
    pub kind: SourceKind,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Placement {
    pub in_ear: Option<bool>,
    pub in_case: Option<bool>,
    pub from_control: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum HeadWear {
    Advertised(bool),
    Control { primary: Option<bool>, secondary: Option<bool> },
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Accessory {
    pub name: String,
    pub model: Model,
    pub sku: String,
    pub ownership: Evidence<bool>,
    pub source: Evidence<SourceReport>,
    pub remote_address: Evidence<Address>,
    pub left: Evidence<Battery>,
    pub right: Evidence<Battery>,
    pub left_placement: Evidence<Placement>,
    pub right_placement: Evidence<Placement>,
    pub case_battery: Evidence<Battery>,
    pub headset: Evidence<Battery>,
    head_worn: Evidence<HeadWear>,
    pub lid: Evidence<LidState>,
    pub noise: Evidence<NoiseMode>,
    pub last_worn: Option<(bool, MonoMs)>,
    pub ble: Evidence<BleLinkState>,
    pub advertised_self_at: [Option<MonoMs>; 2],
    pub pairing_at: Option<MonoMs>,
    pub bluez_connected: bool,
}
impl Accessory {
    pub fn set_identity(&mut self, name: impl Into<String>, sku: &str) {
        (self.name, self.sku, self.model) = (name.into(), sku.to_string(), Model::from_sku(sku));
    }
    pub fn drop_control_reports(&mut self) {
        (self.ownership, self.source, self.remote_address) = Default::default();
        if self.control_head_wear() {
            self.head_worn = Evidence::Unknown;
        }
        for slot in [&mut self.left_placement, &mut self.right_placement] {
            if let Evidence::Fresh { value, .. } | Evidence::Stale { value, .. } = slot {
                value.from_control = false;
            }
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
    pub fn note_battery(&mut self, right: bool, b: Battery, at: MonoMs) {
        *(if right { &mut self.right } else { &mut self.left }) = Evidence::fresh(b, at);
    }
    fn store_placement(&mut self, r: bool, e: Option<bool>, c: Option<bool>, at: MonoMs, k: bool) {
        ret!(!k && self.control_ear_reported());
        *(if r { &mut self.right_placement } else { &mut self.left_placement }) =
            Evidence::fresh(Placement { in_ear: e, in_case: c, from_control: k }, at);
    }
    pub fn note_placement(&mut self, r: bool, ear: Option<bool>, case: Option<bool>, at: MonoMs) {
        self.store_placement(r, ear, case, at, true);
    }
    pub fn note_ble_placement(&mut self, r: bool, e: Option<bool>, c: Option<bool>, at: MonoMs) {
        self.store_placement(r, e, c, at, false);
    }
    pub fn apply_ble_frame(&mut self, frame: &Frame, case_battery: bool, now: MonoMs) {
        self.note_advertisement(now, frame.connection);
        if let Some(worn) = frame.head_worn {
            self.note_head_worn(worn, now);
        }
        if !self.model.is_headset() {
            for r in [false, true] {
                let ear =
                    !frame.both_in_case && if r { frame.right_in_ear } else { frame.left_in_ear };
                let case = if frame.both_in_case { Some(true) } else { ear.then_some(false) };
                self.note_ble_placement(r, Some(ear), case, now);
            }
            if case_battery {
                if let Some(b) = frame.case_level.and_then(|l| Battery::new(l, frame.case_charging))
                {
                    self.case_battery = Evidence::fresh(b, now);
                }
            }
        }
        if let Some(lid) = frame.lid {
            self.lid = Evidence::fresh(lid, now);
            if lid == LidState::Closed {
                self.pairing_at = None;
            }
        }
    }
    pub fn ear_reported(&self) -> bool {
        self.head_worn.as_fresh().is_some()
            || self.left_placement.as_fresh().and_then(|p| p.in_ear).is_some()
            || self.right_placement.as_fresh().and_then(|p| p.in_ear).is_some()
    }
    pub fn control_ear_reported(&self) -> bool {
        [&self.left_placement, &self.right_placement]
            .into_iter()
            .any(|p| p.as_fresh().is_some_and(|p| p.from_control && p.in_ear.is_some()))
    }
    pub fn observe_wear_edge(&mut self, now: MonoMs) -> bool {
        let Some(worn) = self.wearing() else { return false };
        match self.last_worn {
            Some((prev, _)) if prev == worn => false,
            Some((false, since)) if now.saturating_since(since) >= 1_000 => {
                self.last_worn = Some((true, now));
                true
            }
            _ => {
                self.last_worn = Some((worn, now));
                false
            }
        }
    }
    pub fn note_model(&mut self, m: Model) {
        if m != Model::Unknown {
            self.model = m;
        }
    }
    pub fn note_advertisement(&mut self, at: MonoMs, c: BleLinkState) {
        self.ble = Evidence::fresh(c, at);
    }
    pub fn ble_connected_elsewhere(&self) -> bool {
        self.ble.as_fresh().copied().is_some_and(BleLinkState::indicates_connection)
    }
    pub fn ble_streaming(&self) -> bool {
        self.ble.as_fresh().copied().is_some_and(BleLinkState::streaming)
    }
    pub fn pairing(&self, now: MonoMs) -> bool {
        self.pairing_at.is_some_and(|at| now.saturating_since(at) < PAIRING_TTL_MS)
    }
    pub fn note_head_worn(&mut self, worn: bool, at: MonoMs) {
        if !self.control_head_wear() {
            self.head_worn = Evidence::fresh(HeadWear::Advertised(worn), at);
        }
    }
    pub fn note_control_head_wear(&mut self, p: Option<bool>, s: Option<bool>, at: MonoMs) {
        self.head_worn = Evidence::fresh(HeadWear::Control { primary: p, secondary: s }, at);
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
        self.head_wear_state().and_then(|(p, s)| any_worn(p, s))
    }
    pub fn wear_state(&self) -> (Option<bool>, Option<bool>) {
        if let Some(w) = self.head_wear_state() {
            return w;
        }
        ret!(self.model.is_headset(), (None, None));
        let bud = |p: &Evidence<Placement>, b: &Evidence<Battery>| {
            p.as_fresh()
                .and_then(|p| p.in_ear.or_else(|| (p.in_case == Some(true)).then_some(false)))
                .or_else(|| b.as_fresh().is_some_and(|b| b.charging).then_some(false))
        };
        (bud(&self.left_placement, &self.left), bud(&self.right_placement, &self.right))
    }
    pub fn wearing(&self) -> Option<bool> {
        let (p, s) = self.wear_state();
        any_worn(p, s)
    }
    pub fn connection_available(&self, now: MonoMs) -> bool {
        !self.stowed()
            && ((!self.model.is_headset() && self.lid.as_fresh() == Some(&LidState::Open))
                || self.playback_available(now))
    }
    pub fn playback_available(&self, now: MonoMs) -> bool {
        let recent = |at| now.saturating_since(at) <= 10_000;
        ret!(
            self.model == Model::AirPodsMax2,
            self.head_worn.at().is_some_and(recent) && self.head_worn() == Some(true)
        );
        ret!(self.model.is_headset(), self.ble.at().is_some_and(recent));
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
    pub(crate) fn docked_with(
        &self,
        get: impl Fn(&Evidence<Placement>) -> Option<&Placement>,
    ) -> bool {
        !self.model.is_headset()
            && [&self.left_placement, &self.right_placement]
                .into_iter()
                .all(|p| get(p).is_some_and(|p| p.in_case == Some(true) && p.in_ear != Some(true)))
    }
    pub fn stowed(&self) -> bool {
        self.lid.known() == Some(&LidState::Closed) && self.docked_with(Evidence::known)
    }
    pub fn both_docked(&self) -> bool {
        self.docked_with(Evidence::as_fresh)
    }
    pub fn expire(&mut self, now: MonoMs, linked: bool) {
        macro_rules! exp { ($($f:expr),+) => { $($f = std::mem::take(&mut $f).expire(now, REPORT_TTL_MS);)+ }; }
        exp!(self.lid);
        self.ble = std::mem::take(&mut self.ble).expire(now, BLE_LINK_TTL_MS);
        self.pairing_at.take_if(|at| now.saturating_since(*at) >= PAIRING_TTL_MS);
        if !linked || !self.control_head_wear() {
            exp!(self.head_worn);
        }
        if !linked {
            exp!(self.ownership, self.source, self.remote_address, self.left, self.right);
            exp!(
                self.left_placement,
                self.right_placement,
                self.case_battery,
                self.headset,
                self.noise
            );
        }
    }
}
fn any_worn(p: Option<bool>, s: Option<bool>) -> Option<bool> {
    match (p, s) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), _) | (_, Some(false)) => Some(false),
        (None, None) => None,
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PairPrefs {
    pub ear: EarBehavior,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Config {
    pub accessory: Option<Address>,
    pub prefs: PairPrefs,
    pub saved_prefs: std::collections::BTreeMap<Address, PairPrefs>,
}
