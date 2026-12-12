use std::collections::BTreeSet;

use serde_json::{json, Value};

use super::crypto::Pake;
use super::members::{Fleet, GroupKey, Member, Proposal, MEMBER_LIMIT, REMOVED_LIMIT};
use crate::types::{Address, FleetId, InvitationId};

#[derive(Debug)]
pub enum Letter {
    JoinRequest { id: InvitationId, name: String },
    Hello { id: InvitationId, name: String },
    Ack { id: InvitationId },
    Offer { id: InvitationId, attempt: u8, public: Vec<u8> },
    Response { id: InvitationId, attempt: u8, public: Vec<u8>, confirm: [u8; 32] },
    Grant { id: InvitationId, confirm: [u8; 32], proposal: Proposal },
    Saved { id: InvitationId, members: Vec<Member> },
    Commit { id: InvitationId },
    Done { id: InvitationId },
    Dismiss { id: InvitationId, proof: [u8; 32], sealed_done: Option<Vec<u8>> },
    Cancel { id: InvitationId },
    Rejected { id: InvitationId, attempt: u8 },
}

impl Letter {
    pub fn id(&self) -> InvitationId {
        match *self {
            Self::JoinRequest { id, .. }
            | Self::Hello { id, .. }
            | Self::Ack { id }
            | Self::Offer { id, .. }
            | Self::Response { id, .. }
            | Self::Grant { id, .. }
            | Self::Saved { id, .. }
            | Self::Commit { id }
            | Self::Done { id }
            | Self::Dismiss { id, .. }
            | Self::Cancel { id }
            | Self::Rejected { id, .. } => id,
        }
    }
}

pub fn encode(
    from: Address,
    to: Address,
    local_name: &str,
    letter: &Letter,
    pake: Option<&Pake>,
) -> Option<Vec<u8>> {
    let value = match letter {
        Letter::JoinRequest { id, name } => {
            json!({"type": "join_request", "id": id.hex(), "name": name})
        }
        Letter::Hello { id, name } => {
            json!({"address": from.display(), "id": id.hex(), "name": name, "target": to.display(), "type": "invite", "version": 1})
        }
        Letter::Ack { id } => json!({"id": id.hex(), "name": local_name, "type": "ready"}),
        Letter::Offer { id, attempt, public } => {
            json!({"attempt": attempt, "id": id.hex(), "public": b64(public), "type": "offer"})
        }
        Letter::Response { id, attempt, public, confirm } => {
            json!({"attempt": attempt, "confirm": b64(confirm), "id": id.hex(), "public": b64(public), "type": "response"})
        }
        Letter::Grant { id, confirm, proposal } => {
            let sealed = pake?.seal(&encode_fleet(proposal))?;
            json!({"confirm": b64(confirm), "id": id.hex(), "sealed": b64(&sealed), "type": "grant"})
        }
        Letter::Saved { id, members } => {
            let pake = pake?;
            let stored = pake.seal(b"stored")?;
            let listed = pake.seal(&serde_json::to_vec(&member_json(members)).ok()?)?;
            json!({"id": id.hex(), "members_sealed": b64(&listed), "sealed": b64(&stored), "type": "saved"})
        }
        Letter::Commit { id } => {
            json!({"id": id.hex(), "sealed": b64(&pake?.seal(b"commit")?), "type": "commit"})
        }
        Letter::Done { id } => {
            json!({"id": id.hex(), "sealed": b64(&pake?.seal(b"done")?), "type": "done"})
        }
        // A new terminal transmission replaces the previous one's repeats. Keep the
        // joiner's final acknowledgement readable even by an older inviter.
        Letter::Dismiss { id, proof, sealed_done: Some(done) } => {
            json!({"id": id.hex(), "type": "done", "sealed": b64(done), "tag": b64(proof)})
        }
        Letter::Dismiss { id, proof, sealed_done: None } => {
            json!({"id": id.hex(), "type": "dismiss", "tag": b64(proof)})
        }
        Letter::Cancel { id } => match pake.and_then(|p| p.seal(b"cancel")) {
            Some(sealed) => json!({"id": id.hex(), "sealed": b64(&sealed), "type": "cancel"}),
            None => json!({"id": id.hex(), "type": "cancel"}),
        },
        Letter::Rejected { id, attempt } => {
            json!({"attempt": attempt, "id": id.hex(), "type": "code_rejected"})
        }
    };
    serde_json::to_vec(&value).ok()
}

