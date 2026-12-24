use super::{Props, Spec};
use fleetpods::pods::air::{BleLinkState, Frame};
use fleetpods::pods::reports::{Accessory, REPORT_TTL_MS};
use fleetpods::types::{Battery, LidState, Model, MonoMs};
const P: &[&str] = &[
    "earbuds with charging/docked/unknown bud and no worn bud always block playback",
    "AirPods Max 2 blocks playback unless head_worn is freshly Some(true)",
    "stowed earbuds never report connection_available or allow playback",
    "BLE placement never overwrites fresh AAP control ear placement while linked",
    "freshly worn bud or cup allows playback unless stowed",
];
bugs!(
    PartialUnwornReturnsUnknown,
    Max2AllowsUnknownHeadWear,
    StowedAllowsConnection,
    BleOverwritesControlPlacement
);
state!(viol WearState {
    acc: Accessory,
    linked: bool,
    now: MonoMs,
    steps: u8,
});
acts!(Act {
    SetLinked(bool),
    ControlBudPlace { right: bool, ear: Option<bool>, case: Option<bool> },
    BudCharging { right: bool, charging: bool },
    BleBudFrame { both_in_case: bool, left_ear: bool, right_ear: bool, lid: Option<LidState> },
    ControlHeadWear { p: Option<bool>, s: Option<bool> },
    BleHeadWear(bool),
    Expire,
});
fn check_playback_blocked(bug: Bug, acc: &Accessory) -> bool {
    if bug == Bug::PartialUnwornReturnsUnknown && !acc.model.is_headset() {
        // Replays pre-bc56667 bug: charging ignored and any_worn(None, Some(false)) => None.
        let old_bud = |p: &fleetpods::types::Evidence<fleetpods::pods::reports::Placement>| {
            p.as_fresh().and_then(|p| p.in_ear)
        };
        let old_wearing = match (old_bud(&acc.left_placement), old_bud(&acc.right_placement)) {
            (Some(true), _) | (_, Some(true)) => Some(true),
            (Some(false), Some(false)) => Some(false),
            _ => None,
        };
        return acc.stowed() || acc.both_docked() || old_wearing == Some(false);
    }
    if bug == Bug::Max2AllowsUnknownHeadWear && acc.model == Model::AirPodsMax2 {
        return acc.head_worn() == Some(false);
    }
    acc.playback_blocked()
}
impl Spec for Bug {
    type State = WearState;
    type Action = Act;
    const PROPS: &'static [&'static str] = P.split_at(4).0;
    fn init(self) -> Vec<WearState> {
        [Model::AirPodsPro3, Model::AirPodsMax2, Model::AirPodsMaxUsbc]
            .map(|model| {
                let mut acc = Accessory::default();
                acc.note_model(model);
                WearState { acc, linked: true, now: MonoMs(1_000), ..Default::default() }
            })
            .into()
    }
    fn actions(self, s: &WearState, out: &mut Vec<Act>) {
        use Act::*;
        if s.steps >= 4 {
            return;
        }
        out.extend([SetLinked(!s.linked), Expire]);
        if s.acc.model.is_headset() {
            push_if!(out,
                s.linked => [
                    ControlHeadWear { p: Some(true), s: Some(false) },
                    ControlHeadWear { p: Some(false), s: Some(false) },
                    ControlHeadWear { p: None, s: Some(false) },
                ],
            );
            out.extend([BleHeadWear(true), BleHeadWear(false)]);
        } else {
            push_if!(out,
                s.linked => [
                    ControlBudPlace { right: false, ear: None, case: None },
                    ControlBudPlace { right: false, ear: None, case: Some(true) },
                    ControlBudPlace { right: false, ear: Some(true), case: Some(false) },
                    ControlBudPlace { right: true, ear: Some(false), case: Some(false) },
                    ControlBudPlace { right: true, ear: Some(false), case: Some(true) },
                    BudCharging { right: false, charging: true },
                ],
            );
            out.extend([
                BleBudFrame {
                    both_in_case: true,
                    left_ear: false,
                    right_ear: false,
                    lid: Some(LidState::Closed),
                },
                BleBudFrame {
                    both_in_case: false,
                    left_ear: false,
                    right_ear: false,
                    lid: Some(LidState::Open),
                },
                BleBudFrame { both_in_case: false, left_ear: true, right_ear: false, lid: None },
            ]);
        }
    }
    fn step(self, s: &mut WearState, action: Act) -> Option<()> {
        use Act::*;
        s.steps += 1;
        s.now = s.now.saturating_add(100);
        match action {
            SetLinked(linked) => {
                s.linked = linked;
                if !linked {
                    s.acc.drop_control_reports();
                }
            }
            ControlBudPlace { right, ear, case } => {
                s.acc.note_placement(right, ear, case, s.now);
            }
            BudCharging { right, charging } => {
                let bat = Battery::new(70, charging).unwrap();
                s.acc.note_battery(right, bat, s.now);
            }
            BleBudFrame { both_in_case, left_ear, right_ear, lid } => {
                let had_ctrl = s.acc.control_ear_reported();
                let before = (s.acc.left_placement.clone(), s.acc.right_placement.clone());
                let frame = Frame {
                    model: s.acc.model,
                    head_worn: None,
                    primary_left: true,
                    this_in_case: both_in_case,
                    both_in_case,
                    left_in_ear: left_ear,
                    right_in_ear: right_ear,
                    case_level: None,
                    case_charging: false,
                    lid,
                    connection: BleLinkState::from_raw(0),
                    encrypted: [0; 16],
                };
                if self == Bug::BleOverwritesControlPlacement && had_ctrl {
                    s.acc.note_placement(false, Some(left_ear), Some(both_in_case), s.now);
                } else {
                    s.acc.apply_ble_frame(&frame, false, s.now);
                }
                if had_ctrl
                    && (s.acc.left_placement != before.0 || s.acc.right_placement != before.1)
                {
                    s.viol |= 1 << 3;
                }
            }
            ControlHeadWear { p, s: sec } => {
                s.acc.note_control_head_wear(p, sec, s.now);
            }
            BleHeadWear(worn) => {
                s.acc.note_head_worn(worn, s.now);
            }
            Expire => {
                s.now = s.now.saturating_add(REPORT_TTL_MS + 1);
                s.acc.expire(s.now, s.linked);
            }
        }
        let blocked = check_playback_blocked(self, &s.acc);
        // Prop 0: earbuds with any definite unworn/docked/charging bud and no worn bud must block.
        if !s.acc.model.is_headset() {
            let (l, r) = s.acc.wear_state();
            let any_in_ear = l == Some(true) || r == Some(true);
            let any_unworn_or_charging = l == Some(false)
                || r == Some(false)
                || s.acc.left.as_fresh().is_some_and(|b| b.charging)
                || s.acc.right.as_fresh().is_some_and(|b| b.charging);
            if !any_in_ear && any_unworn_or_charging && !blocked {
                s.viol |= 1;
            }
        }
        // Prop 1: AirPods Max 2 must block unless head_worn() == Some(true).
        if s.acc.model == Model::AirPodsMax2 && s.acc.head_worn() != Some(true) && !blocked {
            s.viol |= 1 << 1;
        }
        // Prop 2: stowed earbuds never report connection_available or allow playback.
        let conn_avail = if self == Bug::StowedAllowsConnection && s.acc.stowed() {
            true
        } else {
            s.acc.connection_available(s.now)
        };
        if s.acc.stowed() && (conn_avail || !blocked) {
            s.viol |= 1 << 2;
        }
        Some(())
    }
    fn extra_props(self) -> Props<Self> {
        vec![prop!(P[4], |s| {
            s.acc.stowed() || s.acc.wearing() != Some(true) || !s.acc.playback_blocked()
        })]
    }
}
suite_tests!("wear_telemetry", [
    PartialUnwornReturnsUnknown => 0,
    Max2AllowsUnknownHeadWear => 1,
    StowedAllowsConnection => 2,
    BleOverwritesControlPlacement => 3,
]);
