use super::crypto::{Pake, Reader, SealedRosterAck};
use super::envelope::{SealedEnvelope, SealedRevocation, MAX_ENVELOPE_BYTES};
use super::revalidation::{Check, SealedCheck};
use crate::types::{valid_name, Address, InvitationId, UnixMs};

pub const WIRE_V2: u8 = 2;

const TAG_JOIN_REQUEST: u8 = 1;
const TAG_HELLO: u8 = 2;
const TAG_ACK: u8 = 3;
const TAG_OFFER: u8 = 4;
const TAG_RESPONSE: u8 = 5;
const TAG_GRANT: u8 = 6;
const TAG_SAVED: u8 = 7;
const TAG_COMMIT: u8 = 8;
const TAG_DONE: u8 = 9;
const TAG_DISMISS: u8 = 10;
const TAG_CANCEL: u8 = 11;
const TAG_REJECTED: u8 = 12;
const TAG_ROSTER_SYNC: u8 = 13;
const TAG_ROSTER_ACK: u8 = 14;
const TAG_UPGRADE_HELLO: u8 = 15;
const TAG_REVOKED: u8 = 16;

const MAX_NAME: usize = 64;

#[derive(Debug)]
pub enum Letter {
    JoinRequest { id: InvitationId, name: String },
    Hello { id: InvitationId, name: String },
    UpgradeHello { id: InvitationId, name: String, sent: UnixMs, mac: [u8; 16] },
    Ack { id: InvitationId },
    Offer { id: InvitationId, attempt: u8, public: Vec<u8> },
    Response { id: InvitationId, attempt: u8, public: Vec<u8>, sealed_pk: [u8; 48] },
    Grant { id: InvitationId, confirm: [u8; 16], envelope: SealedEnvelope },
    Saved { id: InvitationId },
    Commit { id: InvitationId },
    Done { id: InvitationId },
    Dismiss { id: InvitationId, proof: [u8; 32], sealed_done: Option<Vec<u8>> },
    Cancel { id: InvitationId, sealed: Option<Vec<u8>> },
    Rejected { id: InvitationId, attempt: u8, mac: Option<[u8; 16]> },
    RosterSync { envelope: SealedEnvelope },
    RosterAck(SealedRosterAck),
    RosterCheck { kind: Check, sealed: SealedCheck },
    Revoked(SealedRevocation),
}

impl Letter {
    pub fn id(&self) -> Option<InvitationId> {
        match *self {
            Self::JoinRequest { id, .. }
            | Self::Hello { id, .. }
            | Self::UpgradeHello { id, .. }
            | Self::Ack { id }
            | Self::Offer { id, .. }
            | Self::Response { id, .. }
            | Self::Grant { id, .. }
            | Self::Saved { id }
            | Self::Commit { id }
            | Self::Done { id }
            | Self::Dismiss { id, .. }
            | Self::Cancel { id, .. }
            | Self::Rejected { id, .. } => Some(id),
            Self::RosterSync { .. }
            | Self::RosterAck(_)
            | Self::RosterCheck { .. }
            | Self::Revoked(_) => None,
        }
    }
}

