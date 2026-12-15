use super::crypto::{fresh_within, FleetKeys, Reader, ROUTE_DOMAIN};
use super::presence::SKEW_MS;
use crate::types::{Address, UnixMs};
pub const VERSION: u8 = 5;
pub const PACKET_LEN: usize = 111;
pub const LIFETIME_MS: u64 = 30_000;
pub const RETRY_MS: u64 = 1_500;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Request = 1,
    Admission = 2,
    Connection = 3,
    Complete = 4,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Answer {
    Ok = 0,
    Busy = 1,
    Unavailable = 2,
    RosterChanged = 3,
    WriteFailed = 4,
    TimedOut = 5,
    ConnectionFailed = 6,
    VerifyConnection = 7,
}
impl Answer {
    pub fn text(self) -> &'static str {
        const S: [&str; 8] = [
            "ok",
            "peer_busy",
            "control_unavailable",
            "roster_changed",
            "priority_write_failed",
            "timed_out",
            "connection_failed",
            "verify_connection",
        ];
        S[self as usize]
    }
}
#[derive(Clone)]
pub struct Message {
    pub kind: Kind,
    pub result: Answer,
    pub source: Address,
    pub target: Address,
    pub source_session: [u8; 16],
    pub target_session: [u8; 16],
    pub sequence: u64,
    pub transaction: [u8; 8],
    pub sent: UnixMs,
    pub accessory: Address,
    pub retain: Option<Address>,
}
pub fn advertise(m: &Message, keys: &FleetKeys) -> Option<Vec<u8>> {
    valid_message(m).then(|| {
        let body = [
            &[m.kind as u8, m.result as u8][..],
            &m.source.bytes(),
            &m.target.bytes(),
            &m.source_session,
            &m.target_session,
            &m.sequence.to_be_bytes(),
            &m.transaction,
            &m.sent.0.to_be_bytes(),
            &m.accessory.bytes(),
            &m.retain.map_or([0; 6], Address::bytes),
        ]
        .concat();
        keys.seal(VERSION, ROUTE_DOMAIN, &body)
    })?
}
pub fn read(packet: &[u8], keys: &FleetKeys) -> Option<Message> {
    use Answer::*;
    const KINDS: [Kind; 4] = [Kind::Request, Kind::Admission, Kind::Connection, Kind::Complete];
    const ANSWERS: [Answer; 8] = [
        Ok,
        Busy,
        Unavailable,
        RosterChanged,
        WriteFailed,
        TimedOut,
        ConnectionFailed,
        VerifyConnection,
    ];
    let body = keys.open_fixed(VERSION, PACKET_LEN - 29, ROUTE_DOMAIN, packet)?;
    let mut r = Reader::new(&body);
    let m = Message {
        kind: *KINDS.get(usize::from(r.u8()?.checked_sub(1)?))?,
        result: *ANSWERS.get(usize::from(r.u8()?))?,
        source: r.addr()?,
        target: r.addr()?,
        source_session: r.take::<16>()?,
        target_session: r.take::<16>()?,
        sequence: r.u64()?,
        transaction: r.take::<8>()?,
        sent: r.unix()?,
        accessory: r.addr()?,
        retain: r.opt_addr()?,
    };
    valid_message(&m).then_some(m)
}
pub fn fresh(sent: UnixMs, now: UnixMs) -> bool {
    fresh_within(sent, now, SKEW_MS, LIFETIME_MS, true)
}
fn valid_message(m: &Message) -> bool {
    ret!(
        m.source == m.target
            || m.accessory == m.source
            || m.accessory == m.target
            || m.source_session == [0; 16]
            || m.target_session == [0; 16]
            || m.sequence == 0
            || m.sent.0 == 0
            || (m.result == Answer::VerifyConnection && m.kind != Kind::Admission)
            || (m.kind == Kind::Request && m.result != Answer::Ok),
        false
    );
    match m.retain {
        None => {
            m.kind == Kind::Request
                || (m.kind == Kind::Admission
                    && !matches!(m.result, Answer::Ok | Answer::VerifyConnection))
        }
        Some(ret) => {
            ret != m.accessory
                && ret
                    != if matches!(m.kind, Kind::Request | Kind::Connection) {
                        m.source
                    } else {
                        m.target
                    }
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Phase {
    #[default]
    Idle,
    WaitingAdmission,
    Admitting,
    Connecting,
    WaitingConnection,
    WaitingCompletion,
    Success,
    Failed,
}
impl Phase {
    pub fn wire(self) -> &'static str {
        const S: [&str; 8] = [
            "idle",
            "waiting_admission",
            "admitting",
            "connecting",
            "waiting_connection",
            "waiting_completion",
            "success",
            "failed",
        ];
        S[self as usize]
    }
    pub fn busy(self) -> bool {
        !matches!(self, Self::Idle | Self::Success | Self::Failed)
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Intent {
    #[default]
    None,
    Claim,
    Release,
}
impl Intent {
    pub fn wire(self) -> &'static str {
        ["none", "claim", "release"][self as usize]
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    Sent { tx: u64 },
    Duplicate,
    Busy,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Outcome {
    pub at: UnixMs,
    pub result: &'static str,
    pub peer: Address,
    pub retain: Option<Address>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Routing {
    pub phase: Phase,
    pub tx: u64,
    next_tx: u64,
    pub peer: Option<Address>,
    pub retain: Option<Address>,
    pub error: &'static str,
    pub outcome: Option<Outcome>,
}
impl Routing {
    fn begin(&mut self, peer: Address, tx: u64, phase: Phase) {
        (self.tx, self.peer, self.retain, self.phase, self.error) =
            (tx, Some(peer), None, phase, "");
    }
    pub fn clear_failed(&mut self) {
        if self.phase == Phase::Failed {
            (self.phase, self.error, self.peer, self.retain) = (Phase::Idle, "", None, None);
        }
    }
    pub fn restart(&mut self) {
        self.tx = self.tx.wrapping_add(1);
        if self.phase.busy() {
            (self.phase, self.error) = (Phase::Failed, "interrupted");
        }
    }
    pub fn start(&mut self, peer: Address) -> Start {
        ret!(
            self.phase.busy(),
            if self.peer == Some(peer) { Start::Duplicate } else { Start::Busy }
        );
        self.next_tx += 1;
        let tx = self.next_tx;
        self.begin(peer, tx, Phase::WaitingAdmission);
        Start::Sent { tx }
    }
    pub fn accept_request(&mut self, peer: Address, tx: u64) -> bool {
        ret!(self.phase.busy(), false);
        self.next_tx = self.next_tx.max(tx);
        self.begin(peer, tx, Phase::Admitting);
        true
    }
    pub fn grant(&mut self, tx: u64, retain: Option<Address>) -> bool {
        (tx == self.tx && self.phase == Phase::Admitting)
            .then(|| (self.retain, self.phase) = (retain, Phase::WaitingConnection))
            .is_some()
    }
    pub fn peer_busy(&mut self, tx: u64) -> bool {
        (tx == self.tx && self.phase == Phase::WaitingAdmission)
            .then(|| self.error = "peer_busy")
            .is_some()
    }
    pub fn admit(&mut self, tx: u64, retain: Option<Address>) -> bool {
        (tx == self.tx && self.phase == Phase::WaitingAdmission)
            .then(|| (self.retain, self.phase) = (retain, Phase::Connecting))
            .is_some()
    }
    pub fn note_connecting(&mut self, tx: u64) -> bool {
        (tx == self.tx && matches!(self.phase, Phase::Connecting | Phase::WaitingCompletion))
            .then(|| self.phase = Phase::WaitingCompletion)
            .is_some()
    }
    pub fn complete(&mut self, tx: u64, alongside: bool, at: UnixMs) -> bool {
        let (true, Some(peer)) = (tx == self.tx && self.phase.busy(), self.peer) else {
            return false;
        };
        let helper = matches!(self.phase, Phase::Admitting | Phase::WaitingConnection);
        let result = match (helper, alongside) {
            (true, true) => "admitted_alongside",
            (true, false) => "admitted",
            (false, true) => "joined_alongside",
            (false, false) => "joined",
        };
        (self.phase, self.error) = (Phase::Success, "");
        self.outcome = Some(Outcome { at, result, peer, retain: self.retain });
        true
    }
    pub fn fail(&mut self, tx: u64, reason: &'static str, at: UnixMs) -> bool {
        let ok = matches!(
            self.phase,
            Phase::WaitingAdmission | Phase::Admitting | Phase::WaitingConnection
        );
        let (true, Some(peer)) = (tx == self.tx && ok, self.peer) else { return false };
        (self.phase, self.error) = (Phase::Failed, reason);
        self.outcome = Some(Outcome { at, result: reason, peer, retain: self.retain });
        true
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn addr(b: u8) -> Address {
        Address::new([b, 0, 0, 0, 0, 1]).unwrap()
    }
    #[test]
    fn route_aead_round_trip_tamper_and_retain_guard() {
        let (keys, other) = (
            FleetKeys { id: [3; 16], key: [0x11; 32] },
            FleetKeys { id: [3; 16], key: [0x22; 32] },
        );
        let req = Message {
            kind: Kind::Request,
            result: Answer::Ok,
            source: addr(1),
            target: addr(2),
            source_session: [4; 16],
            target_session: [5; 16],
            sequence: 3,
            transaction: 9u64.to_be_bytes(),
            sent: UnixMs(1_700_000_000_000),
            accessory: addr(3),
            retain: None,
        };
        let frame = advertise(&req, &keys).unwrap();
        assert_eq!((frame.len(), frame[0]), (PACKET_LEN, VERSION));
        let got = read(&frame, &keys).unwrap();
        assert_eq!((got.kind, got.target, got.retain), (Kind::Request, addr(2), None));
        assert!(read(&frame, &other).is_none());
        let mut bad = frame.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(read(&bad, &keys).is_none());
        let mut adm = Message {
            kind: Kind::Admission,
            source: addr(2),
            target: addr(1),
            retain: Some(addr(2)),
            ..req
        };
        assert_eq!(read(&advertise(&adm, &keys).unwrap(), &keys).unwrap().retain, Some(addr(2)));
        adm.retain = None;
        assert!(advertise(&adm, &keys).is_none());
    }
}
