use crate::notes::SOURCE;
use crate::{
    Error,
    wire::{Hash, Installation, RUN_LIMIT, Reader, Submission},
};
use exact_collection::storage::source_record_key;
use exact_store_api::{Bound, Range, Store};

const INTENT: u8 = b'I';
const REFUSED: u8 = b'R';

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
        let mut out = vec![1];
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
        if r.byte()? != 1 {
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

pub(crate) fn intent_name(number: u64) -> Vec<u8> {
    key(INTENT, number)
}

pub(crate) fn refusal_name(number: u64) -> Vec<u8> {
    key(REFUSED, number)
}

fn key(family: u8, number: u64) -> Vec<u8> {
    [&[family][..], number.to_be_bytes().as_slice()].concat()
}

fn intent_key(number: u64) -> Vec<u8> {
    source_record_key(SOURCE, &intent_name(number))
}

pub(crate) fn refusal_key(number: u64) -> Vec<u8> {
    source_record_key(SOURCE, &refusal_name(number))
}

pub(crate) fn load(store: &impl Store, header: Header) -> Result<Vec<Submission>, Error> {
    let Some(next) = header.decided.checked_add(1) else {
        return Ok(vec![]);
    };
    let range = Range {
        lo: Bound::Included(&intent_key(next)),
        hi: Bound::Included(&intent_key(u64::MAX)),
        reverse: false,
        limit: RUN_LIMIT + 1,
    };
    let mut log: Vec<Submission> = Vec::new();
    let mut invalid = false;
    store.range(range, &mut |key, value| {
        let mut reader = Reader(value);
        let item = Submission::decode(&mut reader).and_then(|item| {
            reader.finish()?;
            Ok(item)
        });
        let valid = item.is_ok_and(|item| {
            let (previous, chain) = log.last().map_or((header.decided, header.chain), |prior| {
                (prior.number, prior.chain)
            });
            if log.len() == RUN_LIMIT
                || previous.checked_add(1) != Some(item.number)
                || key != intent_key(item.number)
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
    })?;
    if invalid {
        return Err(Error::DamagedJournal);
    }
    Ok(log)
}
