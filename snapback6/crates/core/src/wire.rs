//! Fields and bounds are specified in WIRE.md.

use sha2::{Digest as _, Sha256};

pub const RUN_LIMIT: usize = 64;
pub const IMAGE_LIMIT: usize = 128;
pub const EVIDENCE_LIMIT: usize = 3 * RUN_LIMIT;
const ID_LIMIT: usize = 128;
const TITLE_LIMIT: usize = 4096;
pub(crate) const APPEND_LIMIT: usize = TITLE_LIMIT;
const BODY_LIMIT: usize = 256;
const OP_LIMIT: usize = 1 + 2 + ID_LIMIT + 2 + TITLE_LIMIT;
const ACCEPTED_TITLE_LIMIT: usize = 64;

pub type Hash = [u8; 32];
pub type Installation = [u8; 16];
pub type WriteId = [u8; 16];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Invalid;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Edit {
    Add { id: String, title: String },
    Replace { id: String, title: String },
    Remove { id: String },
    Append { id: String, text: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Content {
    pub title: String,
    pub body: String,
}

impl Edit {
    pub fn id(&self) -> &str {
        match self {
            Self::Add { id, .. }
            | Self::Replace { id, .. }
            | Self::Remove { id }
            | Self::Append { id, .. } => id,
        }
    }

    /// The server also enforces title size. Relative edits use the same
    /// base-dependent operation during prediction and execution.
    pub fn apply(&self, row: &mut Option<Content>) -> Result<bool, Refusal> {
        match self {
            Self::Add { title, .. } if row.is_none() => {
                *row = Some(Content {
                    title: title.clone(),
                    body: String::new(),
                });
            }
            Self::Add { .. } => return Err(Refusal::AlreadyExists),
            Self::Remove { .. } => return Ok(row.take().is_some()),
            Self::Replace { title, .. } => {
                row.as_mut()
                    .ok_or(Refusal::MissingNote)?
                    .title
                    .clone_from(title);
            }
            Self::Append { text, .. } => {
                let row = row.as_mut().ok_or(Refusal::MissingNote)?;
                if text.len() > BODY_LIMIT.saturating_sub(row.body.len()) {
                    return Err(Refusal::BodyTooLong);
                }
                row.body.push_str(text);
            }
        }
        Ok(true)
    }

    pub fn validate_title(&self) -> Result<(), Refusal> {
        match self {
            Self::Add { title, .. } | Self::Replace { title, .. }
                if title.len() > ACCEPTED_TITLE_LIMIT =>
            {
                Err(Refusal::TitleTooLong)
            }
            _ => Ok(()),
        }
    }

    pub fn validate_id(&self) -> Result<(), Invalid> {
        validate_id(self.id())
    }

    fn encode(&self) -> Result<Vec<u8>, Invalid> {
        self.validate_id()?;
        let mut out = Vec::new();
        out.push(match self {
            Self::Add { .. } => 0,
            Self::Replace { .. } => 1,
            Self::Remove { .. } => 2,
            Self::Append { .. } => 3,
        });
        blob(&mut out, self.id().as_bytes(), ID_LIMIT)?;
        match self {
            Self::Add { title, .. } | Self::Replace { title, .. } => {
                blob(&mut out, title.as_bytes(), TITLE_LIMIT)?
            }
            Self::Append { text, .. } => blob(&mut out, text.as_bytes(), APPEND_LIMIT)?,
            Self::Remove { .. } => {}
        }
        Ok(out)
    }

    fn decode(bytes: &[u8]) -> Result<Self, Invalid> {
        let mut r = Reader(bytes);
        let tag = r.byte()?;
        let id = r.text(ID_LIMIT)?;
        if id.is_empty() {
            return Err(Invalid);
        }
        let edit = match tag {
            0 => Self::Add {
                id,
                title: r.text(TITLE_LIMIT)?,
            },
            1 => Self::Replace {
                id,
                title: r.text(TITLE_LIMIT)?,
            },
            2 => Self::Remove { id },
            3 => Self::Append {
                id,
                text: r.text(APPEND_LIMIT)?,
            },
            _ => return Err(Invalid),
        };
        r.finish()?;
        Ok(edit)
    }
}

pub(crate) fn validate_id(id: &str) -> Result<(), Invalid> {
    (1..=ID_LIMIT)
        .contains(&id.len())
        .then_some(())
        .ok_or(Invalid)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Refusal {
    TitleTooLong = 1,
    MissingNote = 2,
    AlreadyExists = 3,
    MalformedOperation = 4,
    WriteIdConflict = 5,
    BodyTooLong = 6,
}

impl Refusal {
    pub fn from_byte(tag: u8) -> Result<Self, Invalid> {
        match tag {
            1 => Ok(Self::TitleTooLong),
            2 => Ok(Self::MissingNote),
            3 => Ok(Self::AlreadyExists),
            4 => Ok(Self::MalformedOperation),
            5 => Ok(Self::WriteIdConflict),
            6 => Ok(Self::BodyTooLong),
            _ => Err(Invalid),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Submission {
    pub number: u64,
    pub write_id: WriteId,
    pub digest: Hash,
    pub chain: Hash,
    pub operation: Vec<u8>,
}

impl Submission {
    pub fn new(
        number: u64,
        write_id: WriteId,
        previous: Hash,
        edit: &Edit,
    ) -> Result<Self, Invalid> {
        let operation = edit.encode()?;
        let digest = submission_digest(write_id, &operation);
        Ok(Self {
            number,
            write_id,
            digest,
            chain: chain_next(previous, digest),
            operation,
        })
    }

    pub fn edit(&self) -> Result<Edit, Invalid> {
        Edit::decode(&self.operation)
    }

    pub fn follows(&self, previous: Hash) -> bool {
        self.digest == submission_digest(self.write_id, &self.operation)
            && self.chain == chain_next(previous, self.digest)
    }

    pub(crate) fn encode(&self, out: &mut Vec<u8>) -> Result<(), Invalid> {
        out.extend(self.number.to_be_bytes());
        out.extend(self.write_id);
        out.extend(self.digest);
        out.extend(self.chain);
        blob(out, &self.operation, OP_LIMIT)
    }

    pub(crate) fn decode(r: &mut Reader<'_>) -> Result<Self, Invalid> {
        Ok(Self {
            number: r.number()?,
            write_id: r.array()?,
            digest: r.array()?,
            chain: r.array()?,
            operation: r.blob(OP_LIMIT)?.to_vec(),
        })
    }
}

fn hash(parts: &[&[u8]]) -> Hash {
    let mut h = Sha256::new();
    for part in parts {
        h.update(part);
    }
    h.finalize().into()
}

pub fn chain_start(installation: Installation, incarnation: u64) -> Hash {
    hash(&[b"road1/chain", &installation, &incarnation.to_be_bytes()])
}

pub fn chain_next(previous: Hash, digest: Hash) -> Hash {
    hash(&[&previous, &digest])
}

pub fn submission_digest(write_id: WriteId, operation: &[u8]) -> Hash {
    hash(&[b"road1/submission", &write_id, operation])
}

#[cfg(test)]
pub(crate) fn constant_write_id(installation: Installation) -> WriteId {
    hash(&[b"road1/write", &installation])[..16]
        .try_into()
        .unwrap()
}

pub(crate) fn write_id(installation: Installation, number: u64) -> WriteId {
    let mut id = [0; 16];
    id.copy_from_slice(&hash(&[b"road1/write", &installation, &number.to_be_bytes()])[..16]);
    id
}

#[path = "wire/packets.rs"]
mod packets;
pub use packets::{Image, Outcome, Reply, Request, Response};

fn count(out: &mut Vec<u8>, n: usize, max: usize) -> Result<(), Invalid> {
    if n > max {
        return Err(Invalid);
    }
    out.extend(u16::try_from(n).map_err(|_| Invalid)?.to_be_bytes());
    Ok(())
}

fn blob(out: &mut Vec<u8>, bytes: &[u8], max: usize) -> Result<(), Invalid> {
    count(out, bytes.len(), max)?;
    out.extend(bytes);
    Ok(())
}

pub(crate) struct Reader<'a>(pub(crate) &'a [u8]);

impl<'a> Reader<'a> {
    pub(crate) fn array<const N: usize>(&mut self) -> Result<[u8; N], Invalid> {
        self.take(N)?.try_into().map_err(|_| Invalid)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], Invalid> {
        let (field, rest) = self.0.split_at_checked(n).ok_or(Invalid)?;
        self.0 = rest;
        Ok(field)
    }

    pub(crate) fn byte(&mut self) -> Result<u8, Invalid> {
        Ok(self.array::<1>()?[0])
    }

    pub(crate) fn number(&mut self) -> Result<u64, Invalid> {
        Ok(u64::from_be_bytes(self.array()?))
    }

    fn count(&mut self, max: usize) -> Result<usize, Invalid> {
        let n = usize::from(u16::from_be_bytes(self.array()?));
        (n <= max).then_some(n).ok_or(Invalid)
    }

    fn blob(&mut self, max: usize) -> Result<&'a [u8], Invalid> {
        let n = self.count(max)?;
        self.take(n)
    }

    fn text(&mut self, max: usize) -> Result<String, Invalid> {
        Ok(std::str::from_utf8(self.blob(max)?)
            .map_err(|_| Invalid)?
            .to_owned())
    }

    pub(crate) fn finish(self) -> Result<(), Invalid> {
        self.0.is_empty().then_some(()).ok_or(Invalid)
    }
}
