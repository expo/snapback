use crate::host::{Boundary, Call, Stop, Trigger};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Event {
    Add(u8),
    Replace(u8),
    Remove(u8),
    Append(u8),
    Type(u8),
    Save(u8),
    Other(u8),
    Send,
    Request(u8),
    Response(u8),
    Replay(u8),
    Kill,
    Reopen,
    Certify,
    Power(u8),
    Arm(u8),
    Read,
    Retry,
    NamedOther(u8),
    RestartServer,
    FinalAck,
    ReopenDurable,
    Dismiss(u8),
    RequestVariant(u8),
    ResponseVariant(u8),
    Envelope(u8),
    Boundary(u8),
    Second(u8),
}

pub(crate) const WIDTH: u8 = 20;

impl Event {
    pub fn from_pair(op: u8, arg: u8) -> Option<Self> {
        Some(match op {
            0 => Self::Add(arg),
            1 => Self::Replace(arg),
            2 => Self::Remove(arg),
            3 => Self::Append(arg),
            4 => Self::Type(arg),
            5 => Self::Save(arg),
            6 => Self::Other(arg),
            7 => Self::Send,
            8 => Self::Request(arg),
            9 => Self::Response(arg),
            10 => Self::Replay(arg),
            11 => Self::Kill,
            12 => Self::Reopen,
            13 => Self::Certify,
            14 => Self::Power(arg),
            15 => Self::Arm(arg),
            16 => Self::Read,
            17 => Self::Retry,
            18 => Self::NamedOther(arg),
            19 => Self::RestartServer,
            20 => Self::FinalAck,
            21 => Self::ReopenDurable,
            22 => Self::Dismiss(arg),
            23 => Self::RequestVariant(arg),
            24 => Self::ResponseVariant(arg),
            25 => Self::Envelope(arg),
            26 => Self::Boundary(arg),
            27 => Self::Second(arg),
            _ => return None,
        })
    }

    pub fn pair(self) -> (u8, u8) {
        match self {
            Self::Add(x) => (0, x),
            Self::Replace(x) => (1, x),
            Self::Remove(x) => (2, x),
            Self::Append(x) => (3, x),
            Self::Type(x) => (4, x),
            Self::Save(x) => (5, x),
            Self::Other(x) => (6, x),
            Self::Send => (7, 0),
            Self::Request(x) => (8, x),
            Self::Response(x) => (9, x),
            Self::Replay(x) => (10, x),
            Self::Kill => (11, 0),
            Self::Reopen => (12, 0),
            Self::Certify => (13, 0),
            Self::Power(x) => (14, x),
            Self::Arm(x) => (15, x),
            Self::Read => (16, 0),
            Self::Retry => (17, 0),
            Self::NamedOther(x) => (18, x),
            Self::RestartServer => (19, 0),
            Self::FinalAck => (20, 0),
            Self::ReopenDurable => (21, 0),
            Self::Dismiss(arg) => (22, arg),
            Self::RequestVariant(arg) => (23, arg),
            Self::ResponseVariant(arg) => (24, arg),
            Self::Envelope(arg) => (25, arg),
            Self::Boundary(arg) => (26, arg),
            Self::Second(arg) => (27, arg),
        }
    }
}

pub(crate) fn trigger(arg: u8, native: bool) -> Option<Trigger> {
    let site = [
        Call::Commit,
        Call::Open,
        Call::Get,
        Call::Gather,
        Call::Range,
    ];
    let call = site[usize::from(arg % 5)];
    let mode = arg / 5 % 8;
    let skip = arg / 80;
    let selection = 7 * (arg / 40 % 2);
    let stop = match mode {
        0 => Stop::Refuse,
        1 => Stop::LoseBefore,
        2 => Stop::LoseReturn,
        3 if native => Stop::Power(Boundary::Before, selection),
        4 if native => Stop::Power(Boundary::Readable, selection),
        5 if native => Stop::Power(Boundary::Barrier, selection),
        6 if native => Stop::Power(Boundary::Return, selection),
        7 if native => Stop::Power(Boundary::File(arg / 8), selection),
        _ => return None,
    };
    Some(Trigger { call, skip, stop })
}
