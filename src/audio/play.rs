use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::audio::route::StreamTarget;
use crate::types::{EarBehavior, MonoMs, PlayKind, PlaybackEvent, UnixMs};

const TOKEN_LIMIT: usize = 64;
const EAR_DEBOUNCE_MS: u64 = 400;
const HEAD_REMOVAL_DEBOUNCE_MS: u64 = 100;
const OBSERVER_TTL_MS: u64 = 5_000;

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
    if matches!(suffix, "sink" | "source" | "unit" | "headset") {
        return None;
    }
    Some(suffix.to_ascii_uppercase().replace('_', "-"))
}

pub fn codec_from_description(description: &str) -> Option<String> {
    let rest = description.split_once("codec ")?.1;
    let codec = rest.split(')').next().unwrap_or(rest).trim();
    if codec.is_empty() {
        None
    } else {
        Some(codec.to_string())
    }
}

pub fn best_playback(candidates: &[Profile]) -> Option<&Profile> {
    let mut best: Option<&Profile> = None;
    let mut best_bitrate = -1;
    let mut best_priority = i32::MIN;
    for candidate in candidates {
        if !candidate.available || candidate.sinks == 0 || candidate.sources > 0 {
            continue;
        }
        let mut bitrate = codec_from_profile_name(&candidate.name)
            .map(|codec| codec_bitrate_kbps(&codec))
            .unwrap_or(0);
        if bitrate == 0 {
            bitrate = codec_from_description(&candidate.description)
                .map(|codec| codec_bitrate_kbps(&codec))
                .unwrap_or(0);
        }
        if bitrate > best_bitrate || (bitrate == best_bitrate && candidate.priority > best_priority)
        {
            best_bitrate = bitrate;
            best_priority = candidate.priority;
            best = Some(candidate);
        }
    }
    best
}

