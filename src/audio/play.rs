//! Local desktop audio: profile choice, playback observations,
//! ear-detection pauses, and conversation-awareness volume.
//! Stream mute/volume holds and their restoration belong to audio::route.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::audio::route::StreamTarget;
use crate::types::{EarBehavior, MonoMs, PlayKind, PlaybackEvent, UnixMs};

const TOKEN_LIMIT: usize = 64;
const EAR_DEBOUNCE_MS: u64 = 400;
// Headsets have one aggregate report, without the buds' primary-role churn.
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

/// Highest ranked stereo profile. A source means a headset profile, which is skipped.
/// Called on every activation; the previous choice is not sticky.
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

/// Round half up onto a percentage grid. Stem changes use a step of 5.
pub fn snap_percent(value: i32, step: i32) -> i32 {
    let step = if step <= 0 { 1 } else { step.min(100) };
    let clamped = value.clamp(0, 100);
    let snapped = ((clamped + step / 2) / step) * step;
    snapped.clamp(0, 100)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StreamSnap {
    pub id: u32,
    pub generation: u64,
    pub mute: bool,
    /// Linear gain. Values above 1.0 are preserved.
    pub volume: f64,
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
    /// Unknown until the first reading, which is a baseline and not a change.
    settled: Option<Removal>,
    /// Placement and its settle deadline; repeated reports do not postpone it.
    pending: Option<(Removal, MonoMs)>,
    paused_by_us: bool,
    /// The players a removal paused, which reinsertion plays again.
    paused: Vec<String>,
    /// How many buds were worn before that removal; reinsertion resumes at it.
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
    /// Playback reported by a socket command, kept separate from MPRIS.
    socket_playing: bool,
    /// The startup picture has been seen. Players already playing then do not claim.
    players_primed: bool,
    /// This host gave the seat away. A player that is still reported playing does not take it back.
    yielded: bool,
}

/// One MPRIS player the audio server can see right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlayerSeen {
    pub service: String,
    pub playing: bool,
}

