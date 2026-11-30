use super::crypto::{
    address_at, fresh_within, open_fixed_frame, optional_address, seal_frame, u64_be_at,
    ROUTE_DOMAIN,
};
use super::presence::{FleetKeys, SKEW_MS};
use crate::types::{Address, MonoMs, SessionId, UnixMs};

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
        match self {
            Self::Ok => "ok",
            Self::Busy => "peer_busy",
            Self::Unavailable => "control_unavailable",
            Self::RosterChanged => "roster_changed",
            Self::WriteFailed => "priority_write_failed",
            Self::TimedOut => "timed_out",
            Self::ConnectionFailed => "connection_failed",
            Self::VerifyConnection => "verify_connection",
        }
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
    if !valid_message(m) {
        return None;
    }
    let mut body = Vec::with_capacity(82);
    body.extend([m.kind as u8, m.result as u8]);
    body.extend(m.source.bytes());
    body.extend(m.target.bytes());
    body.extend(m.source_session);
    body.extend(m.target_session);
    body.extend(m.sequence.to_be_bytes());
    body.extend(m.transaction);
    body.extend(m.sent.0.to_be_bytes());
    body.extend(m.accessory.bytes());
    body.extend(m.retain.map_or([0; 6], Address::bytes));
    let frame = seal_frame(VERSION, ROUTE_DOMAIN, &keys.id, &keys.key, &body)?;
    (frame.len() == PACKET_LEN).then_some(frame)
}

pub fn read(packet: &[u8], keys: &FleetKeys) -> Option<Message> {
    let body =
        open_fixed_frame(VERSION, PACKET_LEN - 29, ROUTE_DOMAIN, &keys.id, &keys.key, packet)?;
    let kind = match *body.first()? {
        1 => Kind::Request,
        2 => Kind::Admission,
        3 => Kind::Connection,
        4 => Kind::Complete,
        _ => return None,
    };
    let result = match *body.get(1)? {
        0 => Answer::Ok,
        1 => Answer::Busy,
        2 => Answer::Unavailable,
        3 => Answer::RosterChanged,
        4 => Answer::WriteFailed,
        5 => Answer::TimedOut,
        6 => Answer::ConnectionFailed,
        7 => Answer::VerifyConnection,
        _ => return None,
    };
    let m = Message {
        kind,
        result,
        source: address_at(&body, 2)?,
        target: address_at(&body, 8)?,
        source_session: body.get(14..30)?.try_into().ok()?,
        target_session: body.get(30..46)?.try_into().ok()?,
        sequence: u64_be_at(&body, 46)?,
        transaction: body.get(54..62)?.try_into().ok()?,
        sent: UnixMs(u64_be_at(&body, 62)?),
        accessory: address_at(&body, 70)?,
        retain: optional_address(&body, 76)?,
    };
    valid_message(&m).then_some(m)
}

pub fn fresh(sent: UnixMs, now: UnixMs) -> bool {
    fresh_within(sent, now, SKEW_MS, LIFETIME_MS, true)
}

