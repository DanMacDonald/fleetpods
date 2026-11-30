use crate::types::{Address, HostId, UnixMs};

pub const FRESH_MS: u64 = 30_000;
const MAX_HOSTS: usize = 64;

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
        if self.hosts.len() >= MAX_HOSTS && !self.make_room(sent, authenticated) {
            return false;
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

    pub fn observe_presence(&mut self, sight: super::presence::Sight, host: HostId) {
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

    fn make_room(&mut self, sent: UnixMs, authenticated: bool) -> bool {
        let Some((index, victim)) =
            self.hosts.iter().enumerate().min_by_key(|(_, h)| (h.authenticated, h.sent))
        else {
            return false;
        };
        if (victim.authenticated && !authenticated)
            || (victim.authenticated == authenticated && sent <= victim.sent)
        {
            return false;
        }
        self.hosts.remove(index);
        true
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

    fn addr(byte: u8) -> Address {
        Address::new([byte, 0, 0, 0, 0, 1]).unwrap()
    }

    #[test]
    fn authenticated_traffic_keeps_only_its_known_session_fresh() {
        let mut d = Discovery::new();
        let (host, session) = (HostId::new([1; 16]), [4; 16]);
        assert!(!d.refresh_session(addr(1), session, UnixMs(20_000)));
        d.observe(host, addr(1), "public", UnixMs(1_000), false, None);
        assert!(!d.refresh_session(addr(1), session, UnixMs(20_000)));
        d.observe(host, addr(1), "gram", UnixMs(2_000), true, Some(session));
        assert!(!d.refresh_session(addr(1), [5; 16], UnixMs(20_000)));
        assert!(!d.refresh_session(addr(2), session, UnixMs(20_000)));
        assert!(d.refresh_session(addr(1), session, UnixMs(20_000)));
        d.expire(UnixMs(32_001));
        assert_eq!(d.hosts().len(), 1);
        assert!(d.refresh_session(addr(1), session, UnixMs(10_000)));
        assert_eq!((d.hosts()[0].sent, d.hosts()[0].fresh), (UnixMs(2_000), UnixMs(20_000)));
        d.expire(UnixMs(50_001));
        assert!(d.hosts().is_empty() && !d.refresh_session(addr(1), session, UnixMs(50_001)));
    }

    #[test]
    fn public_frames_cannot_downgrade_or_evict_sealed_hosts_and_cap_is_bounded() {
        let mut d = Discovery::new();
        let host = HostId::new([1; 16]);
        assert!(d.observe(host, addr(1), "sealed", UnixMs(1_000), true, Some([4; 16])));
        assert!(!d.observe(host, addr(1), "public", UnixMs(9_000), false, None));
        assert_eq!((d.hosts()[0].name.as_str(), d.hosts()[0].session), ("sealed", Some([4; 16])));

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
        assert!(mixed.hosts().iter().any(|h| h.address == addr(2) && h.authenticated));
        assert!(!sealed.observe(HostId::new([90; 16]), addr(90), "n", UnixMs(10_000), false, None));
        assert_eq!(sealed.hosts().len(), MAX_HOSTS);
    }
}
