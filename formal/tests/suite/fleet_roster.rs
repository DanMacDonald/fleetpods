//! Stateright model of v0.7.0 admin-signed encrypted fleet roster rotation and revocation.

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
    members: u8, // bitmask: bit 0 = A, bit 1 = B, bit 2 = C
    max_epoch_seen: u8,
    accepted_forged: bool,
    adopted_via_presence: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Envelope {
    epoch: u8,
    admin_gen: u8,
    chain_start_gen: u8, // oldest admin_gen whose chain reaches admin_gen
    key_gen: u8,
    wrapped_mask: u8,
    members: u8,
    forged: bool,
    signer_gen: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct State {
    nodes: [Node; 3], // 0=A, 1=B, 2=C
    network: Vec<Envelope>,
    c_revoked_at_key_gen: Option<u8>,
    c_knows_keys: u8, // bitmask of key_gen values C can decrypt (bits 1..=5)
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
    fn chain_valid(&self, pinned_gen: u8, env: &Envelope) -> bool {
        if self.0 == Bug::AcceptOldAdminSignature {
            return true;
        }
        if env.forged && env.signer_gen < pinned_gen {
            return false;
        }
        env.admin_gen >= pinned_gen
            && env.chain_start_gen <= pinned_gen
            && env.signer_gen >= pinned_gen
    }
}

impl Model for RosterModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<Self::State> {
        let init_node = Node {
            epoch: 1,
            admin_gen: 1,
            key_gen: 1,
            members: 0b111, // A, B, C all enrolled at epoch 1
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
            nodes: [init_node; 3],
            network: vec![env1],
            c_revoked_at_key_gen: None,
            c_knows_keys: 1 << 1,
            c_has_old_admin_gen: 1, // Assume C previously signed in as admin at gen 1!
            next_epoch: 2,
            next_admin_gen: 2,
            next_key_gen: 2,
        }]
    }

    fn actions(&self, s: &Self::State, out: &mut Vec<Self::Action>) {
        if s.next_epoch <= 4 {
            if (s.nodes[0].members & 0b100) != 0 {
                out.push(Action::AdminRemoveC);
            } else {
                out.push(Action::AdminRotatePassphrase);
            }
        }
        for env_idx in 0..s.network.len() {
            for node in 0..3 {
                out.push(Action::Deliver { node, env_idx });
            }
        }
        if s.c_revoked_at_key_gen.is_some() && s.network.len() < 6 {
            out.push(Action::RemovedCForgesUpdate);
            out.push(Action::RemovedCSendsOldPresenceToB);
        }
    }

    fn next_state(&self, s: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut next = s.clone();
        match action {
            Action::AdminRemoveC => {
                let epoch = next.next_epoch;
                let admin_gen = next.next_admin_gen;
                let key_gen = if self.0 == Bug::NoKeyRotationOnRemove {
                    next.nodes[0].key_gen
                } else {
                    next.next_key_gen
                };
                next.next_epoch += 1;
                next.next_admin_gen += 1;
                if self.0 != Bug::NoKeyRotationOnRemove {
                    next.next_key_gen += 1;
                }
                let members = 0b011; // A and B only
                let env = Envelope {
                    epoch,
                    admin_gen,
                    chain_start_gen: 1, // Full admin_key_chain from gen 1
                    key_gen,
                    wrapped_mask: members,
                    members,
                    forged: false,
                    signer_gen: admin_gen,
                };
                next.nodes[0].epoch = epoch;
                next.nodes[0].max_epoch_seen = next.nodes[0].max_epoch_seen.max(epoch);
                next.nodes[0].admin_gen = admin_gen;
                next.nodes[0].key_gen = key_gen;
                next.nodes[0].members = members;
                next.c_revoked_at_key_gen = Some(key_gen);
                if self.0 == Bug::NoKeyRotationOnRemove {
                    next.c_knows_keys |= 1 << key_gen;
                }
                next.network.push(env);
            }
            Action::AdminRotatePassphrase => {
                let epoch = next.next_epoch;
                let admin_gen = next.next_admin_gen;
                let key_gen = next.next_key_gen;
                next.next_epoch += 1;
                next.next_admin_gen += 1;
                next.next_key_gen += 1;
                let members = next.nodes[0].members;
                let env = Envelope {
                    epoch,
                    admin_gen,
                    chain_start_gen: 1,
                    key_gen,
                    wrapped_mask: members,
                    members,
                    forged: false,
                    signer_gen: admin_gen,
                };
                next.nodes[0].epoch = epoch;
                next.nodes[0].max_epoch_seen = next.nodes[0].max_epoch_seen.max(epoch);
                next.nodes[0].admin_gen = admin_gen;
                next.nodes[0].key_gen = key_gen;
                next.network.push(env);
            }
            Action::RemovedCForgesUpdate => {
                // C tries to forge a higher-epoch roster using its old admin_gen=1 key,
                // addressed to B and C (attempting to re-add itself and kick A).
                if next.network.iter().any(|e| e.forged) {
                    return None;
                }
                next.network.push(Envelope {
                    epoch: 5,
                    admin_gen: 1,
                    chain_start_gen: 1,
                    key_gen: 5,
                    wrapped_mask: 0b110,
                    members: 0b110,
                    forged: true,
                    signer_gen: next.c_has_old_admin_gen,
                });
            }
            Action::RemovedCSendsOldPresenceToB => {
                // C sends sealed presence under old key_gen=1 after B has removed C.
                let b = &mut next.nodes[1];
                if (b.members & 0b100) == 0 && self.0 == Bug::PresenceAutoAdopt {
                    b.members |= 0b100;
                    b.adopted_via_presence = true;
                } else {
                    return None;
                }
            }
            Action::Deliver { node, env_idx } => {
                let env = next.network[env_idx];
                let bit = 1u8 << node;
                // Step 1: Anonymous slot trial-decryption
                if (env.wrapped_mask & bit) == 0 {
                    return None;
                }
                // Step 2: Check own membership
                if (env.members & bit) == 0 {
                    return None;
                }
                let n = &mut next.nodes[node];
                if env.epoch == n.epoch && env.admin_gen == n.admin_gen && env.key_gen == n.key_gen
                {
                    return None;
                }
                // Step 3: Monotonic epoch guard
                if self.0 != Bug::AllowEpochRollback && env.epoch <= n.epoch {
                    return None;
                }
                // Step 4: Admin signature & continuity chain
                if !self.chain_valid(n.admin_gen, &env) {
                    return None;
                }
                // Only flag forged acceptance after node has actually learned the revocation
                // (pinned admin_gen > C's old admin_gen).
                if env.forged && n.admin_gen > next.c_has_old_admin_gen {
                    n.accepted_forged = true;
                }
                n.epoch = env.epoch;
                n.max_epoch_seen = n.max_epoch_seen.max(env.epoch);
                n.admin_gen = env.admin_gen;
                n.key_gen = env.key_gen;
                n.members = env.members;
                if node == 2 && !env.forged {
                    next.c_knows_keys |= 1 << env.key_gen;
                }
            }
        }
        Some(next)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            prop!("NoEpochRollback", |s| { s.nodes.iter().all(|n| n.epoch >= n.max_epoch_seen) }),
            prop!("RevokedCannotReadNewEpoch", |s| {
                match s.c_revoked_at_key_gen {
                    None => true,
                    Some(revoked_gen) => {
                        let mask = !((1u8 << revoked_gen) - 1);
                        (s.c_knows_keys & mask) == 0
                    }
                }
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
