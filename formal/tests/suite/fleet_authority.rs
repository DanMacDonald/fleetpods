//! Stateright model of FleetPods fail-closed authority lifecycle:
//! pairwise confirmation leases, same-epoch roster swaps, session-only admin TTL & teardown,
//! keyring lock/invalid/missing transitions, revocation persistence & restart, and shared-key
//! presence isolation.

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
    /// Pairwise confirmation deadlines for the 2 peers (peer 0 = admin, peer 1 = lagging peer).
    /// `None` means local identity or roster checks were reset and need rebuilding.
    checks: Option<[Option<u8>; 2]>,
    admin: Option<AdminKind>,
    revocation_pending: bool,
    revoked_persisted: bool,
    world_revoked: bool,
    /// Bitmask of peers confirmed via pairwise proof on current roster.
    peer_epoch_seen: u8,
    /// Bitmask of peers actually confirmed pairwise on current roster (ground truth).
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
        let Store::Open { .. } = s.store else { return false };
        let Some(checks) = s.checks else { return false };
        if self.0 == Bug::LaggingPeerAloneActivatesRevokedHost {
            checks.iter().any(|c| c.is_some_and(|until| s.now < until))
        } else {
            checks.iter().all(|c| c.is_some_and(|until| s.now < until))
        }
    }

    fn fleet_active(&self, s: &State) -> bool {
        !s.revocation_pending && self.is_revalidated(s)
    }

    fn admin_unlocked(&self, s: &State) -> bool {
        self.fleet_active(s) && s.admin.is_some()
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
            out.push(Action::ConfirmPeer(0));
            out.push(Action::ConfirmPeer(1));
            out.push(Action::SharedKeyPresence(1));
            if !s.same_epoch_swapped {
                out.push(Action::SameEpochSwap);
            }
            if self.fleet_active(s) && s.admin.is_none() {
                out.push(Action::UnlockSessionAdmin);
                out.push(Action::UnlockPersistedAdmin);
            }
        }
        out.push(Action::Suspend);
        match s.store {
            Store::Open { .. } => {
                out.push(Action::KeyringLock);
                out.push(Action::KeyringMarkInvalid);
            }
            Store::Unavailable { .. } => {
                out.push(Action::KeyringUnlock);
                out.push(Action::KeyringLoadMissing);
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
        let mut next = *s;
        match action {
            Action::Tick => {
                let was_active = self.fleet_active(s);
                next.now += 1;
                if let Some(checks) = &mut next.checks {
                    for slot in checks.iter_mut() {
                        if slot.is_some_and(|until| next.now >= until) {
                            *slot = None;
                        }
                    }
                }
                if was_active && !self.fleet_active(&next) {
                    next.traffic_live = false;
                }
                if self.0 != Bug::UnboundedSessionAdmin {
                    if let Some(AdminKind::Session { expires_at }) = next.admin {
                        if next.now >= expires_at {
                            next.admin = None;
                        }
                    }
                }
            }
            Action::ConfirmPeer(peer) => {
                let Store::Open { hash } = next.store else { return None };
                if next.revocation_pending {
                    return None;
                }
                // Peer 0 (admin) refuses to confirm the pre-revocation roster once world_revoked,
                // and refuses to confirm a same-epoch swap until explicitly confirmed on hash 2.
                if peer == 0 && next.world_revoked && hash == 1 {
                    return None;
                }
                let checks = next.checks.get_or_insert([None, None]);
                checks[peer] = Some(next.now.saturating_add(LEASE_TICKS));
                next.peer_epoch_seen |= 1 << peer;
                next.pairwise_confirmed_mask |= 1 << peer;
                if self.fleet_active(&next) {
                    next.traffic_live = true;
                }
            }
            Action::SharedKeyPresence(peer) => {
                let Store::Open { .. } = next.store else { return None };
                if self.0 == Bug::PresenceMarksEpochSeen {
                    next.peer_epoch_seen |= 1 << peer;
                } else {
                    return None;
                }
            }
            Action::SameEpochSwap => {
                let Store::Open { hash } = next.store else { return None };
                if hash == 2 || next.revocation_pending {
                    return None;
                }
                next.store = Store::Open { hash: 2 };
                next.same_epoch_swapped = true;
                next.peer_epoch_seen = 0;
                next.pairwise_confirmed_mask = 0;
                if self.0 != Bug::SameEpochSwapKeepsChecks {
                    next.checks = None;
                    next.traffic_live = false;
                }
            }
            Action::UnlockSessionAdmin => {
                if !self.fleet_active(&next) {
                    return None;
                }
                next.admin = Some(AdminKind::Session {
                    expires_at: next.now.saturating_add(ADMIN_TTL_TICKS),
                });
            }
            Action::UnlockPersistedAdmin => {
                if !self.fleet_active(&next) {
                    return None;
                }
                next.admin = Some(AdminKind::Persisted);
            }
            Action::Suspend => {
                next.checks = next.checks.map(|_| [None, None]);
                if matches!(next.admin, Some(AdminKind::Session { .. })) {
                    next.admin = None;
                }
                next.traffic_live = false;
            }
            Action::KeyringLock => {
                let Store::Open { hash } = next.store else { return None };
                next.checks = next.checks.map(|_| [None, None]);
                if matches!(next.admin, Some(AdminKind::Session { .. })) {
                    next.admin = None;
                }
                next.traffic_live = false;
                next.store = Store::Unavailable { invalid: false, cached_hash: Some(hash) };
            }
            Action::KeyringMarkInvalid => {
                let cached = match next.store {
                    Store::Open { hash } => Some(hash),
                    Store::Unavailable { cached_hash, .. } => cached_hash,
                    Store::Empty => None,
                };
                next.checks = next.checks.map(|_| [None, None]);
                if matches!(next.admin, Some(AdminKind::Session { .. })) {
                    next.admin = None;
                }
                next.traffic_live = false;
                next.invalid_seen = true;
                next.store = Store::Unavailable { invalid: true, cached_hash: cached };
            }
            Action::KeyringUnlock => {
                let Store::Unavailable { invalid, cached_hash } = next.store else { return None };
                if self.0 == Bug::UnlockClearsInvalid {
                    next.store = match cached_hash {
                        Some(hash) => Store::Open { hash },
                        None => Store::Empty,
                    };
                } else if !invalid {
                    let hash = cached_hash?;
                    next.store = Store::Open { hash };
                } else {
                    return None;
                }
            }
            Action::KeyringLoadMissing => {
                let Store::Unavailable { cached_hash, .. } = next.store else { return None };
                if next.revocation_pending {
                    return None;
                }
                next.missing_loaded = true;
                next.traffic_live = false;
                next.checks = None;
                next.admin = None;
                next.peer_epoch_seen = 0;
                next.pairwise_confirmed_mask = 0;
                if self.0 == Bug::MissingLoadResurrectsCache {
                    next.store = match cached_hash {
                        Some(hash) => Store::Open { hash },
                        None => Store::Empty,
                    };
                } else {
                    next.store = Store::Empty;
                    next.invalid_seen = false;
                }
            }
            Action::WorldRevokeHost => {
                // Ground truth: peer 0 removes this host (creating epoch 2 without this host).
                // On a live lease, authority drops when the lease expires or revocation arrives.
                next.world_revoked = true;
                // Model lease check at boundary: peer 0 is no longer on hash 1.
                if let Some(checks) = &mut next.checks {
                    checks[0] = None;
                }
                if !self.fleet_active(&next) {
                    next.traffic_live = false;
                }
            }
            Action::ReceiveRevocationNotice => {
                if !next.world_revoked || next.revocation_pending {
                    return None;
                }
                next.revocation_pending = true;
                next.checks = None;
                if self.0 != Bug::RevocationPendingLeaksTraffic {
                    next.traffic_live = false;
                }
            }
            Action::PersistRevocationOk => {
                if !next.revocation_pending {
                    return None;
                }
                next.revocation_pending = false;
                next.revoked_persisted = true;
                next.store = Store::Empty;
                next.checks = None;
                next.admin = None;
                next.peer_epoch_seen = 0;
                next.pairwise_confirmed_mask = 0;
                next.traffic_live = false;
            }
            Action::Restart => {
                next.traffic_live = false;
                next.revocation_pending = false;
                next.peer_epoch_seen = 0;
                next.pairwise_confirmed_mask = 0;
                if matches!(next.admin, Some(AdminKind::Session { .. })) {
                    next.admin = None;
                }
                if next.revoked_persisted {
                    next.store = Store::Empty;
                    next.checks = None;
                    next.admin = None;
                } else if let Store::Open { hash } = next.store {
                    next.store = Store::Open { hash };
                    next.checks = Some([None, None]);
                }
            }
        }
        Some(next)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::<Self>::always("active_requires_fresh_unrevoked_exact_roster", |m, s| {
                if !m.fleet_active(s) {
                    return true;
                }
                let Store::Open { hash } = s.store else { return false };
                let all_fresh =
                    s.checks.is_some_and(|c| c.iter().all(|v| v.is_some_and(|u| s.now < u)));
                let not_revoked_old_hash = !(s.world_revoked && hash == 1);
                let swap_reconfirmed =
                    !(s.same_epoch_swapped && hash == 2 && s.pairwise_confirmed_mask != 0b11);
                !s.revocation_pending && all_fresh && not_revoked_old_hash && swap_reconfirmed
            }),
            Property::<Self>::always("session_admin_is_monotonically_bounded", |m, s| {
                if !m.admin_unlocked(s) {
                    return true;
                }
                match s.admin {
                    Some(AdminKind::Session { expires_at }) => s.now < expires_at,
                    Some(AdminKind::Persisted) => true,
                    None => false,
                }
            }),
            Property::<Self>::always(
                "invalid_and_missing_keyring_never_resurrect_fleet",
                |_, s| {
                    let invalid_ok = !s.invalid_seen || !matches!(s.store, Store::Open { .. });
                    let missing_ok = !s.missing_loaded || matches!(s.store, Store::Empty);
                    invalid_ok && missing_ok
                },
            ),
            Property::<Self>::always(
                "no_live_traffic_when_suspended_locked_or_revocation_pending",
                |m, s| {
                    if s.traffic_live {
                        m.fleet_active(s)
                            && !s.revocation_pending
                            && matches!(s.store, Store::Open { .. })
                    } else {
                        true
                    }
                },
            ),
            Property::<Self>::always("shared_key_presence_never_marks_epoch_seen", |_, s| {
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
