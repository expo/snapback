use crate::{
    Error,
    wire::{Hash, Installation, RUN_LIMIT, Reader, Refusal, Submission, submission_digest},
};
use exact_collection::{Engine, SourceGrant};
use exact_store_api::Store;

const INTENT: u8 = b'I';
const REFUSAL: u8 = b'R';

#[derive(Clone, Copy)]
pub(crate) struct Header {
    pub(crate) incarnation: u64,
    pub(crate) installation: Installation,
    pub(crate) cut: u64,
    pub(crate) decided: u64,
    pub(crate) chain: Hash,
    pub(crate) certified: u64,
}

impl Header {
    pub(crate) fn encode(self) -> Vec<u8> {
        let mut out = vec![2];
        out.extend(self.incarnation.to_be_bytes());
        out.extend(self.installation);
        out.extend(self.cut.to_be_bytes());
        out.extend(self.decided.to_be_bytes());
        out.extend(self.chain);
        out.extend(self.certified.to_be_bytes());
        out
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let mut r = Reader(bytes);
        if r.byte()? != 2 {
            return Err(Error::DamagedJournal);
        }
        let header = Self {
            incarnation: r.number()?,
            installation: r.array()?,
            cut: r.number()?,
            decided: r.number()?,
            chain: r.array()?,
            certified: r.number()?,
        };
        r.finish()?;
        if header.certified > header.decided {
            return Err(Error::DamagedJournal);
        }
        Ok(header)
    }
}

pub(crate) fn intent_name(number: u64) -> [u8; 9] {
    name(INTENT, number)
}

pub(crate) fn refusal_name(number: u64) -> [u8; 9] {
    name(REFUSAL, number)
}

fn name(family: u8, number: u64) -> [u8; 9] {
    let mut out = [family; 9];
    out[1..].copy_from_slice(&number.to_be_bytes());
    out
}

pub(crate) struct Kept {
    pub submission: Submission,
    pub reason: Refusal,
}

impl Kept {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut out = vec![self.reason as u8];
        self.submission.encode(&mut out)?;
        Ok(out)
    }

    fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let mut reader = Reader(bytes);
        let reason = Refusal::from_byte(reader.byte()?)?;
        let submission = Submission::decode(&mut reader)?;
        reader.finish()?;
        if submission.digest != submission_digest(submission.write_id, &submission.operation)
            || submission.edit().is_err()
        {
            return Err(Error::DamagedJournal);
        }
        Ok(Self { submission, reason })
    }
}

pub(crate) fn load(
    grant: &SourceGrant<&Engine<'_, impl Store>>,
    header: Header,
) -> Result<Vec<Submission>, Error> {
    let mut log: Vec<Submission> = Vec::new();
    let mut invalid = false;
    grant.records(
        &[INTENT],
        Some(&intent_name(header.decided)),
        RUN_LIMIT + 1,
        &mut |name, value| {
            let (previous, chain) = log.last().map_or((header.decided, header.chain), |prior| {
                (prior.number, prior.chain)
            });
            let mut reader = Reader(value);
            let valid = Submission::decode(&mut reader).is_ok_and(|item| {
                if reader.finish().is_err()
                    || log.len() == RUN_LIMIT
                    || previous.checked_add(1) != Some(item.number)
                    || name != intent_name(item.number)
                    || !item.follows(chain)
                    || item.edit().is_err()
                {
                    return false;
                }
                log.push(item);
                true
            });
            invalid = !valid;
            valid
        },
    )?;
    if invalid {
        return Err(Error::DamagedJournal);
    }
    Ok(log)
}

pub(crate) fn load_refusals(
    grant: &SourceGrant<&Engine<'_, impl Store>>,
    header: Header,
    pending: usize,
) -> Result<Vec<Kept>, Error> {
    let mut kept = Vec::new();
    let mut invalid = false;
    grant.records(
        &[REFUSAL],
        None,
        RUN_LIMIT + 1 - pending,
        &mut |name, value| {
            let valid = Kept::decode(value).is_ok_and(|item| {
                let number = item.submission.number;
                if pending + kept.len() == RUN_LIMIT
                    || number == 0
                    || number > header.decided
                    || name != refusal_name(number)
                {
                    return false;
                }
                kept.push(item);
                true
            });
            invalid = !valid;
            valid
        },
    )?;
    if invalid {
        return Err(Error::DamagedJournal);
    }
    Ok(kept)
}
