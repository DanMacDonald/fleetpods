use std::collections::BTreeMap;

pub use super::crypto::FleetKeys;
use super::crypto::{fresh_within, Reader, PRESENCE_DOMAIN};
use crate::types::{valid_name, Address, UnixMs};

pub const VERSION: u8 = 2;
pub const SETUP: u8 = 5;
pub const SEALED: u8 = 3;
pub const SEALED_SESSION: u8 = 4;
pub const MAX_NAME: usize = 64;
pub const MAX_ADVERTISEMENT: usize = 123;
pub const SKEW_MS: u64 = 5_000;
pub const REFRESH_MS: u64 = 3_000;
pub const FRESH_MS: u64 = 30_000;
const MAX_HOSTS: usize = 64;

pub struct Sight {
    pub address: Address,
    pub name: String,
    pub sent: UnixMs,
    pub authenticated: bool,
    pub session: Option<[u8; 16]>,
    pub enrolled: Option<bool>,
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
    Some([&[SETUP, flag][..], &clear_body(address, name, sent, None, false)?].concat())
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
    if session == Some([0; 16]) {
        return None;
    }
    let body = clear_body(address, name, sent, session, true)?;
    let frame =
        keys.seal(if session.is_some() { SEALED_SESSION } else { SEALED }, PRESENCE_DOMAIN, &body)?;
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
    let owned;
    let body = if authenticated {
        owned = keys?.open(version, PRESENCE_DOMAIN, &data[1..])?;
        owned.as_slice()
    } else {
        &data[if version == SETUP { 2 } else { 1 }..]
    };
    let mut r = Reader::new(body);
    let sent = r.unix()?;
    if !fresh_within(sent, now, SKEW_MS, FRESH_MS, true) {
        return None;
    }
    let address = r.addr()?;
    if local == Some(address) {
        return None;
    }
    let session = if version == SEALED_SESSION {
        let s = r.take::<16>()?;
        if s == [0; 16] {
            return None;
        }
        Some(s)
    } else {
        None
    };
    let tail = r.rest();
    if tail.is_empty() || tail.len() > MAX_NAME {
        return None;
    }
    let name_bytes = if authenticated {
        let trimmed = tail.strip_suffix(&[]).unwrap_or(tail);
        let end = trimmed.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
        &trimmed[..end]
    } else {
        tail
    };
    if name_bytes.is_empty() {
        return None;
    }
    let name = std::str::from_utf8(name_bytes).ok().filter(|n| valid_name(n))?;
    Some(Sight { address, name: name.to_string(), sent, authenticated, session, enrolled })
}

