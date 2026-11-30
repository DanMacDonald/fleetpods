use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rand::rngs::OsRng;
use rand::RngCore;
use serde_json::{json, Value};
use sha2::Sha256;
use spake2::{Ed25519Group, Identity, Password, Spake2};
use zeroize::Zeroizing;

use crate::types::{Address, InvitationId, UnixMs};

pub const FLEET_SERVICE_UUID: &str = "bf3f771e-2938-4a3e-b227-746d5d706f64";
pub const ENROLLMENT_CONTEXT: &str = "omnipods-fleet-v1";
pub const KEYRING_SCHEMA: &str = "io.github.danmacdonald.omnipods.Pairing";
pub const KEYRING_APP: &str = "omnipods";
pub const PRESENCE_DOMAIN: &[u8] = b"omnipods-presence-v1";
pub const ROSTER_DOMAIN: &[u8] = b"omnipods-roster-v1";
pub const ROUTE_DOMAIN: &[u8] = b"omnipods-routing-v1";

pub fn enrollment_context(
    id: InvitationId,
    initiator: bool,
    local: Address,
    peer: Address,
    local_name: &str,
    peer_name: &str,
    attempt: u8,
) -> Vec<u8> {
    let (ia, ja, iname, jname) = if initiator {
        (local, peer, local_name, peer_name)
    } else {
        (peer, local, peer_name, local_name)
    };
    let mut items = vec![
        json!(ENROLLMENT_CONTEXT),
        json!(id.hex()),
        json!(ia.display()),
        json!(ja.display()),
        json!(iname),
        json!(jname),
    ];
    if attempt > 0 {
        items.push(json!(attempt));
    }
    serde_json::to_vec(&Value::Array(items)).unwrap_or_default()
}

pub struct Pake {
    pending: Option<Spake2<Ed25519Group>>,
    key: Zeroizing<[u8; 32]>,
    context: Vec<u8>,
    initiator: bool,
    ready: bool,
}

impl Pake {
    pub fn start(initiator: bool, code: &[u8], context: &[u8]) -> (Self, Vec<u8>) {
        let id = |r: &[u8]| [ENROLLMENT_CONTEXT.as_bytes(), b"/", r, b"/", context].concat();
        let (inv, join) = (id(b"inviter"), id(b"joiner"));
        let (inviter, joiner, pw) =
            (Identity::new(&inv), Identity::new(&join), Password::new(code));
        let (pending, message) = if initiator {
            Spake2::start_a(&pw, &inviter, &joiner)
        } else {
            Spake2::start_b(&pw, &inviter, &joiner)
        };
        (
            Self {
                pending: Some(pending),
                key: Zeroizing::new([0; 32]),
                context: context.to_vec(),
                initiator,
                ready: false,
            },
            message,
        )
    }

    pub fn finish(&mut self, message: &[u8]) -> bool {
        let Some(Ok(shared)) = self.pending.take().map(|p| p.finish(message)) else { return false };
        let shared = Zeroizing::new(shared);
        let label = [ENROLLMENT_CONTEXT.as_bytes(), b"/session"].concat();
        self.ready = Hkdf::<Sha256>::new(Some(&self.context), &shared)
            .expand(&label, self.key.as_mut())
            .is_ok();
        self.ready
    }

    pub fn confirm(&self) -> Option<[u8; 32]> {
        let bytes = self.mac(self.initiator)?.finalize().into_bytes();
        bytes.as_slice().try_into().ok()
    }

    pub fn verify(&self, tag: &[u8]) -> bool {
        self.mac(!self.initiator).is_some_and(|mac| mac.verify_slice(tag).is_ok())
    }

    fn mac(&self, initiator: bool) -> Option<Hmac<Sha256>> {
        if !self.ready {
            return None;
        }
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(self.key.as_ref()).ok()?;
        mac.update(if initiator { b"inviter-confirm" } else { b"joiner-confirm" });
        mac.update(&self.context);
        Some(mac)
    }

    pub fn seal(&self, clear: &[u8]) -> Option<Vec<u8>> {
        self.crypt(true, clear)
    }
    pub fn open(&self, sealed: &[u8]) -> Option<Vec<u8>> {
        self.crypt(false, sealed)
    }

    fn crypt(&self, encrypt: bool, input: &[u8]) -> Option<Vec<u8>> {
        if !self.ready {
            return None;
        }
        let mut key = Zeroizing::new([0u8; 32]);
        let label: &[u8] = if encrypt == self.initiator { b"inviter-data" } else { b"joiner-data" };
        Hkdf::<Sha256>::new(None, self.key.as_ref()).expand(label, key.as_mut()).ok()?;
        let cipher = ChaCha20Poly1305::new_from_slice(key.as_ref()).ok()?;
        if encrypt {
            let mut nonce = [0u8; 12];
            OsRng.fill_bytes(&mut nonce);
            let body = cipher
                .encrypt(Nonce::from_slice(&nonce), Payload { msg: input, aad: &self.context })
                .ok()?;
            Some([nonce.as_slice(), &body].concat())
        } else {
            if input.len() < 28 {
                return None;
            }
            cipher
                .decrypt(
                    Nonce::from_slice(&input[..12]),
                    Payload { msg: &input[12..], aad: &self.context },
                )
                .ok()
        }
    }
}

