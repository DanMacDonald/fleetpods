use crate::audio::route::StreamTarget;
use crate::types::{EarBehavior, MonoMs};
use std::collections::BTreeMap;
pub fn codec_rank(name: &str, desc: &str) -> u8 {
    let rank = |c: &str| match c {
        "AAC" => 3,
        "SBC" => 2,
        "SBC-XQ" => 1,
        _ => 0,
    };
    let from_name = name
        .rsplit_once('-')
        .map(|(_, s)| s)
        .filter(|s| !matches!(*s, "sink" | "source" | "unit" | "headset"))
        .map_or(0, |s| rank(&s.to_ascii_uppercase().replace('_', "-")));
    if from_name != 0 {
        from_name
    } else if let Some((_, r)) = desc.split_once("codec ") {
        rank(r.split(')').next().unwrap_or(r).trim())
    } else if name == "a2dp-sink" {
        3
    } else {
        0
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EarAction {
    Hold,
    Pause(Vec<String>),
    Resume(Vec<String>),
}
#[derive(Clone, Debug, Default)]
struct Ears {
    settled: Option<u8>,
    pending: Option<(u8, MonoMs)>,
    pause: Option<(Vec<String>, u8)>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlayerSeen {
    pub service: String,
    pub playing: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudibleStream {
    pub target: StreamTarget,
    pub initial: bool,
}
fn valid_service(s: &str) -> bool {
    !s.is_empty() && s.chars().count() <= 256
}
#[derive(Default)]
pub struct Audio {
    pub local_playing: bool,
    ears: Ears,
    known_players: BTreeMap<String, bool>,
    pub(crate) audible_streams: BTreeMap<StreamTarget, bool>,
    stream_observed: bool,
    players_primed: bool,
}
impl Audio {
    pub fn reset_accessory(&mut self) {
        self.ears = Ears::default();
    }
    pub fn step_aside(&mut self) -> Vec<String> {
        let p = self.playing_players();
        self.recompute_local();
        p
    }
    pub fn playing_players(&self) -> Vec<String> {
        self.known_players.iter().filter(|(_, on)| **on).map(|(s, _)| s.clone()).collect()
    }
    pub fn clear_yield(&mut self) {
        self.audible_streams.values_mut().for_each(|v| *v = true);
        self.recompute_local();
    }
    pub fn player_playing(&self, s: &str) -> bool {
        self.known_players.get(s).copied().unwrap_or(false)
    }
    pub fn any_mpris_playing(&self) -> bool {
        self.known_players.values().any(|p| *p)
    }
    pub fn observed_playback(&self) -> Option<bool> {
        (!self.known_players.is_empty() || !self.audible_streams.is_empty() || self.stream_observed)
            .then_some(self.local_playing)
    }
    pub fn startup_players(&mut self, seen: &[PlayerSeen]) {
        self.players_primed = true;
        self.known_players.clear();
        for p in seen.iter().filter(|p| valid_service(&p.service)) {
            self.known_players.insert(p.service.clone(), p.playing);
        }
        self.recompute_local();
    }
    pub fn update_player(&mut self, service: &str, playing: Option<bool>) -> bool {
        ret!(!valid_service(service), false);
        if !std::mem::replace(&mut self.players_primed, true) {
            if let Some(p) = playing {
                self.known_players.insert(service.to_string(), p);
            }
            self.recompute_local();
            return false;
        }
        let was = self.known_players.get(service).copied();
        let claim = match playing {
            Some(now_p) => {
                let fresh = now_p && was != Some(true);
                self.known_players.insert(service.to_string(), now_p);
                if fresh {
                    let _ = self.release_ear_pause();
                }
                fresh
            }
            None => {
                self.known_players.remove(service);
                false
            }
        };
        self.recompute_local();
        claim
    }
    pub fn update_audible_streams(
        &mut self,
        seen: &[AudibleStream],
        allow: bool,
        aside: bool,
    ) -> (bool, bool) {
        let (was_p, was_m, mut fresh, mut next) =
            (self.local_playing, self.any_mpris_playing(), false, BTreeMap::new());
        for s in seen {
            self.stream_observed = true;
            let active = match self.audible_streams.get(&s.target) {
                Some(&prev) => prev,
                None if !allow => false,
                None if s.initial => !aside,
                None => {
                    fresh = true;
                    true
                }
            };
            next.insert(s.target, active);
        }
        if fresh {
            let _ = self.release_ear_pause();
        }
        self.audible_streams = next;
        self.recompute_local();
        (fresh && !was_m && (!was_p || aside), fresh)
    }
    pub fn clear_audible_streams(&mut self, forget: bool) {
        self.audible_streams.clear();
        if forget {
            self.stream_observed = false;
        }
        self.recompute_local();
    }
    pub(crate) fn recompute_local(&mut self) {
        if self.ears.pause.is_none() {
            self.local_playing = self.known_players.values().any(|p| *p)
                || self.audible_streams.values().any(|a| *a);
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub fn ears(
        &mut self,
        l: Option<bool>,
        r: Option<bool>,
        b: EarBehavior,
        hs: bool,
        routed: bool,
        aside: bool,
        now: MonoMs,
    ) -> EarAction {
        let (Some(l), Some(r)) = (l, r) else {
            self.ears.pending = None;
            return EarAction::Hold;
        };
        let worn = u8::from(l) + u8::from(r);
        if self.ears.settled.is_none() {
            self.ears.settled = Some(worn);
            return EarAction::Hold;
        }
        if Some(worn) == self.ears.settled {
            self.ears.pending = None;
            return EarAction::Hold;
        }
        if !self.ears.pending.is_some_and(|(p, _)| p == worn) {
            self.ears.pending = Some((worn, now + if hs && worn < 2 { 100 } else { 400 }));
        }
        self.ears_tick(b, routed, aside, now)
    }
    pub fn ears_tick(
        &mut self,
        b: EarBehavior,
        routed: bool,
        aside: bool,
        now: MonoMs,
    ) -> EarAction {
        let Some((worn, deadline)) = self.ears.pending else { return EarAction::Hold };
        ret!(now < deadline, EarAction::Hold);
        self.ears.pending = None;
        let before = self.ears.settled.replace(worn).unwrap_or(2);
        if worn < before && worn == 1 && b == EarBehavior::PauseOne {
            ret!(self.ears.pause.is_some() || !routed || aside, EarAction::Hold);
            let playing = self.playing_players();
            ret!(playing.is_empty(), EarAction::Hold);
            (self.ears.pause, self.local_playing) = (Some((playing.clone(), before)), false);
            EarAction::Pause(playing)
        } else if self.ears.pause.as_ref().is_some_and(|(_, at)| worn >= *at) {
            let (players, _) = self.ears.pause.take().unwrap();
            if routed && !aside {
                self.local_playing = true;
                EarAction::Resume(players)
            } else {
                self.recompute_local();
                EarAction::Hold
            }
        } else {
            EarAction::Hold
        }
    }
    pub fn release_ear_pause(&mut self) -> Vec<String> {
        let Some((players, _)) = self.ears.pause.take() else { return Vec::new() };
        self.recompute_local();
        players
    }
}
