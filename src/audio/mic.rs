use crate::types::{Model, MonoMs};

pub const MAX_QUEUE_SAMPLES: u32 = 65_536;
pub const PRIME_MS: u32 = 200;
pub const RESTART_BUDGET: u8 = 2;
pub const STALL_MS: u64 = 2_000;
pub const SOURCE_NAME: &str = "fleetpods.hires-microphone";
pub const MIC_GAIN: f32 = 2.5;

const AUDIO_PREFIX: [u8; 8] = [0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x01, 0x00];
const AUDIO_HEADER: usize = 22;
const FRAME_HEADER: usize = 5;

pub fn amplify(samples: &mut [f32]) {
    for s in samples {
        *s = (*s * MIC_GAIN).clamp(-1.0, 1.0);
    }
}

pub fn start_command() -> Vec<u8> {
    vec![
        0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x00, 0x00, 0x09, 0x00, 0x00, 0x01, 0x82, 0x00, 0x00,
        0x00, 0x04, 0x96, 0x00,
    ]
}

pub fn stop_command() -> Vec<u8> {
    vec![0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x00, 0x00, 0x02, 0x00, 0x03, 0x01]
}

pub fn audio_units(packet: &[u8]) -> Option<Result<Vec<&[u8]>, ()>> {
    if !packet.starts_with(&AUDIO_PREFIX) {
        return None;
    }
    if packet.len() <= AUDIO_HEADER {
        return Some(Err(()));
    }
    let (mut offset, mut units) = (AUDIO_HEADER, Vec::new());
    while offset < packet.len() {
        if packet.len() - offset < FRAME_HEADER {
            return Some(Err(()));
        }
        let len = packet[offset + 4] as usize;
        offset += FRAME_HEADER;
        if len == 0 || len > packet.len() - offset {
            return Some(Err(()));
        }
        units.push(&packet[offset..offset + len]);
        offset += len;
    }
    Some(Ok(units))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub model: Model,
    pub audio_specific_config: [u8; 4],
    pub coding_hz: u32,
    pub delivery_hz: u32,
    pub samples_per_frame: u32,
}

impl Format {
    pub fn prime_samples(self) -> u32 {
        self.delivery_hz / 1000 * PRIME_MS
    }
}

