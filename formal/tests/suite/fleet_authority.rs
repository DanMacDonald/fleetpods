use super::{guard, Props, Spec};
const P: &[&str] = &[
    "active_requires_fresh_unrevoked_exact_roster",
    "session_admin_is_monotonically_bounded",
    "invalid_and_missing_keyring_never_resurrect_fleet",
    "no_live_traffic_when_suspended_locked_or_revocation_pending",
    "shared_key_presence_never_marks_epoch_seen",
];
bugs! {
    PresenceMarksEpochSeen, UnlockClearsInvalid, MissingLoadResurrectsCache,
    UnboundedSessionAdmin, SameEpochSwapKeepsChecks, LaggingPeerAloneActivatesRevokedHost,
    RevocationPendingLeaksTraffic
}
acts!(#[derive(Copy, Default)] Store {
    #[default] Empty, Open { hash: u8 }, Unavailable { invalid: bool, cached_hash: Option<u8> },
});
acts!(#[derive(Copy)] AdminKind { Session { expires_at: u8 }, Persisted });
const LEASE_TICKS: u8 = 2;
const ADMIN_TTL_TICKS: u8 = 2;
const MAX_TIME: u8 = 4;
state!(#[derive(Copy)] State {
    now: u8, store: Store, checks: Option<[Option<u8>; 2]>, admin: Option<AdminKind>,
    revocation_pending: bool, revoked_persisted: bool, world_revoked: bool,
    peer_epoch_seen: u8, pairwise_confirmed_mask: u8, traffic_live: bool,
    invalid_seen: bool, missing_loaded: bool, same_epoch_swapped: bool,
});
acts!(#[derive(Copy)] Action {
    Tick, ConfirmPeer(usize), SharedKeyPresence(usize), SameEpochSwap, UnlockAdmin(bool),
    Suspend, KeyringUnavailable(bool), KeyringUnlock, KeyringLoadMissing,
    WorldRevokeHost, ReceiveRevocationNotice, PersistRevocationOk, Restart,
});
impl Bug {
    fn is_revalidated(self, s: &State) -> bool {
        let (Store::Open { .. }, Some(checks)) = (s.store, s.checks) else { return false };
        let fresh = |c: &Option<u8>| c.is_some_and(|u| s.now < u);
        if self == Bug::LaggingPeerAloneActivatesRevokedHost {
            checks.iter().any(fresh)
        } else {
            checks.iter().all(fresh)
        }
    }
    fn fleet_active(self, s: &State) -> bool {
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
        (n.checks, n.admin, n.peer_epoch_seen, n.pairwise_confirmed_mask, n.traffic_live) =
            (None, None, 0, 0, false);
    }
}
impl Spec for Bug {
    type State = State;
    type Action = Action;
    fn init(self) -> Vec<State> {
        vec![State {
            store: Store::Open { hash: 1 },
            checks: Some([None, None]),
            ..State::default()
        }]
    }
    fn actions(self, s: &State, out: &mut Vec<Action>) {
        use Action::*;
        let open = matches!(s.store, Store::Open { .. });
        let unrev = open && !s.revocation_pending;
        out.extend([Suspend, Restart]);
        push_if!(out,
            s.now < MAX_TIME => Tick,
            unrev => [ConfirmPeer(0), ConfirmPeer(1), SharedKeyPresence(1)],
            unrev && !s.same_epoch_swapped => SameEpochSwap,
            unrev && self.fleet_active(s) && s.admin.is_none() => [UnlockAdmin(true), UnlockAdmin(false)],
            open => [KeyringUnavailable(false), KeyringUnavailable(true)],
            matches!(s.store, Store::Unavailable { .. }) => [KeyringUnlock, KeyringLoadMissing],
            !s.world_revoked => WorldRevokeHost,
            s.world_revoked && unrev && !s.revoked_persisted => ReceiveRevocationNotice,
            s.revocation_pending => PersistRevocationOk,
        );
    }
    fn step(self, n: &mut State, action: Action) -> Option<()> {
        use Action::*;
        let open_cached = |h: Option<u8>| h.map_or(Store::Empty, |hash| Store::Open { hash });
        match action {
            Tick => {
                let was_active = self.fleet_active(n);
                n.now += 1;
                if let Some(checks) = &mut n.checks {
                    for slot in checks.iter_mut().filter(|c| c.is_some_and(|u| n.now >= u)) {
                        *slot = None;
                    }
                }
                n.traffic_live &= !was_active || self.fleet_active(n);
                if self != Bug::UnboundedSessionAdmin
                    && matches!(n.admin, Some(AdminKind::Session { expires_at }) if n.now >= expires_at)
                {
                    n.admin = None;
                }
            }
            ConfirmPeer(peer) => {
                let Store::Open { hash } = n.store else { return None };
                guard(!n.revocation_pending && !(peer == 0 && n.world_revoked && hash == 1))?;
                n.checks.get_or_insert([None, None])[peer] =
                    Some(n.now.saturating_add(LEASE_TICKS));
                n.peer_epoch_seen |= 1 << peer;
                n.pairwise_confirmed_mask |= 1 << peer;
                n.traffic_live |= self.fleet_active(n);
            }
            SharedKeyPresence(peer) => {
                let ok =
                    matches!(n.store, Store::Open { .. }) && self == Bug::PresenceMarksEpochSeen;
                guard(ok)?;
                n.peer_epoch_seen |= 1 << peer;
            }
            SameEpochSwap => {
                let Store::Open { hash } = n.store else { return None };
                guard(hash != 2 && !n.revocation_pending)?;
                (n.store, n.same_epoch_swapped) = (Store::Open { hash: 2 }, true);
                (n.peer_epoch_seen, n.pairwise_confirmed_mask) = (0, 0);
                if self != Bug::SameEpochSwapKeepsChecks {
                    (n.checks, n.traffic_live) = (None, false);
                }
            }
            UnlockAdmin(session) => {
                guard(self.fleet_active(n))?;
                n.admin = Some(if session {
                    AdminKind::Session { expires_at: n.now.saturating_add(ADMIN_TTL_TICKS) }
                } else {
                    AdminKind::Persisted
                });
            }
            Suspend => Self::suspend_session(n),
            KeyringUnavailable(invalid) => {
                let Store::Open { hash } = n.store else { return None };
                Self::suspend_session(n);
                n.invalid_seen |= invalid;
                n.store = Store::Unavailable { invalid, cached_hash: Some(hash) };
            }
            KeyringUnlock => {
                let Store::Unavailable { invalid, cached_hash } = n.store else { return None };
                guard(!invalid || self == Bug::UnlockClearsInvalid)?;
                n.store = if self == Bug::UnlockClearsInvalid {
                    open_cached(cached_hash)
                } else {
                    Store::Open { hash: cached_hash? }
                };
            }
            KeyringLoadMissing => {
                let Store::Unavailable { cached_hash, .. } = n.store else { return None };
                guard(!n.revocation_pending)?;
                n.missing_loaded = true;
                Self::clear_fleet(n);
                if self == Bug::MissingLoadResurrectsCache {
                    n.store = open_cached(cached_hash);
                } else {
                    (n.store, n.invalid_seen) = (Store::Empty, false);
                }
            }
            WorldRevokeHost => {
                n.world_revoked = true;
                if let Some(checks) = &mut n.checks {
                    checks[0] = None;
                }
                n.traffic_live &= self.fleet_active(n);
            }
            ReceiveRevocationNotice => {
                guard(n.world_revoked && !n.revocation_pending)?;
                (n.revocation_pending, n.checks) = (true, None);
                n.traffic_live &= self == Bug::RevocationPendingLeaksTraffic;
            }
            PersistRevocationOk => {
                guard(n.revocation_pending)?;
                (n.revocation_pending, n.revoked_persisted, n.store) = (false, true, Store::Empty);
                Self::clear_fleet(n);
            }
            Restart => {
                (n.traffic_live, n.revocation_pending) = (false, false);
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
        Some(())
    }
    fn extra_props(self) -> Props<Self> {
        vec![
            prop!(P[0], |m, s| {
                !m.fleet_active(s)
                    || matches!(s.store, Store::Open { hash }
                        if !s.revocation_pending
                            && s.checks.is_some_and(|c| c.iter().all(|v| v.is_some_and(|u| s.now < u)))
                            && !(s.world_revoked && hash == 1)
                            && !(s.same_epoch_swapped && hash == 2 && s.pairwise_confirmed_mask != 0b11))
            }),
            prop!(P[1], |m, s| {
                !m.fleet_active(s)
                    || !matches!(s.admin, Some(AdminKind::Session { expires_at }) if s.now >= expires_at)
            }),
            prop!(P[2], |s| {
                (!s.invalid_seen || !matches!(s.store, Store::Open { .. }))
                    && (!s.missing_loaded || matches!(s.store, Store::Empty))
            }),
            prop!(P[3], |m, s| {
                !s.traffic_live
                    || (m.fleet_active(s)
                        && !s.revocation_pending
                        && matches!(s.store, Store::Open { .. }))
            }),
            prop!(P[4], |s| (s.peer_epoch_seen & !s.pairwise_confirmed_mask) == 0),
        ]
    }
}
suite_tests!("fleet_authority", [
    PresenceMarksEpochSeen => 4, UnlockClearsInvalid => 2, MissingLoadResurrectsCache => 2,
    UnboundedSessionAdmin => 1, SameEpochSwapKeepsChecks => 0,
    LaggingPeerAloneActivatesRevokedHost => 0, RevocationPendingLeaksTraffic => 3
]);
