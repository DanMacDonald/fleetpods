use crate::fleet::roster::RosterReport;
use crate::pods::reports::SourceReport;
use crate::types::{Address, Clock, Evidence, MonoMs, UnixMs};

pub const USER_WINDOW_MS: u64 = 30_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Holder {
    Unknown,
    Local { playing: bool },
    Remote { address: Option<Address>, playing: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    None,
    Direct,
    Fleet,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub holder: Holder,
    pub source: Source,
}

#[must_use]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Intent {
    Claim,
    Release,
}

pub struct Inputs<'a> {
    pub ownership: &'a Evidence<bool>,
    pub source_report: &'a Evidence<SourceReport>,
    pub remote: &'a Evidence<Address>,
    pub fleet: Option<&'a RosterReport>,
    pub local_address: Option<Address>,
    pub local_playing: bool,
    pub routed_here: bool,
    pub observed_local: Option<bool>,
    pub playback_blocked: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SeatState {
    #[default]
    Neutral,
    Held,
    Yielded,
}

#[derive(Clone, Debug, Default)]
pub struct Seat {
    state: SeatState,
    pub failure: &'static str,
    pub updated: Option<UnixMs>,
    pub ownership_at_claim: Option<MonoMs>,
    user_claimed_at: Option<MonoMs>,
}

impl Seat {
    pub fn held(&self) -> bool {
        self.state == SeatState::Held
    }
    pub fn yielded(&self) -> bool {
        self.state == SeatState::Yielded
    }

    pub fn claim(&mut self, now: Clock) -> Intent {
        (self.state, self.failure, self.updated) = (SeatState::Held, "", Some(now.unix));
        Intent::Claim
    }

    pub fn claim_user(&mut self, now: Clock) -> Intent {
        self.user_claimed_at = Some(now.mono);
        self.claim(now)
    }

    pub fn user_intent_fresh(&self, now: MonoMs) -> bool {
        self.user_claimed_at.is_some_and(|at| now.saturating_since(at) < USER_WINDOW_MS)
    }

    pub fn step_back(&mut self, now: Clock) -> Intent {
        (self.state, self.failure, self.updated, self.user_claimed_at) =
            (SeatState::Yielded, "", Some(now.unix), None);
        Intent::Release
    }

    pub fn note_failure(&mut self, reason: &'static str, now: Clock) {
        (self.failure, self.updated) = (reason, Some(now.unix));
    }

    pub fn note_failure_if_empty(&mut self, reason: &'static str, now: Clock) {
        if self.failure.is_empty() {
            self.note_failure(reason, now);
        }
    }

    pub fn mark_local_owned(&mut self) {
        if self.state == SeatState::Yielded {
            self.state = SeatState::Neutral;
        }
    }

    pub fn wants_local_confirm(
        &self,
        want: bool,
        local_playing: bool,
        audio_yielded: bool,
        ownership: &Evidence<bool>,
        now: MonoMs,
    ) -> bool {
        if !want || audio_yielded || (!local_playing && !self.user_intent_fresh(now)) {
            return false;
        }
        match ownership {
            Evidence::Fresh { value: false, at } => {
                self.ownership_at_claim.is_some_and(|seen| *at <= seen)
            }
            _ => true,
        }
    }

    pub fn resolve(
        &self,
        i: Inputs<'_>,
        observed_remote: &dyn Fn(Address) -> Option<bool>,
    ) -> Resolved {
        let mut resolved = if let Some(mut holder) =
            from_direct(i.ownership, i.source_report, i.remote)
        {
            if let Holder::Local { playing } = &mut holder {
                *playing |= i.local_playing && i.routed_here;
            }
            Resolved { holder, source: Source::Direct }
        } else if let Some(r) = i.fleet.filter(|r| !r.flag.is_pending() && r.audio_source.is_some())
        {
            let a = r.audio_source.unwrap();
            let holder = if Some(a) == i.local_address {
                Holder::Local {
                    playing: !r.flag.is_audio_idle() || (i.local_playing && i.routed_here),
                }
            } else {
                Holder::Remote { address: Some(a), playing: !r.flag.is_audio_idle() }
            };
            Resolved { holder, source: Source::Fleet }
        } else if let Some(mut holder) = from_last_report(i.ownership, i.source_report, i.remote) {
            if let Holder::Local { playing } = &mut holder {
                *playing = i.local_playing && i.routed_here;
            }
            Resolved { holder, source: Source::Direct }
        } else {
            Resolved { holder: Holder::Unknown, source: Source::None }
        };
        match &mut resolved.holder {
            Holder::Local { playing } => {
                if let Some(obs) = i.observed_local {
                    *playing = obs;
                }
            }
            Holder::Remote { address: Some(peer), playing } => {
                if let Some(obs) = observed_remote(*peer) {
                    *playing = obs;
                }
            }
            _ => {}
        }
        if i.playback_blocked {
            if let Holder::Local { playing } | Holder::Remote { playing, .. } = &mut resolved.holder
            {
                *playing = false;
            }
        }
        resolved
    }
}

fn from_last_report(
    ownership: &Evidence<bool>,
    source_report: &Evidence<SourceReport>,
    remote: &Evidence<Address>,
) -> Option<Holder> {
    let local = source_report
        .known()
        .filter(|s| s.kind.is_playing())
        .filter(|_| match (source_report.at(), ownership.at()) {
            (Some(s), Some(o)) => s > o,
            (Some(_), None) => true,
            _ => false,
        })
        .map(|s| s.local)
        .or_else(|| ownership.known().copied())?;
    Some(if local {
        Holder::Local { playing: false }
    } else {
        Holder::Remote { address: remote.known().copied(), playing: false }
    })
}

fn from_direct(
    ownership: &Evidence<bool>,
    source_report: &Evidence<SourceReport>,
    remote: &Evidence<Address>,
) -> Option<Holder> {
    if let Evidence::Fresh { value, at } = source_report {
        let takes = match ownership {
            Evidence::Fresh { at: own_at, value: own_local } => {
                value.local == *own_local || *at > *own_at
            }
            _ => true,
        };
        if value.kind.is_playing() && takes {
            return Some(if value.local {
                Holder::Local { playing: true }
            } else {
                Holder::Remote { address: remote.as_fresh().copied(), playing: true }
            });
        }
    }
    match ownership {
        Evidence::Fresh { value: true, .. } => Some(Holder::Local { playing: false }),
        Evidence::Fresh { value: false, .. } => {
            Some(Holder::Remote { address: remote.as_fresh().copied(), playing: false })
        }
        _ => None,
    }
}
