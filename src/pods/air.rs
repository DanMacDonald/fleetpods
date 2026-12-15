use crate::types::{Address, LidState, Model};
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
pub fn pairing_model(p: &[u8]) -> Option<Model> {
    ret!(p.len() != 27 || p[0] != 0x07 || p[1] != 25 || p[2] != 7, None);
    let m = Model::from_product(u16::from_be_bytes([p[3], p[4]]));
    (m != Model::Unknown).then_some(m)
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BleLinkState(u8);
impl BleLinkState {
    pub const fn from_raw(raw: u8) -> Self {
        Self(raw)
    }
    pub const fn raw(self) -> u8 {
        self.0
    }
    pub const fn indicates_connection(self) -> bool {
        matches!(self.0, 4 | 5 | 6 | 7 | 9 | 13)
    }
    pub const fn streaming(self) -> bool {
        matches!(self.0, 5 | 7 | 9 | 13)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    pub model: Model,
    pub head_worn: Option<bool>,
    pub primary_left: bool,
    pub this_in_case: bool,
    pub both_in_case: bool,
    pub left_in_ear: bool,
    pub right_in_ear: bool,
    pub case_level: Option<u8>,
    pub case_charging: bool,
    pub lid: Option<LidState>,
    pub connection: BleLinkState,
    pub encrypted: [u8; 16],
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision {
    pub adopt_model: bool,
    pub case_battery: bool,
    pub encrypted: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    pub level: u8,
    pub charging: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Levels {
    pub left: Option<Cell>,
    pub right: Option<Cell>,
    pub case: Option<Cell>,
    pub headset: Option<Cell>,
}
pub fn parse(p: &[u8]) -> Option<Frame> {
    ret!(p.len() < 27 || p[0] != 0x07 || p[2] != 0x01, None);
    let model = Model::from_product(u16::from_be_bytes([p[3], p[4]]));
    let (status, nibble) = (p[5], p[7] & 0x0f);
    let (primary_left, this_in_case, both_in_case) =
        (status & 0x20 != 0, status & 0x40 != 0, status & 0x04 != 0);
    let swapped = !primary_left ^ this_in_case;
    Some(Frame {
        model,
        head_worn: (model == Model::AirPodsMax2).then_some(status & 0x0a != 0),
        primary_left,
        this_in_case,
        both_in_case,
        left_in_ear: (status & if swapped { 0x08 } else { 0x02 }) != 0,
        right_in_ear: (status & if swapped { 0x02 } else { 0x08 }) != 0,
        case_level: (nibble != 15).then_some(nibble * 10),
        case_charging: (p[7] >> 4) & 0x04 != 0,
        lid: (!model.is_headset() && (this_in_case || both_in_case))
            .then_some(if p[8] & 0x08 == 0 { LidState::Open } else { LidState::Closed }),
        connection: BleLinkState::from_raw(p[10]),
        encrypted: p[p.len() - 16..].try_into().ok()?,
    })
}
pub fn decide(irk_match: bool, model_ok: bool, headset: bool, irk_known: bool) -> Option<Decision> {
    ret!(!irk_match && (irk_known || !model_ok), None);
    Some(Decision { adopt_model: model_ok, case_battery: !headset, encrypted: irk_match })
}
fn rpa_hash(irk: &[u8; 16], prand: [u8; 3]) -> [u8; 3] {
    let (mut secret, mut block) = (*irk, [0u8; 16]);
    (block[15], block[14], block[13]) = (prand[2], prand[1], prand[0]);
    secret.reverse();
    let mut hashed = aes_block(&secret, &block, true);
    hashed.reverse();
    [hashed[2], hashed[1], hashed[0]]
}
pub fn resolves(irk: &[u8; 16], address: Address) -> bool {
    let b = address.bytes();
    b[0] & 0xc0 == 0x40 && rpa_hash(irk, [b[0], b[1], b[2]]) == b[3..6]
}
pub fn open_block(key: &[u8; 16], block: &[u8; 16]) -> [u8; 16] {
    aes_block(key, block, false)
}
pub fn levels(plain: &[u8; 16], primary_left: bool, in_case: bool, headset: bool) -> Levels {
    ret!(headset, Levels { left: None, right: None, case: None, headset: cell(plain[1]) });
    let (l, r) = if primary_left { (1, 2) } else { (2, 1) };
    Levels {
        left: cell(plain[l]),
        right: cell(plain[r]),
        case: cell(plain[3]).filter(|c| c.level > 0 || in_case),
        headset: None,
    }
}
fn cell(b: u8) -> Option<Cell> {
    let level = b & 0x7f;
    (level <= 100).then_some(Cell { level, charging: b & 0x80 != 0 })
}
fn aes_block(key: &[u8; 16], block: &[u8; 16], encrypt: bool) -> [u8; 16] {
    let cipher = aes::Aes128::new(key.into());
    let mut out = aes::cipher::generic_array::GenericArray::from(*block);
    if encrypt {
        cipher.encrypt_block(&mut out);
    } else {
        cipher.decrypt_block(&mut out);
    }
    out.into()
}
#[cfg(test)]
pub(crate) fn rpa_for_irk(irk: &[u8; 16], prand: [u8; 3]) -> Address {
    let p = [(prand[0] & 0x3f) | 0x40, prand[1], prand[2]];
    let h = rpa_hash(irk, p);
    Address::new([p[0], p[1], p[2], h[0], h[1], h[2]]).unwrap()
}
#[cfg(test)]
mod tests {
    use super::*;
    fn header(byte8: u8) -> Vec<u8> {
        let mut frame = vec![0x07, 0x19, 0x01, 0x27, 0x20, 0x55, 0x87, 0xb1, byte8, 0x00, 0x04];
        frame.extend_from_slice(&[0; 16]);
        frame
    }
    #[test]
    fn max2_wear_uses_either_sensor_without_inventing_case_or_older_max_wear() {
        let mut frame: Vec<u8> =
            "07 19 01 2d 20 23 f9 8f 06 13 04 74 0f 4d 64 71 ed 5b b0 11 06 6e 42 36 72 eb 01"
                .split_whitespace()
                .map(|b| u8::from_str_radix(b, 16).unwrap())
                .collect();
        for (status, worn) in
            [(0x20, false), (0x21, false), (0x23, true), (0x28, true), (0x2b, true)]
        {
            frame[5] = status;
            let p = parse(&frame).unwrap();
            assert_eq!((p.model, p.head_worn, p.lid), (Model::AirPodsMax2, Some(worn), None));
        }
        frame[5] = 0x64;
        assert_eq!(parse(&frame).unwrap().lid, None);
        for product in [0x0a, 0x1f, 0x27, 0xff] {
            frame[3] = product;
            assert_eq!(parse(&frame).unwrap().head_worn, None);
        }
    }
    #[test]
    fn pairing_envelope_is_separate_from_placement_and_recognizes_known_models() {
        let mut frame = header(0x31);
        frame[2] = 7;
        assert_eq!(pairing_model(&frame), Some(Model::AirPodsPro3));
        assert!(parse(&frame).is_none() && pairing_model(&frame[..26]).is_none());
        for (b, want) in
            [(0x2d, Some(Model::AirPodsMax2)), (0x24, Some(Model::AirPodsPro2Usbc)), (0xff, None)]
        {
            frame[3] = b;
            assert_eq!(pairing_model(&frame), want);
        }
        (frame[3], frame[1]) = (0x27, 24);
        assert!(pairing_model(&frame).is_none() && pairing_model(&header(0x31)).is_none());
    }
    #[test]
    fn a_captured_case_header_names_the_lid_and_drops_a_short_frame() {
        let c = parse(&header(0x39)).unwrap();
        assert_eq!(
            (c.model, c.lid, c.case_level, c.case_charging, c.both_in_case),
            (Model::AirPodsPro3, Some(LidState::Closed), Some(10), false, true)
        );
        assert_eq!(c.connection, BleLinkState::from_raw(0x04));
        assert!(c.connection.indicates_connection() && !c.connection.streaming());
        assert!(BleLinkState::from_raw(0x0d).streaming());
        assert_eq!(parse(&header(0x31)).unwrap().lid, Some(LidState::Open));
        assert!(parse(&header(0x39)[..26]).is_none());
        for (idx, val) in [(2, 0x00), (0, 0x01)] {
            let mut bad = header(0x39);
            bad[idx] = val;
            assert!(parse(&bad).is_none());
        }
    }
    #[test]
    fn the_stored_resolving_key_matches_one_address() {
        let irk: [u8; 16] = std::array::from_fn(|i| i as u8);
        let addr = Address::parse("40:11:22:83:AC:CD").unwrap();
        assert!(resolves(&irk, addr));
        let mut other = irk;
        other[0] ^= 1;
        assert!(!resolves(&other, addr));
        assert!(!resolves(&irk, Address::parse("00:11:22:83:AC:CD").unwrap()));
    }
    #[test]
    fn the_encrypted_block_is_a_battery_and_an_unknown_byte_is_absent() {
        let cipher = [
            0x55, 0xde, 0xd4, 0x4f, 0xf0, 0x65, 0x42, 0xdc, 0x10, 0xa8, 0x03, 0xc1, 0xdb, 0x77,
            0x45, 0x85,
        ];
        let plain = open_block(&[0x22; 16], &cipher);
        let r = levels(&plain, true, true, false);
        assert_eq!(r.left, Some(Cell { level: 83, charging: true }));
        assert_eq!(r.right, Some(Cell { level: 60, charging: false }));
        assert_eq!(r.case, Some(Cell { level: 40, charging: true }));
        assert!(r.headset.is_none());
        let mut unknown = plain;
        unknown[3] = 0x7f;
        assert!(levels(&unknown, true, false, false).case.is_none());
        unknown[3] = 0x00;
        assert!(levels(&unknown, true, false, false).case.is_none());
        assert_eq!(
            levels(&unknown, true, true, false).case,
            Some(Cell { level: 0, charging: false })
        );
        assert_eq!(
            levels(&plain, true, true, true).headset,
            Some(Cell { level: 83, charging: true })
        );
    }
    #[test]
    fn a_foreign_key_is_rejected_and_a_recognized_model_is_not() {
        assert!(
            decide(false, true, false, true).is_none()
                && decide(false, false, false, false).is_none()
        );
        let open = decide(false, true, false, false).unwrap();
        assert!(open.adopt_model && open.case_battery && !open.encrypted);
        let matched = decide(true, true, true, true).unwrap();
        assert!(matched.encrypted && !matched.case_battery);
    }
}
