use super::REOPEN_HOLD_MS;
use crate::types::MonoMs;

pub const OUTSIDE_PLAYING_HOLD_MS: u64 = 10 * 60_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(super) enum Displacement {
    #[default]
    None,
    Displaced {
        outside_playing_until: Option<MonoMs>,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(super) enum OwnerHold {
    #[default]
    Idle,
    Pending,
    Grace {
        until: MonoMs,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ReopenHold {
    displacement: Displacement,
    pub(super) slot_until: Option<MonoMs>,
    owner: OwnerHold,
}

#[cfg(feature = "formal")]
impl ReopenHold {
    pub fn formal_clear(&mut self) {
        self.clear();
    }
    pub fn formal_is_displaced(&self) -> bool {
        self.is_displaced()
    }
    pub fn formal_mark_displaced(&mut self, outside_playing_until: Option<MonoMs>) {
        self.mark_displaced(outside_playing_until);
    }
    pub fn formal_clear_displacement(&mut self) {
        self.clear_displacement();
    }
    pub fn formal_clear_slot_loss(&mut self) {
        self.clear_slot_loss();
    }
    pub fn formal_hold_slot(&mut self, until: MonoMs) {
        self.hold_slot(until);
    }
    pub fn formal_wait_for_owner(&mut self) {
        self.wait_for_owner();
    }
    pub fn formal_owner_landed(&mut self) {
        self.owner_landed();
    }
    pub fn formal_outside_playing_blocks_input(&self, now: MonoMs) -> bool {
        self.outside_playing_blocks_input(now)
    }
    pub fn formal_passive_blocked(&mut self, now: MonoMs) -> bool {
        self.passive_blocked(now)
    }
    pub fn formal_slot_until(&self) -> Option<MonoMs> {
        self.slot_until
    }
}

impl ReopenHold {
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(super) fn is_displaced(&self) -> bool {
        matches!(self.displacement, Displacement::Displaced { .. })
    }

    pub(super) fn mark_displaced(&mut self, outside_playing_until: Option<MonoMs>) {
        self.displacement = Displacement::Displaced { outside_playing_until };
    }

    pub(super) fn clear_displacement(&mut self) {
        self.displacement = Displacement::None;
    }

    pub(super) fn clear_slot_loss(&mut self) {
        self.displacement = Displacement::None;
        self.slot_until = None;
    }

    pub(super) fn hold_slot(&mut self, until: MonoMs) {
        if self.slot_until.is_none_or(|held| held.0 < until.0) {
            self.slot_until = Some(until);
        }
    }

    pub(super) fn wait_for_owner(&mut self) {
        self.owner = OwnerHold::Pending;
    }

    pub(super) fn owner_landed(&mut self) {
        self.owner = OwnerHold::Idle;
    }

    #[cfg(test)]
    pub(super) fn waiting_for_owner(&self) -> bool {
        !matches!(self.owner, OwnerHold::Idle)
    }

    pub(super) fn slot_held(&mut self, now: MonoMs) -> bool {
        if self.slot_until.is_some_and(|until| now.0 < until.0) {
            return true;
        }
        self.slot_until = None;
        false
    }

    pub(super) fn owner_blocked(&mut self, now: MonoMs) -> bool {
        let until = match self.owner {
            OwnerHold::Idle => return false,
            OwnerHold::Pending => {
                let until = now.saturating_add(REOPEN_HOLD_MS);
                self.owner = OwnerHold::Grace { until };
                until
            }
            OwnerHold::Grace { until } => until,
        };
        if now.0 < until.0 {
            return true;
        }
        self.owner_landed();
        false
    }

    pub(super) fn outside_playing_blocks_input(&self, now: MonoMs) -> bool {
        matches!(
            self.displacement,
            Displacement::Displaced { outside_playing_until: Some(until) } if now.0 < until.0
        )
    }

    pub(super) fn passive_blocked(&mut self, now: MonoMs) -> bool {
        self.is_displaced() || self.slot_held(now) || self.owner_blocked(now)
    }
}
