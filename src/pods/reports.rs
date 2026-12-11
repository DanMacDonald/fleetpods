use crate::pods::air::BleLinkState;
use crate::types::{
    Address, Battery, EarBehavior, Evidence, Lid, LidState, Model, MonoMs, NoiseMode,
};

pub const REPORT_TTL_MS: u64 = 120_000;
pub const BLE_LINK_TTL_MS: u64 = 20_000;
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
    pub from_control: bool,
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
    pub last_worn: Option<(bool, MonoMs)>,
    pub ble: Evidence<BleLinkState>,
    pub advertised_self_at: [Option<MonoMs>; 2],
    pub pairing_at: Option<MonoMs>,
    pub bluez_connected: bool,
}

impl Accessory {
    pub fn set_identity(&mut self, name: impl Into<String>, sku: &str) {
        self.name = name.into();
        self.sku = sku.to_string();
        self.model = Model::from_sku(sku);
    }
    pub fn drop_control_reports(&mut self) {
        (self.ownership, self.source, self.remote_address) =
            (Evidence::Unknown, Evidence::Unknown, Evidence::Unknown);
        if self.control_head_wear() {
            self.head_worn = Evidence::Unknown;
        }
        for slot in [&mut self.left_placement, &mut self.right_placement] {
            if let Evidence::Fresh { value, .. } | Evidence::Stale { value, .. } = slot {
                value.from_control = false;
            }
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
    fn store_pod(&mut self, right: bool, mut pod: Pod, at: MonoMs, from_control: bool) {
        let pl = if right { &self.right_placement } else { &self.left_placement };
        pod.in_ear = pod.in_ear.or(pl.known().and_then(|p| p.in_ear));
        let slot = if right { &mut self.right } else { &mut self.left };
        if let Some(prev) = slot.known() {
            pod.in_ear = pod.in_ear.or(prev.in_ear);
        }
        *slot = Evidence::fresh(pod, at);
        if from_control {
            self.note_placement(right, pod.in_ear, pod.in_case, at);
        } else {
            self.note_ble_placement(right, pod.in_ear, pod.in_case, at);
        }
    }
    pub fn note_pod(&mut self, right: bool, pod: Pod, at: MonoMs) {
        self.store_pod(right, pod, at, true);
    }
    pub fn note_ble_pod(&mut self, right: bool, pod: Pod, at: MonoMs) {
        self.store_pod(right, pod, at, false);
    }
    fn store_placement(
        &mut self,
        right: bool,
        in_ear: Option<bool>,
        in_case: Option<bool>,
        at: MonoMs,
        from_control: bool,
    ) {
        if !from_control && self.control_ear_reported() {
            return;
        }
        let slot = if right { &mut self.right_placement } else { &mut self.left_placement };
        *slot = Evidence::fresh(Placement { in_ear, in_case, from_control }, at);
        if in_ear.is_some() {
            self.ear_reported = true;
        }
    }
    pub fn note_placement(
        &mut self,
        right: bool,
        in_ear: Option<bool>,
        in_case: Option<bool>,
        at: MonoMs,
    ) {
        self.store_placement(right, in_ear, in_case, at, true);
    }
    pub fn note_ble_placement(
        &mut self,
        right: bool,
        in_ear: Option<bool>,
        in_case: Option<bool>,
        at: MonoMs,
    ) {
        self.store_placement(right, in_ear, in_case, at, false);
    }
    pub fn control_ear_reported(&self) -> bool {
        [&self.left_placement, &self.right_placement]
            .into_iter()
            .any(|p| p.as_fresh().is_some_and(|p| p.from_control && p.in_ear.is_some()))
    }
    /// Update `last_worn` from current `wearing()` state; returns true on a genuine
    /// off -> worn insertion edge after being unworn for at least 1 second.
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
    pub fn note_model(&mut self, model: Model) {
        if model != Model::Unknown {
            self.model = model;
        }
    }
    pub fn note_advertisement(&mut self, at: MonoMs, connection: BleLinkState) {
        self.ble = Evidence::fresh(connection, at);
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
            return self.ble.at().is_some_and(recent);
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
    fn docked_both(&self, fresh: bool) -> bool {
        let ok = |p: &Evidence<Placement>| {
            (if fresh { p.as_fresh() } else { p.known() })
                .is_some_and(|p| p.in_case == Some(true) && p.in_ear != Some(true))
        };
        !self.model.is_headset() && ok(&self.left_placement) && ok(&self.right_placement)
    }
    pub fn stowed(&self) -> bool {
        self.lid.last_known == Some(LidState::Closed) && self.docked_both(false)
    }
    pub fn both_docked(&self) -> bool {
        self.docked_both(true)
    }
    pub fn expire(&mut self, now: MonoMs, linked: bool) {
        macro_rules! exp {
            ($($f:expr),+) => { $($f = std::mem::take(&mut $f).expire(now, REPORT_TTL_MS);)+ };
        }
        exp!(self.lid.latest);
        self.ble = std::mem::take(&mut self.ble).expire(now, BLE_LINK_TTL_MS);
        self.pairing_at.take_if(|at| now.saturating_since(*at) >= PAIRING_TTL_MS);
        if !linked || !self.control_head_wear() {
            exp!(self.head_worn);
        }
        if linked {
            return;
        }
        exp!(
            self.ownership,
            self.source,
            self.remote_address,
            self.left,
            self.right,
            self.left_placement,
            self.right_placement,
            self.case_battery,
            self.headset,
            self.noise,
            self.adaptive,
            self.conversation,
            self.one_bud,
            self.ear
        );
        if self.wear_state() == (None, None) {
            self.ear_reported = false;
        }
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
    pub prefs: PairPrefs,
    pub saved_prefs: std::collections::BTreeMap<Address, PairPrefs>,
}
