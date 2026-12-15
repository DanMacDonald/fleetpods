use super::crypto::{Pake, Reader, SealedRosterAck};
use super::envelope::{SealedEnvelope, SealedRevocation, MAX_ENVELOPE_BYTES};
use crate::types::{valid_name, InvitationId, UnixMs};
pub const WIRE_V2: u8 = 2;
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
    Revoked(SealedRevocation),
}
impl Letter {
    fn tag_id(&self) -> (u8, Option<InvitationId>) {
        match *self {
            Self::JoinRequest { id, .. } => (1, Some(id)),
            Self::Hello { id, .. } => (2, Some(id)),
            Self::Ack { id } => (3, Some(id)),
            Self::Offer { id, .. } => (4, Some(id)),
            Self::Response { id, .. } => (5, Some(id)),
            Self::Grant { id, .. } => (6, Some(id)),
            Self::Saved { id } => (7, Some(id)),
            Self::Commit { id } => (8, Some(id)),
            Self::Done { id } => (9, Some(id)),
            Self::Dismiss { id, .. } => (10, Some(id)),
            Self::Cancel { id, .. } => (11, Some(id)),
            Self::Rejected { id, .. } => (12, Some(id)),
            Self::RosterSync { .. } => (13, None),
            Self::RosterAck(_) => (14, None),
            Self::UpgradeHello { id, .. } => (15, Some(id)),
            Self::Revoked(_) => (16, None),
        }
    }
    pub fn id(&self) -> Option<InvitationId> {
        self.tag_id().1
    }
}
pub fn encode(local_name: &str, letter: &Letter, pake: Option<&Pake>) -> Option<Vec<u8>> {
    let (tag, id) = letter.tag_id();
    let mut out = Vec::with_capacity(64);
    out.extend([WIRE_V2, tag]);
    if let Some(id) = id {
        out.extend(id.bytes());
    }
    match letter {
        Letter::JoinRequest { name, .. } | Letter::Hello { name, .. } => push_name(&mut out, name)?,
        Letter::UpgradeHello { name, sent, mac, .. } => {
            push_name(&mut out, name)?;
            out.extend(sent.0.to_be_bytes());
            out.extend(mac);
        }
        Letter::Ack { .. } => push_name(&mut out, local_name)?,
        Letter::Offer { attempt, public, .. } => {
            out.push(*attempt);
            push_bytes_u8(&mut out, public)?;
        }
        Letter::Response { attempt, public, sealed_pk, .. } => {
            out.push(*attempt);
            push_bytes_u8(&mut out, public)?;
            out.extend(sealed_pk);
        }
        Letter::Grant { confirm, envelope, .. } => {
            ret!(envelope.is_empty() || envelope.len() > MAX_ENVELOPE_BYTES, None);
            out.extend(confirm);
            out.extend(envelope.as_bytes());
        }
        Letter::Saved { .. } | Letter::Commit { .. } | Letter::Done { .. } => {
            let lbl = [b"stored".as_slice(), b"commit", b"done"][usize::from(tag - 7)];
            push_bytes_u8(&mut out, &pake?.seal(lbl)?)?;
        }
        Letter::Dismiss { proof, sealed_done, .. } => {
            out.extend(proof);
            push_opt_bytes_u8(&mut out, sealed_done.as_deref())?;
        }
        Letter::Cancel { sealed, .. } => {
            let fb = sealed.is_none().then(|| pake.and_then(|p| p.seal(b"cancel"))).flatten();
            push_opt_bytes_u8(&mut out, sealed.as_deref().or(fb.as_deref()))?;
        }
        Letter::Rejected { attempt, mac, .. } => {
            out.extend([*attempt, u8::from(mac.is_some())]);
            if let Some(m) = mac {
                out.extend(m);
            }
        }
        Letter::RosterSync { envelope } => {
            ret!(envelope.is_empty() || envelope.len() > MAX_ENVELOPE_BYTES, None);
            out.extend(envelope.as_bytes());
        }
        Letter::RosterAck(s) => out.extend(s.as_bytes()),
        Letter::Revoked(s) => out.extend(s.as_bytes()),
    }
    Some(out)
}
pub fn decode(payload: &[u8], pake: Option<&Pake>) -> Option<(Letter, Option<String>)> {
    let mut r = Reader::new(payload);
    ret!(r.u8()? != WIRE_V2, None);
    let tag = r.u8()?;
    match tag {
        13 => {
            return Some((
                Letter::RosterSync { envelope: SealedEnvelope::from_wire(r.rest().to_vec())? },
                None,
            ))
        }
        14 => {
            return Some((Letter::RosterAck(SealedRosterAck::from_wire(r.rest().to_vec())?), None))
        }
        16 => {
            return Some((Letter::Revoked(SealedRevocation::from_wire(r.rest().to_vec())?), None))
        }
        _ => {}
    }
    let id = InvitationId::new(r.take::<16>()?);
    let mut sender_name = None;
    let letter = match tag {
        1 | 2 => {
            let name = read_name(&mut r)?;
            sender_name = Some(name.clone());
            if tag == 1 {
                Letter::JoinRequest { id, name }
            } else {
                Letter::Hello { id, name }
            }
        }
        15 => {
            let (name, sent, mac) = (read_name(&mut r)?, r.unix()?, r.take::<16>()?);
            sender_name = Some(name.clone());
            Letter::UpgradeHello { id, name, sent, mac }
        }
        3 => {
            sender_name = Some(read_name(&mut r)?);
            Letter::Ack { id }
        }
        4 => Letter::Offer { id, attempt: r.u8()?, public: read_bytes_u8(&mut r)? },
        5 => Letter::Response {
            id,
            attempt: r.u8()?,
            public: read_bytes_u8(&mut r)?,
            sealed_pk: r.take::<48>()?,
        },
        6 => {
            let confirm = r.take::<16>()?;
            let envelope = SealedEnvelope::from_wire(r.rest().to_vec())?;
            return Some((Letter::Grant { id, confirm, envelope }, None));
        }
        7..=9 => {
            let exp = [b"stored".as_slice(), b"commit", b"done"][usize::from(tag - 7)];
            ret!(pake?.open(&read_bytes_u8(&mut r)?)? != exp, None);
            [Letter::Saved { id }, Letter::Commit { id }, Letter::Done { id }]
                .into_iter()
                .nth(usize::from(tag - 7))?
        }
        10 => {
            let proof = r.take::<32>()?;
            let sealed_done = match (read_opt_bytes_u8(&mut r)?, pake) {
                (Some(b), Some(p)) => Some((p.open(&b).as_deref() == Some(b"done")).then_some(b)?),
                _ => None,
            };
            Letter::Dismiss { id, proof, sealed_done }
        }
        11 => {
            let raw = read_opt_bytes_u8(&mut r)?;
            let sealed = if let Some(p) = pake.filter(|p| p.is_ready()) {
                let b = raw?;
                Some((p.open(&b).as_deref() == Some(b"cancel")).then_some(b)?)
            } else {
                None
            };
            Letter::Cancel { id, sealed }
        }
        12 => Letter::Rejected {
            id,
            attempt: r.u8()?,
            mac: match r.u8()? {
                0 => None,
                1 => Some(r.take::<16>()?),
                _ => return None,
            },
        },
        _ => return None,
    };
    r.finish().then_some((letter, sender_name))
}
fn push_name(out: &mut Vec<u8>, name: &str) -> Option<()> {
    (name.len() <= MAX_NAME).then(|| push_bytes_u8(out, name.as_bytes()))?
}
fn read_name(r: &mut Reader<'_>) -> Option<String> {
    let len = usize::from(r.u8()?);
    let name =
        (1..=MAX_NAME).contains(&len).then(|| std::str::from_utf8(r.take_slice(len)?).ok())??;
    valid_name(name).then(|| name.into())
}
fn push_bytes_u8(out: &mut Vec<u8>, bytes: &[u8]) -> Option<()> {
    let len = u8::try_from(bytes.len()).ok().filter(|&n| n > 0)?;
    out.push(len);
    out.extend(bytes);
    Some(())
}
fn push_opt_bytes_u8(out: &mut Vec<u8>, bytes: Option<&[u8]>) -> Option<()> {
    match bytes {
        Some(b) => push_bytes_u8(out, b),
        None => {
            out.push(0);
            Some(())
        }
    }
}
fn read_bytes_u8(r: &mut Reader<'_>) -> Option<Vec<u8>> {
    let len = usize::from(r.u8()?).checked_sub(1)? + 1;
    Some(r.take_slice(len)?.to_vec())
}
fn read_opt_bytes_u8(r: &mut Reader<'_>) -> Option<Option<Vec<u8>>> {
    let len = usize::from(r.u8()?);
    Some(if len == 0 { None } else { Some(r.take_slice(len)?.to_vec()) })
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
    ret!(!bytes.len().is_multiple_of(4), None);
    let chunks = bytes.len() / 4;
    let mut out = Vec::with_capacity(chunks * 3);
    for (idx, c) in bytes.chunks(4).enumerate() {
        let (p2, p3) = (c[2] == b'=', c[3] == b'=');
        ret!(((p2 || p3) && idx + 1 != chunks) || (p2 && !p3), None);
        let (a, b) = (val(c[0])?, val(c[1])?);
        let c2 = if p2 { (b & 0x0f == 0).then_some(0)? } else { val(c[2])? };
        let c3 = if p3 { (c2 & 0x03 == 0).then_some(0)? } else { val(c[3])? };
        let n = (u32::from(a) << 18) | (u32::from(b) << 12) | (u32::from(c2) << 6) | u32::from(c3);
        out.push((n >> 16) as u8);
        if !p2 {
            out.push((n >> 8) as u8);
        }
        if !p3 {
            out.push(n as u8);
        }
    }
    Some(out)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::crypto::{enrollment_context, FleetKeys, Pake, RosterAckProof};
    use crate::fleet::envelope::{DeviceKeypair, RevocationNotice};
    use crate::fleet::radio::CHUNK;
    use crate::types::Address;
    fn addr(b: u8) -> Address {
        Address::new([b, 1, 2, 3, 4, 5]).unwrap()
    }
    fn enc(name: &str, letter: &Letter, pake: Option<&Pake>) -> Vec<u8> {
        encode(name, letter, pake).unwrap()
    }
    #[test]
    fn binary_control_letters_fit_single_ble_fragment_and_cancel_requires_seal() {
        let id = InvitationId::new([7; 16]);
        let bad = enc("bad\nname", &Letter::Hello { id, name: "bad\nname".into() }, None);
        assert!(decode(&bad, None).is_none());
        let ctx = enrollment_context(id, true, addr(1), addr(2), "xps", "gram", 0);
        let (mut inv, offer) = Pake::start(true, b"123456", &ctx);
        let (mut join, resp) = Pake::start(false, b"123456", &ctx);
        assert!(join.finish(&offer) && inv.finish(&resp));
        let offer_wire = enc("xps", &Letter::Offer { id, attempt: 0, public: offer }, None);
        assert!(offer_wire.len() <= CHUNK);
        let dev = DeviceKeypair::from_secret([0x42; 32]);
        let sealed_pk = join.seal_response_pk(dev.public()).unwrap();
        let resp_wire =
            enc("gram", &Letter::Response { id, attempt: 0, public: resp, sealed_pk }, None);
        assert!(resp_wire.len() <= CHUNK && !resp_wire.windows(32).any(|w| w == dev.public()));
        assert!(matches!(
            decode(&resp_wire, None),
            Some((Letter::Response { sealed_pk: got, .. }, None))
                if inv.open_response_pk(&got).map(|k| k.0) == Some(dev.public())
        ));
        let plain_cancel = enc("xps", &Letter::Cancel { id, sealed: None }, None);
        assert!(plain_cancel.len() <= CHUNK && decode(&plain_cancel, None).is_some());
        assert!(decode(&plain_cancel, Some(&join)).is_none());
        let sealed_cancel = enc("xps", &Letter::Cancel { id, sealed: inv.seal(b"cancel") }, None);
        assert!(sealed_cancel.len() <= CHUNK);
        assert!(matches!(decode(&sealed_cancel, Some(&join)), Some((Letter::Cancel { .. }, _))));
        let fk = FleetKeys { id: [1; 16], key: [2; 32] };
        let ack = RosterAckProof::sign(&fk, 4, &[9; 32], addr(2), addr(1), &[3; 32])
            .seal_wire(&fk)
            .unwrap();
        let rev = RevocationNotice {
            epoch: 5,
            admin_pk: [3; 32],
            admin_key_chain: vec![],
            signature: [7; 64],
        }
        .seal_for(dev.public())
        .unwrap();
        let rev_wire = enc("xps", &Letter::Revoked(rev), None);
        assert!(!rev_wire.windows(32).any(|w| w == [3; 32]) && rev_wire.len() <= CHUNK * 2);
        for w in [
            enc("gram", &Letter::Saved { id }, Some(&join)),
            enc("xps", &Letter::Commit { id }, Some(&inv)),
            enc("gram", &Letter::Done { id }, Some(&join)),
            enc("gram", &Letter::RosterAck(ack), None),
        ] {
            assert!(w.len() <= CHUNK);
        }
        assert_eq!(unb64(&b64(b"hello!")), Some(b"hello!".to_vec()));
        assert!(unb64("AA==AA==").is_none() && unb64("AA=B").is_none() && unb64("AB==").is_none());
    }
    #[test]
    fn unauthenticated_cancel_with_sealed_bytes_cannot_spoof_authenticated_cancel() {
        let id = InvitationId::new([7; 16]);
        let forged =
            enc("xps", &Letter::Cancel { id, sealed: Some(vec![0xde, 0xad, 0xbe, 0xef]) }, None);
        assert!(matches!(decode(&forged, None).unwrap().0, Letter::Cancel { sealed: None, .. }));
        let (unready, _) = Pake::start(true, b"123456", b"ctx");
        assert!(matches!(
            decode(&forged, Some(&unready)).unwrap().0,
            Letter::Cancel { sealed: None, .. }
        ));
    }
}
