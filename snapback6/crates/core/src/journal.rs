use crate::{
    Error,
    wire::{Hash, Installation, RUN_LIMIT, Reader, Refusal, Submission, WriteId},
};
use exact_collection::{Engine, SourceGrant};
use exact_store_api::Store;

const INTENT: u8 = b'I';
const RECEIPT: u8 = b'R';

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

pub(crate) fn intent_name(number: u64) -> [u8; 9] {
    name(INTENT, number)
}

pub(crate) fn receipt_name(number: u64) -> [u8; 9] {
    name(RECEIPT, number)
}

fn name(family: u8, number: u64) -> [u8; 9] {
    let mut out = [family; 9];
    out[1..].copy_from_slice(&number.to_be_bytes());
    out
}

pub(crate) type Receipt = (Option<(WriteId, Option<u64>)>, Option<Refusal>);

pub(crate) fn encode_receipt(
    id: WriteId,
    identity: Option<u64>,
    reason: Option<Refusal>,
) -> Vec<u8> {
    let mut result = id.to_vec();
    result.push(u8::from(identity.is_some()));
    if let Some(identity) = identity {
        result.extend(identity.to_be_bytes());
    }
    result.extend(reason.map(|reason| reason as u8));
    result
}

pub(crate) fn decode_receipt(bytes: &[u8]) -> Result<Receipt, Error> {
    if let [reason] = bytes {
        return Ok((None, Some(Refusal::from_byte(*reason)?)));
    }
    let mut reader = Reader(bytes);
    let id = reader.array()?;
    let identity = match reader.byte()? {
        0 => None,
        1 => Some(reader.number()?),
        _ => return Err(Error::DamagedJournal),
    };
    let reason = if reader.0.is_empty() {
        None
    } else {
        Some(Refusal::from_byte(reader.byte()?)?)
    };
    reader.finish()?;
    Ok((Some((id, identity)), reason))
}

pub(crate) struct Intent {
    pub submission: Submission,
    pub identity: Option<u64>,
}

pub(crate) fn decode_intent(value: &[u8]) -> Result<Intent, Error> {
    let mut reader = Reader(value);
    let submission = Submission::decode(&mut reader)?;
    // Earlier logs carry only the wire submission.
    let identity = if reader.0.is_empty() {
        None
    } else {
        Some(reader.number()?)
    };
    reader.finish()?;
    Ok(Intent {
        submission,
        identity,
    })
}

pub(crate) fn load(
    grant: &SourceGrant<&Engine<'_, impl Store>>,
    header: Header,
) -> Result<Vec<Intent>, Error> {
    if header.decided == u64::MAX {
        return Ok(vec![]);
    }
    let mut log: Vec<Intent> = Vec::new();
    let mut invalid = false;
    grant.records(
        &[INTENT],
        Some(&intent_name(header.decided)),
        RUN_LIMIT + 1,
        &mut |name, value| {
            let valid = decode_intent(value).is_ok_and(|intent| {
                let item = &intent.submission;
                let (previous, chain) =
                    log.last().map_or((header.decided, header.chain), |prior| {
                        (prior.submission.number, prior.submission.chain)
                    });
                if log.len() == RUN_LIMIT
                    || previous.checked_add(1) != Some(item.number)
                    || name != intent_name(item.number)
                    || !item.follows(chain)
                    || item.edit().is_err()
                {
                    return false;
                }
                log.push(intent);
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

#[cfg(test)]
#[test]
fn receipts_preserve_admission_identity_and_read_earlier_refusals() {
    let id = [13; 16];
    let refusal = Refusal::MissingNote;
    assert_eq!(
        decode_receipt(&[refusal as u8]).unwrap(),
        (None, Some(refusal))
    );
    for identity in [None, Some(0), Some(17)] {
        let bytes = encode_receipt(id, identity, Some(refusal));
        assert_eq!(
            decode_receipt(&bytes).unwrap(),
            (Some((id, identity)), Some(refusal))
        );
    }
}
