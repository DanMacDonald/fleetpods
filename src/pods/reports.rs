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

#[derive(Clone, Debug)]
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
        Self {
            name: String::new(),
            model: Model::Unknown,
            sku: String::new(),
            ownership: Evidence::Unknown,
            source: Evidence::Unknown,
            remote_address: Evidence::Unknown,
            left: Evidence::Unknown,
            right: Evidence::Unknown,
            left_placement: Evidence::Unknown,
            right_placement: Evidence::Unknown,
            case_battery: Evidence::Unknown,
            headset: Evidence::Unknown,
            head_worn: Evidence::Unknown,
            lid: Lid::default(),
            noise: Evidence::Unknown,
            adaptive: Evidence::Unknown,
            conversation: Evidence::Unknown,
            one_bud: Evidence::Unknown,
            ear: Evidence::Unknown,
            ear_reported: false,
            advertised_at: None,
            pairing_at: None,
            ble_connection: None,
            bluez_connected: false,
        }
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
        if self.source.known().is_some_and(|source| source.local != local) {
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
        let placement = if right { &self.right_placement } else { &self.left_placement };
        pod.in_ear = pod.in_ear.or(placement.known().and_then(|placement| placement.in_ear));
        let slot = if right { &mut self.right } else { &mut self.left };
        if let Some(previous) = slot.known() {
            pod.in_ear = pod.in_ear.or(previous.in_ear);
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

    pub fn note_case(&mut self, battery: Battery, at: MonoMs) {
        self.case_battery = Evidence::fresh(battery, at);
    }

    pub fn note_headset(&mut self, battery: Battery, at: MonoMs) {
        self.headset = Evidence::fresh(battery, at);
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

    pub fn head_worn(&self) -> Option<bool> {
        let (primary, secondary) = self.head_wear_state()?;
        any_worn(primary, secondary)
    }

    fn head_wear_state(&self) -> Option<(Option<bool>, Option<bool>)> {
        match self.head_worn.as_fresh()? {
            HeadWear::Advertised(worn) => Some((Some(*worn), Some(*worn))),
            HeadWear::Control { primary, secondary } => {
                let secondary = if self.model == Model::AirPodsMax2 { secondary } else { primary };
                Some((*primary, *secondary))
            }
        }
    }

    fn control_head_wear(&self) -> bool {
        matches!(self.head_worn.as_fresh(), Some(HeadWear::Control { .. }))
    }

    pub fn wear_state(&self) -> (Option<bool>, Option<bool>) {
        if let Some(wear) = self.head_wear_state() {
            return wear;
        }
        if self.model.is_headset() {
            return (None, None);
        }
        let ear = |pod: &Evidence<Placement>| pod.as_fresh().and_then(|pod| pod.in_ear);
        (ear(&self.left_placement), ear(&self.right_placement))
    }

    pub fn wearing(&self) -> Option<bool> {
        let (primary, secondary) = self.wear_state();
        any_worn(primary, secondary)
    }

    pub fn note_lid(&mut self, state: LidState, at: MonoMs) {
        self.lid.observe(state, at);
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
        [&self.left_placement, &self.right_placement].into_iter().any(|pod| {
            pod.at().is_some_and(recent)
                && pod
                    .as_fresh()
                    .is_some_and(|pod| pod.in_ear == Some(true) || pod.in_case == Some(false))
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
        let docked = |pod: &Evidence<Placement>| {
            pod.known().is_some_and(|pod| pod.in_case == Some(true) && pod.in_ear != Some(true))
        };
        !self.model.is_headset()
            && self.lid.last_known == Some(LidState::Closed)
            && docked(&self.left_placement)
            && docked(&self.right_placement)
    }

    pub fn both_docked(&self) -> bool {
        let docked = |pod: &Evidence<Placement>| {
            pod.as_fresh().is_some_and(|pod| pod.in_case == Some(true) && pod.in_ear != Some(true))
        };
        !self.model.is_headset() && docked(&self.left_placement) && docked(&self.right_placement)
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

    pub fn note_noise(&mut self, mode: NoiseMode, at: MonoMs) {
        self.noise = Evidence::fresh(mode, at);
    }

    pub fn note_adaptive(&mut self, level: u8, at: MonoMs) {
        if level <= 100 {
            self.adaptive = Evidence::fresh(level, at);
        }
    }

    pub fn note_conversation(&mut self, enabled: bool, at: MonoMs) {
        self.conversation = Evidence::fresh(enabled, at);
    }

    pub fn note_one_bud(&mut self, enabled: bool, at: MonoMs) {
        self.one_bud = Evidence::fresh(enabled, at);
    }

    pub fn note_ear(&mut self, behavior: EarBehavior, at: MonoMs) {
        self.ear = Evidence::fresh(behavior, at);
    }

    pub fn expire(&mut self, now: MonoMs, linked: bool) {
        self.lid.latest = std::mem::take(&mut self.lid.latest).expire(now, REPORT_TTL_MS);
        if self.pairing_at.is_some_and(|at| now.saturating_since(at) >= PAIRING_TTL_MS) {
            self.pairing_at = None;
        }
        if !linked || !self.control_head_wear() {
            self.head_worn = std::mem::take(&mut self.head_worn).expire(now, REPORT_TTL_MS);
        }
        if linked {
            return;
        }
        self.ownership = std::mem::take(&mut self.ownership).expire(now, REPORT_TTL_MS);
        self.source = std::mem::take(&mut self.source).expire(now, REPORT_TTL_MS);
        self.remote_address = std::mem::take(&mut self.remote_address).expire(now, REPORT_TTL_MS);
        self.left = std::mem::take(&mut self.left).expire(now, REPORT_TTL_MS);
        self.right = std::mem::take(&mut self.right).expire(now, REPORT_TTL_MS);
        self.left_placement = std::mem::take(&mut self.left_placement).expire(now, REPORT_TTL_MS);
        self.right_placement = std::mem::take(&mut self.right_placement).expire(now, REPORT_TTL_MS);
        if self.wear_state() == (None, None) {
            self.ear_reported = false;
        }
        self.case_battery = std::mem::take(&mut self.case_battery).expire(now, REPORT_TTL_MS);
        self.headset = std::mem::take(&mut self.headset).expire(now, REPORT_TTL_MS);
        self.noise = std::mem::take(&mut self.noise).expire(now, REPORT_TTL_MS);
        self.adaptive = std::mem::take(&mut self.adaptive).expire(now, REPORT_TTL_MS);
        self.conversation = std::mem::take(&mut self.conversation).expire(now, REPORT_TTL_MS);
        self.one_bud = std::mem::take(&mut self.one_bud).expire(now, REPORT_TTL_MS);
        self.ear = std::mem::take(&mut self.ear).expire(now, REPORT_TTL_MS);
    }
}

fn any_worn(primary: Option<bool>, secondary: Option<bool>) -> Option<bool> {
    match (primary, secondary) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

impl Default for Accessory {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_cups_require_a_verified_model() {
        // Compatibility policy, not captures from these older models: an
        // unverified second reading must not disable their primary wear signal.
        for sku in ["A2096", "A3184", ""] {
            let mut accessory = Accessory::new();
            accessory.set_identity("Max", sku);
            for secondary in [None, Some(true), Some(false)] {
                for primary in [Some(true), Some(false), None] {
                    accessory.note_control_head_wear(primary, secondary, MonoMs(0));
                    assert_eq!(accessory.wear_state(), (primary, primary));
                    assert_eq!(accessory.head_worn(), primary);
                }
            }
        }
        let mut accessory = Accessory::new();
        accessory.note_control_head_wear(Some(false), Some(true), MonoMs(0));
        assert_eq!(accessory.head_worn(), Some(false));
        accessory.set_identity("Max", "A3454");
        assert_eq!(accessory.wear_state(), (Some(false), Some(true)));
        assert_eq!(accessory.head_worn(), Some(true), "late identity keeps both raw readings");
        assert!(!accessory.playback_blocked());
        accessory.note_control_head_wear(Some(false), None, MonoMs(1));
        assert_eq!(accessory.head_worn(), None, "unknown second cup is not full removal");
        assert!(accessory.playback_blocked(), "unknown wear cannot take speaker playback");
    }

    #[test]
    fn buds_out_of_both_ears_cannot_take_playback() {
        let mut accessory = Accessory::new();
        accessory.set_identity("AirPods Pro", "A3064");
        assert!(!accessory.playback_blocked(), "no ear report leaves the buds available");
        for (left, right, blocked) in [
            (Some(false), Some(false), true),
            (Some(true), Some(false), false),
            (Some(false), None, false),
        ] {
            accessory.note_placement(false, left, Some(false), MonoMs(0));
            accessory.note_placement(true, right, Some(false), MonoMs(0));
            assert_eq!(accessory.playback_blocked(), blocked, "left={left:?} right={right:?}");
        }
    }

    #[test]
    fn max2_playback_requires_positive_wear_evidence() {
        let mut accessory = Accessory::new();
        accessory.set_identity("Max", "A3454");
        assert!(accessory.playback_blocked());
        for primary in [None, Some(false), Some(true)] {
            for secondary in [None, Some(false), Some(true)] {
                accessory.note_control_head_wear(primary, secondary, MonoMs(0));
                assert_eq!(
                    accessory.playback_blocked(),
                    primary != Some(true) && secondary != Some(true),
                    "primary={primary:?} secondary={secondary:?}"
                );
            }
        }
        accessory.drop_control_reports();
        assert!(accessory.playback_blocked(), "link loss retires positive control evidence");
        accessory.note_head_worn(true, MonoMs(1));
        assert!(!accessory.playback_blocked(), "fresh on-head advertising also permits playback");
    }

    #[test]
    fn control_wear_stands_until_link_loss_then_advertisements_take_over() {
        let mut accessory = Accessory::new();
        accessory.set_identity("Max", "A3454");
        accessory.note_head_worn(true, MonoMs(0));
        accessory.note_control_head_wear(Some(false), Some(false), MonoMs(1));
        accessory.note_head_worn(true, MonoMs(2));
        accessory.expire(MonoMs(REPORT_TTL_MS + 3), true);
        assert_eq!(accessory.wearing(), Some(false));
        accessory.drop_control_reports();
        assert_eq!(accessory.wearing(), None);
        accessory.note_head_worn(true, MonoMs(REPORT_TTL_MS + 4));
        assert_eq!(accessory.wearing(), Some(true));
        accessory.expire(MonoMs(2 * REPORT_TTL_MS + 5), true);
        assert_eq!(accessory.wearing(), None);
    }
}