pub fn encode(
    _from: Address,
    _to: Address,
    local_name: &str,
    letter: &Letter,
    pake: Option<&Pake>,
) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(64);
    out.push(WIRE_V2);
    match letter {
        Letter::JoinRequest { id, name } => {
            out.push(TAG_JOIN_REQUEST);
            out.extend_from_slice(&id.bytes());
            push_name(&mut out, name)?;
        }
        Letter::Hello { id, name } => {
            out.push(TAG_HELLO);
            out.extend_from_slice(&id.bytes());
            push_name(&mut out, name)?;
        }
        Letter::UpgradeHello { id, name, sent, mac } => {
            out.push(TAG_UPGRADE_HELLO);
            out.extend_from_slice(&id.bytes());
            push_name(&mut out, name)?;
            out.extend_from_slice(&sent.0.to_be_bytes());
            out.extend_from_slice(mac);
        }
        Letter::Ack { id } => {
            out.push(TAG_ACK);
            out.extend_from_slice(&id.bytes());
            push_name(&mut out, local_name)?;
        }
        Letter::Offer { id, attempt, public } => {
            out.push(TAG_OFFER);
            out.extend_from_slice(&id.bytes());
            out.push(*attempt);
            push_bytes_u8(&mut out, public)?;
        }
        Letter::Response { id, attempt, public, sealed_pk } => {
            out.push(TAG_RESPONSE);
            out.extend_from_slice(&id.bytes());
            out.push(*attempt);
            push_bytes_u8(&mut out, public)?;
            out.extend_from_slice(sealed_pk);
        }
        Letter::Grant { id, confirm, envelope } => {
            let bytes = envelope.as_bytes();
            if bytes.is_empty() || bytes.len() > MAX_ENVELOPE_BYTES {
                return None;
            }
            out.push(TAG_GRANT);
            out.extend_from_slice(&id.bytes());
            out.extend_from_slice(confirm);
            out.extend_from_slice(bytes);
        }
        Letter::Saved { id } => {
            let sealed = pake?.seal(b"stored")?;
            out.push(TAG_SAVED);
            out.extend_from_slice(&id.bytes());
            push_bytes_u8(&mut out, &sealed)?;
        }
        Letter::Commit { id } => {
            let sealed = pake?.seal(b"commit")?;
            out.push(TAG_COMMIT);
            out.extend_from_slice(&id.bytes());
            push_bytes_u8(&mut out, &sealed)?;
        }
        Letter::Done { id } => {
            let sealed = pake?.seal(b"done")?;
            out.push(TAG_DONE);
            out.extend_from_slice(&id.bytes());
            push_bytes_u8(&mut out, &sealed)?;
        }
        Letter::Dismiss { id, proof, sealed_done } => {
            out.push(TAG_DISMISS);
            out.extend_from_slice(&id.bytes());
            out.extend_from_slice(proof);
            match sealed_done {
                Some(done) => push_bytes_u8(&mut out, done)?,
                None => out.push(0),
            }
        }
        Letter::Cancel { id, sealed } => {
            out.push(TAG_CANCEL);
            out.extend_from_slice(&id.bytes());
            if let Some(bytes) = sealed {
                push_bytes_u8(&mut out, bytes)?;
            } else if let Some(bytes) = pake.and_then(|p| p.seal(b"cancel")) {
                push_bytes_u8(&mut out, &bytes)?;
            } else {
                out.push(0);
            }
        }
        Letter::Rejected { id, attempt, mac } => {
            out.push(TAG_REJECTED);
            out.extend_from_slice(&id.bytes());
            out.push(*attempt);
            if let Some(m) = mac {
                out.push(1);
                out.extend_from_slice(m);
            } else {
                out.push(0);
            }
        }
        Letter::RosterSync { envelope } => {
            let bytes = envelope.as_bytes();
            if bytes.is_empty() || bytes.len() > MAX_ENVELOPE_BYTES {
                return None;
            }
            out.push(TAG_ROSTER_SYNC);
            out.extend_from_slice(bytes);
        }
        Letter::RosterAck(sealed) => {
            out.push(TAG_ROSTER_ACK);
            out.extend_from_slice(sealed.as_bytes());
        }
        Letter::RosterCheck { kind, sealed } => {
            out.push(*kind as u8);
            out.extend_from_slice(sealed);
        }
        Letter::Revoked(sealed) => {
            out.push(TAG_REVOKED);
            out.extend_from_slice(sealed.as_bytes());
        }
    }
    Some(out)
}

pub fn decode(payload: &[u8], pake: Option<&Pake>) -> Option<(Letter, Option<String>)> {
    let mut r = Reader::new(payload);
    if r.u8()? != WIRE_V2 {
        return None;
    }
    let tag = r.u8()?;
    match tag {
        TAG_ROSTER_SYNC => {
            let envelope = SealedEnvelope::from_wire(r.rest().to_vec())?;
            Some((Letter::RosterSync { envelope }, None))
        }
        TAG_ROSTER_ACK => {
            let sealed = SealedRosterAck::from_wire(r.rest().to_vec())?;
            Some((Letter::RosterAck(sealed), None))
        }
        t if t == Check::Challenge as u8 || t == Check::Confirmation as u8 => {
            let kind =
                if t == Check::Challenge as u8 { Check::Challenge } else { Check::Confirmation };
            Some((Letter::RosterCheck { kind, sealed: r.rest().try_into().ok()? }, None))
        }
        TAG_REVOKED => {
            let sealed = SealedRevocation::from_wire(r.rest().to_vec())?;
            Some((Letter::Revoked(sealed), None))
        }
        _ => decode_invitation(tag, r, pake),
    }
}

