use stateright::{Model, Property};
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Bug {
    None,
    PresenceMarksEpochSeen,
    UnlockClearsInvalid,
    MissingLoadResurrectsCache,
    UnboundedSessionAdmin,
    SameEpochSwapKeepsChecks,
    LaggingPeerAloneActivatesRevokedHost,
    RevocationPendingLeaksTraffic,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Store {
    Empty,
    Open { hash: u8 },
    Unavailable { invalid: bool, cached_hash: Option<u8> },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum AdminKind {
    Session { expires_at: u8 },
    Persisted,
}
const LEASE_TICKS: u8 = 2;
const ADMIN_TTL_TICKS: u8 = 2;
const MAX_TIME: u8 = 4;
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct State {
    now: u8,
    store: Store,
    checks: Option<[Option<u8>; 2]>,
    admin: Option<AdminKind>,
    revocation_pending: bool,
    revoked_persisted: bool,
    world_revoked: bool,
    peer_epoch_seen: u8,
    pairwise_confirmed_mask: u8,
    traffic_live: bool,
    invalid_seen: bool,
    missing_loaded: bool,
    same_epoch_swapped: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Action {
    Tick,
    ConfirmPeer(usize),
    SharedKeyPresence(usize),
    SameEpochSwap,
    UnlockSessionAdmin,
    UnlockPersistedAdmin,
    Suspend,
    KeyringLock,
    KeyringUnlock,
    KeyringMarkInvalid,
    KeyringLoadMissing,
    WorldRevokeHost,
    ReceiveRevocationNotice,
    PersistRevocationOk,
    Restart,
}
struct AuthorityModel(Bug);
impl AuthorityModel {
    fn is_revalidated(&self, s: &State) -> bool {
        let (Store::Open { .. }, Some(checks)) = (s.store, s.checks) else { return false };
        let fresh = |c: &Option<u8>| c.is_some_and(|u| s.now < u);
        if self.0 == Bug::LaggingPeerAloneActivatesRevokedHost {
            checks.iter().any(fresh)
        } else {
            checks.iter().all(fresh)
        }
    }
    fn fleet_active(&self, s: &State) -> bool {
        !s.revocation_pending && self.is_revalidated(s)
    }
    fn suspend_session(n: &mut State) {
        n.checks = n.checks.map(|_| [None, None]);
        if matches!(n.admin, Some(AdminKind::Session { .. })) {
            n.admin = None;
        }
        n.traffic_live = false;
    }
    fn clear_fleet(n: &mut State) {
        n.checks = None;
        n.admin = None;
        n.peer_epoch_seen = 0;
        n.pairwise_confirmed_mask = 0;
        n.traffic_live = false;
    }
}
impl Model for AuthorityModel {
    type State = State;
    type Action = Action;
    fn init_states(&self) -> Vec<Self::State> {
        vec![State {
            now: 0,
            store: Store::Open { hash: 1 },
            checks: Some([None, None]),
            admin: None,
            revocation_pending: false,
            revoked_persisted: false,
            world_revoked: false,
            peer_epoch_seen: 0,
            pairwise_confirmed_mask: 0,
            traffic_live: false,
            invalid_seen: false,
            missing_loaded: false,
            same_epoch_swapped: false,
        }]
    }
    fn actions(&self, s: &Self::State, out: &mut Vec<Self::Action>) {
        if s.now < MAX_TIME {
            out.push(Action::Tick);
        }
        if matches!(s.store, Store::Open { .. }) && !s.revocation_pending {
            out.extend([
                Action::ConfirmPeer(0),
                Action::ConfirmPeer(1),
                Action::SharedKeyPresence(1),
            ]);
            if !s.same_epoch_swapped {
                out.push(Action::SameEpochSwap);
            }
            if self.fleet_active(s) && s.admin.is_none() {
                out.extend([Action::UnlockSessionAdmin, Action::UnlockPersistedAdmin]);
            }
        }
        out.push(Action::Suspend);
        match s.store {
            Store::Open { .. } => out.extend([Action::KeyringLock, Action::KeyringMarkInvalid]),
            Store::Unavailable { .. } => {
                out.extend([Action::KeyringUnlock, Action::KeyringLoadMissing])
            }
            Store::Empty => {}
        }
        if !s.world_revoked {
            out.push(Action::WorldRevokeHost);
        } else if !s.revocation_pending
            && !s.revoked_persisted
            && matches!(s.store, Store::Open { .. })
        {
            out.push(Action::ReceiveRevocationNotice);
        }
        if s.revocation_pending {
            out.push(Action::PersistRevocationOk);
        }
        out.push(Action::Restart);
    }
    fn next_state(&self, s: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut n = *s;
        match action {
            Action::Tick => {
                let was_active = self.fleet_active(s);
                n.now += 1;
                if let Some(checks) = &mut n.checks {
                    for slot in checks.iter_mut() {
                        if slot.is_some_and(|u| n.now >= u) {
                            *slot = None;
                        }
                    }
                }
                if was_active && !self.fleet_active(&n) {
                    n.traffic_live = false;
                }
                if self.0 != Bug::UnboundedSessionAdmin
                    && matches!(n.admin, Some(AdminKind::Session { expires_at }) if n.now >= expires_at)
                {
                    n.admin = None;
                }
            }
            Action::ConfirmPeer(peer) => {
                let Store::Open { hash } = n.store else { return None };
                if n.revocation_pending || (peer == 0 && n.world_revoked && hash == 1) {
                    return None;
                }
                n.checks.get_or_insert([None, None])[peer] =
                    Some(n.now.saturating_add(LEASE_TICKS));
                n.peer_epoch_seen |= 1 << peer;
                n.pairwise_confirmed_mask |= 1 << peer;
                if self.fleet_active(&n) {
                    n.traffic_live = true;
                }
            }
            Action::SharedKeyPresence(peer) => {
                if !matches!(n.store, Store::Open { .. }) || self.0 != Bug::PresenceMarksEpochSeen {
                    return None;
                }
                n.peer_epoch_seen |= 1 << peer;
            }
            Action::SameEpochSwap => {
                let Store::Open { hash } = n.store else { return None };
                if hash == 2 || n.revocation_pending {
                    return None;
                }
                n.store = Store::Open { hash: 2 };
                n.same_epoch_swapped = true;
                (n.peer_epoch_seen, n.pairwise_confirmed_mask) = (0, 0);
                if self.0 != Bug::SameEpochSwapKeepsChecks {
                    (n.checks, n.traffic_live) = (None, false);
                }
            }
            Action::UnlockSessionAdmin => {
                if !self.fleet_active(&n) {
                    return None;
                }
                n.admin =
                    Some(AdminKind::Session { expires_at: n.now.saturating_add(ADMIN_TTL_TICKS) });
            }
            Action::UnlockPersistedAdmin => {
                if !self.fleet_active(&n) {
                    return None;
                }
                n.admin = Some(AdminKind::Persisted);
            }
            Action::Suspend => Self::suspend_session(&mut n),
            Action::KeyringLock => {
                let Store::Open { hash } = n.store else { return None };
                Self::suspend_session(&mut n);
                n.store = Store::Unavailable { invalid: false, cached_hash: Some(hash) };
            }
            Action::KeyringMarkInvalid => {
                let cached_hash = match n.store {
                    Store::Open { hash } => Some(hash),
                    Store::Unavailable { cached_hash, .. } => cached_hash,
                    Store::Empty => None,
                };
                Self::suspend_session(&mut n);
                n.invalid_seen = true;
                n.store = Store::Unavailable { invalid: true, cached_hash };
            }
            Action::KeyringUnlock => {
                let Store::Unavailable { invalid, cached_hash } = n.store else { return None };
                if self.0 == Bug::UnlockClearsInvalid {
                    n.store = cached_hash.map_or(Store::Empty, |hash| Store::Open { hash });
                } else if !invalid {
                    n.store = Store::Open { hash: cached_hash? };
                } else {
                    return None;
                }
            }
            Action::KeyringLoadMissing => {
                let Store::Unavailable { cached_hash, .. } = n.store else { return None };
                if n.revocation_pending {
                    return None;
                }
                n.missing_loaded = true;
                Self::clear_fleet(&mut n);
                if self.0 == Bug::MissingLoadResurrectsCache {
                    n.store = cached_hash.map_or(Store::Empty, |hash| Store::Open { hash });
                } else {
                    (n.store, n.invalid_seen) = (Store::Empty, false);
                }
            }
            Action::WorldRevokeHost => {
                n.world_revoked = true;
                if let Some(checks) = &mut n.checks {
                    checks[0] = None;
                }
                if !self.fleet_active(&n) {
                    n.traffic_live = false;
                }
            }
            Action::ReceiveRevocationNotice => {
                if !n.world_revoked || n.revocation_pending {
                    return None;
                }
                (n.revocation_pending, n.checks) = (true, None);
                if self.0 != Bug::RevocationPendingLeaksTraffic {
                    n.traffic_live = false;
                }
            }
            Action::PersistRevocationOk => {
                if !n.revocation_pending {
                    return None;
                }
                (n.revocation_pending, n.revoked_persisted, n.store) = (false, true, Store::Empty);
                Self::clear_fleet(&mut n);
            }
            Action::Restart => {
                n.traffic_live = false;
                n.revocation_pending = false;
                (n.peer_epoch_seen, n.pairwise_confirmed_mask) = (0, 0);
                if matches!(n.admin, Some(AdminKind::Session { .. })) {
                    n.admin = None;
                }
                if n.revoked_persisted {
                    (n.store, n.checks, n.admin) = (Store::Empty, None, None);
                } else if matches!(n.store, Store::Open { .. }) {
                    n.checks = Some([None, None]);
                }
            }
        }
        Some(n)
    }
    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            prop!("active_requires_fresh_unrevoked_exact_roster", |m, s| {
                if !m.fleet_active(s) {
                    return true;
                }
                let Store::Open { hash } = s.store else { return false };
                !s.revocation_pending
                    && s.checks.is_some_and(|c| c.iter().all(|v| v.is_some_and(|u| s.now < u)))
                    && !(s.world_revoked && hash == 1)
                    && !(s.same_epoch_swapped && hash == 2 && s.pairwise_confirmed_mask != 0b11)
            }),
            prop!("session_admin_is_monotonically_bounded", |m, s| {
                !(m.fleet_active(s) && s.admin.is_some())
                    || match s.admin {
                        Some(AdminKind::Session { expires_at }) => s.now < expires_at,
                        Some(AdminKind::Persisted) => true,
                        None => false,
                    }
            }),
            prop!("invalid_and_missing_keyring_never_resurrect_fleet", |s| {
                (!s.invalid_seen || !matches!(s.store, Store::Open { .. }))
                    && (!s.missing_loaded || matches!(s.store, Store::Empty))
            }),
            prop!("no_live_traffic_when_suspended_locked_or_revocation_pending", |m, s| {
                !s.traffic_live
                    || (m.fleet_active(s)
                        && !s.revocation_pending
                        && matches!(s.store, Store::Open { .. }))
            }),
            prop!("shared_key_presence_never_marks_epoch_seen", |s| {
                (s.peer_epoch_seen & !s.pairwise_confirmed_mask) == 0
            }),
        ]
    }
}
suite_tests!(
    "fleet_authority",
    AuthorityModel,
    [
        (Bug::PresenceMarksEpochSeen, "shared_key_presence_never_marks_epoch_seen"),
        (Bug::UnlockClearsInvalid, "invalid_and_missing_keyring_never_resurrect_fleet"),
        (Bug::MissingLoadResurrectsCache, "invalid_and_missing_keyring_never_resurrect_fleet"),
        (Bug::UnboundedSessionAdmin, "session_admin_is_monotonically_bounded"),
        (Bug::SameEpochSwapKeepsChecks, "active_requires_fresh_unrevoked_exact_roster"),
        (Bug::LaggingPeerAloneActivatesRevokedHost, "active_requires_fresh_unrevoked_exact_roster"),
        (
            Bug::RevocationPendingLeaksTraffic,
            "no_live_traffic_when_suspended_locked_or_revocation_pending"
        ),
    ]
);
