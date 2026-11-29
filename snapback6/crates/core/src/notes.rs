//! The one collection stores both the confirmed value and any pending projection.

use crate::{Error, wire::Edit};
use exact_collection_api::{
    Anchor, Collection, Coverage, Cut, Delta, DeltaEdit, Demand, Descriptor, Field, Holding, Mark,
    Projection, Row, Scalar, Source, Span, Value,
};

pub(crate) const SOURCE: u32 = 1;
const NOTES: u32 = 1;

pub(crate) static SCHEMA: Descriptor<'static> = Descriptor {
    sources: &[Source {
        id: SOURCE,
        collections: &[NOTES],
    }],
    collections: &[Collection {
        id: NOTES,
        holding: Holding::Windowed,
        shape: NOTES,
        version: 1,
        // The final two fields carry the local projection. They don't travel on the wire.
        fields: &[
            Field {
                number: 1,
                scalar: Scalar::Text,
                nullable: false,
                apart: None,
            },
            Field {
                number: 2,
                scalar: Scalar::Text,
                nullable: true,
                apart: None,
            },
            Field {
                number: 3,
                scalar: Scalar::Boolean,
                nullable: false,
                apart: None,
            },
            Field {
                number: 4,
                scalar: Scalar::Text,
                nullable: true,
                apart: None,
            },
        ],
        primary: &[1],
        order: &[Projection {
            field: 1,
            descending: false,
        }],
        prefix_len: 0,
    }],
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Note {
    pub id: String,
    pub title: String,
    pub pending: bool,
}

#[derive(Default, Eq, PartialEq)]
pub(crate) struct Record {
    pub(crate) confirmed: Option<String>,
    pending: Option<Option<String>>,
}

impl Record {
    pub(crate) fn decode(row: &Row) -> Result<Self, Error> {
        let [
            Value::Text(_),
            confirmed,
            Value::Boolean(pending),
            projection,
        ] = &row.fields[..]
        else {
            return Err(Error::DamagedJournal);
        };
        Ok(Self {
            confirmed: title(confirmed)?,
            pending: if *pending {
                Some(title(projection)?)
            } else {
                None
            },
        })
    }

    pub(crate) fn visible(&self) -> &Option<String> {
        self.pending.as_ref().unwrap_or(&self.confirmed)
    }

    pub(crate) fn predict(&mut self, edit: &Edit) {
        let mut value = self.visible().clone();
        if edit.apply(&mut value).is_ok() {
            self.pending = Some(value);
        }
    }

    pub(crate) fn confirmed(value: Option<String>) -> Self {
        Self {
            confirmed: value,
            pending: None,
        }
    }

    pub(crate) fn delta(self, id: String) -> Delta {
        let edit = if self.confirmed.is_none() && self.visible().is_none() {
            DeltaEdit::Remove(key(&id))
        } else {
            let pending = self.pending.is_some();
            DeltaEdit::Put(Row {
                shape: NOTES,
                version: 1,
                fields: vec![
                    Value::Text(id),
                    self.confirmed.map_or(Value::Null, Value::Text),
                    Value::Boolean(pending),
                    self.pending.flatten().map_or(Value::Null, Value::Text),
                ],
            })
        };
        Delta {
            collection: NOTES,
            edit,
        }
    }
}

fn title(value: &Value) -> Result<Option<String>, Error> {
    match value {
        Value::Null => Ok(None),
        Value::Text(title) => Ok(Some(title.clone())),
        _ => Err(Error::DamagedJournal),
    }
}

pub(crate) fn present(row: &Row) -> Result<Option<Note>, Error> {
    let Some(Value::Text(id)) = row.fields.first() else {
        return Err(Error::DamagedJournal);
    };
    let record = Record::decode(row)?;
    Ok(record.visible().as_ref().map(|title| Note {
        id: id.clone(),
        title: title.clone(),
        pending: record.pending.is_some(),
    }))
}

pub(crate) fn key(id: &str) -> Vec<Value> {
    vec![Value::Text(id.to_owned())]
}

pub(crate) fn collection() -> u32 {
    NOTES
}

pub(crate) fn load_span() -> Delta {
    Delta {
        collection: NOTES,
        edit: DeltaEdit::Mark(Mark {
            span: Span {
                prefix: vec![],
                lo: Cut::Low,
                hi: Cut::High,
            },
            coverage: Coverage::Loaded,
        }),
    }
}

pub(crate) fn demand() -> Demand {
    Demand {
        collection: NOTES,
        prefix: vec![],
        anchor: Anchor::Start,
        before: 0,
        after: 256,
        velocity_rows_per_second: 0.0,
    }
}
