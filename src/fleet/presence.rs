use super::crypto::{fresh_within, Reader};
use crate::types::{valid_name, Address, UnixMs};
use std::collections::BTreeMap;
pub const SETUP: u8 = 5;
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
    pub enrolled: Option<bool>,
}
pub fn advertise_setup(
    addr: Address,
    name: &str,
    sent: UnixMs,
    enr: Option<bool>,
) -> Option<Vec<u8>> {
    let encoded = name.as_bytes();
    (valid_name(name) && !encoded.is_empty() && encoded.len() <= MAX_NAME).then(|| {
        let flag = enr.map_or(0, |e| if e { 2 } else { 1 });
        [&[SETUP, flag][..], &sent.0.to_be_bytes(), &addr.bytes(), encoded].concat()
    })
}
pub fn observe(data: &[u8], local: Option<Address>, now: UnixMs) -> Option<Sight> {
    ret!(data.len() > MAX_ADVERTISEMENT, None);
    let mut r = Reader::new(data);
    ret!(r.u8()? != SETUP, None);
    let enrolled = [None, Some(false), Some(true)].get(usize::from(r.u8()?)).copied()?;
    let (sent, address) = (r.unix()?, r.addr()?);
    let tail = r.rest();
    ret!(
        !fresh_within(sent, now, SKEW_MS, FRESH_MS, true)
            || local == Some(address)
            || tail.is_empty()
            || tail.len() > MAX_NAME,
        None
    );
    let name = std::str::from_utf8(tail).ok().filter(|n| valid_name(n))?;
    Some(Sight { address, name: name.into(), sent, enrolled })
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
    pub fn record(
        &mut self,
        address: Address,
        name: impl Into<String>,
        sent: UnixMs,
        authenticated: bool,
        session: Option<[u8; 16]>,
        enrolled: Option<bool>,
    ) -> bool {
        ret!(
            authenticated
                && self.seen_authenticated.get(&address).is_some_and(|&prev| sent <= prev),
            false
        );
        let name = name.into();
        let beats = |old: &Nearby| (authenticated, sent) > (old.authenticated, old.sent);
        if let Some(e) = self.hosts.iter_mut().find(|h| h.address == address) {
            ret!(!beats(e), false);
            (e.name, e.fresh, e.sent, e.authenticated, e.session) =
                (name, e.fresh.max(sent), sent, authenticated, session);
            if !authenticated {
                e.enrolled = enrolled;
            }
        } else {
            if self.hosts.len() >= MAX_HOSTS {
                let Some((i, v)) =
                    self.hosts.iter().enumerate().min_by_key(|(_, h)| (h.authenticated, h.sent))
                else {
                    return false;
                };
                ret!(!beats(v), false);
                self.hosts.remove(i);
            }
            self.hosts.push(Nearby {
                address,
                name,
                sent,
                fresh: sent,
                authenticated,
                session,
                enrolled: if authenticated { Some(true) } else { enrolled },
            });
        }
        if authenticated {
            self.seen_authenticated.insert(address, sent);
            super::crypto::cap_oldest(&mut self.seen_authenticated, MAX_HOSTS * 2, |&t| t);
        }
        true
    }
    pub fn observe(
        &mut self,
        address: Address,
        name: impl Into<String>,
        sent: UnixMs,
        authenticated: bool,
        session: Option<[u8; 16]>,
    ) -> bool {
        self.record(address, name, sent, authenticated, session, authenticated.then_some(true))
    }
    pub fn expire(&mut self, now: UnixMs) {
        self.hosts.retain(|h| fresh_within(h.fresh, now, SKEW_MS, FRESH_MS, true));
    }
    pub fn refresh_session(&mut self, address: Address, session: [u8; 16], sent: UnixMs) -> bool {
        self.hosts
            .iter_mut()
            .find(|h| h.address == address && h.authenticated && h.session == Some(session))
            .map(|h| h.fresh = h.fresh.max(sent))
            .is_some()
    }
    pub fn clear_unjoined(&mut self, address: Address) {
        self.hosts.retain(|h| h.address != address || h.authenticated);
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
    #[test]
    fn presence_public_setup_validation() {
        let now = UnixMs(1_700_000_000_000);
        for enrolled in [None, Some(false), Some(true)] {
            let bytes = advertise_setup(addr(2), "gram", now, enrolled).unwrap();
            let s = observe(&bytes, Some(addr(1)), now).unwrap();
            assert_eq!((s.enrolled, s.name.as_str()), (enrolled, "gram"));
            assert!(observe(&bytes, Some(addr(1)), UnixMs(now.0 + FRESH_MS + 1)).is_none());
        }
        assert!(observe(&[SETUP], None, now).is_none());
        let mut bad = advertise_setup(addr(2), "gram", now, Some(true)).unwrap();
        bad[1] = 255;
        assert!(observe(&bad, None, now).is_none());
        let frame = advertise_setup(addr(2), "xps", now, Some(false)).unwrap();
        let s = observe(&frame, Some(addr(1)), now).unwrap();
        assert_eq!((s.address, s.name.as_str(), s.sent), (addr(2), "xps", now));
        assert!(observe(&frame, Some(addr(2)), now).is_none());
        assert!(observe(&frame, Some(addr(1)), UnixMs(now.0 - SKEW_MS - 1)).is_none());
        assert!(advertise_setup(addr(2), "", now, None).is_none());
        assert!(advertise_setup(addr(2), &"n".repeat(MAX_NAME + 1), now, None).is_none());
    }
    #[test]
    fn discovery_session_refresh_downgrade_and_cap_guards() {
        let (mut d, session) = (Discovery::default(), [4; 16]);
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
        assert!(
            mixed.hosts().len() == MAX_HOSTS && mixed.hosts().iter().all(|h| h.address != addr(1))
        );
        assert!(!sealed.observe(addr(90), "n", UnixMs(10_000), false, None));
    }
    #[test]
    fn discovery_rejects_post_expiry_replay() {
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
        d.expire(UnixMs(100_000 - SKEW_MS));
        assert_eq!(d.hosts().len(), 1);
        d.expire(UnixMs(100_000 - SKEW_MS - 1));
        assert!(d.hosts().is_empty());
    }
}
