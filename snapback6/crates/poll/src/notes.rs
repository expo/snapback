use crate::{Content, Draft, Edit, Error, Note};
use exact_collection_api::{
    Anchor, Collection, Coverage, Cut, Delta, DeltaEdit, Demand, Descriptor, Field, Holding, Mark,
    Page, Projection, Row, Scalar, Source, Span, Ticket, Value,
};
use std::collections::BTreeMap;

pub(crate) const SOURCE: u32 = 1;
pub(crate) const NOTES: u32 = 1;
pub(crate) const DRAFTS: u32 = 2;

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
        Collection {
            id: DRAFTS,
            holding: Holding::Resident,
            shape: DRAFTS,
            version: 1,
            fields: &[text(1), text(2)],
            primary: &[1],
            order: &[Projection {
                field: 1,
                descending: false,
            }],
            prefix_len: 0,
        },
    ],
};

const fn text(number: u32) -> Field {
    Field {
        number,
        scalar: Scalar::Text,
        nullable: false,
        apart: None,
    }
}

pub(crate) fn replacement(ticket: Ticket, rows: BTreeMap<String, Content>) -> Delta {
    Delta {
        collection: NOTES,
        edit: DeltaEdit::Replace(Page {
            ticket,
            served_position: None,
            rows: rows
                .into_iter()
                .map(|(id, row)| Row {
                    shape: NOTES,
                    version: 1,
                    fields: vec![
                        Value::Text(id),
                        Value::Text(row.title),
                        Value::Text(row.body),
                    ],
                })
                .collect(),
        }),
    }
}

pub(crate) fn draft_row(note: &str, text: &str) -> Delta {
    Delta {
        collection: DRAFTS,
        edit: DeltaEdit::Put(Row {
            shape: DRAFTS,
            version: 1,
            fields: vec![Value::Text(note.to_owned()), Value::Text(text.to_owned())],
        }),
    }
}

pub(crate) fn decode_draft(row: Row) -> Result<Draft, Error> {
    match <[Value; 2]>::try_from(row.fields) {
        Ok([Value::Text(note), Value::Text(text)]) => Ok(Draft { note, text }),
        _ => Err(Error::DamagedJournal),
    }
}

pub(crate) fn remove_draft(note: &str) -> Delta {
    Delta {
        collection: DRAFTS,
        edit: DeltaEdit::Remove(key(note)),
    }
}

pub(crate) fn decode_note(row: &Row) -> Result<(String, Content), Error> {
    let [Value::Text(id), Value::Text(title), Value::Text(body)] = &row.fields[..] else {
        return Err(Error::DamagedJournal);
    };
    Ok((
        id.clone(),
        Content {
            title: title.clone(),
            body: body.clone(),
        },
    ))
}

pub(crate) type Rows = BTreeMap<String, (Option<Content>, bool)>;

pub(crate) fn project<'a>(mut rows: Rows, pending: impl Iterator<Item = &'a Edit>) -> Vec<Note> {
    for edit in pending {
        let (row, changed) = rows.entry(edit.id().to_owned()).or_default();
        if let Ok(wrote) = edit.apply(row) {
            *changed |= wrote;
        }
    }
    rows.into_iter()
        .filter_map(|(id, (row, pending))| {
            row.map(|Content { title, body }| Note {
                id,
                title,
                body,
                pending,
            })
        })
        .collect()
}

pub(crate) fn key(id: &str) -> Vec<Value> {
    vec![Value::Text(id.to_owned())]
}

pub(crate) fn load_span() -> Delta {
    Delta {
        collection: NOTES,
        edit: DeltaEdit::Mark(Mark {
            span: span(),
            coverage: Coverage::Loaded,
        }),
    }
}

pub(crate) fn span() -> Span {
    Span {
        prefix: vec![],
        lo: Cut::Low,
        hi: Cut::High,
    }
}

pub(crate) fn demand() -> Demand {
    Demand {
        collection: NOTES,
        prefix: vec![],
        anchor: Anchor::Start,
        before: 0,
        after: 127,
        velocity_rows_per_second: 0.0,
    }
}