/// One PipeWire playback stream currently producing sustained non-zero audio.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudibleStream {
    pub target: StreamTarget,
    /// Already playing at audio-server startup or re-confirmed after an MPRIS
    /// pause: observe playback without inventing a fresh takeover claim.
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

    /// Drop state tied to the outgoing accessory when switching or unpairing,
    /// while keeping desktop player and audible-stream observations intact.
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

    /// Stop treating current playback as a claim. Returns the MPRIS players that are playing.
    pub fn yield_playback(&mut self) -> Vec<String> {
        // Another device has the pods now; putting a bud back must not resume here.
        self.forget_ear_pause();
        // Non-MPRIS streams cannot be paused remotely, so mark currently audible
        // streams as yielded so continuing speaker audio neither advertises
        // local playback nor steals the seat back.
        for active in self.audible_streams.values_mut() {
            *active = false;
        }
        self.step_aside()
    }

    /// Yield to the speakers while the pods are off or docked. The same pods
    /// come back, so putting them on still resumes what removal paused.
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

    /// A new claim may treat players as playing again. It does not invent a play edge.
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

    #[cfg(test)]
    pub fn set_local_playing_for_test(&mut self, playing: bool) {
        self.local_playing = playing;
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

    fn profile(name: &str, description: &str, priority: i32, sources: u32) -> Profile {
        Profile {
            name: name.into(),
            description: description.into(),
            priority,
            available: true,
            sinks: 1,
            sources,
        }
    }

    #[test]
    fn activation_picks_the_highest_ranked_stereo_profile_every_time() {
        let offers = vec![
            profile("a2dp-sink-aac", "High Fidelity Playback (A2DP Sink, codec AAC)", 50, 0),
            profile("a2dp-sink-sbc_xq", "High Fidelity Playback (A2DP Sink, codec SBC-XQ)", 10, 0),
            profile("headset-head-unit-msbc", "Headset Head Unit (HSP/HFP, codec mSBC)", 100, 1),
        ];
        assert_eq!(best_playback(&offers).unwrap().name, "a2dp-sink-sbc_xq");
        let without_xq =
            vec![profile("a2dp-sink-aac", "", 80, 0), profile("a2dp-sink-sbc", "", 1, 0)];
        assert_eq!(best_playback(&without_xq).unwrap().name, "a2dp-sink-sbc");
        let only_aac = vec![profile("a2dp-sink-aac", "", 1, 0)];
        assert_eq!(best_playback(&only_aac).unwrap().name, "a2dp-sink-aac");

        let mut audio = Audio::new();
        audio.set_offers(offers);
        assert_eq!(audio.activate(), Some("a2dp-sink-sbc_xq"));
        audio.set_offers(without_xq);
        assert_eq!(audio.activate(), Some("a2dp-sink-sbc"));
    }

    #[test]
    fn volume_steps_and_duck_restore_the_pre_duck_level() {
        assert_eq!(snap_percent(7, 5), 5);
        assert_eq!(snap_percent(8, 5), 10);
        assert_eq!(snap_percent(140, 5), 100);
        let mut audio = Audio::new();
        audio.begin_duck(0.8);
        audio.user_volume(0.16);
        assert_eq!(audio.end_duck(), Some(0.8));
    }

    const BRAVE: &str = "org.mpris.MediaPlayer2.brave";

    /// Brave playing through the pods with both buds in.
    fn worn_and_playing() -> Audio {
        let mut audio = Audio::new();
        audio.startup_players(&[]);
        assert!(audio.update_player(BRAVE, Some(true)));
        audio.set_routed(true);
        assert_eq!(
            audio.ears(Some(true), Some(true), EarBehavior::PauseOne, false, MonoMs(0)),
            EarAction::Hold
        );
        audio
    }

    #[test]
    fn head_removal_settles_quickly_without_shortening_rewear_or_bud_debounce() {
        for headset in [false, true] {
            let mut audio = worn_and_playing();
            // A brief sensor flicker is still ignored. One bud out or one cup
            // up pauses; taking them fully off is the speakers' job.
            audio.ears(Some(false), Some(true), EarBehavior::PauseOne, headset, MonoMs(10));
            audio.ears(Some(true), Some(true), EarBehavior::PauseOne, headset, MonoMs(60));
            assert_eq!(audio.ears_tick(EarBehavior::PauseOne, MonoMs(500)), EarAction::Hold);
            audio.ears(Some(false), Some(true), EarBehavior::PauseOne, headset, MonoMs(1_000));
            // Repeated reports cannot postpone the deadline.
            audio.ears(Some(false), Some(true), EarBehavior::PauseOne, headset, MonoMs(1_050));
            let deadline = if headset { 1_100 } else { 1_400 };
            assert_eq!(
                audio.ears_tick(EarBehavior::PauseOne, MonoMs(deadline - 1)),
                EarAction::Hold
            );
            assert_eq!(audio.ears_tick(EarBehavior::PauseOne, MonoMs(deadline)), EarAction::Pause);
            assert_eq!(
                audio.ears_tick(EarBehavior::PauseOne, MonoMs(deadline + 1)),
                EarAction::Hold
            );
            audio.update_player(BRAVE, Some(false));
            audio.ears(Some(true), Some(true), EarBehavior::PauseOne, headset, MonoMs(2_000));
            assert_eq!(audio.ears_tick(EarBehavior::PauseOne, MonoMs(2_100)), EarAction::Hold);
            assert_eq!(audio.ears_tick(EarBehavior::PauseOne, MonoMs(2_400)), EarAction::Resume);
        }
    }

    #[test]
    fn a_fresh_play_overrides_an_ear_pause_but_a_snapshot_does_not() {
        for browser in [false, true] {
            let mut audio = worn_and_playing();
            audio.ears(Some(false), Some(true), EarBehavior::PauseOne, false, MonoMs(100));
            assert_eq!(audio.ears_tick(EarBehavior::PauseOne, MonoMs(500)), EarAction::Pause);
            assert_eq!(audio.ear_paused(), [BRAVE]);
            audio.update_player(BRAVE, Some(false));
            let mut event = PlaybackEvent {
                kind: PlayKind::Snapshot,
                application: "browser".into(),
                time: UnixMs(1_000),
                player: "tab".into(),
                token: "snapshot".into(),
                playing: true,
            };
            assert_eq!(
                audio.player_event(&event, UnixMs(1_000)),
                PlayReply::Accepted { claim: false }
            );
            assert!(!audio.local_playing());
            if browser {
                event.kind = PlayKind::Play;
                event.token = "play".into();
                assert_eq!(
                    audio.player_event(&event, UnixMs(1_000)),
                    PlayReply::Accepted { claim: true }
                );
            } else {
                assert!(audio.update_player(BRAVE, Some(true)), "a new MPRIS play must claim");
            }
            assert!(audio.local_playing(), "the old ear pause must not suppress explicit play");
            assert_eq!(
                audio.ears(Some(false), Some(true), EarBehavior::PauseOne, false, MonoMs(600)),
                EarAction::Hold
            );
            assert!(audio.local_playing(), "unchanged placement must not pause it again");
            // The user's play replaced our pause, so reinsertion resumes nothing.
            audio.ears(Some(true), Some(true), EarBehavior::PauseOne, false, MonoMs(700));
            assert_eq!(audio.ears_tick(EarBehavior::PauseOne, MonoMs(1_100)), EarAction::Hold);
        }
    }

    #[test]
    fn a_flicker_does_not_pause_and_only_our_pause_resumes() {
        let mut audio = worn_and_playing();
        assert_eq!(
            audio.ears(Some(false), Some(true), EarBehavior::PauseOne, false, MonoMs(100)),
            EarAction::Hold
        );
        assert_eq!(
            audio.ears(Some(true), Some(true), EarBehavior::PauseOne, false, MonoMs(150)),
            EarAction::Hold
        );
        assert_eq!(audio.ears_tick(EarBehavior::PauseOne, MonoMs(1_000)), EarAction::Hold);
        assert!(audio.local_playing());
        assert_eq!(
            audio.ears(Some(false), Some(true), EarBehavior::PauseOne, false, MonoMs(1_000)),
            EarAction::Hold
        );
        assert_eq!(audio.ears_tick(EarBehavior::PauseOne, MonoMs(1_400)), EarAction::Pause);
        assert!(!audio.local_playing());
        // Our own pause reported back, then the second bud out: no second pause.
        audio.update_player(BRAVE, Some(false));
        audio.ears(Some(false), Some(false), EarBehavior::PauseOne, false, MonoMs(1_500));
        assert_eq!(audio.ears_tick(EarBehavior::PauseOne, MonoMs(1_900)), EarAction::Hold);
        // One bud back is not yet the two that were worn.
        audio.ears(Some(true), Some(false), EarBehavior::PauseOne, false, MonoMs(2_000));
        assert_eq!(audio.ears_tick(EarBehavior::PauseOne, MonoMs(2_400)), EarAction::Hold);
        audio.ears(Some(true), Some(true), EarBehavior::PauseOne, false, MonoMs(2_500));
        assert_eq!(audio.ears_tick(EarBehavior::PauseOne, MonoMs(2_900)), EarAction::Resume);
        assert_eq!(audio.take_ear_paused(), vec![BRAVE.to_string()]);
    }

    #[test]
    fn only_a_removal_through_the_pods_pauses_a_player_the_daemon_can_pause() {
        let removal = |audio: &mut Audio| {
            audio.ears(Some(false), Some(true), EarBehavior::PauseOne, false, MonoMs(100));
            audio.ears_tick(EarBehavior::PauseOne, MonoMs(500))
        };
        // A bud left in the case from the start is not a removal.
        let mut audio = Audio::new();
        audio.startup_players(&[]);
        audio.update_player(BRAVE, Some(true));
        audio.set_routed(true);
        assert_eq!(
            audio.ears(Some(false), Some(true), EarBehavior::PauseOne, false, MonoMs(0)),
            EarAction::Hold
        );
        assert_eq!(audio.ears_tick(EarBehavior::PauseOne, MonoMs(1_000)), EarAction::Hold);
        assert!(audio.local_playing());
        // Playback on the speakers is not the pods' to pause.
        let mut speakers = worn_and_playing();
        speakers.set_routed(false);
        assert_eq!(removal(&mut speakers), EarAction::Hold);
        assert!(speakers.local_playing());
        // A browser tab without MPRIS cannot be paused, so it is not marked paused.
        let mut tab = Audio::new();
        tab.startup_players(&[]);
        tab.set_routed(true);
        tab.ears(Some(true), Some(true), EarBehavior::PauseOne, false, MonoMs(0));
        let play = PlaybackEvent {
            kind: PlayKind::Play,
            application: "browser".into(),
            time: UnixMs(1_000),
            player: "tab".into(),
            token: "t1".into(),
            playing: true,
        };
        tab.player_event(&play, UnixMs(1_000));
        assert_eq!(removal(&mut tab), EarAction::Hold);
        assert!(tab.local_playing());
        // Taking both off never pauses: playback moves to the speakers instead.
        for behavior in [EarBehavior::PauseOne, EarBehavior::PauseBoth] {
            let mut both = worn_and_playing();
            both.ears(Some(false), Some(false), behavior, false, MonoMs(100));
            assert_eq!(both.ears_tick(behavior, MonoMs(1_000)), EarAction::Hold);
            assert!(both.ear_paused().is_empty());
        }
        // Another device taking the pods ends a pause; reinsertion resumes nothing.
        let mut one = worn_and_playing();
        one.ears(Some(false), Some(true), EarBehavior::PauseOne, false, MonoMs(100));
        assert_eq!(one.ears_tick(EarBehavior::PauseOne, MonoMs(500)), EarAction::Pause);
        one.yield_playback();
        one.ears(Some(true), Some(true), EarBehavior::PauseOne, false, MonoMs(1_100));
        assert_eq!(one.ears_tick(EarBehavior::PauseOne, MonoMs(1_500)), EarAction::Hold);
    }

    #[test]
    fn taking_the_second_bud_out_hands_back_what_the_first_paused() {
        let mut audio = worn_and_playing();
        audio.ears(Some(false), Some(true), EarBehavior::PauseOne, false, MonoMs(100));
        assert_eq!(audio.ears_tick(EarBehavior::PauseOne, MonoMs(500)), EarAction::Pause);
        audio.update_player(BRAVE, Some(false));
        audio.ears(Some(false), Some(false), EarBehavior::PauseOne, false, MonoMs(1_000));
        assert_eq!(audio.ears_tick(EarBehavior::PauseOne, MonoMs(1_400)), EarAction::Hold);
        assert_eq!(audio.release_ear_pause(), vec![BRAVE.to_string()]);
        // Handed back, so putting the buds in later resumes nothing twice.
        audio.ears(Some(true), Some(true), EarBehavior::PauseOne, false, MonoMs(3_000));
        assert_eq!(audio.ears_tick(EarBehavior::PauseOne, MonoMs(3_400)), EarAction::Hold);
    }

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
    fn the_first_sight_of_a_player_does_not_claim_and_one_pause_keeps_another_playing() {
        let mut audio = Audio::new();
        audio.startup_players(&[PlayerSeen {
            service: "org.mpris.MediaPlayer2.spotify".into(),
            playing: true,
        }]);
        assert!(audio.local_playing());
        assert!(!audio.update_player("org.mpris.MediaPlayer2.spotify", Some(false)));
        assert!(!audio.local_playing());
        assert!(audio.update_player("org.mpris.MediaPlayer2.spotify", Some(true)));

        let mut later = Audio::new();
        later.startup_players(&[]);
        assert!(later.update_player("org.mpris.MediaPlayer2.firefox", Some(true)));
        assert!(later.update_player("org.mpris.MediaPlayer2.rhythmbox", Some(true)));
        assert!(!later.update_player("org.mpris.MediaPlayer2.firefox", Some(false)));
        assert!(later.local_playing());
    }

    #[test]
    fn a_yield_holds_playback_until_a_new_play() {
        let mut audio = Audio::new();
        audio.startup_players(&[PlayerSeen {
            service: "org.mpris.MediaPlayer2.spotify".into(),
            playing: true,
        }]);
        let paused = audio.yield_playback();
        assert_eq!(paused, vec!["org.mpris.MediaPlayer2.spotify".to_string()]);
        assert!(audio.local_playing(), "the pause has not landed yet");
        assert!(!audio.update_player("org.mpris.MediaPlayer2.spotify", Some(true)));
        assert!(audio.local_playing());
        assert!(!audio.update_player("org.mpris.MediaPlayer2.spotify", Some(false)));
        assert!(!audio.local_playing());
        assert!(audio.update_player("org.mpris.MediaPlayer2.spotify", Some(true)));
        assert!(audio.local_playing());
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