fn valid_message(m: &Message) -> bool {
    if m.source == m.target
        || m.accessory == m.source
        || m.accessory == m.target
        || m.sequence == 0
        || m.sent.0 == 0
        || (m.result == Answer::VerifyConnection && m.kind != Kind::Admission)
        || (m.kind == Kind::Request && m.result != Answer::Ok)
    {
        return false;
    }
    match m.retain {
        None => {
            m.kind == Kind::Request
                || (m.kind == Kind::Admission
                    && !matches!(m.result, Answer::Ok | Answer::VerifyConnection))
        }
        Some(retain) => {
            let blocked = if matches!(m.kind, Kind::Request | Kind::Connection) {
                m.source
            } else {
                m.target
            };
            retain != m.accessory && retain != blocked
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Phase {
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
        match self {
            Self::Idle => "idle",
            Self::WaitingAdmission => "waiting_admission",
            Self::Admitting => "admitting",
            Self::Connecting => "connecting",
            Self::WaitingConnection => "waiting_connection",
            Self::WaitingCompletion => "waiting_completion",
            Self::Success => "success",
            Self::Failed => "failed",
        }
    }
    pub fn busy(self) -> bool {
        matches!(
            self,
            Self::WaitingAdmission
                | Self::Admitting
                | Self::Connecting
                | Self::WaitingConnection
                | Self::WaitingCompletion
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Intent {
    None,
    Claim,
    Release,
}

impl Intent {
    pub fn wire(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Claim => "claim",
            Self::Release => "release",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    Sent { tx: u64 },
    Duplicate,
    Busy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admit {
    Beside,
    NeedsHandoff,
    Stale,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Outcome {
    pub at: UnixMs,
    pub result: &'static str,
    pub peer: Address,
    pub retain: Option<Address>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Routing {
    pub phase: Phase,
    pub tx: u64,
    next_tx: u64,
    pub peer: Option<Address>,
    pub retain: Option<Address>,
    pub error: &'static str,
    pub admission: &'static str,
    pub intent: Intent,
    pub want_seat: bool,
    pub handoff_result: &'static str,
    pub outcome: Option<Outcome>,
    pub session: SessionId,
    pub claim_queued: bool,
    helper: bool,
}

impl Default for Routing {
    fn default() -> Self {
        Self {
            phase: Phase::Idle,
            tx: 0,
            next_tx: 0,
            peer: None,
            retain: None,
            error: "",
            admission: "none",
            intent: Intent::None,
            want_seat: false,
            handoff_result: "none",
            outcome: None,
            session: SessionId(1),
            claim_queued: false,
            helper: false,
        }
    }
}

impl Routing {
    pub fn new() -> Self {
        Self::default()
    }

    fn begin(&mut self, peer: Address, tx: u64, phase: Phase, helper: bool) {
        (self.tx, self.peer, self.retain, self.phase, self.error, self.admission, self.helper) =
            (tx, Some(peer), None, phase, "", "none", helper);
    }
    pub fn restart(&mut self) {
        self.session = SessionId(self.session.0 + 1);
        self.tx = self.tx.wrapping_add(1);
        if self.phase.busy() {
            (self.phase, self.error) = (Phase::Failed, "interrupted");
        }
        self.claim_queued = false;
    }
    pub fn clear_failure(&mut self) {
        if self.phase == Phase::Failed {
            (self.phase, self.error, self.peer, self.retain, self.admission) =
                (Phase::Idle, "", None, None, "none");
        }
    }
    pub fn start(&mut self, peer: Address) -> Start {
        if self.phase.busy() {
            return if self.peer == Some(peer) { Start::Duplicate } else { Start::Busy };
        }
        self.next_tx += 1;
        let tx = self.next_tx;
        self.begin(peer, tx, Phase::WaitingAdmission, false);
        Start::Sent { tx }
    }
    pub fn accept_request(&mut self, peer: Address, tx: u64) -> bool {
        if self.phase.busy() {
            return false;
        }
        self.next_tx = self.next_tx.max(tx);
        self.begin(peer, tx, Phase::Admitting, true);
        true
    }
    pub fn grant(&mut self, tx: u64, retain: Option<Address>) -> bool {
        if tx != self.tx || self.phase != Phase::Admitting {
            return false;
        }
        (self.retain, self.phase, self.admission) = (retain, Phase::WaitingConnection, "ok");
        true
    }
    pub fn peer_busy(&mut self, tx: u64, _now: MonoMs) -> bool {
        if tx != self.tx || self.phase != Phase::WaitingAdmission {
            return false;
        }
        self.error = "peer_busy";
        true
    }
    pub fn admit(&mut self, tx: u64, free_slot: bool, retain: Option<Address>) -> Admit {
        if tx != self.tx || self.phase != Phase::WaitingAdmission {
            return Admit::Stale;
        }
        (self.retain, self.admission) = (retain, "ok");
        if free_slot {
            self.phase = Phase::Connecting;
            Admit::Beside
        } else {
            self.phase = Phase::Admitting;
            Admit::NeedsHandoff
        }
    }
    pub fn note_connecting(&mut self, tx: u64) -> bool {
        if tx != self.tx || !self.phase.busy() {
            return false;
        }
        self.phase = Phase::WaitingCompletion;
        true
    }
    pub fn complete(&mut self, tx: u64, alongside: bool, at: UnixMs) -> bool {
        let (true, Some(peer)) = (tx == self.tx && self.phase.busy(), self.peer) else {
            return false;
        };
        (self.phase, self.error) = (Phase::Success, "");
        let result = match (self.helper, alongside) {
            (true, true) => "admitted_alongside",
            (true, false) => "admitted",
            (false, true) => "joined_alongside",
            (false, false) => "joined",
        };
        self.outcome = Some(Outcome { at, result, peer, retain: self.retain });
        true
    }
    pub fn fail(&mut self, tx: u64, reason: &'static str, at: UnixMs) -> bool {
        let (true, Some(peer)) = (
            tx == self.tx && self.phase.busy() && (self.helper || self.admission != "ok"),
            self.peer,
        ) else {
            return false;
        };
        (self.phase, self.error) = (Phase::Failed, reason);
        self.outcome = Some(Outcome { at, result: reason, peer, retain: self.retain });
        true
    }
    pub fn claim_audio(&mut self) {
        (self.want_seat, self.intent, self.handoff_result) = (true, Intent::Claim, "none");
    }
    pub fn release_audio(&mut self) {
        (self.want_seat, self.intent, self.handoff_result) = (false, Intent::Release, "none");
    }
    pub fn note_alongside(&mut self, peer: Address, at: UnixMs) {
        self.outcome = Some(Outcome { at, result: "joined_alongside", peer, retain: Some(peer) });
        (self.phase, self.error) = (Phase::Success, "");
    }
    pub fn queue_claim_until_route_lands(&mut self) -> bool {
        if self.phase != Phase::WaitingCompletion {
            return false;
        }
        (self.claim_queued, self.want_seat) = (true, true);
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
