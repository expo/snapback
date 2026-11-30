//! Notes v1 encoding from the Packets section of WIRE.md.

mod test_io;

use sha2::{Digest as _, Sha256};

pub(super) const RUN_LIMIT: usize = 64;
pub(super) const IMAGE_LIMIT: usize = 128;
pub(super) const EVIDENCE_LIMIT: usize = 192;
pub(super) const OPERATION_LIMIT: usize = 4_229;
pub(super) const ID_LIMIT: usize = 128;
pub(super) const OPERATION_TEXT_LIMIT: usize = 4_096;
const TITLE_LIMIT: usize = 64;
const BODY_LIMIT: usize = 256;
const PACKET_LIMIT: usize = 512 * 1024;

pub(super) type Installation = [u8; 16];
type WriteId = [u8; 16];
type Hash = [u8; 32];

#[derive(Debug, PartialEq, Eq)]
pub(super) struct PacketError;

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn packet(bytes: &'a [u8], tag: u8) -> Result<Self, PacketError> {
        let mut reader = Self(bytes);
        if bytes.len() > PACKET_LIMIT || reader.byte()? != tag {
            return Err(PacketError);
        }
        Ok(reader)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], PacketError> {
        let (bytes, rest) = self.0.split_first_chunk().ok_or(PacketError)?;
        self.0 = rest;
        Ok(*bytes)
    }

    fn byte(&mut self) -> Result<u8, PacketError> {
        Ok(self.array::<1>()?[0])
    }

    fn word(&mut self) -> Result<u64, PacketError> {
        Ok(u64::from_be_bytes(self.array()?))
    }

    fn count(&mut self, limit: usize) -> Result<usize, PacketError> {
        let count = usize::from(u16::from_be_bytes(self.array()?));
        if count > limit {
            return Err(PacketError);
        }
        Ok(count)
    }

    fn bytes(&mut self, limit: usize) -> Result<&'a [u8], PacketError> {
        let len = self.count(limit)?;
        let (bytes, rest) = self.0.split_at_checked(len).ok_or(PacketError)?;
        self.0 = rest;
        Ok(bytes)
    }

    fn text(&mut self, limit: usize) -> Result<String, PacketError> {
        str::from_utf8(self.bytes(limit)?)
            .map(str::to_owned)
            .map_err(|_| PacketError)
    }

    fn finish(self) -> Result<(), PacketError> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(PacketError)
        }
    }
}

struct Writer(Vec<u8>);

impl Writer {
    fn byte(&mut self, value: u8) {
        self.0.push(value);
    }

    fn word(&mut self, value: u64) {
        self.raw(&value.to_be_bytes());
    }

    fn raw(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }

    fn count(&mut self, count: usize, limit: usize) -> Result<(), PacketError> {
        if count > limit {
            return Err(PacketError);
        }
        self.raw(&u16::try_from(count).map_err(|_| PacketError)?.to_be_bytes());
        Ok(())
    }

    fn bytes(&mut self, bytes: &[u8], limit: usize) -> Result<(), PacketError> {
        self.count(bytes.len(), limit)?;
        self.raw(bytes);
        Ok(())
    }

    fn packet(self) -> Result<Vec<u8>, PacketError> {
        if self.0.len() > PACKET_LIMIT {
            return Err(PacketError);
        }
        Ok(self.0)
    }
}

#[derive(Debug, Clone)]
pub(super) enum Edit {
    Add { id: String, title: String },
    Replace { id: String, title: String },
    Remove { id: String },
    Append { id: String, text: String },
}

impl Edit {
    pub(super) fn id(&self) -> &str {
        match self {
            Self::Add { id, .. }
            | Self::Replace { id, .. }
            | Self::Remove { id }
            | Self::Append { id, .. } => id,
        }
    }

    pub(super) fn validate_id(&self) -> Result<(), PacketError> {
        validate_id(self.id())
    }

    fn decode(bytes: &[u8]) -> Result<Self, PacketError> {
        let mut reader = Reader(bytes);
        let tag = reader.byte()?;
        let id = reader.text(ID_LIMIT)?;
        validate_id(&id)?;
        let edit = match tag {
            0 => Self::Add {
                id,
                title: reader.text(OPERATION_TEXT_LIMIT)?,
            },
            1 => Self::Replace {
                id,
                title: reader.text(OPERATION_TEXT_LIMIT)?,
            },
            2 => Self::Remove { id },
            3 => Self::Append {
                id,
                text: reader.text(OPERATION_TEXT_LIMIT)?,
            },
            _ => return Err(PacketError),
        };
        reader.finish()?;
        Ok(edit)
    }
}

