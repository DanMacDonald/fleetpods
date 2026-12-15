use crate::fleet::roster::{RosterFlag, RosterReport};
use crate::pods::reports::SourceReport;
use crate::types::{Address, Clock, Evidence, MonoMs};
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
pub(crate) enum SeatState {
    #[default]
    Neutral,
    Held {
        ownership_at_claim: Option<MonoMs>,
        user_claimed_at: Option<MonoMs>,
    },
    Yielded {
        stepped_aside: bool,
    },
}
#[derive(Clone, Debug, Default)]
pub struct Seat {
    pub(crate) state: SeatState,
    pub failure: &'static str,
}
impl Seat {
    pub fn held(&self) -> bool {
        matches!(self.state, SeatState::Held { .. })
    }
    pub fn yielded(&self) -> bool {
        matches!(self.state, SeatState::Yielded { .. })
    }
    pub fn stepped_aside(&self) -> bool {
        matches!(self.state, SeatState::Yielded { stepped_aside: true })
    }
    pub fn clear_yield(&mut self) {
        if self.yielded() {
            self.state = SeatState::Neutral;
        }
    }
    pub fn clear_step_aside(&mut self) {
        if let SeatState::Yielded { stepped_aside } = &mut self.state {
            *stepped_aside = false;
        }
    }
    pub fn claim(&mut self, now: Clock, user: bool) {
        let (own, prev) = match self.state {
            SeatState::Held { ownership_at_claim, user_claimed_at } => {
                (ownership_at_claim, user_claimed_at)
            }
            _ => (None, None),
        };
        let u = if user { Some(now.mono) } else { prev };
        (self.state, self.failure) =
            (SeatState::Held { ownership_at_claim: own, user_claimed_at: u }, "");
    }
    pub fn note_ownership_at_claim(&mut self, at: Option<MonoMs>) {
        if let SeatState::Held { ownership_at_claim, .. } = &mut self.state {
            *ownership_at_claim = at;
        }
    }
    pub fn user_intent_fresh(&self, now: MonoMs) -> bool {
        matches!(self.state, SeatState::Held { user_claimed_at: Some(at), .. } if now.saturating_since(at) < USER_WINDOW_MS)
    }
    pub fn step_back(&mut self, _now: Clock, stepped_aside: bool) {
        (self.state, self.failure) = (SeatState::Yielded { stepped_aside }, "");
    }
    pub fn note_failure(&mut self, reason: &'static str, _now: Clock) {
        self.failure = reason;
    }
    pub fn wants_local_confirm(
        &self,
        want: bool,
        playing: bool,
        own: &Evidence<bool>,
        now: MonoMs,
    ) -> bool {
        ret!(!want || self.stepped_aside() || (!playing && !self.user_intent_fresh(now)), false);
        let seen = match self.state {
            SeatState::Held { ownership_at_claim, .. } => ownership_at_claim,
            _ => None,
        };
        !matches!(own, Evidence::Fresh { value: false, at } if !seen.is_some_and(|s| *at <= s))
    }
}
pub fn resolve(i: Inputs<'_>, observed_remote: &dyn Fn(Address) -> Option<bool>) -> Resolved {
    let fleet =
        i.fleet.filter(|r| r.flag != RosterFlag::Pending).and_then(|r| Some((r, r.audio_source?)));
    let mut res = if let Some(mut holder) =
        from_evidence(i.ownership, i.source_report, i.remote, true)
    {
        match &mut holder {
            Holder::Local { playing } => *playing |= i.local_playing && i.routed_here,
            Holder::Remote { address, playing }
                if !*playing && i.source_report.as_fresh().is_none() =>
            {
                if let Some((r, peer)) = fleet {
                    if Some(peer) != i.local_address
                        && (address.is_none() || *address == Some(peer))
                    {
                        (*address, *playing) = (Some(peer), r.flag != RosterFlag::AudioIdle);
                    }
                }
            }
            _ => {}
        }
        Resolved { holder, source: Source::Direct }
    } else if let Some((r, a)) = fleet {
        let playing = r.flag != RosterFlag::AudioIdle;
        let holder = if Some(a) == i.local_address {
            Holder::Local { playing: playing || (i.local_playing && i.routed_here) }
        } else {
            Holder::Remote { address: Some(a), playing }
        };
        Resolved { holder, source: Source::Fleet }
    } else if let Some(mut holder) = from_evidence(i.ownership, i.source_report, i.remote, false) {
        if let Holder::Local { playing } = &mut holder {
            *playing = i.local_playing && i.routed_here;
        }
        Resolved { holder, source: Source::Direct }
    } else {
        Resolved { holder: Holder::Unknown, source: Source::None }
    };
    match &mut res.holder {
        Holder::Local { playing } => *playing = i.observed_local.unwrap_or(*playing),
        Holder::Remote { address: Some(p), playing } => {
            *playing = observed_remote(*p).unwrap_or(*playing)
        }
        _ => {}
    }
    if i.playback_blocked {
        if let Holder::Local { playing } | Holder::Remote { playing, .. } = &mut res.holder {
            *playing = false;
        }
    }
    res
}
fn from_evidence(
    own: &Evidence<bool>,
    src: &Evidence<SourceReport>,
    rem: &Evidence<Address>,
    fresh: bool,
) -> Option<Holder> {
    let own_v = if fresh { own.as_fresh() } else { own.known() };
    let src_v = if fresh { src.as_fresh() } else { src.known() };
    let addr = if fresh { rem.as_fresh() } else { rem.known() }.copied();
    if let (Some(s), Some(at)) = (src_v, src.at()) {
        let takes = match (own_v, own.at()) {
            (Some(&own_local), Some(own_at)) => (fresh && s.local == own_local) || at > own_at,
            _ => true,
        };
        if s.kind.is_playing() && takes {
            return Some(if s.local {
                Holder::Local { playing: fresh }
            } else {
                Holder::Remote { address: addr, playing: fresh }
            });
        }
    }
    Some(if *own_v? {
        Holder::Local { playing: false }
    } else {
        Holder::Remote { address: addr, playing: false }
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::roster::RosterFlag;
    use crate::pods::reports::SourceKind;
    use crate::types::UnixMs;
    fn addr(b: u8) -> Address {
        Address::new([b, 2, 3, 4, 5, 6]).unwrap()
    }
    #[test]
    fn ownership_false_before_source_report_keeps_playing_fleet_peer() {
        let (xps, mbp) = (addr(1), addr(2));
        let fleet = RosterReport {
            reporter_address: mbp,
            accessory: addr(9),
            seq: 1,
            at: MonoMs(1_000),
            sent: UnixMs(1_000),
            peers: vec![mbp],
            audio_source: Some(mbp),
            flag: RosterFlag::Plain,
            air_session: [0u8; 16],
        };
        let ownership = Evidence::fresh(false, MonoMs(1_100));
        let remote = Evidence::fresh(mbp, MonoMs(1_150));
        let idle_src = Evidence::fresh(
            SourceReport { local: false, kind: SourceKind::Inactive },
            MonoMs(1_200),
        );
        let run = |src, rem, obs: &dyn Fn(Address) -> Option<bool>| {
            resolve(
                Inputs {
                    ownership: &ownership,
                    source_report: src,
                    remote: rem,
                    fleet: Some(&fleet),
                    local_address: Some(xps),
                    local_playing: false,
                    routed_here: false,
                    observed_local: None,
                    playback_blocked: false,
                },
                obs,
            )
            .holder
        };
        assert_eq!(
            run(&Evidence::Unknown, &Evidence::Unknown, &|_| None),
            Holder::Remote { address: Some(mbp), playing: true }
        );
        assert_eq!(
            run(&Evidence::Unknown, &remote, &|_| None),
            Holder::Remote { address: Some(mbp), playing: true }
        );
        assert_eq!(
            run(&Evidence::Unknown, &remote, &|p| (p == mbp).then_some(false)),
            Holder::Remote { address: Some(mbp), playing: false }
        );
        assert_eq!(
            run(&idle_src, &remote, &|_| None),
            Holder::Remote { address: Some(mbp), playing: false }
        );
    }
}
