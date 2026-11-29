use crate::{
    Error, drafts,
    wire::{Content, Edit, Image},
};
use exact_collection_api::{
    Anchor, Collection, Coverage, Cut, Delta, DeltaEdit, Demand, Descriptor, Field, Holding, Mark,
    Projection, Row, Scalar, Source, Span, Value,
};
use std::collections::BTreeMap;

pub(crate) const SOURCE: u32 = 1;
const NOTES: u32 = 1;
const WINDOW_LIMIT: usize = 256;

pub(crate) static SCHEMA: Descriptor<'static> = Descriptor {
    sources: &[Source {
        id: SOURCE,
        collections: &[NOTES],
    }],
    collections: &[
        Collection {
            id: NOTES,
            holding: Holding::Windowed,
            shape: NOTES,
            version: 1,
            fields: &[text(1), text(2), text(3)],
            primary: &[1],
            order: &[Projection {
                field: 1,
                descending: false,
            }],
            prefix_len: 0,
        },
        drafts::DESCRIPTOR,
    ],
};

pub(crate) const fn text(number: u32) -> Field {
    Field {
        number,
        scalar: Scalar::Text,
        nullable: false,
        apart: None,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Note {
    pub id: String,
    pub title: String,
    pub body: String,
    pub pending: bool,
}

pub(crate) fn delta(image: Image) -> Delta {
    let edit = match image.row {
        Some(row) => DeltaEdit::Put(Row {
            shape: NOTES,
            version: 1,
            fields: vec![
                Value::Text(image.id),
                Value::Text(row.title),
                Value::Text(row.body),
            ],
        }),
        None => DeltaEdit::Remove(key(&image.id)),
    };
    Delta {
        collection: NOTES,
        edit,
    }
}

pub(crate) fn project<'a>(
    confirmed: impl Iterator<Item = &'a Row>,
    pending: &[Edit],
) -> Result<Vec<Note>, Error> {
    let mut rows = BTreeMap::new();
    for row in confirmed {
        let [Value::Text(id), Value::Text(title), Value::Text(body)] = &row.fields[..] else {
            return Err(Error::DamagedJournal);
        };
        rows.insert(
            id.as_str(),
            (
                Some(Content {
                    title: title.clone(),
                    body: body.clone(),
                }),
                false,
            ),
        );
    }
    for edit in pending {
        let (row, changed) = rows.entry(edit.id()).or_default();
        if let Ok(wrote) = edit.apply(row) {
            *changed |= wrote;
        }
    }
    let visible: Vec<_> = rows
        .into_iter()
        .filter_map(|(id, (row, pending))| {
            row.map(|Content { title, body }| Note {
                id: id.to_owned(),
                title,
                body,
                pending,
            })
        })
        .collect();
    if visible.len() > WINDOW_LIMIT {
        return Err(Error::WindowLimit);
    }
    Ok(visible)
}

pub(crate) fn key(id: &str) -> Vec<Value> {
    vec![Value::Text(id.to_owned())]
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
        after: WINDOW_LIMIT as u32,
        velocity_rows_per_second: 0.0,
    }
}
