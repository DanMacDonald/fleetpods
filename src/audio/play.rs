use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::audio::route::StreamTarget;
use crate::types::{EarBehavior, MonoMs, PlayKind, PlaybackEvent, UnixMs};

const TOKEN_LIMIT: usize = 64;
const EAR_DEBOUNCE_MS: u64 = 400;
const HEAD_REMOVAL_DEBOUNCE_MS: u64 = 100;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    pub name: String,
    pub description: String,
    pub priority: i32,
    pub available: bool,
    pub sinks: u32,
    pub sources: u32,
}

pub fn codec_bitrate_kbps(codec: &str) -> i32 {
    match codec {
        "SBC-XQ" => 453,
        "SBC" => 328,
        "AAC" => 256,
        _ => 0,
    }
}

pub fn codec_from_profile_name(name: &str) -> Option<String> {
    let suffix = name.rsplit_once('-')?.1;
    (!matches!(suffix, "sink" | "source" | "unit" | "headset"))
        .then(|| suffix.to_ascii_uppercase().replace('_', "-"))
}

pub fn codec_from_description(desc: &str) -> Option<String> {
    let rest = desc.split_once("codec ")?.1;
    let codec = rest.split(')').next().unwrap_or(rest).trim();
    (!codec.is_empty()).then(|| codec.to_string())
}

pub fn best_playback(candidates: &[Profile]) -> Option<&Profile> {
    candidates.iter().filter(|c| c.available && c.sinks > 0 && c.sources == 0).max_by_key(|c| {
        let br = codec_from_profile_name(&c.name).map_or(0, |s| codec_bitrate_kbps(&s));
        let br = if br != 0 {
            br
        } else {
            codec_from_description(&c.description).map_or(0, |s| codec_bitrate_kbps(&s))
        };
        (br, c.priority)
    })
}

#[derive(Clone, Copy, Debug)]
pub struct StreamSnap {
    pub id: u32,
    pub generation: u64,
    pub mute: bool,
    pub volume: f64,
}

impl PartialEq for StreamSnap {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.generation == other.generation
            && self.mute == other.mute
            && self.volume.to_bits() == other.volume.to_bits()
    }
}

impl Eq for StreamSnap {}