fn clear_body(
    address: Address,
    name: &str,
    sent: UnixMs,
    session: Option<[u8; 16]>,
    pad_name: bool,
) -> Option<Vec<u8>> {
    let encoded = name.as_bytes();
    if !valid_name(name) || encoded.is_empty() || encoded.len() > MAX_NAME {
        return None;
    }
    let name_cap = if pad_name { MAX_NAME } else { encoded.len() };
    let mut body = Vec::with_capacity(30 + name_cap);
    body.extend(sent.0.to_be_bytes());
    body.extend(address.bytes());
    if let Some(session) = session {
        body.extend(session);
    }
    body.extend(encoded);
    if pad_name {
        body.resize(body.len() + (MAX_NAME - encoded.len()), 0);
    }
    Some(body)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Nearby {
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
    seen_authenticated: BTreeMap<Address, UnixMs>,
}

impl Discovery {
    pub fn observe(
        &mut self,
        address: Address,
        name: impl Into<String>,
        sent: UnixMs,
        authenticated: bool,
        session: Option<[u8; 16]>,
    ) -> bool {
        if authenticated && self.seen_authenticated.get(&address).is_some_and(|&prev| sent <= prev)
        {
            return false;
        }
        let name = name.into();
        let beats = |old: &Nearby| (authenticated, sent) > (old.authenticated, old.sent);
        if let Some(e) = self.hosts.iter_mut().find(|item| item.address == address) {
            if !beats(e) {
                return false;
            }
            (e.name, e.fresh, e.sent, e.authenticated, e.session) =
                (name, e.fresh.max(sent), sent, authenticated, session);
            if authenticated {
                self.seen_authenticated.insert(address, sent);
            }
            return true;
        }
        if self.hosts.len() >= MAX_HOSTS {
            let Some((i, v)) =
                self.hosts.iter().enumerate().min_by_key(|(_, h)| (h.authenticated, h.sent))
            else {
                return false;
            };
            if !beats(v) {
                return false;
            }
            self.hosts.remove(i);
        }
        self.hosts.push(Nearby {
            address,
            name,
            sent,
            fresh: sent,
            authenticated,
            session,
            enrolled: authenticated.then_some(true),
        });
        if authenticated {
            self.seen_authenticated.insert(address, sent);
            super::crypto::cap_oldest(&mut self.seen_authenticated, MAX_HOSTS * 2, |&t| t);
        }
        true
    }
    pub fn observe_presence(&mut self, sight: Sight) -> bool {
        if !self.observe(sight.address, sight.name, sight.sent, sight.authenticated, sight.session)
        {
            return false;
        }
        if let Some(peer) = self.hosts.iter_mut().find(|p| p.address == sight.address) {
            peer.enrolled = sight.enrolled;
        }
        true
    }
    pub fn has_authenticated_session(&self, address: Address, session: [u8; 16]) -> bool {
        self.hosts
            .iter()
            .any(|h| h.address == address && h.authenticated && h.session == Some(session))
    }
    pub fn expire(&mut self, now: UnixMs) {
        self.hosts.retain(|h| fresh_within(h.fresh, now, SKEW_MS, FRESH_MS, true));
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
    pub fn refresh_authenticated(&mut self, address: Address, now: UnixMs) -> bool {
        let Some(h) = self.hosts.iter_mut().find(|h| h.address == address && h.authenticated)
        else {
            return false;
        };
        h.fresh = h.fresh.max(now);
        true
    }
    pub fn clear_unjoined(&mut self, address: Address) {
        self.hosts.retain(|h| !(h.address == address && !h.authenticated));
    }
    pub fn hosts(&self) -> &[Nearby] {
        &self.hosts
    }
    pub(crate) fn forget(&mut self, address: Address) {
        self.hosts.retain(|h| h.address != address);
        self.seen_authenticated.remove(&address);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(b: u8) -> Address {
        Address::new([b, 0, 0, 0, 0, 1]).unwrap()
    }
    fn advertise(address: Address, name: &str, sent: UnixMs) -> Option<Vec<u8>> {
        Some([&[VERSION][..], &clear_body(address, name, sent, None, false)?].concat())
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
        let mut d = Discovery::default();
        let session = [4; 16];
        assert!(!d.refresh_session(addr(1), session, UnixMs(20_000)));
        d.observe(addr(1), "public", UnixMs(1_000), false, None);
        assert!(!d.refresh_session(addr(1), session, UnixMs(20_000)));
        d.observe(addr(1), "gram", UnixMs(2_000), true, Some(session));
        assert!(!d.observe(addr(1), "public", UnixMs(9_000), false, None));
        assert!(!d.refresh_session(addr(1), [5; 16], UnixMs(20_000)));
        assert!(d.refresh_session(addr(1), session, UnixMs(20_000)));
        d.expire(UnixMs(32_001));
        assert_eq!(d.hosts().len(), 1);
        d.expire(UnixMs(50_001));
        assert!(d.hosts().is_empty());

        let (mut mixed, mut sealed) = (Discovery::default(), Discovery::default());
        for b in 1..=MAX_HOSTS as u8 {
            assert!(mixed.observe(addr(b), "p", UnixMs(u64::from(b)), b != 1, None));
            assert!(sealed.observe(addr(b), "p", UnixMs(u64::from(b)), true, None));
        }
        assert!(mixed.observe(addr(90), "n", UnixMs(1_000), false, None));
        assert_eq!(mixed.hosts().len(), MAX_HOSTS);
        assert!(mixed.hosts().iter().all(|h| h.address != addr(1)));
        assert!(!sealed.observe(addr(90), "n", UnixMs(10_000), false, None));
    }

    #[test]
    fn sealed_presence_rejects_version_flip_and_post_expiry_replay() {
        let now = UnixMs(1_700_000_000_000);
        let keys = FleetKeys { id: [3; 16], key: [0x11; 32] };
        let mut with_session = advertise_sealed(addr(2), "xps", now, &keys, Some([9; 16])).unwrap();
        assert_eq!(with_session[0], SEALED_SESSION);
        with_session[0] = SEALED;
        assert!(observe(&with_session, Some(addr(1)), now, Some(&keys)).is_none());

        let mut d = Discovery::default();
        assert!(d.observe(addr(2), "fresh", UnixMs(5_000), true, Some([1; 16])));
        d.expire(UnixMs(5_000 + FRESH_MS + 1));
        assert!(d.hosts().is_empty());
        assert!(!d.observe(addr(2), "stale", UnixMs(5_000), true, Some([1; 16])));
        assert!(!d.observe(addr(2), "older", UnixMs(4_000), true, Some([1; 16])));
        assert!(d.observe(addr(2), "newer", UnixMs(6_000), true, Some([2; 16])));
    }

    #[test]
    fn discovery_expire_drops_entries_pinned_in_future_after_backward_clock_jump() {
        let mut d = Discovery::default();
        assert!(d.observe(addr(2), "xps", UnixMs(100_000), true, Some([1; 16])));
        // Small backward skew within SKEW_MS stays fresh.
        d.expire(UnixMs(100_000 - SKEW_MS));
        assert_eq!(d.hosts().len(), 1);
        // Large backward wall-clock jump beyond SKEW_MS must fail closed and drop the entry.
        d.expire(UnixMs(100_000 - SKEW_MS - 1));
        assert!(d.hosts().is_empty());
    }
}
