use zeroize::Zeroize;

use super::crypto::{address_at, open_fleet, seal_frame, u64_be_at, PRESENCE_DOMAIN};
use crate::types::{valid_name, Address, HostId, UnixMs};

pub const VERSION: u8 = 2;
pub const SETUP: u8 = 5;
pub const SEALED: u8 = 3;
pub const SEALED_SESSION: u8 = 4;
pub const MAX_NAME: usize = 64;
pub const MAX_ADVERTISEMENT: usize = 123;
pub const SKEW_MS: u64 = 5_000;
pub const REFRESH_MS: u64 = 3_000;
pub const FRESH_MS: u64 = 30_000;
const MAX_BODY: usize = 128;
const MAX_HOSTS: usize = 64;

pub struct FleetKeys {
    pub id: [u8; 16],
    pub key: [u8; 32],
}

impl Drop for FleetKeys {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

pub struct Sight {
    pub address: Address,
    pub name: String,
    pub sent: UnixMs,
    pub authenticated: bool,
    pub session: Option<[u8; 16]>,
    pub enrolled: Option<bool>,
}

pub fn advertise(address: Address, name: &str, sent: UnixMs) -> Option<Vec<u8>> {
    Some([&[VERSION][..], &clear_body(address, name, sent, None)?].concat())
}

pub fn advertise_setup(
    address: Address,
    name: &str,
    sent: UnixMs,
    enrolled: Option<bool>,
) -> Option<Vec<u8>> {
    let flag = match enrolled {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    };
    Some([&[SETUP, flag][..], &clear_body(address, name, sent, None)?].concat())
}

pub fn is_public(data: &[u8]) -> bool {
    matches!(data.first(), Some(&VERSION | &SETUP))
}

pub fn advertise_sealed(
    address: Address,
    name: &str,
    sent: UnixMs,
    keys: &FleetKeys,
    session: Option<[u8; 16]>,
) -> Option<Vec<u8>> {
    let body = clear_body(address, name, sent, session)?;
    let frame = seal_frame(
        if session.is_some() { SEALED_SESSION } else { SEALED },
        PRESENCE_DOMAIN,
        &keys.id,
        &keys.key,
        &body,
    )?;
    (frame.len() <= MAX_ADVERTISEMENT).then_some(frame)
}

pub fn observe(
    data: &[u8],
    local: Option<Address>,
    now: UnixMs,
    keys: Option<&FleetKeys>,
) -> Option<Sight> {
    let &version = data.first().filter(|&&v| {
        data.len() <= MAX_ADVERTISEMENT && matches!(v, VERSION | SEALED | SEALED_SESSION | SETUP)
    })?;
    let authenticated = !is_public(data);
    let enrolled = match version {
        SETUP => match *data.get(1)? {
            0 => None,
            1 => Some(false),
            2 => Some(true),
            _ => return None,
        },
        _ if authenticated => Some(true),
        _ => None,
    };
    let body = if authenticated {
        let keys = keys?;
        open_fleet(PRESENCE_DOMAIN, &keys.id, &keys.key, &data[1..])?
    } else {
        data[if version == SETUP { 2 } else { 1 }..].to_vec()
    };
    let name_at = if version == SEALED_SESSION { 30 } else { 14 };
    if body.len() <= name_at || body.len() > name_at + MAX_NAME {
        return None;
    }
    let sent = UnixMs(u64_be_at(&body, 0)?);
    if sent.0 > now.0.saturating_add(SKEW_MS) || sent.0.saturating_add(FRESH_MS) < now.0 {
        return None;
    }
    let address = address_at(&body, 8)?;
    if local == Some(address) {
        return None;
    }
    let session = (version == SEALED_SESSION).then(|| body[14..30].try_into().ok()).flatten();
    let name = std::str::from_utf8(&body[name_at..]).ok().filter(|n| valid_name(n))?;
    Some(Sight { address, name: name.to_string(), sent, authenticated, session, enrolled })
}

fn clear_body(
    address: Address,
    name: &str,
    sent: UnixMs,
    session: Option<[u8; 16]>,
) -> Option<Vec<u8>> {
    let encoded = name.as_bytes();
    if !valid_name(name) || encoded.is_empty() || encoded.len() > MAX_NAME {
        return None;
    }
    let mut body = Vec::with_capacity(30 + encoded.len());
    body.extend(sent.0.to_be_bytes());
    body.extend(address.bytes());
    if let Some(session) = session {
        body.extend(session);
    }
    body.extend(encoded);
    (body.len() <= MAX_BODY).then_some(body)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Nearby {
    pub host: HostId,
    pub address: Address,
    pub name: String,
    pub sent: UnixMs,
    pub fresh: UnixMs,
    pub authenticated: bool,
    pub session: Option<[u8; 16]>,
    pub enrolled: Option<bool>,
}

#[derive(Default)]
pub struct Discovery {
    hosts: Vec<Nearby>,
}

impl Discovery {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn observe(
        &mut self,
        host: HostId,
        address: Address,
        name: impl Into<String>,
        sent: UnixMs,
        authenticated: bool,
        session: Option<[u8; 16]>,
    ) -> bool {
        let name = name.into();
        if let Some(e) = self.hosts.iter_mut().find(|item| item.host == host) {
            if (e.authenticated && !authenticated)
                || (e.authenticated == authenticated && sent <= e.sent)
            {
                return false;
            }
            (e.address, e.name, e.fresh, e.sent, e.authenticated, e.session) =
                (address, name, e.fresh.max(sent), sent, authenticated, session);
            return true;
        }
        if self.hosts.len() >= MAX_HOSTS {
            let Some((i, v)) =
                self.hosts.iter().enumerate().min_by_key(|(_, h)| (h.authenticated, h.sent))
            else {
                return false;
            };
            if (v.authenticated && !authenticated)
                || (v.authenticated == authenticated && sent <= v.sent)
            {
                return false;
            }
            self.hosts.remove(i);
        }
        self.hosts.push(Nearby {
            host,
            address,
            name,
            sent,
            fresh: sent,
            authenticated,
            session,
            enrolled: authenticated.then_some(true),
        });
        true
    }
    pub fn observe_presence(&mut self, sight: Sight, host: HostId) {
        if self.observe(
            host,
            sight.address,
            sight.name,
            sight.sent,
            sight.authenticated,
            sight.session,
        ) {
            if let Some(peer) = self.hosts.iter_mut().find(|p| p.host == host) {
                peer.enrolled = sight.enrolled;
            }
        }
    }
    pub fn expire(&mut self, now: UnixMs) {
        self.hosts.retain(|h| h.fresh.0.saturating_add(FRESH_MS) >= now.0);
    }
    pub fn refresh_session(&mut self, address: Address, session: [u8; 16], sent: UnixMs) -> bool {
        let Some(h) = self
            .hosts
            .iter_mut()
            .find(|h| h.address == address && h.authenticated && h.session == Some(session))
        else {
            return false;
        };
        h.fresh = h.fresh.max(sent);
        true
    }
    pub fn hosts(&self) -> &[Nearby] {
        &self.hosts
    }
    pub(crate) fn forget(&mut self, address: Address) {
        self.hosts.retain(|h| h.address != address);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(b: u8) -> Address {
        Address::new([b, 0, 0, 0, 0, 1]).unwrap()
    }

    #[test]
    fn presence_public_setup_and_sealed_security() {
        let now = UnixMs(1_700_000_000_000);
        for enrolled in [None, Some(false), Some(true)] {
            let bytes = advertise_setup(addr(2), "gram", now, enrolled).unwrap();
            let s = observe(&bytes, Some(addr(1)), now, None).unwrap();
            assert_eq!(
                (s.enrolled, s.authenticated, s.session, s.name.as_str()),
                (enrolled, false, None, "gram")
            );
            assert!(observe(&bytes, Some(addr(1)), UnixMs(now.0 + FRESH_MS + 1), None).is_none());
        }
        assert!(observe(&[SETUP], None, now, None).is_none());
        let mut bad_setup = advertise_setup(addr(2), "gram", now, Some(true)).unwrap();
        bad_setup[1] = 255;
        assert!(observe(&bad_setup, None, now, None).is_none());

        let frame = advertise(addr(2), "xps", now).unwrap();
        let s = observe(&frame, Some(addr(1)), now, None).unwrap();
        assert_eq!(
            (s.address, s.name.as_str(), s.sent, s.authenticated),
            (addr(2), "xps", now, false)
        );
        assert!(observe(&frame, Some(addr(2)), now, None).is_none());
        assert!(observe(&frame, Some(addr(1)), UnixMs(now.0 + FRESH_MS + 1), None).is_none());
        assert!(observe(&frame, Some(addr(1)), UnixMs(now.0 - SKEW_MS - 1), None).is_none());
        assert!(
            advertise(addr(2), "", now).is_none()
                && advertise(addr(2), &"n".repeat(MAX_NAME + 1), now).is_none()
        );

        let (keys, other) = (
            FleetKeys { id: [3; 16], key: [0x11; 32] },
            FleetKeys { id: [3; 16], key: [0x22; 32] },
        );
        let frame = advertise_sealed(addr(2), "xps", now, &keys, None).unwrap();
        assert_eq!(frame[0], SEALED);
        let s = observe(&frame, Some(addr(1)), now, Some(&keys)).unwrap();
        assert!(s.authenticated && s.name == "xps" && s.session.is_none());
        assert!(observe(&frame, Some(addr(1)), now, Some(&other)).is_none());
        assert!(observe(&frame, Some(addr(1)), now, None).is_none());
        let mut tampered = frame.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(observe(&tampered, Some(addr(1)), now, Some(&keys)).is_none());
        let with_session = advertise_sealed(addr(2), "xps", now, &keys, Some([9; 16])).unwrap();
        assert_eq!(
            observe(&with_session, Some(addr(1)), now, Some(&keys)).unwrap().session,
            Some([9; 16])
        );
    }

    #[test]
    fn discovery_session_refresh_downgrade_and_cap_guards() {
        let mut d = Discovery::new();
        let (host, session) = (HostId::new([1; 16]), [4; 16]);
        assert!(!d.refresh_session(addr(1), session, UnixMs(20_000)));
        d.observe(host, addr(1), "public", UnixMs(1_000), false, None);
        assert!(!d.refresh_session(addr(1), session, UnixMs(20_000)));
        d.observe(host, addr(1), "gram", UnixMs(2_000), true, Some(session));
        assert!(!d.observe(host, addr(1), "public", UnixMs(9_000), false, None));
        assert!(!d.refresh_session(addr(1), [5; 16], UnixMs(20_000)));
        assert!(d.refresh_session(addr(1), session, UnixMs(20_000)));
        d.expire(UnixMs(32_001));
        assert_eq!(d.hosts().len(), 1);
        d.expire(UnixMs(50_001));
        assert!(d.hosts().is_empty());

        let (mut mixed, mut sealed) = (Discovery::new(), Discovery::new());
        for b in 1..=MAX_HOSTS as u8 {
            assert!(mixed.observe(
                HostId::new([b; 16]),
                addr(b),
                "p",
                UnixMs(u64::from(b)),
                b != 1,
                None
            ));
            assert!(sealed.observe(
                HostId::new([b; 16]),
                addr(b),
                "p",
                UnixMs(u64::from(b)),
                true,
                None
            ));
        }
        assert!(mixed.observe(HostId::new([90; 16]), addr(90), "n", UnixMs(1_000), false, None));
        assert_eq!(mixed.hosts().len(), MAX_HOSTS);
        assert!(mixed.hosts().iter().all(|h| h.address != addr(1)));
        assert!(!sealed.observe(HostId::new([90; 16]), addr(90), "n", UnixMs(10_000), false, None));
    }
}