fn validate_id(id: &str) -> Result<(), PacketError> {
    if id.is_empty() || id.len() > ID_LIMIT {
        return Err(PacketError);
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub(super) struct Submission {
    pub number: u64,
    pub write_id: WriteId,
    pub digest: Hash,
    pub chain: Hash,
    pub operation: Vec<u8>,
}

impl Submission {
    fn read(reader: &mut Reader<'_>) -> Result<Self, PacketError> {
        Ok(Self {
            number: reader.word()?,
            write_id: reader.array()?,
            digest: reader.array()?,
            chain: reader.array()?,
            operation: reader.bytes(OPERATION_LIMIT)?.to_vec(),
        })
    }

    pub(super) fn follows(&self, previous: Hash) -> bool {
        self.digest == submission_digest(self.write_id, &self.operation)
            && self.chain == chain_next(previous, self.digest)
    }

    pub(super) fn edit(&self) -> Result<Edit, PacketError> {
        Edit::decode(&self.operation)
    }
}

fn hash(parts: &[&[u8]]) -> Hash {
    let mut digest = Sha256::new();
    for bytes in parts {
        digest.update(bytes);
    }
    digest.finalize().into()
}

pub(super) fn chain_start(installation: Installation, incarnation: u64) -> Hash {
    hash(&[b"road1/chain", &installation, &incarnation.to_be_bytes()])
}

pub(super) fn submission_digest(write_id: WriteId, operation: &[u8]) -> Hash {
    hash(&[b"road1/submission", &write_id, operation])
}

pub(super) fn chain_next(previous: Hash, digest: Hash) -> Hash {
    hash(&[&previous, &digest])
}

pub(super) fn default_write_id(installation: Installation, number: u64) -> WriteId {
    let digest = hash(&[b"road1/write", &installation, &number.to_be_bytes()]);
    *digest.first_chunk().expect("SHA-256 is 32 bytes")
}

pub(super) struct Request {
    pub incarnation: u64,
    pub installation: Installation,
    pub base: u64,
    pub ack: u64,
    pub run: Vec<Submission>,
}

impl Request {
    pub(super) fn decode(bytes: &[u8]) -> Result<Self, PacketError> {
        let mut reader = Reader::packet(bytes, 1)?;
        let incarnation = reader.word()?;
        let installation = reader.array()?;
        let base = reader.word()?;
        let ack = reader.word()?;
        let count = reader.count(RUN_LIMIT)?;
        let run = (0..count)
            .map(|_| Submission::read(&mut reader))
            .collect::<Result<_, _>>()?;
        reader.finish()?;
        Ok(Self {
            incarnation,
            installation,
            base,
            ack,
            run,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Content {
    pub title: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Image {
    pub id: String,
    pub row: Option<Content>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Refusal {
    TitleTooLong = 1,
    MissingNote = 2,
    AlreadyExists = 3,
    MalformedOperation = 4,
    WriteIdConflict = 5,
    BodyTooLong = 6,
}

impl Refusal {
    pub(super) fn from_byte(byte: u8) -> Result<Self, PacketError> {
        match byte {
            1 => Ok(Self::TitleTooLong),
            2 => Ok(Self::MissingNote),
            3 => Ok(Self::AlreadyExists),
            4 => Ok(Self::MalformedOperation),
            5 => Ok(Self::WriteIdConflict),
            6 => Ok(Self::BodyTooLong),
            _ => Err(PacketError),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    Accepted { wrote: bool },
    Refused(Refusal),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Reply {
    Sync = 0,
    Gap = 1,
    ChainMismatch = 2,
}

pub(super) struct Response {
    pub incarnation: u64,
    pub installation: Installation,
    pub base: u64,
    pub cut: u64,
    pub decided_through: u64,
    pub chain: Hash,
    pub reply: Reply,
    pub images: Vec<Image>,
    pub outcomes: Vec<(u64, Outcome)>,
}

impl Response {
    pub(super) fn encode(&self) -> Result<Vec<u8>, PacketError> {
        self.validate()?;
        let mut writer = Writer(vec![2, self.reply as u8]);
        writer.word(self.incarnation);
        writer.raw(&self.installation);
        writer.word(self.base);
        writer.word(self.cut);
        writer.word(self.decided_through);
        writer.raw(&self.chain);
        writer.count(self.images.len(), IMAGE_LIMIT)?;
        for image in &self.images {
            validate_id(&image.id)?;
            writer.bytes(image.id.as_bytes(), ID_LIMIT)?;
            match &image.row {
                None => writer.byte(0),
                Some(row) => {
                    writer.byte(1);
                    writer.bytes(row.title.as_bytes(), TITLE_LIMIT)?;
                    writer.bytes(row.body.as_bytes(), BODY_LIMIT)?;
                }
            }
        }
        writer.count(self.outcomes.len(), EVIDENCE_LIMIT)?;
        for &(number, outcome) in &self.outcomes {
            writer.word(number);
            match outcome {
                Outcome::Accepted { wrote } => writer.byte(if wrote { 2 } else { 1 }),
                Outcome::Refused(reason) => {
                    writer.byte(3);
                    writer.byte(reason as u8);
                }
            }
        }
        writer.packet()
    }

    fn validate(&self) -> Result<(), PacketError> {
        if self.cut < self.base
            || self.cut < self.decided_through
            || (self.reply != Reply::Sync && !(self.images.is_empty() && self.outcomes.is_empty()))
            || !self.images.is_sorted_by(|a, b| a.id < b.id)
            || !self.outcomes.is_sorted_by(|a, b| a.0 < b.0)
            || self.outcomes.first().is_some_and(|entry| entry.0 == 0)
            || self
                .outcomes
                .last()
                .is_some_and(|entry| entry.0 > self.decided_through)
        {
            return Err(PacketError);
        }
        Ok(())
    }
}