fn decode_invitation(
    tag: u8,
    mut r: Reader<'_>,
    pake: Option<&Pake>,
) -> Option<(Letter, Option<String>)> {
    let id = InvitationId::new(r.take::<16>()?);
    let mut sender_name = None;
    let letter = match tag {
        TAG_JOIN_REQUEST => {
            let name = read_name(&mut r)?;
            sender_name = Some(name.clone());
            Letter::JoinRequest { id, name }
        }
        TAG_HELLO => {
            let name = read_name(&mut r)?;
            sender_name = Some(name.clone());
            Letter::Hello { id, name }
        }
        TAG_UPGRADE_HELLO => {
            let name = read_name(&mut r)?;
            let sent = UnixMs(u64::from_be_bytes(r.take::<8>()?));
            let mac = r.take::<16>()?;
            sender_name = Some(name.clone());
            Letter::UpgradeHello { id, name, sent, mac }
        }
        TAG_ACK => {
            sender_name = Some(read_name(&mut r)?);
            Letter::Ack { id }
        }
        TAG_OFFER => {
            let attempt = r.u8()?;
            let public = read_bytes_u8(&mut r)?;
            Letter::Offer { id, attempt, public }
        }
        TAG_RESPONSE => {
            let attempt = r.u8()?;
            let public = read_bytes_u8(&mut r)?;
            let sealed_pk = r.take::<48>()?;
            Letter::Response { id, attempt, public, sealed_pk }
        }
        TAG_GRANT => {
            let confirm = r.take::<16>()?;
            let envelope = SealedEnvelope::from_wire(r.rest().to_vec())?;
            return Some((Letter::Grant { id, confirm, envelope }, None));
        }
        TAG_SAVED => {
            let sealed = read_bytes_u8(&mut r)?;
            if pake?.open(&sealed)? != b"stored" {
                return None;
            }
            Letter::Saved { id }
        }
        TAG_COMMIT => {
            let sealed = read_bytes_u8(&mut r)?;
            if pake?.open(&sealed)? != b"commit" {
                return None;
            }
            Letter::Commit { id }
        }
        TAG_DONE => {
            let sealed = read_bytes_u8(&mut r)?;
            if pake?.open(&sealed)? != b"done" {
                return None;
            }
            Letter::Done { id }
        }
        TAG_DISMISS => {
            let proof = r.take::<32>()?;
            let len = r.u8()? as usize;
            let sealed_done = if len == 0 {
                None
            } else {
                let bytes = take_slice(&mut r, len)?;
                if let Some(p) = pake {
                    if p.open(&bytes).as_deref() != Some(b"done") {
                        return None;
                    }
                    Some(bytes)
                } else {
                    None
                }
            };
            Letter::Dismiss { id, proof, sealed_done }
        }
        TAG_CANCEL => {
            let len = r.u8()? as usize;
            let raw_sealed = if len == 0 { None } else { Some(take_slice(&mut r, len)?) };
            let sealed = if pake.is_some_and(Pake::is_ready) {
                let bytes = raw_sealed?;
                if pake?.open(&bytes).as_deref() != Some(b"cancel") {
                    return None;
                }
                Some(bytes)
            } else {
                None
            };
            Letter::Cancel { id, sealed }
        }
        TAG_REJECTED => {
            let attempt = r.u8()?;
            let mac = match r.u8()? {
                0 => None,
                1 => Some(r.take::<16>()?),
                _ => return None,
            };
            Letter::Rejected { id, attempt, mac }
        }
        _ => return None,
    };
    if !r.rest().is_empty() {
        return None;
    }
    Some((letter, sender_name))
}

fn push_name(out: &mut Vec<u8>, name: &str) -> Option<()> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_NAME {
        return None;
    }
    out.push(bytes.len() as u8);
    out.extend_from_slice(bytes);
    Some(())
}