pub fn format_for_sku(sku: &str) -> Option<Format> {
    let model = match sku {
        "A3063" | "A3064" | "A3065" => Model::AirPodsPro3,
        "A2698" => Model::AirPodsPro2Lightning,
        "A3454" => Model::AirPodsMax2,
        _ => return None,
    };
    Some(Format {
        model,
        audio_specific_config: [0xf8, 0xe6, 0x30, 0x00],
        coding_hz: 48_000,
        delivery_hz: 64_000,
        samples_per_frame: 480,
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Down,
    Idle,
    Capturing,
    NeedsReopen,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Motion {
    None,
    Start,
    Stop,
}

#[derive(Default)]
pub struct Microphone {
    phase: Phase,
    restarts: u8,
    started_at: Option<MonoMs>,
    last_packet: Option<MonoMs>,
    frames: u32,
    malformed: u32,
    max_gap_ms: u64,
}

impl Microphone {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn frames(&self) -> u32 {
        self.frames
    }
    pub fn malformed(&self) -> u32 {
        self.malformed
    }
    pub fn max_gap_ms(&self) -> u64 {
        self.max_gap_ms
    }
    pub fn phase(&self) -> Phase {
        self.phase
    }
    pub fn capturing(&self) -> bool {
        self.phase == Phase::Capturing
    }

    pub fn phase_wire(&self) -> &'static str {
        match self.phase {
            Phase::Down => "down",
            Phase::Idle => "idle",
            Phase::Capturing => "capturing",
            Phase::NeedsReopen => "needs_reopen",
        }
    }

    pub fn set_control_ready(&mut self, ready: bool) {
        if ready {
            if self.phase == Phase::Down {
                self.phase = Phase::Idle;
                self.restarts = 0;
            }
        } else {
            self.phase = Phase::Down;
            self.restarts = 0;
            self.started_at = None;
            self.last_packet = None;
        }
    }

    pub fn note_live(&mut self, live: bool) -> Motion {
        if self.phase == Phase::Down {
            return Motion::None;
        }
        if !live {
            let stop = self.phase == Phase::Capturing;
            self.phase = Phase::Idle;
            self.restarts = 0;
            self.started_at = None;
            self.last_packet = None;
            return if stop { Motion::Stop } else { Motion::None };
        }
        if self.phase != Phase::Idle {
            return Motion::None;
        }
        self.phase = Phase::Capturing;
        Motion::Start
    }

    pub fn stalled(&mut self) -> Phase {
        if self.phase == Phase::Capturing {
            if self.restarts < RESTART_BUDGET {
                self.restarts += 1;
            } else {
                self.phase = Phase::NeedsReopen;
            }
        }
        self.phase
    }

    pub fn arm(&mut self, now: MonoMs) {
        self.started_at = Some(now);
        self.last_packet = None;
    }

    pub fn quiet_for(&self, now: MonoMs) -> Option<u64> {
        Some(now.saturating_since(self.last_packet.or(self.started_at)?))
    }

    pub fn note_frames(&mut self, frames: u32, now: MonoMs) {
        if let Some(prev) = self.last_packet {
            self.max_gap_ms = self.max_gap_ms.max(now.saturating_since(prev));
        }
        self.last_packet = Some(now);
        self.frames = self.frames.saturating_add(frames);
    }

    pub fn note_malformed(&mut self) {
        self.malformed = self.malformed.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_formats_are_explicit_and_stalls_are_bounded() {
        for (sku, model) in [
            ("A3064", Model::AirPodsPro3),
            ("A2698", Model::AirPodsPro2Lightning),
            ("A3454", Model::AirPodsMax2),
        ] {
            let f = format_for_sku(sku).unwrap();
            assert_eq!(
                (f.model, f.coding_hz, f.delivery_hz, f.samples_per_frame, f.prime_samples()),
                (model, 48_000, 64_000, 480, 12_800)
            );
            assert_eq!(f.audio_specific_config, [0xf8, 0xe6, 0x30, 0x00]);
        }
        for unsupported in ["A2084", "A2096", "A3184", ""] {
            assert!(format_for_sku(unsupported).is_none());
        }
        let mut mic = Microphone::new();
        assert_eq!(mic.note_live(true), Motion::None);
        mic.set_control_ready(true);
        assert_eq!(mic.note_live(true), Motion::Start);
        assert_eq!(mic.note_live(true), Motion::None);
        assert_eq!(mic.note_live(false), Motion::Stop);
        assert_eq!(mic.note_live(true), Motion::Start);
        assert_eq!(mic.stalled(), Phase::Capturing);
        assert_eq!(mic.stalled(), Phase::Capturing);
        assert_eq!(mic.stalled(), Phase::NeedsReopen);
        assert_eq!(mic.note_live(true), Motion::None);
        assert_eq!(mic.note_live(false), Motion::None);
        assert_eq!(mic.phase(), Phase::Idle);
        assert_eq!(mic.note_live(true), Motion::Start);
        mic.set_control_ready(false);
        assert_eq!(mic.phase(), Phase::Down);
        assert_eq!(mic.note_live(true), Motion::None);
    }

    #[test]
    fn an_audio_packet_yields_frames_and_a_short_one_does_not() {
        let mut pkt = vec![0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x01, 0x00];
        pkt.extend(std::iter::repeat_n(0, 14));
        pkt.extend_from_slice(&[
            0x01, 0x00, 0x00, 0x00, 2, 0xaa, 0xbb, 0x02, 0x00, 0x00, 0x00, 1, 0xcc,
        ]);
        assert_eq!(audio_units(&pkt).unwrap().unwrap().len(), 2);
        assert_eq!(audio_units(&pkt[..pkt.len() - 1]), Some(Err(())));
        assert_eq!(audio_units(&start_command()), None);
        assert_eq!(audio_units(&[0x04, 0x00]), None);
    }

    #[test]
    fn decoded_samples_are_amplified_and_peaks_stay_in_range() {
        let mut samples = [0.2, -0.2, 0.5, -0.8];
        amplify(&mut samples);
        assert!((samples[0] - 0.5).abs() < 1e-5 && (samples[1] + 0.5).abs() < 1e-5);
        assert_eq!((samples[2], samples[3]), (1.0, -1.0));
    }
}
