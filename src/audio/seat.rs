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
    Yielded,
}

#[derive(Clone, Debug, Default)]
pub struct Seat {
    pub(crate) state: SeatState,
    pub failure: &'static str,
    pub updated: Option<UnixMs>,
}

impl Seat {
    pub fn held(&self) -> bool {
        matches!(self.state, SeatState::Held { .. })
    }
    pub fn yielded(&self) -> bool {
        self.state == SeatState::Yielded
    }
    pub fn clear_yield(&mut self) {
        if self.state == SeatState::Yielded {
            self.state = SeatState::Neutral;
        }
    }
    pub fn claim(&mut self, now: Clock, user: bool) {
        let (ownership_at_claim, prev_user) = match self.state {
            SeatState::Held { ownership_at_claim, user_claimed_at } => {
                (ownership_at_claim, user_claimed_at)
            }
            _ => (None, None),
        };
        let user_claimed_at = if user { Some(now.mono) } else { prev_user };
        (self.state, self.failure, self.updated) =
            (SeatState::Held { ownership_at_claim, user_claimed_at }, "", Some(now.unix));
    }
    pub fn note_ownership_at_claim(&mut self, at: Option<MonoMs>) {
        if let SeatState::Held { ownership_at_claim, .. } = &mut self.state {
            *ownership_at_claim = at;
        }
    }
    pub fn user_intent_fresh(&self, now: MonoMs) -> bool {
        matches!(
            self.state,
            SeatState::Held { user_claimed_at: Some(at), .. }
                if now.saturating_since(at) < USER_WINDOW_MS
        )
    }
    pub fn step_back(&mut self, now: Clock) {
        (self.state, self.failure, self.updated) = (SeatState::Yielded, "", Some(now.unix));
    }
    pub fn note_failure(&mut self, reason: &'static str, now: Clock) {
        (self.failure, self.updated) = (reason, Some(now.unix));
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
        let ownership_at_claim = match self.state {
            SeatState::Held { ownership_at_claim, .. } => ownership_at_claim,
            _ => None,
        };
        match ownership {
            Evidence::Fresh { value: false, at } => {
                ownership_at_claim.is_some_and(|seen| *at <= seen)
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
            from_evidence(i.ownership, i.source_report, i.remote, true)
        {
            match &mut holder {
                Holder::Local { playing } => {
                    *playing |= i.local_playing && i.routed_here;
                }
                Holder::Remote { address, playing }
                    if !*playing && i.source_report.as_fresh().is_none() =>
                {
                    if let Some(r) =
                        i.fleet.filter(|r| !r.flag.is_pending() && r.audio_source.is_some())
                    {
                        let peer = r.audio_source.unwrap();
                        if Some(peer) != i.local_address
                            && (address.is_none() || *address == Some(peer))
                        {
                            *address = Some(peer);
                            *playing = !r.flag.is_audio_idle();
                        }
                    }
                }
                _ => {}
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
        } else if let Some(mut holder) =
            from_evidence(i.ownership, i.source_report, i.remote, false)
        {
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

fn from_evidence(
    ownership: &Evidence<bool>,
    source: &Evidence<SourceReport>,
    remote: &Evidence<Address>,
    fresh_only: bool,
) -> Option<Holder> {
    let own = if fresh_only { ownership.as_fresh() } else { ownership.known() };
    let src = if fresh_only { source.as_fresh() } else { source.known() };
    let addr = if fresh_only { remote.as_fresh() } else { remote.known() }.copied();
    if let (Some(src), Some(at)) = (src, source.at()) {
        let takes = match (own, ownership.at()) {
            (Some(&own_local), Some(own_at)) => {
                (fresh_only && src.local == own_local) || at > own_at
            }
            _ => true,
        };
        if src.kind.is_playing() && takes {
            return Some(if src.local {
                Holder::Local { playing: fresh_only }
            } else {
                Holder::Remote { address: addr, playing: fresh_only }
            });
        }
    }
    Some(match *own? {
        true => Holder::Local { playing: false },
        false => Holder::Remote { address: addr, playing: false },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::roster::RosterFlag;
    use crate::pods::reports::SourceKind;

    fn addr(b: u8) -> Address {
        Address::new([b, 2, 3, 4, 5, 6]).unwrap()
    }

    fn fleet_report(
        reporter_address: Address,
        audio_source: Option<Address>,
        flag: RosterFlag,
    ) -> RosterReport {
        RosterReport {
            reporter_address,
            accessory: addr(9),
            seq: 1,
            at: MonoMs(1_000),
            sent: UnixMs(1_000),
            peers: vec![reporter_address],
            audio_source,
            flag,
            air_session: [0u8; 16],
        }
    }

    #[test]
    fn ownership_false_before_source_report_keeps_playing_fleet_peer() {
        let (xps, mbp) = (addr(1), addr(2));
        let seat = Seat::default();
        let fleet = fleet_report(mbp, Some(mbp), RosterFlag::Plain);
        let ownership = Evidence::fresh(false, MonoMs(1_100));
        let source_report = Evidence::Unknown;

        // Before PodPeers sets remote_address:
        let res = seat.resolve(
            Inputs {
                ownership: &ownership,
                source_report: &source_report,
                remote: &Evidence::Unknown,
                fleet: Some(&fleet),
                local_address: Some(xps),
                local_playing: false,
                routed_here: false,
                observed_local: None,
                playback_blocked: false,
            },
            &|_| None,
        );
        assert_eq!(res.holder, Holder::Remote { address: Some(mbp), playing: true });

        // After PodPeers sets remote_address = mbp, still before SourceReport:
        let remote = Evidence::fresh(mbp, MonoMs(1_150));
        let res2 = seat.resolve(
            Inputs {
                ownership: &ownership,
                source_report: &source_report,
                remote: &remote,
                fleet: Some(&fleet),
                local_address: Some(xps),
                local_playing: false,
                routed_here: false,
                observed_local: None,
                playback_blocked: false,
            },
            &|_| None,
        );
        assert_eq!(res2.holder, Holder::Remote { address: Some(mbp), playing: true });

        // Direct PeerPlaying(mbp, false) still overrides fleet beacon:
        let res3 = seat.resolve(
            Inputs {
                ownership: &ownership,
                source_report: &source_report,
                remote: &remote,
                fleet: Some(&fleet),
                local_address: Some(xps),
                local_playing: false,
                routed_here: false,
                observed_local: None,
                playback_blocked: false,
            },
            &|peer| (peer == mbp).then_some(false),
        );
        assert_eq!(res3.holder, Holder::Remote { address: Some(mbp), playing: false });

        // Once a fresh idle SourceReport arrives, fleet does not resurrect playing=true:
        let idle_src = Evidence::fresh(
            SourceReport { local: false, kind: SourceKind::Inactive },
            MonoMs(1_200),
        );
        let res4 = seat.resolve(
            Inputs {
                ownership: &ownership,
                source_report: &idle_src,
                remote: &remote,
                fleet: Some(&fleet),
                local_address: Some(xps),
                local_playing: false,
                routed_here: false,
                observed_local: None,
                playback_blocked: false,
            },
            &|_| None,
        );
        assert_eq!(res4.holder, Holder::Remote { address: Some(mbp), playing: false });
    }
}