pub fn decode(payload: &[u8], pake: Option<&Pake>) -> Option<(Letter, Option<String>)> {
    let v: Value = serde_json::from_slice(payload).ok()?;
    let id = InvitationId::parse_hex(v.get("id")?.as_str()?)?;
    let field_b64 = |k| unb64(v.get(k)?.as_str()?);
    let open = |k| pake?.open(&field_b64(k)?);
    let sender_name = v
        .get("name")
        .and_then(Value::as_str)
        .filter(|n| crate::types::valid_name(n))
        .map(str::to_string);
    let letter = match v.get("type")?.as_str()? {
        "join_request" => Letter::JoinRequest { id, name: sender_name.clone()? },
        "invite" if v.get("version")?.as_i64()? == 1 => {
            Letter::Hello { id, name: sender_name.clone()? }
        }
        "ready" => Letter::Ack { id },
        "offer" => Letter::Offer { id, attempt: attempt(&v), public: field_b64("public")? },
        "response" => Letter::Response {
            id,
            attempt: attempt(&v),
            public: field_b64("public")?,
            confirm: field_b64("confirm")?.try_into().ok()?,
        },
        "grant" => Letter::Grant {
            id,
            confirm: field_b64("confirm")?.try_into().ok()?,
            proposal: decode_fleet(&open("sealed")?)?,
        },
        "saved" => {
            if open("sealed")? != b"stored" {
                return None;
            }
            let members = open("members_sealed")
                .and_then(|clear| parse_members(&serde_json::from_slice(&clear).ok()?))
                .unwrap_or_default();
            Letter::Saved { id, members }
        }
        "commit" if open("sealed")? == b"commit" => Letter::Commit { id },
        "done" if pake.is_some() => {
            let sealed = field_b64("sealed")?;
            if pake?.open(&sealed)? != b"done" {
                return None;
            }
            match field_b64("tag").and_then(|bytes| bytes.try_into().ok()) {
                Some(proof) => Letter::Dismiss { id, proof, sealed_done: Some(sealed) },
                None => Letter::Done { id },
            }
        }
        "done" | "dismiss" if pake.is_none() => {
            Letter::Dismiss { id, proof: field_b64("tag")?.try_into().ok()?, sealed_done: None }
        }
        "cancel" => {
            if pake.is_some_and(Pake::is_ready) && open("sealed").as_deref() != Some(b"cancel") {
                return None;
            }
            Letter::Cancel { id }
        }
        "code_rejected" => Letter::Rejected { id, attempt: attempt(&v) },
        _ => return None,
    };
    Some((letter, sender_name))
}

fn attempt(v: &Value) -> u8 {
    v.get("attempt").and_then(Value::as_u64).and_then(|n| u8::try_from(n).ok()).unwrap_or(0)
}

pub fn encode_fleet(f: &Fleet) -> Vec<u8> {
    let mut obj =
        json!({"id": f.id.hex(), "key": b64(f.key.as_bytes()), "members": member_json(&f.members)});
    if !f.removed.is_empty() {
        let removed: Vec<Value> = f.removed.iter().map(|a| json!(a.display())).collect();
        obj["removed"] = Value::Array(removed);
    }
    serde_json::to_vec(&obj).unwrap_or_default()
}

fn member_json(members: &[Member]) -> Vec<Value> {
    members.iter().map(|m| json!({"address": m.address.display(), "label": m.label})).collect()
}

pub fn decode_fleet(bytes: &[u8]) -> Option<Fleet> {
    let v: Value = serde_json::from_slice(bytes).ok()?;
    let members = parse_members(v.get("members")?)?;
    let removed = match v.get("removed") {
        None => BTreeSet::new(),
        Some(raw) => {
            let list = raw.as_array()?;
            if list.len() > REMOVED_LIMIT {
                return None;
            }
            list.iter()
                .map(|item| Address::parse(item.as_str()?))
                .collect::<Option<BTreeSet<_>>>()?
        }
    };
    if members.iter().any(|m| removed.contains(&m.address)) {
        return None;
    }
    (members.len() <= MEMBER_LIMIT).then_some(Fleet {
        id: FleetId::parse_hex(v.get("id")?.as_str()?)?,
        key: GroupKey::new(unb64(v.get("key")?.as_str()?)?.try_into().ok()?),
        members,
        removed,
    })
}

fn parse_members(v: &Value) -> Option<Vec<Member>> {
    v.as_array()?
        .iter()
        .map(|i| {
            Some(Member {
                address: Address::parse(i.get("address")?.as_str()?)?,
                label: i.get("label")?.as_str()?.to_string(),
            })
        })
        .collect()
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
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for c in bytes.chunks(4) {
        let (a, b) = (val(c[0])?, val(c[1])?);
        let c2 = if c[2] == b'=' { 0 } else { val(c[2])? };
        let c3 = if c[3] == b'=' { 0 } else { val(c[3])? };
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

    fn addr(b: u8) -> Address {
        Address::new([b, 1, 2, 3, 4, 5]).unwrap()
    }

    #[test]
    fn invite_requires_valid_name_cancel_requires_seal_post_pake_and_fleet_disjoint() {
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
        let plain_cancel = encode(addr(1), addr(2), "xps", &Letter::Cancel { id }, None).unwrap();
        assert!(decode(&plain_cancel, None).is_some());
        assert!(decode(&plain_cancel, Some(&join)).is_none());
        let sealed_cancel =
            encode(addr(1), addr(2), "xps", &Letter::Cancel { id }, Some(&inv)).unwrap();
        assert!(matches!(decode(&sealed_cancel, Some(&join)), Some((Letter::Cancel { .. }, _))));

        let mut overlap = Fleet {
            id: FleetId::new([1; 16]),
            key: GroupKey::new([2; 32]),
            members: vec![Member { address: addr(1), label: "xps".into() }],
            removed: BTreeSet::from([addr(1)]),
        };
        assert!(decode_fleet(&encode_fleet(&overlap)).is_none());
        overlap.removed.clear();
        assert!(decode_fleet(&encode_fleet(&overlap)).is_some());
    }
}
