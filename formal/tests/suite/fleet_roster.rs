use super::{guard, Props, Spec};
const P: &[&str] = &[
    "NoEpochRollback",
    "RevokedCannotReadNewEpoch",
    "ForgedEnvelopeNeverAccepted",
    "PresenceNeverAdoptsUnknownMember",
];
bugs!(NoKeyRotationOnRemove, AcceptOldAdminSignature, AllowEpochRollback, PresenceAutoAdopt);
state! { #[derive(Copy)] Node {
    epoch: u8, admin_gen: u8, key_gen: u8, members: u8, max_epoch_seen: u8,
    accepted_forged: bool, adopted_via_presence: bool,
}}
state! { #[derive(Copy)] Envelope {
    epoch: u8, admin_gen: u8, chain_start_gen: u8, key_gen: u8,
    wrapped_mask: u8, members: u8, forged: bool, signer_gen: u8,
}}
state!(State {
    nodes: [Node; 3], network: Vec<Envelope>, c_revoked_at_key_gen: Option<u8>,
    c_knows_keys: u8, c_has_old_admin_gen: u8, next_epoch: u8, next_admin_gen: u8, next_key_gen: u8,
});
acts!(#[derive(Copy)] Action {
    AdminRemoveC, AdminRotatePassphrase, Deliver { node: usize, env_idx: usize },
    RemovedCForgesUpdate, RemovedCSendsOldPresenceToB,
});
fn env([epoch, admin_gen, key_gen, members, signer_gen]: [u8; 5], forged: bool) -> Envelope {
    Envelope {
        epoch,
        admin_gen,
        chain_start_gen: 1,
        key_gen,
        wrapped_mask: members,
        members,
        forged,
        signer_gen,
    }
}
impl Bug {
    fn chain_valid(self, pinned: u8, env: &Envelope) -> bool {
        self == Bug::AcceptOldAdminSignature
            || (!(env.forged && env.signer_gen < pinned)
                && env.admin_gen >= pinned
                && env.chain_start_gen <= pinned
                && env.signer_gen >= pinned)
    }
    fn admin_publish(self, s: &mut State, members: u8, rotate_key: bool) -> u8 {
        let (epoch, admin_gen) = (s.next_epoch, s.next_admin_gen);
        let key_gen = if rotate_key { s.next_key_gen } else { s.nodes[0].key_gen };
        (s.next_epoch, s.next_admin_gen) = (epoch + 1, admin_gen + 1);
        s.next_key_gen += u8::from(rotate_key);
        let a = &mut s.nodes[0];
        a.epoch = epoch;
        a.max_epoch_seen = a.max_epoch_seen.max(epoch);
        (a.admin_gen, a.key_gen, a.members) = (admin_gen, key_gen, members);
        s.network.push(env([epoch, admin_gen, key_gen, members, admin_gen], false));
        key_gen
    }
}
impl Spec for Bug {
    type State = State;
    type Action = Action;
    fn init(self) -> Vec<State> {
        let n = Node {
            epoch: 1,
            admin_gen: 1,
            key_gen: 1,
            members: 7,
            max_epoch_seen: 1,
            ..Node::default()
        };
        vec![State {
            nodes: [n; 3],
            network: vec![env([1, 1, 1, 7, 1], false)],
            c_knows_keys: 1 << 1,
            c_has_old_admin_gen: 1,
            next_epoch: 2,
            next_admin_gen: 2,
            next_key_gen: 2,
            ..Default::default()
        }]
    }
    fn actions(self, s: &State, out: &mut Vec<Action>) {
        use Action::*;
        push_if!(out,
            s.next_epoch <= 4 => if (s.nodes[0].members & 0b100) != 0 { AdminRemoveC } else { AdminRotatePassphrase },
            s.c_revoked_at_key_gen.is_some() && s.network.len() < 6 => [RemovedCForgesUpdate, RemovedCSendsOldPresenceToB],
        );
        out.extend(
            (0..s.network.len())
                .flat_map(|env_idx| (0..3).map(move |node| Deliver { node, env_idx })),
        );
    }
    fn step(self, s: &mut State, action: Action) -> Option<()> {
        use Action::*;
        match action {
            AdminRemoveC => {
                let rotate = self != Bug::NoKeyRotationOnRemove;
                let kg = self.admin_publish(s, 0b011, rotate);
                s.c_revoked_at_key_gen = Some(kg);
                if !rotate {
                    s.c_knows_keys |= 1 << kg;
                }
            }
            AdminRotatePassphrase => {
                let members = s.nodes[0].members;
                self.admin_publish(s, members, true);
            }
            RemovedCForgesUpdate => {
                guard(!s.network.iter().any(|e| e.forged))?;
                s.network.push(env([5, 1, 5, 0b110, s.c_has_old_admin_gen], true));
            }
            RemovedCSendsOldPresenceToB => {
                let b = &mut s.nodes[1];
                guard((b.members & 0b100) == 0 && self == Bug::PresenceAutoAdopt)?;
                b.members |= 0b100;
                b.adopted_via_presence = true;
            }
            Deliver { node, env_idx } => {
                let env = s.network[env_idx];
                let bit = 1u8 << node;
                guard((env.wrapped_mask & bit) != 0 && (env.members & bit) != 0)?;
                let n = &mut s.nodes[node];
                guard(
                    (env.epoch, env.admin_gen, env.key_gen) != (n.epoch, n.admin_gen, n.key_gen)
                        && (self == Bug::AllowEpochRollback || env.epoch > n.epoch)
                        && self.chain_valid(n.admin_gen, &env),
                )?;
                n.accepted_forged |= env.forged && n.admin_gen > s.c_has_old_admin_gen;
                n.epoch = env.epoch;
                n.max_epoch_seen = n.max_epoch_seen.max(env.epoch);
                (n.admin_gen, n.key_gen, n.members) = (env.admin_gen, env.key_gen, env.members);
                if node == 2 && !env.forged {
                    s.c_knows_keys |= 1 << env.key_gen;
                }
            }
        }
        Some(())
    }
    fn extra_props(self) -> Props<Self> {
        vec![
            prop!(P[0], |s| s.nodes.iter().all(|n| n.epoch >= n.max_epoch_seen)),
            prop!(P[1], |s| {
                s.c_revoked_at_key_gen.is_none_or(|g| (s.c_knows_keys & !((1u8 << g) - 1)) == 0)
            }),
            prop!(P[2], |s| !s.nodes[0].accepted_forged && !s.nodes[1].accepted_forged),
            prop!(P[3], |s| s.nodes.iter().all(|n| !n.adopted_via_presence)),
        ]
    }
}
suite_tests!("fleet_roster", [
    NoKeyRotationOnRemove => 1, AcceptOldAdminSignature => 2,
    AllowEpochRollback => 0, PresenceAutoAdopt => 3
]);
