use crate::{Error, notes};
use exact_collection_api::{Collection, Delta, DeltaEdit, Holding, Projection, Row, Value};

pub(crate) const SOURCE: u32 = 2;
pub(crate) const COLLECTION: u32 = 2;

pub(crate) const DESCRIPTOR: Collection<'static> = Collection {
    id: COLLECTION,
    holding: Holding::Resident,
    shape: COLLECTION,
    version: 1,
    fields: &[notes::text(1), notes::text(2)],
    primary: &[1],
    order: &[Projection {
        field: 1,
        descending: false,
    }],
    prefix_len: 0,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Draft {
    pub note: String,
    pub text: String,
}

impl Draft {
    pub(crate) fn decode(row: Row) -> Result<Self, Error> {
        match <[Value; 2]>::try_from(row.fields) {
            Ok([Value::Text(note), Value::Text(text)]) => Ok(Self { note, text }),
            _ => Err(Error::DamagedJournal),
        }
    }

    pub(crate) fn put(self) -> Delta {
        Delta {
            collection: COLLECTION,
            edit: DeltaEdit::Put(Row {
                shape: COLLECTION,
                version: 1,
                fields: vec![Value::Text(self.note), Value::Text(self.text)],
            }),
        }
    }
}

pub(crate) fn remove(note: &str) -> Delta {
    Delta {
        collection: COLLECTION,
        edit: DeltaEdit::Remove(notes::key(note)),
    }
}
