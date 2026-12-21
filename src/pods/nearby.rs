use super::{
    air,
    reports::{Accessory, REPORT_TTL_MS},
};
use crate::types::{Address, LidState, Model, MonoMs};
use serde_json::{json, Value};
const MAX_CANDIDATES: usize = 32;
const SESSION_MS: u64 = 120_000;
const PAIRING_MS: u64 = 3_000;
pub(crate) struct Candidate {
    address: Address,
    report: Accessory,
    seen: MonoMs,
    rssi: Option<i16>,
    signal: Option<(f64, MonoMs)>,
}
impl Candidate {
    fn open_and_docked(&self, now: MonoMs) -> bool {
        self.report.lid.fresh_at(now, REPORT_TTL_MS) == Some(&LidState::Open)
            && self.report.docked_with(|p| p.fresh_at(now, REPORT_TTL_MS))
    }
    pub(crate) fn pairing(&self, now: MonoMs) -> bool {
        self.report.pairing(now)
    }
}
#[derive(Default)]
pub struct Nearby {
    pub(crate) candidates: Vec<Candidate>,
    selected: Option<Address>,
    focused_at: Option<MonoMs>,
}
impl Nearby {
    pub fn hear(&mut self, addr: Address, payload: &[u8], now: MonoMs) -> bool {
        let (pairing, frame) = (air::pairing_model(payload), air::parse(payload));
        let Some(model) =
            pairing.or_else(|| frame.as_ref().map(|f| f.model)).filter(|m| *m != Model::Unknown)
        else {
            return false;
        };
        self.candidates.retain(|c| {
            Some(c.address) == self.selected || now.saturating_since(c.seen) < SESSION_MS
        });
        let i = match self.candidates.iter().position(|c| c.address == addr) {
            Some(i) => i,
            None => {
                if self.candidates.len() >= MAX_CANDIDATES {
                    let old = self
                        .candidates
                        .iter()
                        .enumerate()
                        .filter(|(_, c)| Some(c.address) != self.selected)
                        .max_by_key(|(_, c)| now.saturating_since(c.seen))
                        .unwrap()
                        .0;
                    self.candidates.remove(old);
                }
                self.candidates.push(Candidate {
                    address: addr,
                    report: Accessory::default(),
                    seen: now,
                    rssi: None,
                    signal: None,
                });
                self.candidates.len() - 1
            }
        };
        let cand = &mut self.candidates[i];
        cand.seen = now;
        cand.report.note_model(model);
        if pairing.is_some() {
            cand.report.note_advertisement(now, air::BleLinkState::from_raw(255));
            cand.report.pairing_at = Some(now);
        } else if let Some(frame) = frame {
            cand.report.apply_ble_frame(&frame, true, now);
        }
        let focus_live = self.focused_at.is_some_and(|at| now.saturating_since(at) < PAIRING_MS);
        if pairing.is_some() && (!focus_live || self.selected == Some(addr)) {
            (self.selected, self.focused_at) = (Some(addr), Some(now));
        } else if self.selected.is_none() {
            self.selected = Some(addr);
        }
        self.prefer_signal(now);
        true
    }
    pub fn metadata(&mut self, addr: Address, name: &str, rssi: Option<i16>, now: MonoMs) {
        if let Some(c) = self.candidates.iter_mut().find(|c| c.address == addr) {
            if !name.trim().is_empty() {
                c.report.name = name.chars().take(128).collect();
            }
            if let Some(r) = rssi.filter(|r| (-127..=20).contains(r)) {
                c.rssi = Some(r);
                let s = match c.signal {
                    Some((p, at)) if now.saturating_since(at) < SESSION_MS => {
                        p * 0.75 + f64::from(r) * 0.25
                    }
                    _ => f64::from(r),
                };
                c.signal = Some((s, now));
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
        ret!(self.focused_at.is_some_and(|at| now.saturating_since(at) < PAIRING_MS));
        let sig = |c: &Candidate| {
            c.signal
                .filter(|(_, at)| {
                    now.saturating_since(*at) < SESSION_MS
                        && now.saturating_since(c.seen) < SESSION_MS
                })
                .map_or(f64::NEG_INFINITY, |(s, _)| s)
        };
        let have_open = self.candidates.iter().any(|c| c.open_and_docked(now));
        let elig = |c: &&Candidate| {
            (c.report.ear_reported() || c.report.model.is_headset())
                && (!have_open || c.open_and_docked(now))
        };
        let best = self
            .candidates
            .iter()
            .filter(elig)
            .map(|c| (c.address, sig(c)))
            .max_by(|a, b| a.1.total_cmp(&b.1));
        let cur =
            self.candidates.iter().filter(elig).find(|c| Some(c.address) == self.selected).map(sig);
        if let Some((addr, s)) = best {
            if cur.is_none_or(|c| s > c && s >= c + 8.0) {
                self.selected = Some(addr);
            }
        }
    }
    pub fn report_for_pairing(&self, addr: Address, now: MonoMs) -> Option<Accessory> {
        ret!(self.candidates.is_empty(), None);
        let mut r = self
            .candidates
            .iter()
            .find(|c| c.address == addr)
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
    pub fn status(&self, now: MonoMs) -> Value {
        json!(self.candidates.iter()
            .filter(|c| Some(c.address) == self.selected || now.saturating_since(c.seen) < SESSION_MS)
            .map(|c| {
                let r = &c.report;
                json!({
                    "address": c.address.display(), "name": r.name,
                    "model_name": r.model.display_name(), "model_int": r.model.wire(),
                    "selected": self.selected == Some(c.address), "rssi_dbm": c.rssi,
                    "smoothed_rssi_dbm": c.signal.map(|(s, _)| s),
                    "last_seen_age_ms": now.saturating_since(c.seen), "pairing_mode": c.pairing(now),
                    "last_known_lid_state": r.lid.known().copied().map(LidState::wire),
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
    use crate::fleet::testutil::addr;
    fn frame(model: u8, mode: u8, lid: u8) -> Vec<u8> {
        [&[7, 0x19, mode, model, 0x20, 0x55, 0x87, 0xb1, lid, 0, 4][..], &[0; 16]].concat()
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