pub fn snap_percent(value: i32, step: i32) -> i32 {
    let step = if step <= 0 { 1 } else { step.min(100) };
    let clamped = value.clamp(0, 100);
    let snapped = ((clamped + step / 2) / step) * step;
    snapped.clamp(0, 100)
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
        self.id.hash(state);
        self.generation.hash(state);
        self.mute.hash(state);
        self.volume.to_bits().hash(state);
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
struct Duck {
    saved: Option<f64>,
    active: bool,
}

#[derive(Clone, Debug)]
struct Ears {
    settled: Option<Removal>,
    pending: Option<(Removal, MonoMs)>,
    paused_by_us: bool,
    paused: Vec<String>,
    resume_at: u8,
}

pub struct Audio {
    offers: Vec<Profile>,
    selected: Option<String>,
    local_playing: bool,
    routed: bool,
    observers: BTreeMap<String, UnixMs>,
    tokens: VecDeque<String>,
    token_set: BTreeSet<String>,
    duck: Duck,
    ears: Ears,
    conversation_suspended: Option<bool>,
    known_players: BTreeMap<String, bool>,
    /// PipeWire streams currently producing sustained non-zero audio.
    /// `true` contributes to `local_playing`; `false` was already playing when
    /// this host yielded and must not advertise playback or re-claim while it
    /// keeps running on the speakers.
    audible_streams: BTreeMap<StreamTarget, bool>,
    /// At least one audible PipeWire stream has been observed since audio
    /// connected, so a later silence counts as an explicit local pause even
    /// without an MPRIS player.
    stream_observed: bool,
    socket_playing: bool,
    players_primed: bool,
    yielded: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlayerSeen {
    pub service: String,
    pub playing: bool,
}

/// One PipeWire playback stream currently producing sustained non-zero audio.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudibleStream {
    pub target: StreamTarget,
    pub initial: bool,
}

impl Audio {
    pub fn new() -> Self {
        Self {
            offers: Vec::new(),
            selected: None,
            local_playing: false,
            routed: false,
            observers: BTreeMap::new(),
            tokens: VecDeque::new(),
            token_set: BTreeSet::new(),
            duck: Duck { saved: None, active: false },
            ears: Ears {
                settled: None,
                pending: None,
                paused_by_us: false,
                paused: Vec::new(),
                resume_at: 2,
            },
            conversation_suspended: None,
            known_players: BTreeMap::new(),
            audible_streams: BTreeMap::new(),
            stream_observed: false,
            socket_playing: false,
            players_primed: false,
            yielded: false,
        }
    }

    pub fn reset_accessory(&mut self) {
        self.offers.clear();
        self.selected = None;
        self.routed = false;
        self.duck = Duck { saved: None, active: false };
        self.ears = Ears {
            settled: None,
            pending: None,
            paused_by_us: false,
            paused: Vec::new(),
            resume_at: 2,
        };
        self.conversation_suspended = None;
        self.yielded = false;
    }

    pub fn yield_playback(&mut self) -> Vec<String> {
        self.forget_ear_pause();
        for active in self.audible_streams.values_mut() {
            *active = false;
        }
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
        self.known_players
            .iter()
            .filter(|(_, on)| **on)
            .map(|(service, _)| service.clone())
            .collect()
    }

    pub fn clear_yield(&mut self) {
        self.yielded = false;
        for active in self.audible_streams.values_mut() {
            *active = true;
        }
        self.recompute_local();
    }

    pub fn yielded(&self) -> bool {
        self.yielded
    }

    pub fn player_playing(&self, service: &str) -> bool {
        self.known_players.get(service).copied().unwrap_or(false)
    }

    pub fn any_mpris_playing(&self) -> bool {
        self.known_players.values().any(|playing| *playing)
    }

    pub fn has_audible_streams(&self) -> bool {
        !self.audible_streams.is_empty()
    }

    pub fn local_playing(&self) -> bool {
        self.local_playing
    }

    /// An observed desktop player can explicitly pause even while the accessory
    /// retains its previous nonzero source category. Absence alone is not a pause.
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
        self.selected = best_playback(&self.offers).map(|profile| profile.name.clone());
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
            PlayKind::Heartbeat => {
                self.observers.insert(event.application.clone(), now);
                PlayReply::Ok
            }
            PlayKind::Reset => {
                self.observers.remove(&event.application);
                PlayReply::Ok
            }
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
                self.observers.insert(event.application.clone(), now);
                if event.kind == PlayKind::Play {
                    self.yielded = false;
                    self.forget_ear_pause();
                }
                self.socket_playing = match event.kind {
                    PlayKind::Play => true,
                    PlayKind::Pause => false,
                    PlayKind::Snapshot => event.playing,
                    PlayKind::Heartbeat | PlayKind::Reset => self.socket_playing,
                };
                self.recompute_local();
                PlayReply::Accepted { claim: event.kind == PlayKind::Play }
            }
        }
    }

    /// The first picture. Players already playing do not claim.
    pub fn startup_players(&mut self, seen: &[PlayerSeen]) {
        self.players_primed = true;
        self.known_players.clear();
        for player in seen {
            if player.service.is_empty() || player.service.chars().count() > 256 {
                continue;
            }
            self.known_players.insert(player.service.clone(), player.playing);
        }
        self.recompute_local();
    }

    /// One player changed. A transition to playing after the startup picture claims.
    /// One player pausing leaves `local_playing` set while another is still playing.
    /// After a yield, a player that was already playing does not claim again.
    pub fn update_player(&mut self, service: &str, playing: Option<bool>) -> bool {
        if service.is_empty() || service.chars().count() > 256 {
            return false;
        }
        if !self.players_primed {
            self.players_primed = true;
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
                    // The user's new play supersedes an earlier removal pause.
                    // Snapshots and repeated Playing reports do not clear it.
                    self.forget_ear_pause();
                }
                if self.yielded {
                    if was != Some(true) && now_playing {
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

    /// MPRIS names stay fresh without a synthetic playback event.
    pub fn touch_players(&mut self, now: UnixMs) {
        let names: Vec<String> = self.known_players.keys().cloned().collect();
        for name in names {
            self.observers.insert(name, now);
        }
    }

    /// Replace the set of currently audible PipeWire streams.
    ///
    /// Returns `true` when a newly audible, non-initial stream should claim
    /// playback (while no MPRIS player already owns the claim).
    pub fn update_audible_streams(&mut self, seen: &[AudibleStream]) -> bool {
        let was_playing = self.local_playing;
        let was_yielded = self.yielded;
        let was_mpris = self.any_mpris_playing();
        let mut fresh = false;
        let mut next = BTreeMap::new();
        for stream in seen {
            self.stream_observed = true;
            if let Some(&prev_active) = self.audible_streams.get(&stream.target) {
                next.insert(stream.target, prev_active);
            } else if stream.initial {
                next.insert(stream.target, !self.yielded);
            } else {
                fresh = true;
                next.insert(stream.target, true);
            }
        }
        if fresh {
            self.forget_ear_pause();
            self.yielded = false;
        }
        self.audible_streams = next;
        self.recompute_local();
        fresh && !was_mpris && (!was_playing || was_yielded)
    }

    /// Drop tracked PipeWire stream audibility. `forget_observed` clears the
    /// pause-observation latch too (used on audio-server loss).
    pub fn clear_audible_streams(&mut self, forget_observed: bool) {
        self.audible_streams.clear();
        if forget_observed {
            self.stream_observed = false;
        }
        self.recompute_local();
    }

    fn recompute_local(&mut self) {
        if self.ears.paused_by_us {
            return;
        }
        let mpris = self.known_players.values().any(|playing| *playing);
        let streams = self.audible_streams.values().any(|active| *active);
        self.local_playing = self.socket_playing || mpris || streams;
    }

    pub fn observer_fresh(&self, application: &str, now: UnixMs) -> bool {
        self.observers
            .get(application)
            .is_some_and(|seen| now.0.saturating_sub(seen.0) <= OBSERVER_TTL_MS)
    }

    pub fn begin_duck(&mut self, current: f64) {
        if !self.duck.active {
            self.duck.saved = Some(current);
            self.duck.active = true;
        }
    }

    pub fn end_duck(&mut self) -> Option<f64> {
        self.duck.active = false;
        self.duck.saved.take()
    }

    /// A notification caused by our own duck must not replace the saved level.
    pub fn user_volume(&mut self, level: f64) {
        if !self.duck.active {
            self.duck.saved = Some(level);
        }
    }

    pub fn suspend_conversation(&mut self, currently_on: bool) {
        if self.conversation_suspended.is_none() {
            self.conversation_suspended = Some(currently_on);
        }
    }

    pub fn resume_conversation(&mut self) -> Option<bool> {
        self.conversation_suspended.take()
    }

    /// Closely spaced ear reports wait out the debounce before pausing or resuming.
    /// Resume only happens for playback this daemon paused.
    pub fn ears(
        &mut self,
        left: Option<bool>,
        right: Option<bool>,
        behavior: EarBehavior,
        headset: bool,
        now: MonoMs,
    ) -> EarAction {
        let Some(removal) = removal(left, right) else {
            self.ears.pending = None;
            return EarAction::Hold;
        };
        if self.ears.settled.is_none() {
            self.ears.settled = Some(removal);
            return EarAction::Hold;
        }
        if Some(removal) == self.ears.settled {
            self.ears.pending = None;
            return EarAction::Hold;
        }
        if !self.ears.pending.is_some_and(|(pending, _)| pending == removal) {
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
        let Some((removal, deadline)) = self.ears.pending else {
            return EarAction::Hold;
        };
        if now < deadline {
            return EarAction::Hold;
        }
        self.ears.pending = None;
        self.settle(removal, behavior)
    }

    /// A removal pauses when fewer buds are worn than before, so a bud left
    /// in the case is not a removal. Only a partial removal (one bud out, one
    /// cup up) pauses: taking the pods fully off moves playback to the
    /// speakers instead (`Daemon::follow_removal`). Only MPRIS players playing through the
    /// pods are paused: the daemon cannot pause anything else, and playback on
    /// the speakers is not the pods' to pause. `local_playing` follows only a
    /// pause that is sent.
    fn settle(&mut self, removal: Removal, behavior: EarBehavior) -> EarAction {
        let worn = |removal: Removal| match removal {
            Removal::None => 2,
            Removal::One => 1,
            Removal::Both => 0,
        };
        let before = self.ears.settled.map_or(2, worn);
        self.ears.settled = Some(removal);
        let now_worn = worn(removal);
        let should_pause =
            now_worn < before && removal == Removal::One && behavior == EarBehavior::PauseOne;
        if should_pause {
            if self.ears.paused_by_us || !self.routed || self.yielded {
                return EarAction::Hold;
            }
            let playing: Vec<String> = self
                .known_players
                .iter()
                .filter(|(_, on)| **on)
                .map(|(service, _)| service.clone())
                .collect();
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

    /// The players the last removal paused. A resume takes them.
    pub fn ear_paused(&self) -> &[String] {
        &self.ears.paused
    }

    pub fn take_ear_paused(&mut self) -> Vec<String> {
        std::mem::take(&mut self.ears.paused)
    }

    /// The pods came fully off after one bud out paused playback: hand back
    /// what that paused, to play on the speakers instead.
    pub fn release_ear_pause(&mut self) -> Vec<String> {
        self.ears.paused_by_us = false;
        std::mem::take(&mut self.ears.paused)
    }

    fn forget_ear_pause(&mut self) {
        self.ears.paused_by_us = false;
        self.ears.paused.clear();
    }
}

impl Default for Audio {
    fn default() -> Self {
        Self::new()
    }
}

fn removal(left: Option<bool>, right: Option<bool>) -> Option<Removal> {
    match (left, right) {
        (Some(true), Some(true)) => Some(Removal::None),
        (Some(false), Some(false)) => Some(Removal::Both),
        (Some(_), Some(_)) => Some(Removal::One),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const BRAVE: &str = "org.mpris.MediaPlayer2.chromium.instance1";

    #[test]
    fn snapshots_do_not_claim_and_stale_events_are_rejected() {
        let mut audio = Audio::new();
        let snapshot = audio.player_event(
            &PlaybackEvent {
                kind: PlayKind::Snapshot,
                application: "browser".into(),
                time: UnixMs(5_000),
                player: "tab".into(),
                token: "s".into(),
                playing: true,
            },
            UnixMs(5_000),
        );
        assert_eq!(snapshot, PlayReply::Accepted { claim: false });
        assert!(audio.local_playing());
        let stale = audio.player_event(
            &PlaybackEvent {
                kind: PlayKind::Play,
                application: "browser".into(),
                time: UnixMs(0),
                player: "tab".into(),
                token: "late".into(),
                playing: true,
            },
            UnixMs(5_000),
        );
        assert_eq!(stale, PlayReply::InvalidOrStale);
        let dup = audio.player_event(
            &PlaybackEvent {
                kind: PlayKind::Play,
                application: "browser".into(),
                time: UnixMs(5_000),
                player: "tab".into(),
                token: "s".into(),
                playing: true,
            },
            UnixMs(5_000),
        );
        assert_eq!(dup, PlayReply::Duplicate);
    }

    #[test]
    fn audible_non_mpris_streams_claim_override_paused_mpris_and_respect_yield_and_startup() {
        let ladybird = StreamTarget { id: 33, generation: 33 };
        let other = StreamTarget { id: 44, generation: 44 };

        // Startup audio observes playback without claiming.
        let mut audio = Audio::new();
        audio.startup_players(&[PlayerSeen { service: BRAVE.into(), playing: false }]);
        assert_eq!(audio.observed_playback(), Some(false));
        assert!(!audio.update_audible_streams(&[AudibleStream { target: ladybird, initial: true }]));
        assert!(audio.local_playing());
        assert_eq!(
            audio.observed_playback(),
            Some(true),
            "paused MPRIS must not hide active non-MPRIS playback"
        );

        // Stopping clears local playback, and a fresh start claims.
        assert!(!audio.update_audible_streams(&[]));
        assert!(!audio.local_playing());
        assert_eq!(audio.observed_playback(), Some(false));
        assert!(audio.update_audible_streams(&[AudibleStream { target: ladybird, initial: false }]));
        assert!(audio.local_playing());

        // Yielding to another device silences the continuing non-MPRIS stream
        // so ongoing speaker playback neither advertises playing nor re-claims.
        audio.yield_playback();
        assert!(!audio.local_playing());
        assert!(
            !audio.update_audible_streams(&[AudibleStream { target: ladybird, initial: false }])
        );
        assert!(!audio.local_playing());

        // A brand-new stream after yield claims normally.
        assert!(audio.update_audible_streams(&[
            AudibleStream { target: ladybird, initial: false },
            AudibleStream { target: other, initial: false },
        ]));
        assert!(audio.local_playing());

        // Stepping aside to speakers (pods taken off) keeps local_playing set for re-insertion.
        audio.step_aside();
        assert!(audio.local_playing());
        audio.clear_yield();
        assert!(audio.local_playing());

        // A stream becoming audible while MPRIS already plays must not double-claim.
        let mut with_mpris = Audio::new();
        with_mpris.startup_players(&[]);
        assert!(with_mpris.update_player(BRAVE, Some(true)));
        assert!(!with_mpris
            .update_audible_streams(&[AudibleStream { target: ladybird, initial: false }]));
        assert!(with_mpris.local_playing());

        // Audio-server loss clears stream state and observation latch.
        let mut no_mpris = Audio::new();
        assert!(
            no_mpris.update_audible_streams(&[AudibleStream { target: ladybird, initial: false }])
        );
        assert_eq!(no_mpris.observed_playback(), Some(true));
        no_mpris.clear_audible_streams(true);
        assert!(!no_mpris.local_playing());
        assert_eq!(no_mpris.observed_playback(), None);
    }
}
