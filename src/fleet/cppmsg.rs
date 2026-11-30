use serde_json::{json, Value};

use super::crypto::Pake;
use super::members::{Fleet, GroupKey, Member, Proposal, MEMBER_LIMIT};
use crate::types::{Address, FleetId, InvitationId};

#[derive(Debug)]
pub struct Outbound {
    pub to: Address,
    pub body: Letter,
}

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
    Cancel { id: InvitationId },
    Rejected { id: InvitationId, attempt: u8 },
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
        Letter::Cancel { id } => json!({"id": id.hex(), "type": "cancel"}),
        Letter::Rejected { id, attempt } => {
            json!({"attempt": attempt, "id": id.hex(), "type": "code_rejected"})
        }
    };
    serde_json::to_vec(&value).ok()
}

pub fn sender_name(payload: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(payload).ok()?;
    value.get("name")?.as_str().filter(|n| crate::types::valid_name(n)).map(str::to_string)
}

pub fn decode(payload: &[u8], pake: Option<&Pake>) -> Option<Letter> {
    let v: Value = serde_json::from_slice(payload).ok()?;
    let id = InvitationId::parse_hex(v.get("id")?.as_str()?)?;
    let field_b64 = |k| unb64(v.get(k)?.as_str()?);
    match v.get("type")?.as_str()? {
        "join_request" => {
            let name = v.get("name")?.as_str().filter(|n| crate::types::valid_name(n))?;
            Some(Letter::JoinRequest { id, name: name.into() })
        }
        "invite" if v.get("version")?.as_i64()? == 1 => {
            Some(Letter::Hello { id, name: v.get("name")?.as_str()?.to_string() })
        }
        "ready" => Some(Letter::Ack { id }),
        "offer" => Some(Letter::Offer { id, attempt: attempt(&v), public: field_b64("public")? }),
        "response" => Some(Letter::Response {
            id,
            attempt: attempt(&v),
            public: field_b64("public")?,
            confirm: fixed(&field_b64("confirm")?)?,
        }),
        "grant" => Some(Letter::Grant {
            id,
            confirm: fixed(&field_b64("confirm")?)?,
            proposal: decode_fleet(&pake?.open(&field_b64("sealed")?)?)?,
        }),
        "saved" => {
            if pake?.open(&field_b64("sealed")?)? != b"stored" {
                return None;
            }
            let members = field_b64("members_sealed")
                .and_then(|b| pake?.open(&b))
                .and_then(|clear| members_of(&clear))
                .unwrap_or_default();
            Some(Letter::Saved { id, members })
        }
        "commit" => opened(pake, &v, b"commit").map(|()| Letter::Commit { id }),
        "done" => opened(pake, &v, b"done").map(|()| Letter::Done { id }),
        "cancel" => Some(Letter::Cancel { id }),
        "code_rejected" => Some(Letter::Rejected { id, attempt: attempt(&v) }),
        _ => None,
    }
}

fn opened(pake: Option<&Pake>, v: &Value, expect: &[u8]) -> Option<()> {
    (pake?.open(&unb64(v.get("sealed")?.as_str()?)?)? == expect).then_some(())
}

fn attempt(v: &Value) -> u8 {
    v.get("attempt").and_then(Value::as_u64).and_then(|n| u8::try_from(n).ok()).unwrap_or(0)
}

pub fn encode_fleet(f: &Fleet) -> Vec<u8> {
    serde_json::to_vec(
        &json!({"id": f.id.hex(), "key": b64(f.key.as_bytes()), "members": member_json(&f.members)}),
    )
    .unwrap_or_default()
}

fn member_json(members: &[Member]) -> Vec<Value> {
    members.iter().map(|m| json!({"address": m.address.display(), "label": m.label})).collect()
}

pub fn decode_fleet(bytes: &[u8]) -> Option<Fleet> {
    let v: Value = serde_json::from_slice(bytes).ok()?;
    let members = parse_members(v.get("members")?)?;
    (members.len() <= MEMBER_LIMIT).then_some(Fleet {
        id: FleetId::parse_hex(v.get("id")?.as_str()?)?,
        key: GroupKey::new(fixed(&unb64(v.get("key")?.as_str()?)?)?),
        members,
    })
}

fn members_of(bytes: &[u8]) -> Option<Vec<Member>> {
    parse_members(&serde_json::from_slice::<Value>(bytes).ok()?)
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

fn fixed<const N: usize>(bytes: &[u8]) -> Option<[u8; N]> {
    bytes.try_into().ok()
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
