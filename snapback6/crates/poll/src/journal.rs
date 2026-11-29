use crate::{Edit, Error, REQUEST_LIMIT, Refusal, Verdict, Write, WriteId, notes::SOURCE};
use exact_collection::storage::source_record_key;
use exact_store_api::{Bound, Operation, Range, Store};
use sha2::{Digest, Sha256};

pub(crate) const TEXT_LIMIT: usize = 4_096;

pub(crate) struct Pending {
    pub order: u64,
    pub write: Write,
    pub offered: bool,
}

pub(crate) fn load(store: &impl Store, head: u64) -> Result<Vec<Pending>, Error> {
    let lo = source_record_key(SOURCE, b"I");
    let hi = source_record_key(SOURCE, b"J");
    let mut pending: Vec<Pending> = vec![];
    let mut damaged = false;
    store.range(
        Range {
            lo: Bound::Included(&lo),
            hi: Bound::Excluded(&hi),
            reverse: false,
            limit: REQUEST_LIMIT + 1,
        },
        &mut |key, value| {
            let item = (|| {
                let order = u64::from_be_bytes(key.strip_prefix(lo.as_slice())?.try_into().ok()?);
                let (&id, value) = value.split_first_chunk::<16>()?;
                let edit = decode_edit(value)?;
                (order > 0
                    && order <= head
                    && pending.len() < REQUEST_LIMIT
                    && pending.iter().all(|item| item.write.id != id))
                .then_some(Pending {
                    order,
                    write: Write { id, edit },
                    offered: false,
                })
            })();
            if let Some(item) = item {
                pending.push(item);
                true
            } else {
                damaged = true;
                false
            }
        },
    )?;
    if damaged {
        return Err(Error::DamagedJournal);
    }
    Ok(pending)
}

fn name(order: u64) -> Vec<u8> {
    [b"I".as_slice(), &order.to_be_bytes()].concat()
}

impl Pending {
    pub fn put(&self) -> Result<Operation, Error> {
        let edit = encode_edit(&self.write.edit).ok_or(Error::InvalidEdit)?;
        Ok(Operation::Put(
            name(self.order),
            [self.write.id.as_slice(), &edit].concat(),
        ))
    }

    pub fn retire(&self, verdict: Verdict) -> [Operation; 2] {
        let value = match verdict {
            Verdict::Accepted => 0,
            Verdict::Refused(reason) => reason as u8,
        };
        [
            Operation::Delete(name(self.order)),
            Operation::Put(receipt_name(self.write.id), vec![value]),
        ]
    }
}

fn receipt_name(id: WriteId) -> Vec<u8> {
    [b"V".as_slice(), &id].concat()
}

pub(crate) fn receipt(store: &impl Store, id: WriteId) -> Result<Option<Verdict>, Error> {
    let bytes = store.get(&source_record_key(SOURCE, &receipt_name(id)))?;
    match bytes.as_deref() {
        None => Ok(None),
        Some([0]) => Ok(Some(Verdict::Accepted)),
        Some([reason]) => Refusal::from_byte(*reason)
            .map(|reason| Some(Verdict::Refused(reason)))
            .map_err(|_| Error::DamagedJournal),
        _ => Err(Error::DamagedJournal),
    }
}

pub(crate) fn digest(edit: &Edit) -> [u8; 32] {
    let (tag, text) = edit_payload(edit);
    let id = edit.id().as_bytes();
    let mut hash = Sha256::new();
    hash.update([tag]);
    hash.update((id.len() as u64).to_be_bytes());
    hash.update(id);
    hash.update(text);
    hash.finalize().into()
}

fn edit_payload(edit: &Edit) -> (u8, &[u8]) {
    match edit {
        Edit::Add { title, .. } => (0, title.as_bytes()),
        Edit::Replace { title, .. } => (1, title.as_bytes()),
        Edit::Remove { .. } => (2, b""),
        Edit::Append { text, .. } => (3, text.as_bytes()),
    }
}

fn encode_edit(edit: &Edit) -> Option<Vec<u8>> {
    edit.validate_id().ok()?;
    let (tag, text) = edit_payload(edit);
    let id = edit.id().as_bytes();
    (text.len() <= TEXT_LIMIT).then(|| [&[tag, id.len() as u8], id, text].concat())
}

fn decode_edit(bytes: &[u8]) -> Option<Edit> {
    let (&[tag, len], bytes) = bytes.split_first_chunk::<2>()?;
    let (id, text) = bytes.split_at_checked(len as usize)?;
    let id = std::str::from_utf8(id).ok()?.to_owned();
    let text = std::str::from_utf8(text).ok()?.to_owned();
    if text.len() > TEXT_LIMIT {
        return None;
    }
    let edit = match tag {
        0 => Edit::Add { id, title: text },
        1 => Edit::Replace { id, title: text },
        2 if text.is_empty() => Edit::Remove { id },
        3 => Edit::Append { id, text },
        _ => return None,
    };
    edit.validate_id().ok()?;
    Some(edit)
}