fn read_name(r: &mut Reader<'_>) -> Option<String> {
    let len = r.u8()? as usize;
    if len == 0 || len > MAX_NAME {
        return None;
    }
    let bytes = take_slice(r, len)?;
    let name = std::str::from_utf8(&bytes).ok()?;
    valid_name(name).then(|| name.to_string())
}

fn push_bytes_u8(out: &mut Vec<u8>, bytes: &[u8]) -> Option<()> {
    let len = u8::try_from(bytes.len()).ok()?;
    if len == 0 {
        return None;
    }
    out.push(len);
    out.extend_from_slice(bytes);
    Some(())
}

fn read_bytes_u8(r: &mut Reader<'_>) -> Option<Vec<u8>> {
    let len = r.u8()? as usize;
    if len == 0 {
        return None;
    }
    take_slice(r, len)
}

fn take_slice(r: &mut Reader<'_>, len: usize) -> Option<Vec<u8>> {
    Some(r.take_slice(len)?.to_vec())
}

pub(crate) fn b64(bytes: &[u8]) -> String {
    const D: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = u32::from_be_bytes([0, c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)]);
        out.push(D[((n >> 18) & 63) as usize] as char);
        out.push(D[((n >> 12) & 63) as usize] as char);
        out.push(if c.len() > 1 { D[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if c.len() > 2 { D[(n & 63) as usize] as char } else { '=' });
    }
    out
}

