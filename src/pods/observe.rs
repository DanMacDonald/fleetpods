use crate::pods::setup::{FollowUp, Place, Setup};
use crate::types::{Address, MonoMs, NoiseMode};

#[derive(Clone, Debug, PartialEq)]
pub enum Observation {
    Bud { bud: crate::pods::setup::Bud, level: u8, charging: bool, place: Option<Place> },
    HeadWear { primary: Option<bool>, secondary: Option<bool> },
    CaseBattery { level: u8, charging: bool },
    Ownership(bool),
    Source { local: bool, kind: u8, remote: Option<Address> },
    Noise(NoiseMode),
    Identity { name: String, model: String },
    Keys { irk: [u8; 16], encryption: [u8; 16] },
    PodPeers { peers: Vec<Address>, owner: Option<Address> },
    PeerName { address: Address, label: String },
    PeerPlaying { address: Address, playing: bool },
    PriorityAcknowledged,
    PeerReconnect(Address),
    Ready,
}

pub fn translate(
    setup: &mut Setup,
    packet: &[u8],
    local: Option<Address>,
    setup_time: Option<MonoMs>,
) -> (Option<FollowUp>, Vec<Observation>) {
    let mut observations = Vec::new();
    if let Some(report) = crate::pods::peer::parse(packet) {
        if let Some(label) = report.name {
            observations.push(Observation::PeerName { address: report.sender, label });
        }
        if let Some(playing) = report.playing {
            observations.push(Observation::PeerPlaying { address: report.sender, playing });
        }
    }
    if crate::pods::setup::priority_acknowledged(packet) {
        observations.push(Observation::PriorityAcknowledged);
    }
    if let Some(peer) = crate::pods::setup::peer_reconnect(packet) {
        observations.push(Observation::PeerReconnect(peer));
    }
    let (follow, events) = setup.observe(packet, local, setup_time);
    observations.extend(events);
    (follow, observations)
}
