use super::{air, reports::Accessory};
use crate::types::{Address, Battery, LidState, Model, MonoMs};
use serde_json::{json, Value};

const MAX_CANDIDATES: usize = 32;
const SESSION_MS: u64 = 120_000;
const PAIRING_MS: u64 = 3_000;

struct Candidate {
    address: Address,
    report: Accessory,
    seen: MonoMs,
    rssi: Option<i16>,
    signal: Option<(f64, MonoMs)>,
}

impl Candidate {
    fn open_and_docked(&self, now: MonoMs) -> bool {
        let mut r = self.report.clone();
        r.expire(now, false);
        r.lid.latest.as_fresh() == Some(&LidState::Open) && r.both_docked()
    }
    fn pairing(&self, now: MonoMs) -> bool {
        self.report.pairing_at.is_some_and(|at| now.saturating_since(at) < PAIRING_MS)
    }
}

#[derive(Default)]
pub struct Nearby {
    candidates: Vec<Candidate>,
    selected: Option<Address>,
    focused_at: Option<MonoMs>,
}

impl Nearby {
    pub fn hear(&mut self, address: Address, payload: &[u8], now: MonoMs) -> bool {
        let (pairing, frame) = (air::pairing_model(payload), air::parse(payload));
        let Some(model) =
            pairing.or_else(|| frame.as_ref().map(|f| f.model)).filter(|m| *m != Model::Unknown)
        else {
            return false;
        };
        self.candidates.retain(|c| {
            Some(c.address) == self.selected || now.saturating_since(c.seen) < SESSION_MS
        });
        if !self.candidates.iter().any(|c| c.address == address) {
            if self.candidates.len() >= MAX_CANDIDATES {
                let oldest = self
                    .candidates
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| Some(c.address) != self.selected)
                    .max_by_key(|(_, c)| now.saturating_since(c.seen))
                    .map(|(i, _)| i)
                    .unwrap();
                self.candidates.remove(oldest);
            }
            self.candidates.push(Candidate {
                address,
                report: Accessory::default(),
                seen: now,
                rssi: None,
                signal: None,
            });
        }
        let cand = self.candidates.iter_mut().find(|c| c.address == address).unwrap();
        cand.seen = now;
        cand.report.note_model(model);
        if pairing.is_some() {
            cand.report.note_advertisement(now, 255);
            cand.report.pairing_at = Some(now);
        } else if let Some(frame) = frame {
            cand.report.note_advertisement(now, frame.connection);
            if let Some(worn) = frame.head_worn {
                cand.report.note_head_worn(worn, now);
            }
            if !model.is_headset() {
                for right in [false, true] {
                    let ear = !frame.both_in_case
                        && if right { frame.right_in_ear } else { frame.left_in_ear };
                    let docked = if frame.both_in_case { Some(true) } else { ear.then_some(false) };
                    cand.report.note_placement(right, Some(ear), docked, now);
                }
                if let Some(b) = frame.case_level.and_then(|l| Battery::new(l, frame.case_charging))
                {
                    cand.report.case_battery = crate::types::Evidence::fresh(b, now);
                }
            }
            if let Some(lid) = frame.lid {
                cand.report.lid.observe(lid, now);
                if lid == LidState::Closed {
                    cand.report.pairing_at = None;
                }
            }
        }
        let focus_live = self.focused_at.is_some_and(|at| now.saturating_since(at) < PAIRING_MS);
        if pairing.is_some() && (!focus_live || self.selected == Some(address)) {
            self.selected = Some(address);
            self.focused_at = Some(now);
        } else if self.selected.is_none() {
            self.selected = Some(address);
        }
        self.prefer_signal(now);
        true
    }

    pub fn metadata(&mut self, address: Address, name: &str, rssi: Option<i16>, now: MonoMs) {
        if let Some(cand) = self.candidates.iter_mut().find(|c| c.address == address) {
            if !name.trim().is_empty() {
                cand.report.name = name.chars().take(128).collect();
            }
            if let Some(rssi) = rssi.filter(|r| (-127..=20).contains(r)) {
                cand.rssi = Some(rssi);
                let smoothed = match cand.signal {
                    Some((prev, at)) if now.saturating_since(at) < SESSION_MS => {
                        prev * 0.75 + f64::from(rssi) * 0.25
                    }
                    _ => f64::from(rssi),
                };
                cand.signal = Some((smoothed, now));
            }
        }
        self.prefer_signal(now);
    }

    pub fn refresh(&mut self, now: MonoMs) -> bool {
        let prev = self.selected;
        self.prefer_signal(now);
        prev != self.selected
    }

    fn prefer_signal(&mut self, now: MonoMs) {
        if self.focused_at.is_some_and(|at| now.saturating_since(at) < PAIRING_MS) {
            return;
        }
        let signal = |c: &Candidate| {
            c.signal
                .filter(|(_, at)| {
                    now.saturating_since(*at) < SESSION_MS
                        && now.saturating_since(c.seen) < SESSION_MS
                })
                .map_or(f64::NEG_INFINITY, |(s, _)| s)
        };
        let have_open = self.candidates.iter().any(|c| c.open_and_docked(now));
        let eligible = |c: &&Candidate| {
            (c.report.ear_reported || c.report.model.is_headset())
                && (!have_open || c.open_and_docked(now))
        };
        let best = self
            .candidates
            .iter()
            .filter(eligible)
            .map(|c| (c.address, signal(c)))
            .max_by(|a, b| a.1.total_cmp(&b.1));
        let cur = self
            .candidates
            .iter()
            .filter(eligible)
            .find(|c| Some(c.address) == self.selected)
            .map(signal);
        if let Some((addr, strength)) = best {
            if cur.is_none_or(|c| strength > c && strength >= c + 8.0) {
                self.selected = Some(addr);
            }
        }
    }

    pub fn report_for_pairing(&self, address: Address, now: MonoMs) -> Option<Accessory> {
        if self.candidates.is_empty() {
            return None;
        }
        let mut r = self
            .candidates
            .iter()
            .find(|c| c.address == address)
            .map(|c| c.report.clone())
            .unwrap_or_default();
        r.pairing_at = None;
        r.expire(now, false);
        Some(r)
    }

    pub fn selected_report(&self, now: MonoMs) -> Option<Accessory> {
        let mut r =
            self.candidates.iter().find(|c| Some(c.address) == self.selected)?.report.clone();
        r.expire(now, false);
        Some(r)
    }

    pub fn pairing_count(&self, now: MonoMs) -> usize {
        self.candidates.iter().filter(|c| c.pairing(now)).count()
    }

    pub fn status(&self, now: MonoMs) -> Value {
        json!(self
            .candidates
            .iter()
            .filter(|c| Some(c.address) == self.selected || now.saturating_since(c.seen) < SESSION_MS)
            .map(|c| {
                let r = &c.report;
                json!({
                    "address": c.address.display(), "name": r.name,
                    "model_name": r.model.display_name(), "model_int": r.model.wire(),
                    "selected": self.selected == Some(c.address), "rssi_dbm": c.rssi,
                    "smoothed_rssi_dbm": c.signal.map(|(s, _)| s),
                    "last_seen_age_ms": now.saturating_since(c.seen), "pairing_mode": c.pairing(now),
                    "last_known_lid_state": r.lid.last_known.map(LidState::wire),
                    "left_in_case": r.left_placement.known().and_then(|p| p.in_case),
                    "right_in_case": r.right_placement.known().and_then(|p| p.in_case),
                })
            })
            .collect::<Vec<_>>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn addr(n: u8) -> Address {
        Address::new([2, 0, 0, 0, 0, n]).unwrap()
    }
    fn frame(model: u8, mode: u8, lid: u8) -> Vec<u8> {
        let mut b = vec![7, 0x19, mode, model, 0x20, 0x55, 0x87, 0xb1, lid, 0, 4];
        b.extend_from_slice(&[0; 16]);
        b
    }

    #[test]
    fn candidates_are_bounded_and_metadata_cannot_create_or_refresh_presence() {
        let mut nearby = Nearby::default();
        nearby.metadata(addr(1), "Not an AirPods advertisement", Some(-10), MonoMs(0));
        assert!(nearby.candidates.is_empty());
        for n in 1..64 {
            nearby.hear(addr(n), &frame(0x27, 1, 0x31), MonoMs(n as u64));
        }
        assert_eq!(nearby.candidates.len(), MAX_CANDIDATES);
        nearby.metadata(addr(1), "name update", Some(-40), MonoMs(120_002));
        nearby.hear(addr(100), &frame(0x27, 1, 0x39), MonoMs(120_064));
        assert!(nearby.candidates.len() <= 2);
        nearby.metadata(addr(100), "Fresh", Some(-80), MonoMs(120_064));
        assert_eq!(nearby.selected, Some(addr(100)));
    }
}