impl std::hash::Hash for StreamSnap {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (self.id, self.generation, self.mute, self.volume.to_bits()).hash(state);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayReply {
    Ok,
    Accepted { claim: bool },
    InvalidOrStale,
    InvalidEvent,
    Duplicate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Removal {
    None,
    One,
    Both,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EarAction {
    Hold,
    Pause,
    Resume,
}

#[derive(Clone, Debug)]
struct Ears {
    settled: Option<Removal>,
    pending: Option<(Removal, MonoMs)>,
    paused_by_us: bool,
    paused: Vec<String>,
    resume_at: u8,
}

impl Default for Ears {
    fn default() -> Self {
        Self { settled: None, pending: None, paused_by_us: false, paused: Vec::new(), resume_at: 2 }
    }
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

#[derive(Default)]
pub struct Audio {
    offers: Vec<Profile>,
    selected: Option<String>,
    local_playing: bool,
    routed: bool,
    tokens: VecDeque<String>,
    token_set: BTreeSet<String>,
    ears: Ears,
    conversation_suspended: Option<bool>,
    known_players: BTreeMap<String, bool>,
    audible_streams: BTreeMap<StreamTarget, bool>,
    stream_observed: bool,
    socket_playing: bool,
    players_primed: bool,
    yielded: bool,
}

impl Audio {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset_accessory(&mut self) {
        self.offers.clear();
        self.selected = None;
        self.routed = false;
        self.ears = Ears::default();
        self.conversation_suspended = None;
        self.yielded = false;
    }

    pub fn yield_playback(&mut self) -> Vec<String> {
        self.forget_ear_pause();
        self.audible_streams.values_mut().for_each(|v| *v = false);
        self.step_aside()
    }

    pub fn step_aside(&mut self) -> Vec<String> {
        let playing = self.playing_players();
        self.yielded = true;
        self.socket_playing = false;
        self.recompute_local();
        playing
    }

    pub fn playing_players(&self) -> Vec<String> {
        self.known_players.iter().filter(|(_, on)| **on).map(|(s, _)| s.clone()).collect()
    }

    pub fn clear_yield(&mut self) {
        self.yielded = false;
        self.audible_streams.values_mut().for_each(|v| *v = true);
        self.recompute_local();
    }

    pub fn yielded(&self) -> bool {
        self.yielded
    }
    pub fn player_playing(&self, service: &str) -> bool {
        self.known_players.get(service).copied().unwrap_or(false)
    }
    pub fn any_mpris_playing(&self) -> bool {
        self.known_players.values().any(|p| *p)
    }
    pub fn has_audible_streams(&self) -> bool {
        !self.audible_streams.is_empty()
    }
    pub fn local_playing(&self) -> bool {
        self.local_playing
    }
    pub fn observed_playback(&self) -> Option<bool> {
        (!self.known_players.is_empty()
            || !self.audible_streams.is_empty()
            || self.stream_observed
            || self.socket_playing)
            .then_some(self.local_playing)
    }
    pub fn routed(&self) -> bool {
        self.routed
    }
    pub fn selected(&self) -> Option<&str> {
        self.selected.as_deref()
    }
    pub fn set_offers(&mut self, offers: Vec<Profile>) {
        self.offers = offers;
    }
    pub fn activate(&mut self) -> Option<&str> {
        self.selected = best_playback(&self.offers).map(|p| p.name.clone());
        self.selected.as_deref()
    }
    pub fn set_routed(&mut self, routed: bool) {
        self.routed = routed;
    }

    pub fn player_event(&mut self, event: &PlaybackEvent, now: UnixMs) -> PlayReply {
        if event.application.is_empty() || event.application.chars().count() > 256 {
            return PlayReply::InvalidOrStale;
        }
        let age = now.0 as i64 - event.time.0 as i64;
        if !(-250..=2_000).contains(&age) {
            return PlayReply::InvalidOrStale;
        }
        match event.kind {
            PlayKind::Heartbeat | PlayKind::Reset => PlayReply::Ok,
            PlayKind::Play | PlayKind::Pause | PlayKind::Snapshot => {
                if event.token.is_empty()
                    || event.player.is_empty()
                    || event.token.chars().count() > 512
                    || event.player.chars().count() > 512
                {
                    return PlayReply::InvalidEvent;
                }
                if !self.token_set.insert(event.token.clone()) {
                    return PlayReply::Duplicate;
                }
                self.tokens.push_back(event.token.clone());
                if self.tokens.len() > TOKEN_LIMIT {
                    if let Some(old) = self.tokens.pop_front() {
                        self.token_set.remove(&old);
                    }
                }
                if event.kind == PlayKind::Play {
                    self.yielded = false;
                    self.forget_ear_pause();
                }
                self.socket_playing = match event.kind {
                    PlayKind::Play => true,
                    PlayKind::Pause => false,
                    PlayKind::Snapshot => event.playing,
                    _ => self.socket_playing,
                };
                self.recompute_local();
                PlayReply::Accepted { claim: event.kind == PlayKind::Play }
            }
        }
    }

    pub fn startup_players(&mut self, seen: &[PlayerSeen]) {
        self.players_primed = true;
        self.known_players.clear();
        for p in seen {
            if !p.service.is_empty() && p.service.chars().count() <= 256 {
                self.known_players.insert(p.service.clone(), p.playing);
            }
        }
        self.recompute_local();
    }

    pub fn update_player(&mut self, service: &str, playing: Option<bool>) -> bool {
        if service.is_empty() || service.chars().count() > 256 {
            return false;
        }
        if !std::mem::replace(&mut self.players_primed, true) {
            if let Some(playing) = playing {
                self.known_players.insert(service.to_string(), playing);
            }
            self.recompute_local();
            return false;
        }
        let was = self.known_players.get(service).copied();
        let claim = match playing {
            Some(now_playing) => {
                let fresh = now_playing && was != Some(true);
                self.known_players.insert(service.to_string(), now_playing);
                if fresh {
                    self.forget_ear_pause();
                }
                if self.yielded {
                    if fresh {
                        self.yielded = false;
                        true
                    } else {
                        false
                    }
                } else {
                    fresh
                }
            }
            None => {
                self.known_players.remove(service);
                false
            }
        };
        self.recompute_local();
        claim
    }

    pub fn update_audible_streams(&mut self, seen: &[AudibleStream]) -> bool {
        let (was_playing, was_yielded, was_mpris) =
            (self.local_playing, self.yielded, self.any_mpris_playing());
        let mut fresh = false;
        let mut next = BTreeMap::new();
        for s in seen {
            self.stream_observed = true;
            let active = match self.audible_streams.get(&s.target) {
                Some(&prev) => prev,
                None if s.initial => !self.yielded,
                None => {
                    fresh = true;
                    true
                }
            };
            next.insert(s.target, active);
        }
        if fresh {
            self.forget_ear_pause();
            self.yielded = false;
        }
        self.audible_streams = next;
        self.recompute_local();
        fresh && !was_mpris && (!was_playing || was_yielded)
    }

    pub fn clear_audible_streams(&mut self, forget_observed: bool) {
        self.audible_streams.clear();
        if forget_observed {
            self.stream_observed = false;
        }
        self.recompute_local();
    }

    fn recompute_local(&mut self) {
        if !self.ears.paused_by_us {
            self.local_playing = self.socket_playing
                || self.known_players.values().any(|p| *p)
                || self.audible_streams.values().any(|a| *a);
        }
    }

    pub fn suspend_conversation(&mut self, currently_on: bool) {
        self.conversation_suspended.get_or_insert(currently_on);
    }

    pub fn resume_conversation(&mut self) -> Option<bool> {
        self.conversation_suspended.take()
    }

    pub fn ears(
        &mut self,
        left: Option<bool>,
        right: Option<bool>,
        behavior: EarBehavior,
        headset: bool,
        now: MonoMs,
    ) -> EarAction {
        let removal = match (left, right) {
            (Some(true), Some(true)) => Removal::None,
            (Some(false), Some(false)) => Removal::Both,
            (Some(_), Some(_)) => Removal::One,
            _ => {
                self.ears.pending = None;
                return EarAction::Hold;
            }
        };
        if self.ears.settled.is_none() {
            self.ears.settled = Some(removal);
            return EarAction::Hold;
        }
        if Some(removal) == self.ears.settled {
            self.ears.pending = None;
            return EarAction::Hold;
        }
        if !self.ears.pending.is_some_and(|(p, _)| p == removal) {
            let delay = if headset && removal != Removal::None {
                HEAD_REMOVAL_DEBOUNCE_MS
            } else {
                EAR_DEBOUNCE_MS
            };
            self.ears.pending = Some((removal, now.saturating_add(delay)));
        }
        self.ears_tick(behavior, now)
    }

    pub fn ears_tick(&mut self, behavior: EarBehavior, now: MonoMs) -> EarAction {
        let Some((removal, deadline)) = self.ears.pending else { return EarAction::Hold };
        if now < deadline {
            return EarAction::Hold;
        }
        self.ears.pending = None;
        let worn = |r| match r {
            Removal::None => 2,
            Removal::One => 1,
            Removal::Both => 0,
        };
        let before = self.ears.settled.map_or(2, worn);
        self.ears.settled = Some(removal);
        let now_worn = worn(removal);
        if now_worn < before && removal == Removal::One && behavior == EarBehavior::PauseOne {
            if self.ears.paused_by_us || !self.routed || self.yielded {
                return EarAction::Hold;
            }
            let playing = self.playing_players();
            if playing.is_empty() {
                return EarAction::Hold;
            }
            self.ears.paused_by_us = true;
            self.ears.paused = playing;
            self.ears.resume_at = before;
            self.local_playing = false;
            EarAction::Pause
        } else if self.ears.paused_by_us && now_worn >= self.ears.resume_at {
            self.ears.paused_by_us = false;
            if self.routed && !self.yielded {
                self.local_playing = true;
                EarAction::Resume
            } else {
                self.ears.paused.clear();
                self.recompute_local();
                EarAction::Hold
            }
        } else {
            EarAction::Hold
        }
    }

    pub fn ear_paused(&self) -> &[String] {
        &self.ears.paused
    }
    pub fn take_ear_paused(&mut self) -> Vec<String> {
        std::mem::take(&mut self.ears.paused)
    }
    pub fn release_ear_pause(&mut self) -> Vec<String> {
        self.ears.paused_by_us = false;
        std::mem::take(&mut self.ears.paused)
    }
    fn forget_ear_pause(&mut self) {
        self.ears.paused_by_us = false;
        self.ears.paused.clear();
    }
}
