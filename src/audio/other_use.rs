//! The one place that knows another device is using the shared AirPods.
//!
//! A phone or Mac holding the AirPods for music or a call is not something this computer
//! should interrupt. Evidence comes from the control link while it is up, from the AirPods'
//! own advertisement while it is not, and from the link ending without this computer's help.
//! Every passive way of opening the link or claiming audio asks [`OtherUse::active`] and waits;
//! explicit user actions [`OtherUse::clear`] it.

use crate::types::MonoMs;

/// How long after the last sign of use the other device still counts as in use.
pub const GRACE_MS: u64 = 5_000;
/// How long after the link ended unasked the AirPods advertisement is given to show why.
pub const KICK_MS: u64 = 6_000;
/// The advertisement is only believed while it is this recent.
pub const ADVERTISEMENT_FRESH_MS: u64 = 4_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct OtherUse {
    until: Option<MonoMs>,
}

impl OtherUse {
    /// Evidence the other device is using the AirPods right now.
    pub fn busy(&mut self, now: MonoMs) {
        self.extend(now.saturating_add(GRACE_MS));
    }
    /// The link ended without this computer asking: wait to learn who took it.
    pub fn kicked(&mut self, now: MonoMs) {
        self.extend(now.saturating_add(KICK_MS));
    }
    pub fn clear(&mut self) {
        self.until = None;
    }
    pub fn active(&self, now: MonoMs) -> bool {
        self.until.is_some_and(|u| now.0 < u.0)
    }
    fn extend(&mut self, until: MonoMs) {
        if self.until.is_none_or(|u| u.0 < until.0) {
            self.until = Some(until);
        }
    }
}

/// What the AirPods advertisement says about their connection, as read on real devices:
/// 0 and 4 are idle; 5 is audio playing; 9 and 13 appear around calls and are treated as
/// use, because wrongly waiting is gentler than wrongly interrupting.
pub fn advertised_busy(state: u8) -> bool {
    matches!(state, 5..=7 | 9 | 13)
}
