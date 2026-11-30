//! Notes wire v2 codec, from WIRE.md §§5.2–5.3.

use sha2::{Digest, Sha256};

pub(super) type Installation = [u8; 16];
pub(super) type Chain = [u8; 32];
pub(super) const TITLE_MAX: usize = 64;
pub(super) const BODY_MAX: usize = 256;
const OP_MAX: usize = 1 + 2 + 128 + 2 + 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Kind {
    Changes = 0,
    Gap = 1,
    Mismatch = 2,
    Whole = 3,
    Stale = 4,
}

#[repr(u8)]
pub(super) enum Refusal {
    Unreadable = 1,
    WrongPeer = 2,
    WrongBase = 3,
    TooMany = 4,
    Exhausted = 5,
}

impl Refusal {
    pub(super) fn packet(self) -> Vec<u8> {
        vec![3, self as u8]
    }
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub(super) enum Reason {
    TitleTooLong = 1,
    Missing = 2,
    Exists = 3,
    Malformed = 4,
    BodyTooLong = 6,
    Full = 7,
}

#[derive(Clone, Copy)]
pub(super) enum Edit<'a> {
    Add(&'a [u8], &'a [u8]),
    Replace(&'a [u8], &'a [u8]),
    Remove(&'a [u8]),
    Append(&'a [u8], &'a [u8]),
}

impl<'a> Edit<'a> {
    pub(super) fn decode(bytes: &'a [u8]) -> Option<Self> {
        let mut reader = Reader(bytes);
        let tag = reader.byte()?;
        let key = reader.text(128)?;
        if key.is_empty() {
            return None;
        }
        let edit = match tag {
            0 => Self::Add(key, reader.text(4096)?),
            1 => Self::Replace(key, reader.text(4096)?),
            2 => Self::Remove(key),
            3 => Self::Append(key, reader.text(4096)?),
            _ => return None,
        };
        reader.0.is_empty().then_some(edit)
    }
}

pub(super) struct Request<'a> {
    pub incarnation: u64,
    pub installation: Installation,
    pub base: u64,
    pub acknowledged: u64,
    pub predecessor: u64,
    pub last: u64,
    pub chain: Chain,
    pub ops: Vec<&'a [u8]>,
}

impl<'a> Request<'a> {
    pub(super) fn max_encoded_len(run: u16) -> usize {
        let header = 1 + 8 + 16 + 8 + 8 + 8 + 32 + 2;
        header + usize::from(run) * (2 + OP_MAX)
    }

    pub(super) fn decode(bytes: &'a [u8], run: u16) -> Option<Self> {
        let mut reader = Reader(bytes);
        if reader.byte()? != 1 {
            return None;
        }
        let incarnation = reader.number()?;
        let installation = *reader.take()?;
        let base = reader.number()?;
        let acknowledged = reader.number()?;
        let predecessor = reader.number()?.checked_sub(1)?;
        let chain = *reader.take()?;
        let count = reader.count()?;
        if count > run {
            return None;
        }
        let last = predecessor.checked_add(u64::from(count))?;
        let mut ops = Vec::new();
        for _ in 0..count {
            ops.push(reader.blob(OP_MAX)?);
        }
        reader.0.is_empty().then_some(Self {
            incarnation,
            installation,
            base,
            acknowledged,
            predecessor,
            last,
            chain,
            ops,
        })
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take<const N: usize>(&mut self) -> Option<&'a [u8; N]> {
        let (field, tail) = self.0.split_first_chunk()?;
        self.0 = tail;
        Some(field)
    }

    fn count(&mut self) -> Option<u16> {
        Some(u16::from_be_bytes(*self.take()?))
    }

    fn byte(&mut self) -> Option<u8> {
        Some(self.take::<1>()?[0])
    }

    fn number(&mut self) -> Option<u64> {
        Some(u64::from_be_bytes(*self.take()?))
    }

    fn blob(&mut self, max: usize) -> Option<&'a [u8]> {
        let len = usize::from(self.count()?);
        if len > max {
            return None;
        }
        let (field, tail) = self.0.split_at_checked(len)?;
        self.0 = tail;
        Some(field)
    }

    fn text(&mut self, max: usize) -> Option<&'a [u8]> {
        let field = self.blob(max)?;
        std::str::from_utf8(field).ok()?;
        Some(field)
    }
}

pub(super) fn genesis(installation: Installation, incarnation: u64) -> Chain {
    let mut hash = Sha256::new();
    hash.update(b"numbered/1/chain");
    hash.update(installation);
    hash.update(incarnation.to_be_bytes());
    hash.finalize().into()
}

pub(super) fn link(predecessor: Chain, operation: &[u8]) -> Chain {
    let mut operation_hash = Sha256::new();
    operation_hash.update(b"numbered/1/operation");
    operation_hash.update(operation);
    let mut hash = Sha256::new();
    hash.update(predecessor);
    hash.update(operation_hash.finalize());
    hash.finalize().into()
}

pub(super) struct Image {
    pub key: Vec<u8>,
    pub row: Option<(Vec<u8>, Vec<u8>)>,
}

pub(super) struct Outcome {
    pub number: u64,
    pub reason: Option<u8>,
}

pub(super) struct Response<'a> {
    pub request: &'a Request<'a>,
    pub kind: Kind,
    pub position: u64,
    pub frontier: u64,
    pub acknowledged: u64,
    pub chain: Chain,
    pub images: Vec<Image>,
    pub outcomes: Vec<Outcome>,
}

impl Response<'_> {
    pub(super) fn encode(self) -> Vec<u8> {
        let mut bytes = vec![2, self.kind as u8];
        bytes.extend_from_slice(&self.request.incarnation.to_be_bytes());
        bytes.extend_from_slice(&self.request.installation);
        for number in [
            self.request.base,
            self.position,
            self.frontier,
            self.acknowledged,
        ] {
            bytes.extend_from_slice(&number.to_be_bytes());
        }
        bytes.extend_from_slice(&self.chain);
        count(&mut bytes, self.images.len());
        for image in self.images {
            text(&mut bytes, &image.key);
            match image.row {
                Some((title, body)) => {
                    bytes.push(1);
                    text(&mut bytes, &title);
                    text(&mut bytes, &body);
                }
                None => bytes.push(0),
            }
        }
        count(&mut bytes, self.outcomes.len());
        for outcome in self.outcomes {
            bytes.extend_from_slice(&outcome.number.to_be_bytes());
            match outcome.reason {
                Some(reason) => bytes.extend_from_slice(&[2, reason]),
                None => bytes.push(1),
            }
        }
        bytes
    }
}

fn count(bytes: &mut Vec<u8>, value: usize) {
    bytes.extend_from_slice(&u16::try_from(value).unwrap().to_be_bytes());
}

fn text(bytes: &mut Vec<u8>, value: &[u8]) {
    count(bytes, value.len());
    bytes.extend_from_slice(value);
}