pub fn seal_frame(
    version: u8,
    domain: &[u8],
    id: &[u8; 16],
    key: &[u8; 32],
    body: &[u8],
) -> Option<Vec<u8>> {
    Some([&[version][..], &seal_fleet(domain, id, key, body)?].concat())
}

pub fn open_fixed_frame(
    version: u8,
    body_len: usize,
    domain: &[u8],
    id: &[u8; 16],
    key: &[u8; 32],
    packet: &[u8],
) -> Option<Vec<u8>> {
    if packet.len() != body_len + 29 || packet.first() != Some(&version) {
        return None;
    }
    open_fleet(domain, id, key, &packet[1..]).filter(|b| b.len() == body_len)
}

pub fn address_at(body: &[u8], at: usize) -> Option<Address> {
    Address::new(body.get(at..at + 6)?.try_into().ok()?)
}

pub fn optional_address(body: &[u8], at: usize) -> Option<Option<Address>> {
    let bytes: [u8; 6] = body.get(at..at + 6)?.try_into().ok()?;
    Some(if bytes == [0; 6] { None } else { Some(Address::new(bytes)?) })
}

pub fn u64_be_at(body: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(body.get(at..at + 8)?.try_into().ok()?))
}

pub fn fresh_within(sent: UnixMs, now: UnixMs, skew_ms: u64, ttl_ms: u64, inclusive: bool) -> bool {
    sent.0 != 0
        && sent.0 <= now.0.saturating_add(skew_ms)
        && if inclusive {
            sent.0.saturating_add(ttl_ms) >= now.0
        } else {
            sent.0.saturating_add(ttl_ms) > now.0
        }
}

pub fn seal_fleet(domain: &[u8], id: &[u8; 16], key: &[u8; 32], clear: &[u8]) -> Option<Vec<u8>> {
    let (cipher, context) = fleet_cipher(domain, id, key)?;
    let mut nonce = [0u8; 12];
    OsRng.fill_bytes(&mut nonce);
    let body =
        cipher.encrypt(Nonce::from_slice(&nonce), Payload { msg: clear, aad: &context }).ok()?;
    Some([nonce.as_slice(), &body].concat())
}

pub fn open_fleet(domain: &[u8], id: &[u8; 16], key: &[u8; 32], sealed: &[u8]) -> Option<Vec<u8>> {
    if sealed.len() < 28 {
        return None;
    }
    let (cipher, context) = fleet_cipher(domain, id, key)?;
    cipher
        .decrypt(Nonce::from_slice(&sealed[..12]), Payload { msg: &sealed[12..], aad: &context })
        .ok()
}

fn fleet_cipher(
    domain: &[u8],
    id: &[u8; 16],
    key: &[u8; 32],
) -> Option<(ChaCha20Poly1305, Vec<u8>)> {
    let context = [domain, id.as_slice()].concat();
    let mut derived = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(Some(id), key).expand(&context, derived.as_mut()).ok()?;
    Some((ChaCha20Poly1305::new_from_slice(derived.as_ref()).ok()?, context))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_roles_bind_the_same_context_and_spake2_rejects_wrong_code() {
        let id = InvitationId::new([1; 16]);
        let (gram, xps) = (
            Address::parse("11:22:33:44:55:66").unwrap(),
            Address::parse("AA:BB:CC:DD:EE:FF").unwrap(),
        );
        let from_inviter = enrollment_context(id, true, gram, xps, "gram", "xps", 0);
        assert_eq!(from_inviter, enrollment_context(id, false, xps, gram, "xps", "gram", 0));
        let text = String::from_utf8(from_inviter.clone()).unwrap();
        assert!(text.starts_with(&format!("[\"{ENROLLMENT_CONTEXT}\"")) && !text.contains(' '));
        assert!(String::from_utf8(enrollment_context(id, true, gram, xps, "gram", "xps", 2))
            .unwrap()
            .ends_with(",2]"));

        let (mut inv, offer) = Pake::start(true, b"012345", &from_inviter);
        let (mut join, resp) = Pake::start(false, b"012345", &from_inviter);
        assert!(join.finish(&offer) && inv.finish(&resp) && inv.verify(&join.confirm().unwrap()));

        let (mut inv, offer) = Pake::start(true, b"012345", &from_inviter);
        let (mut join, resp) = Pake::start(false, b"999999", &from_inviter);
        assert!(join.finish(&offer) && inv.finish(&resp) && !inv.verify(&join.confirm().unwrap()));
    }
}
