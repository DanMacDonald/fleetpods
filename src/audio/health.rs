use crate::audio::route::Graph;
use crate::types::{Address, MonoMs};
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SinkState {
    Running,
    Idle,
    Suspended,
    Invalid,
    Init,
    Unlinked,
    Other(i32),
}

impl SinkState {
    pub const fn from_raw(raw: i32) -> Self {
        match raw {
            0 => Self::Running,
            1 => Self::Idle,
            2 => Self::Suspended,
            -1 => Self::Invalid,
            -2 => Self::Init,
            -3 => Self::Unlinked,
            other => Self::Other(other),
        }
    }

    pub const fn raw(self) -> i32 {
        match self {
            Self::Running => 0,
            Self::Idle => 1,
            Self::Suspended => 2,
            Self::Invalid => -1,
            Self::Init => -2,
            Self::Unlinked => -3,
            Self::Other(other) => other,
        }
    }

    pub const fn is_unhealthy(self) -> bool {
        matches!(self, Self::Unlinked | Self::Init | Self::Invalid | Self::Idle | Self::Suspended)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    pub name: String,
    pub index: u32,
    pub address: Option<Address>,
    pub profile: Option<String>,
    pub state: SinkState,
    pub muted: bool,
    pub volume_percent: f64,
}

#[derive(Default)]
pub struct Health {
    pub outputs: Vec<Output>,
    failed: HashSet<(String, u32)>,
    suspect: Option<(u32, MonoMs)>,
    last_reset: Option<MonoMs>,
}

impl Health {
    pub fn observe(&mut self, outputs: Vec<Output>) {
        self.failed.retain(|(name, index)| {
            outputs
                .iter()
                .any(|o| o.name == *name && o.index == *index && o.state != SinkState::Running)
        });
        for output in &outputs {
            if output.state == SinkState::Unlinked {
                self.failed.insert((output.name.clone(), output.index));
            }
        }
        self.outputs = outputs;
    }

    pub fn failed(&self, address: Address) -> bool {
        self.output(address).is_some_and(|o| self.failed.contains(&(o.name.clone(), o.index)))
    }

    pub fn running(&self, address: Address) -> bool {
        self.output(address).is_some_and(|o| o.state == SinkState::Running)
    }

    pub fn forget_server(&mut self) {
        self.outputs.clear();
        self.failed.clear();
        self.suspect = None;
    }

    pub fn output(&self, address: Address) -> Option<&Output> {
        self.outputs.iter().find(|output| {
            output.address == Some(address)
                && output.profile.as_deref().is_some_and(|p| p.contains("a2dp-sink"))
        })
    }

    pub fn check(
        &mut self,
        address: Option<Address>,
        graph: Option<&Graph>,
        eligible: bool,
        now: MonoMs,
    ) -> Option<Output> {
        let bad = address.and_then(|address| self.output(address)).filter(|output| {
            eligible
                && output.state.is_unhealthy()
                && !output.muted
                && output.volume_percent > 0.0
                && graph.is_some_and(|graph| {
                    graph.streams.iter().any(|stream| {
                        stream.sink == output.name
                            && !stream.corked
                            && !stream.mute
                            && !stream.temporarily_muted
                            && stream.volume > 0.0
                    })
                })
        });
        let Some(output) = bad.cloned() else {
            self.suspect = None;
            return None;
        };
        let since = match self.suspect {
            Some((index, since)) if index == output.index => since,
            _ => {
                self.suspect = Some((output.index, now));
                now
            }
        };
        if now.saturating_since(since) < 3_000
            || self.last_reset.is_some_and(|last| now.saturating_since(last) < 30_000)
        {
            return None;
        }
        Some(output)
    }

    pub fn started(&mut self, now: MonoMs) {
        self.last_reset = Some(now);
        self.suspect = None;
    }
}
