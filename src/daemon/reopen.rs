use super::REOPEN_HOLD_MS;
use crate::types::MonoMs;

pub const OUTSIDE_PLAYING_HOLD_MS: u64 = 10 * 60_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum Displacement {
    #[default]
    None,
    Displaced {
        outside_playing_until: Option<MonoMs>,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum OwnerHold {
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
    slot_until: Option<MonoMs>,
    owner: OwnerHold,
}

impl ReopenHold {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn is_displaced(&self) -> bool {
        matches!(self.displacement, Displacement::Displaced { .. })
    }

    #[cfg(feature = "formal")]
    pub fn slot_until(&self) -> Option<MonoMs> {
        self.slot_until
    }

    pub fn mark_displaced(&mut self, outside_playing_until: Option<MonoMs>) {
        self.displacement = Displacement::Displaced { outside_playing_until };
    }

    pub fn clear_displacement(&mut self) {
        self.displacement = Displacement::None;
    }

    pub fn clear_slot_loss(&mut self) {
        self.displacement = Displacement::None;
        self.slot_until = None;
    }

    pub fn hold_slot(&mut self, until: MonoMs) {
        if self.slot_until.is_none_or(|held| held.0 < until.0) {
            self.slot_until = Some(until);
        }
    }

    pub fn wait_for_owner(&mut self) {
        self.owner = OwnerHold::Pending;
    }

    pub fn owner_landed(&mut self) {
        self.owner = OwnerHold::Idle;
    }

    pub fn slot_held(&mut self, now: MonoMs) -> bool {
        if self.slot_until.is_some_and(|until| now.0 < until.0) {
            return true;
        }
        self.slot_until = None;
        false
    }

    pub fn owner_blocked(&mut self, now: MonoMs) -> bool {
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

    pub fn outside_playing_blocks_input(&self, now: MonoMs) -> bool {
        matches!(
            self.displacement,
            Displacement::Displaced { outside_playing_until: Some(until) } if now.0 < until.0
        )
    }

    pub fn passive_blocked(&mut self, now: MonoMs) -> bool {
        self.is_displaced() || self.slot_held(now) || self.owner_blocked(now)
    }
}