pub(crate) fn unb64(text: &str) -> Option<Vec<u8>> {
    let val = |b| match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let chunks = bytes.len() / 4;
    let mut out = Vec::with_capacity(chunks * 3);
    for (idx, c) in bytes.chunks(4).enumerate() {
        let last = idx + 1 == chunks;
        if (c[2] == b'=' || c[3] == b'=') && !last {
            return None;
        }
        if c[2] == b'=' && c[3] != b'=' {
            return None;
        }
        let (a, b) = (val(c[0])?, val(c[1])?);
        let c2 = if c[2] == b'=' {
            if b & 0x0f != 0 {
                return None;
            }
            0
        } else {
            val(c[2])?
        };
        let c3 = if c[3] == b'=' {
            if c2 & 0x03 != 0 {
                return None;
            }
            0
        } else {
            val(c[3])?
        };
        let n = (u32::from(a) << 18) | (u32::from(b) << 12) | (u32::from(c2) << 6) | u32::from(c3);
        out.push((n >> 16) as u8);
        if c[2] != b'=' {
            out.push((n >> 8) as u8);
        }
        if c[3] != b'=' {
            out.push(n as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::crypto::{enrollment_context, Pake};
    use crate::fleet::radio::CHUNK;

    fn addr(b: u8) -> Address {
        Address::new([b, 1, 2, 3, 4, 5]).unwrap()
    }

    #[test]
    fn binary_control_letters_fit_single_ble_fragment_and_cancel_requires_seal() {
        let id = InvitationId::new([7; 16]);
        let bad_invite = encode(
            addr(1),
            addr(2),
            "bad\nname",
            &Letter::Hello { id, name: "bad\nname".into() },
            None,
        )
        .unwrap();
        assert!(decode(&bad_invite, None).is_none());

        let ctx = enrollment_context(id, true, addr(1), addr(2), "xps", "gram", 0);
        let (mut inv, offer) = Pake::start(true, b"123456", &ctx);
        let (mut join, resp) = Pake::start(false, b"123456", &ctx);
        assert!(join.finish(&offer) && inv.finish(&resp));

        let offer_wire =
            encode(addr(1), addr(2), "xps", &Letter::Offer { id, attempt: 0, public: offer }, None)
                .unwrap();
        assert!(offer_wire.len() <= CHUNK, "Offer was {} bytes (> {CHUNK})", offer_wire.len());

        let dev = crate::fleet::envelope::DeviceKeypair::from_secret([0x42; 32]);
        let sealed_pk = join.seal_response_pk(dev.public()).unwrap();
        let resp_wire = encode(
            addr(2),
            addr(1),
            "gram",
            &Letter::Response { id, attempt: 0, public: resp, sealed_pk },
            None,
        )
        .unwrap();
        assert!(resp_wire.len() <= CHUNK, "Response was {} bytes (> {CHUNK})", resp_wire.len());
        // Joiner's static X25519 public key must never appear in plaintext on BLE.
        assert!(!resp_wire.windows(32).any(|w| w == dev.public()));
        assert!(matches!(
            decode(&resp_wire, None),
            Some((Letter::Response { sealed_pk: got, .. }, None))
                if inv.open_response_pk(&got).map(|k| k.as_bytes()) == Some(dev.public())
        ));

        let plain_cancel =
            encode(addr(1), addr(2), "xps", &Letter::Cancel { id, sealed: None }, None).unwrap();
        assert!(plain_cancel.len() <= CHUNK);
        assert!(decode(&plain_cancel, None).is_some());
        assert!(decode(&plain_cancel, Some(&join)).is_none());
        let sealed_cancel = encode(
            addr(1),
            addr(2),
            "xps",
            &Letter::Cancel { id, sealed: inv.seal(b"cancel") },
            None,
        )
        .unwrap();
        assert!(sealed_cancel.len() <= CHUNK);
        assert!(matches!(decode(&sealed_cancel, Some(&join)), Some((Letter::Cancel { .. }, _))));

        let saved_wire =
            encode(addr(2), addr(1), "gram", &Letter::Saved { id }, Some(&join)).unwrap();
        let commit_wire =
            encode(addr(1), addr(2), "xps", &Letter::Commit { id }, Some(&inv)).unwrap();
        let done_wire =
            encode(addr(2), addr(1), "gram", &Letter::Done { id }, Some(&join)).unwrap();
        let fk = crate::fleet::crypto::FleetKeys { id: [1; 16], key: [2; 32] };
        let ack = crate::fleet::crypto::RosterAckProof::sign(
            crate::types::FleetId::new([1; 16]),
            &[2; 32],
            4,
            &[9; 32],
            addr(2),
            addr(1),
            &[3; 32],
        )
        .seal_wire(&fk)
        .unwrap();
        let ack_wire = encode(addr(2), addr(1), "gram", &Letter::RosterAck(ack), None).unwrap();
        let rev = crate::fleet::envelope::RevocationNotice {
            epoch: 5,
            admin_pk: [3; 32],
            admin_key_chain: vec![],
            signature: [7; 64],
        }
        .seal_for(dev.public())
        .unwrap();
        let rev_wire = encode(addr(1), addr(2), "xps", &Letter::Revoked(rev), None).unwrap();
        // Sealed Revoked hides epoch/admin_pk and fits in 2 BLE fragments.
        assert!(!rev_wire.windows(32).any(|w| w == [3; 32]));
        assert!(rev_wire.len() <= CHUNK * 2);
        for (label, w) in [
            ("Saved", saved_wire),
            ("Commit", commit_wire),
            ("Done", done_wire),
            ("RosterAck", ack_wire),
        ] {
            assert!(w.len() <= CHUNK, "{label} was {} bytes (> {CHUNK})", w.len());
        }

        // unb64 rejects malformed / non-canonical Base64 padding.
        assert_eq!(unb64(&b64(b"hello!")), Some(b"hello!".to_vec()));
        assert!(unb64("AA==AA==").is_none());
        assert!(unb64("AA=B").is_none());
        assert!(unb64("AB==").is_none());
    }

    #[test]
    fn unauthenticated_cancel_with_sealed_bytes_cannot_spoof_authenticated_cancel() {
        let id = InvitationId::new([7; 16]);
        let forged = encode(
            addr(1),
            addr(2),
            "xps",
            &Letter::Cancel { id, sealed: Some(vec![0xde, 0xad, 0xbe, 0xef]) },
            None,
        )
        .unwrap();
        let (letter, _) = decode(&forged, None).unwrap();
        assert!(matches!(letter, Letter::Cancel { sealed: None, .. }));
        let (unready_pake, _) = Pake::start(true, b"123456", b"ctx");
        let (letter_unready, _) = decode(&forged, Some(&unready_pake)).unwrap();
        assert!(matches!(letter_unready, Letter::Cancel { sealed: None, .. }));
    }
}
