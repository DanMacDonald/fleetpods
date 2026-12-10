use serde_json::Value;

use crate::types::{
    valid_name, Address, Code, EarBehavior, InvitationId, NoiseMode, PlayKind, PlaybackEvent,
    UnixMs,
};

pub const MAX_BYTES: usize = 8192;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FleetCommand {
    Remove { address: Address },
    Invite { address: Address, name: String },
    Join { address: Address, name: String, leave: bool },
    Submit { id: InvitationId, code: Code },
    LeaveInvitation { id: InvitationId },
    Cancel { id: InvitationId },
    Dismiss { id: InvitationId },
    Bad,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Status,
    FleetReset,
    Activity,
    ActivityAt(UnixMs),
    DeskIdle { idle: bool, at: UnixMs },
    Connect,
    AudioReset,
    Disconnect,
    ReconnectPeer,
    Forget,
    Select(Address),
    Reopen,
    Noise(NoiseMode),
    NoiseCycle,
    Ear(EarBehavior),
    Conversation(bool),
    OneBud(bool),
    Adaptive(u8),
    HandoffClaim,
    HandoffRelease,
    ScanPause,
    ScanResume,
    PanelOpen,
    PanelClosed,
    Solo,
    Priority(String),
    Incoming(Result<Value, ()>),
    Fleet(Result<FleetCommand, ()>),
    Playback(Result<PlaybackEvent, ()>),
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Incoming {
    NeedMore,
    TooLarge,
    Ready(Command),
}

pub fn reply_line(text: impl Into<String>) -> Option<String> {
    let mut text = text.into();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    Some(text)
}

type Verb = (&'static str, bool, fn() -> Command);

const SIMPLE: &[Verb] = &[
    ("status", true, || Command::Status),
    ("fleet-reset", true, || Command::FleetReset),
    ("activity", true, || Command::Activity),
    ("connect", true, || Command::Connect),
    ("audio-reset", true, || Command::AudioReset),
    ("disconnect", false, || Command::Disconnect),
    ("reconnect-peer", true, || Command::ReconnectPeer),
    ("forget", false, || Command::Forget),
    ("reopen", true, || Command::Reopen),
    ("noise:off", false, || Command::Noise(NoiseMode::Off)),
    ("noise:anc", false, || Command::Noise(NoiseMode::Anc)),
    ("noise:transparency", false, || Command::Noise(NoiseMode::Transparency)),
    ("noise:adaptive", false, || Command::Noise(NoiseMode::Adaptive)),
    ("noise:cycle", false, || Command::NoiseCycle),
    ("ear:one", false, || Command::Ear(EarBehavior::PauseOne)),
    ("ear:both", false, || Command::Ear(EarBehavior::PauseBoth)),
    ("ear:off", false, || Command::Ear(EarBehavior::Disabled)),
    ("ca:on", false, || Command::Conversation(true)),
    ("ca:off", false, || Command::Conversation(false)),
    ("onebud:on", false, || Command::OneBud(true)),
    ("onebud:off", false, || Command::OneBud(false)),
    ("handoff:claim", true, || Command::HandoffClaim),
    ("handoff:release", true, || Command::HandoffRelease),
    ("scan:pause", true, || Command::ScanPause),
    ("scan:resume", true, || Command::ScanResume),
    ("panel:open", false, || Command::PanelOpen),
    ("panel:closed", false, || Command::PanelClosed),
    ("solo", false, || Command::Solo),
];

pub fn cli_waits(command: &str) -> bool {
    command == "fleet"
        || command.starts_with("select:")
        || command.starts_with("desktop-activity:")
        || command.starts_with("desktop-idle:")
        || SIMPLE.iter().any(|(wire, waits, _)| *wire == command && *waits)
}

pub fn push(bytes: &[u8]) -> Incoming {
    if bytes.len() > MAX_BYTES {
        return Incoming::TooLarge;
    }
    let framed = [
        b"playback:".as_slice(),
        b"priority:",
        b"incoming:",
        b"fleet:",
        b"desktop-activity:",
        b"desktop-idle:",
    ]
    .into_iter()
    .any(|p| bytes.starts_with(p) || p.starts_with(bytes));
    if framed && !bytes.ends_with(b"\n") {
        return Incoming::NeedMore;
    }
    let text = String::from_utf8_lossy(bytes);
    Incoming::Ready(parse_text(text.trim_end_matches('\n')))
}

fn parse_text(text: &str) -> Command {
    if let Some((prefix, rest)) = text.split_once(':') {
        match prefix {
            "desktop-activity" => {
                return rest
                    .parse()
                    .ok()
                    .map_or(Command::Unknown, |at| Command::ActivityAt(UnixMs(at)));
            }
            "desktop-idle" => {
                return rest
                    .split_once(':')
                    .and_then(|(idle, at)| {
                        let idle = match idle {
                            "1" => Some(true),
                            "0" => Some(false),
                            _ => None,
                        }?;
                        Some(Command::DeskIdle { idle, at: UnixMs(at.parse().ok()?) })
                    })
                    .unwrap_or(Command::Unknown);
            }
            "fleet" => return Command::Fleet(parse_fleet(rest)),
            "incoming" => return Command::Incoming(serde_json::from_str(rest).map_err(|_| ())),
            "playback" => return Command::Playback(parse_playback(rest)),
            "adaptive" => {
                return (!rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
                    .then(|| rest.parse::<u8>().ok().filter(|n| *n <= 100))
                    .flatten()
                    .map_or(Command::Unknown, Command::Adaptive);
            }
            "priority" => return Command::Priority(rest.trim().to_string()),
            "select" => {
                return Address::parse(rest.trim()).map_or(Command::Unknown, Command::Select)
            }
            _ => {}
        }
    }
    SIMPLE.iter().find(|(wire, _, _)| *wire == text).map_or(Command::Unknown, |(_, _, make)| make())
}

fn parse_fleet(json: &str) -> Result<FleetCommand, ()> {
    let value: Value = serde_json::from_str(json).map_err(|_| ())?;
    let obj = value.as_object().ok_or(())?;
    let s = |k| obj.get(k).and_then(Value::as_str);
    let action = s("action").unwrap_or("");
    let cmd = match action {
        "remove" => {
            s("address").and_then(Address::parse).map(|address| FleetCommand::Remove { address })
        }
        "invite" | "join" => s("address")
            .and_then(Address::parse)
            .zip(s("name").filter(|n| valid_name(n)))
            .map(|(address, name)| {
                if action == "join" {
                    FleetCommand::Join {
                        address,
                        name: name.to_string(),
                        leave: obj.get("leave").and_then(Value::as_bool).unwrap_or(false),
                    }
                } else {
                    FleetCommand::Invite { address, name: name.to_string() }
                }
            }),
        "submit" => s("id")
            .and_then(InvitationId::parse_hex)
            .zip(s("code").and_then(Code::parse))
            .map(|(id, code)| FleetCommand::Submit { id, code }),
        "cancel" | "dismiss" | "leave_invitation" => {
            s("id").and_then(InvitationId::parse_hex).map(|id| match action {
                "leave_invitation" => FleetCommand::LeaveInvitation { id },
                "dismiss" => FleetCommand::Dismiss { id },
                _ => FleetCommand::Cancel { id },
            })
        }
        _ => None,
    };
    Ok(cmd.unwrap_or(FleetCommand::Bad))
}

fn parse_playback(json: &str) -> Result<PlaybackEvent, ()> {
    let value: Value = serde_json::from_str(json).map_err(|_| ())?;
    let obj = value.as_object().ok_or(())?;
    let s = |k| obj.get(k).and_then(Value::as_str).unwrap_or("");
    let kind = match s("kind") {
        "heartbeat" => Some(PlayKind::Heartbeat),
        "reset" => Some(PlayKind::Reset),
        "play" => Some(PlayKind::Play),
        "pause" => Some(PlayKind::Pause),
        "snapshot" => Some(PlayKind::Snapshot),
        _ => None,
    };
    Ok(PlaybackEvent {
        kind: kind.unwrap_or(PlayKind::Play),
        application: s("application").to_string(),
        time: UnixMs(obj.get("time").and_then(Value::as_u64).unwrap_or(0)),
        player: if kind.is_some() { s("player").to_string() } else { String::new() },
        token: if kind.is_some() { s("token").to_string() } else { String::new() },
        playing: obj.get("playing").and_then(Value::as_bool).unwrap_or(false),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_framing_enforces_size_limit_and_rejects_malformed_inputs() {
        assert_eq!(push(b"fleet:"), Incoming::NeedMore);
        assert_eq!(push(b"desktop-activity:123"), Incoming::NeedMore);
        assert!(matches!(push(b"adaptive:101"), Incoming::Ready(Command::Unknown)));
        assert!(matches!(push(b"adaptive: 5"), Incoming::Ready(Command::Unknown)));
        assert!(matches!(
            push(b"fleet:{}\n"),
            Incoming::Ready(Command::Fleet(Ok(FleetCommand::Bad)))
        ));
        assert!(matches!(push(b"fleet:nope\n"), Incoming::Ready(Command::Fleet(Err(())))));
        assert_eq!(push(&vec![b'x'; 8193]), Incoming::TooLarge);
    }
}
