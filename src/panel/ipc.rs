use crate::fleet::crypto::SecretText;
use crate::types::{valid_name, Address, Code, EarBehavior, InvitationId, NoiseMode, UnixMs};
use serde_json::Value;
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
        || ["select:", "desktop-activity:", "desktop-idle:"].iter().any(|p| cmd.starts_with(p))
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
    let cmd = match text.split_once(':') {
        Some(("desktop-activity", r)) => r.parse().ok().map(|at| Command::ActivityAt(UnixMs(at))),
        Some(("desktop-idle", r)) => r.split_once(':').and_then(|(i, at)| {
            matches!(i, "0" | "1")
                .then(|| {
                    at.parse().ok().map(|t| Command::DeskIdle { idle: i == "1", at: UnixMs(t) })
                })
                .flatten()
        }),
        Some(("fleet", r)) => Some(Command::Fleet(parse_fleet(r))),
        Some(("adaptive", r)) => r
            .bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| r.parse::<u8>().ok().filter(|&n| n <= 100))
            .flatten()
            .map(Command::Adaptive),
        Some(("select", r)) => Address::parse(r.trim()).map(Command::Select),
        _ => SIMPLE.iter().find(|(w, _, _)| *w == text).map(|(_, _, m)| m()),
    };
    Incoming::Ready(cmd.unwrap_or(Command::Unknown))
}
fn parse_fleet(json: &str) -> Result<FleetCommand, ()> {
    let mut value: Value = serde_json::from_str(json).map_err(|_| ())?;
    let obj = value.as_object_mut().ok_or(())?;
    let mut sec = |k| match obj.remove(k)? {
        Value::String(s) => Some(SecretText::new(s)),
        _ => None,
    };
    let (pw, npw) = (sec("passphrase"), sec("new_passphrase"));
    let s = |k| obj.get(k).and_then(Value::as_str);
    let b = |k, def| obj.get(k).and_then(Value::as_bool).unwrap_or(def);
    let addr = || s("address").and_then(Address::parse);
    let name = || s("name").filter(|n| valid_name(n)).map(str::to_string);
    let id = || s("id").and_then(InvitationId::parse_hex);
    let cmd = (|| match s("action")? {
        "create" => Some(FleetCommand::Create {
            address: addr()?,
            name: name()?,
            passphrase: pw?,
            stay_signed_in: b("stay_signed_in", true),
        }),
        "remove" => Some(FleetCommand::Remove {
            address: addr()?,
            passphrase: pw.filter(|p| !p.is_empty()),
            new_passphrase: npw.filter(|p| !p.is_empty()),
        }),
        "admin_unlock" => Some(FleetCommand::AdminUnlock {
            passphrase: pw?,
            stay_signed_in: b("stay_signed_in", true),
        }),
        "admin_lock" => Some(FleetCommand::AdminLock),
        "change_passphrase" => {
            Some(FleetCommand::ChangePassphrase { passphrase: pw?, new_passphrase: npw? })
        }
        "invite" => Some(FleetCommand::Invite { address: addr()?, name: name()? }),
        "join" => {
            Some(FleetCommand::Join { address: addr()?, name: name()?, leave: b("leave", false) })
        }
        "submit" => Some(FleetCommand::Submit { id: id()?, code: Code::parse(s("code")?)? }),
        "leave_invitation" => Some(FleetCommand::LeaveInvitation { id: id()? }),
        "dismiss" => Some(FleetCommand::Dismiss { id: id()? }),
        "cancel" => Some(FleetCommand::Cancel { id: id()? }),
        _ => None,
    })();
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
