use crate::fleet::crypto::SecretText;
use crate::types::{valid_name, Address, Code, EarBehavior, InvitationId, NoiseMode, UnixMs};
use serde_json::{Map, Value};
pub const MAX_BYTES: usize = 8192;
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FleetCommand {
    Create { address: Address, name: String, passphrase: SecretText, stay_signed_in: bool },
    Remove { address: Address, passphrase: Option<SecretText>, new_passphrase: Option<SecretText> },
    Invite { address: Address, name: String },
    Join { address: Address, name: String, leave: bool },
    Submit { id: InvitationId, code: Code },
    LeaveInvitation { id: InvitationId },
    Cancel { id: InvitationId },
    Dismiss { id: InvitationId },
    AdminUnlock { passphrase: SecretText, stay_signed_in: bool },
    AdminLock,
    ChangePassphrase { passphrase: SecretText, new_passphrase: SecretText },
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
    Noise(NoiseMode),
    Ear(EarBehavior),
    Conversation(bool),
    OneBud(bool),
    Adaptive(u8),
    HandoffRelease,
    ScanPause,
    ScanResume,
    PanelOpen,
    PanelClosed,
    Fleet(Result<FleetCommand, ()>),
    Unknown,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Incoming {
    NeedMore,
    TooLarge,
    Ready(Command),
}
pub fn reply_line(text: impl Into<String>) -> Option<String> {
    let mut t = text.into();
    if !t.ends_with('\n') {
        t.push('\n');
    }
    Some(t)
}
type SimpleCmd = (&'static str, bool, fn() -> Command);
const SIMPLE: &[SimpleCmd] = &[
    ("status", true, || Command::Status),
    ("fleet-reset", true, || Command::FleetReset),
    ("activity", true, || Command::Activity),
    ("connect", true, || Command::Connect),
    ("audio-reset", true, || Command::AudioReset),
    ("disconnect", false, || Command::Disconnect),
    ("reconnect-peer", true, || Command::ReconnectPeer),
    ("forget", false, || Command::Forget),
    ("noise:off", false, || Command::Noise(NoiseMode::Off)),
    ("noise:anc", false, || Command::Noise(NoiseMode::Anc)),
    ("noise:transparency", false, || Command::Noise(NoiseMode::Transparency)),
    ("noise:adaptive", false, || Command::Noise(NoiseMode::Adaptive)),
    ("ear:one", false, || Command::Ear(EarBehavior::PauseOne)),
    ("ear:both", false, || Command::Ear(EarBehavior::PauseBoth)),
    ("ear:off", false, || Command::Ear(EarBehavior::Disabled)),
    ("ca:on", false, || Command::Conversation(true)),
    ("ca:off", false, || Command::Conversation(false)),
    ("onebud:on", false, || Command::OneBud(true)),
    ("onebud:off", false, || Command::OneBud(false)),
    ("handoff:release", true, || Command::HandoffRelease),
    ("scan:pause", true, || Command::ScanPause),
    ("scan:resume", true, || Command::ScanResume),
    ("panel:open", false, || Command::PanelOpen),
    ("panel:closed", false, || Command::PanelClosed),
];
pub fn cli_waits(cmd: &str) -> bool {
    cmd == "fleet"
        || cmd.starts_with("select:")
        || cmd.starts_with("desktop-activity:")
        || cmd.starts_with("desktop-idle:")
        || SIMPLE.iter().any(|(w, waits, _)| *w == cmd && *waits)
}
pub fn push(bytes: &[u8]) -> Incoming {
    ret!(bytes.len() > MAX_BYTES, Incoming::TooLarge);
    let framed = [b"fleet:".as_slice(), b"desktop-activity:", b"desktop-idle:"]
        .into_iter()
        .any(|p| bytes.starts_with(p) || p.starts_with(bytes));
    ret!(framed && !bytes.ends_with(b"\n"), Incoming::NeedMore);
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim_end_matches('\n');
    if let Some((prefix, rest)) = text.split_once(':') {
        let parsed = match prefix {
            "desktop-activity" => rest.parse().ok().map(|at| Command::ActivityAt(UnixMs(at))),
            "desktop-idle" => rest.split_once(':').and_then(|(idle, at)| {
                let idle = match idle {
                    "1" => true,
                    "0" => false,
                    _ => return None,
                };
                Some(Command::DeskIdle { idle, at: UnixMs(at.parse().ok()?) })
            }),
            "fleet" => Some(Command::Fleet(parse_fleet(rest))),
            "adaptive" => (!rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
                .then(|| rest.parse::<u8>().ok().filter(|n| *n <= 100))
                .flatten()
                .map(Command::Adaptive),
            "select" => Address::parse(rest.trim()).map(Command::Select),
            _ => None,
        };
        ret!(
            matches!(prefix, "desktop-activity" | "desktop-idle" | "fleet" | "adaptive" | "select"),
            Incoming::Ready(parsed.unwrap_or(Command::Unknown))
        );
    }
    Incoming::Ready(
        SIMPLE.iter().find(|(w, _, _)| *w == text).map_or(Command::Unknown, |(_, _, m)| m()),
    )
}
fn take_secret(obj: &mut Map<String, Value>, key: &str) -> Option<SecretText> {
    match obj.remove(key)? {
        Value::String(s) => Some(SecretText::new(s)),
        _ => None,
    }
}
fn parse_fleet(json: &str) -> Result<FleetCommand, ()> {
    let mut value: Value = serde_json::from_str(json).map_err(|_| ())?;
    let obj = value.as_object_mut().ok_or(())?;
    let (pw, npw) = (take_secret(obj, "passphrase"), take_secret(obj, "new_passphrase"));
    let s = |k| obj.get(k).and_then(Value::as_str);
    let b = |k, def| obj.get(k).and_then(Value::as_bool).unwrap_or(def);
    let addr = || s("address").and_then(Address::parse);
    let name = || s("name").filter(|n| valid_name(n)).map(str::to_string);
    let id = || s("id").and_then(InvitationId::parse_hex);
    let action = s("action").unwrap_or("");
    let cmd = match action {
        "create" => {
            addr().zip(name()).zip(pw).map(|((address, name), passphrase)| FleetCommand::Create {
                address,
                name,
                passphrase,
                stay_signed_in: b("stay_signed_in", true),
            })
        }
        "remove" => addr().map(|address| FleetCommand::Remove {
            address,
            passphrase: pw.filter(|p| !p.is_empty()),
            new_passphrase: npw.filter(|p| !p.is_empty()),
        }),
        "admin_unlock" => pw.map(|passphrase| FleetCommand::AdminUnlock {
            passphrase,
            stay_signed_in: b("stay_signed_in", true),
        }),
        "admin_lock" => Some(FleetCommand::AdminLock),
        "change_passphrase" => pw.zip(npw).map(|(passphrase, new_passphrase)| {
            FleetCommand::ChangePassphrase { passphrase, new_passphrase }
        }),
        "invite" | "join" => addr().zip(name()).map(|(address, name)| {
            if action == "join" {
                FleetCommand::Join { address, name, leave: b("leave", false) }
            } else {
                FleetCommand::Invite { address, name }
            }
        }),
        "submit" => id()
            .zip(s("code").and_then(Code::parse))
            .map(|(id, code)| FleetCommand::Submit { id, code }),
        "cancel" | "dismiss" | "leave_invitation" => id().map(|id| match action {
            "leave_invitation" => FleetCommand::LeaveInvitation { id },
            "dismiss" => FleetCommand::Dismiss { id },
            _ => FleetCommand::Cancel { id },
        }),
        _ => None,
    };
    Ok(cmd.unwrap_or(FleetCommand::Bad))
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
        let secret_cmd =
            push(b"fleet:{\"action\":\"admin_unlock\",\"passphrase\":\"my-super-secret\"}\n");
        assert!(!format!("{secret_cmd:?}").contains("my-super-secret"));
    }
}
