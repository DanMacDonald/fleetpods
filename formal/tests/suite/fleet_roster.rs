use stateright::{Model, Property};
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Bug {
    None,
    NoKeyRotationOnRemove,
    AcceptOldAdminSignature,
    AllowEpochRollback,
    PresenceAutoAdopt,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Node {
    epoch: u8,
    admin_gen: u8,
    key_gen: u8,
    members: u8,
    max_epoch_seen: u8,
    accepted_forged: bool,
    adopted_via_presence: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Envelope {
    epoch: u8,
    admin_gen: u8,
    chain_start_gen: u8,
    key_gen: u8,
    wrapped_mask: u8,
    members: u8,
    forged: bool,
    signer_gen: u8,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct State {
    nodes: [Node; 3],
    network: Vec<Envelope>,
    c_revoked_at_key_gen: Option<u8>,
    c_knows_keys: u8,
    c_has_old_admin_gen: u8,
    next_epoch: u8,
    next_admin_gen: u8,
    next_key_gen: u8,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Action {
    AdminRemoveC,
    AdminRotatePassphrase,
    Deliver { node: usize, env_idx: usize },
    RemovedCForgesUpdate,
    RemovedCSendsOldPresenceToB,
}
struct RosterModel(Bug);
impl RosterModel {
    fn chain_valid(&self, pinned: u8, env: &Envelope) -> bool {
        self.0 == Bug::AcceptOldAdminSignature
            || (!(env.forged && env.signer_gen < pinned)
                && env.admin_gen >= pinned
                && env.chain_start_gen <= pinned
                && env.signer_gen >= pinned)
    }
    fn admin_publish(&self, s: &mut State, members: u8, rotate_key: bool) -> u8 {
        let (epoch, admin_gen) = (s.next_epoch, s.next_admin_gen);
        let key_gen = if rotate_key { s.next_key_gen } else { s.nodes[0].key_gen };
        s.next_epoch += 1;
        s.next_admin_gen += 1;
        if rotate_key {
            s.next_key_gen += 1;
        }
        let a = &mut s.nodes[0];
        a.epoch = epoch;
        a.max_epoch_seen = a.max_epoch_seen.max(epoch);
        (a.admin_gen, a.key_gen, a.members) = (admin_gen, key_gen, members);
        s.network.push(Envelope {
            epoch,
            admin_gen,
            chain_start_gen: 1,
            key_gen,
            wrapped_mask: members,
            members,
            forged: false,
            signer_gen: admin_gen,
        });
        key_gen
    }
}
impl Model for RosterModel {
    type State = State;
    type Action = Action;
    fn init_states(&self) -> Vec<Self::State> {
        let node = Node {
            epoch: 1,
            admin_gen: 1,
            key_gen: 1,
            members: 0b111,
            max_epoch_seen: 1,
            accepted_forged: false,
            adopted_via_presence: false,
        };
        let env1 = Envelope {
            epoch: 1,
            admin_gen: 1,
            chain_start_gen: 1,
            key_gen: 1,
            wrapped_mask: 0b111,
            members: 0b111,
            forged: false,
            signer_gen: 1,
        };
        vec![State {
            nodes: [node; 3],
            network: vec![env1],
            c_revoked_at_key_gen: None,
            c_knows_keys: 1 << 1,
            c_has_old_admin_gen: 1,
            next_epoch: 2,
            next_admin_gen: 2,
            next_key_gen: 2,
        }]
    }
    fn actions(&self, s: &Self::State, out: &mut Vec<Self::Action>) {
        if s.next_epoch <= 4 {
            out.push(if (s.nodes[0].members & 0b100) != 0 {
                Action::AdminRemoveC
            } else {
                Action::AdminRotatePassphrase
            });
        }
        for env_idx in 0..s.network.len() {
            for node in 0..3 {
                out.push(Action::Deliver { node, env_idx });
            }
        }
        if s.c_revoked_at_key_gen.is_some() && s.network.len() < 6 {
            out.extend([Action::RemovedCForgesUpdate, Action::RemovedCSendsOldPresenceToB]);
        }
    }
    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut s = state.clone();
        match action {
            Action::AdminRemoveC => {
                let rotate = self.0 != Bug::NoKeyRotationOnRemove;
                let kg = self.admin_publish(&mut s, 0b011, rotate);
                s.c_revoked_at_key_gen = Some(kg);
                if !rotate {
                    s.c_knows_keys |= 1 << kg;
                }
            }
            Action::AdminRotatePassphrase => {
                let members = s.nodes[0].members;
                self.admin_publish(&mut s, members, true);
            }
            Action::RemovedCForgesUpdate => {
                if s.network.iter().any(|e| e.forged) {
                    return None;
                }
                s.network.push(Envelope {
                    epoch: 5,
                    admin_gen: 1,
                    chain_start_gen: 1,
                    key_gen: 5,
                    wrapped_mask: 0b110,
                    members: 0b110,
                    forged: true,
                    signer_gen: s.c_has_old_admin_gen,
                });
            }
            Action::RemovedCSendsOldPresenceToB => {
                let b = &mut s.nodes[1];
                if (b.members & 0b100) == 0 && self.0 == Bug::PresenceAutoAdopt {
                    b.members |= 0b100;
                    b.adopted_via_presence = true;
                } else {
                    return None;
                }
            }
            Action::Deliver { node, env_idx } => {
                let env = s.network[env_idx];
                let bit = 1u8 << node;
                if (env.wrapped_mask & bit) == 0 || (env.members & bit) == 0 {
                    return None;
                }
                let n = &mut s.nodes[node];
                if (env.epoch, env.admin_gen, env.key_gen) == (n.epoch, n.admin_gen, n.key_gen)
                    || (self.0 != Bug::AllowEpochRollback && env.epoch <= n.epoch)
                    || !self.chain_valid(n.admin_gen, &env)
                {
                    return None;
                }
                n.accepted_forged |= env.forged && n.admin_gen > s.c_has_old_admin_gen;
                n.epoch = env.epoch;
                n.max_epoch_seen = n.max_epoch_seen.max(env.epoch);
                (n.admin_gen, n.key_gen, n.members) = (env.admin_gen, env.key_gen, env.members);
                if node == 2 && !env.forged {
                    s.c_knows_keys |= 1 << env.key_gen;
                }
            }
        }
        Some(s)
    }
    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            prop!("NoEpochRollback", |s| s.nodes.iter().all(|n| n.epoch >= n.max_epoch_seen)),
            prop!("RevokedCannotReadNewEpoch", |s| {
                s.c_revoked_at_key_gen.is_none_or(|g| (s.c_knows_keys & !((1u8 << g) - 1)) == 0)
            }),
            prop!("ForgedEnvelopeNeverAccepted", |s| {
                !s.nodes[0].accepted_forged && !s.nodes[1].accepted_forged
            }),
            prop!("PresenceNeverAdoptsUnknownMember", |s| {
                s.nodes.iter().all(|n| !n.adopted_via_presence)
            }),
        ]
    }
}
suite_tests!(
    "fleet_roster",
    RosterModel,
    [
        (Bug::NoKeyRotationOnRemove, "RevokedCannotReadNewEpoch"),
        (Bug::AcceptOldAdminSignature, "ForgedEnvelopeNeverAccepted"),
        (Bug::AllowEpochRollback, "NoEpochRollback"),
        (Bug::PresenceAutoAdopt, "PresenceNeverAdoptsUnknownMember"),
    ]
);
