//! Bind v1 bytes to the normal Quarry interpreter, with no protocol evaluator.

use super::packets::{Content, Edit, Outcome, Refusal};
use crate::{
    Engine, RuntimeError, Value,
    engine::{
        Context, WriteState,
        committer::{Committer, Kind, Member, Pending},
        mutation::{ProgramHost, program_attempt},
        program_batch::fault,
    },
    rows::{Bounds, Dir, Rows},
    store_port::{AnyStore, AnyTx},
};
use std::{collections::BTreeMap, fmt::Write as _};

pub(super) const NOW: i64 = 1000;
pub(super) const SOURCE: &str = include_str!("notes.q");

pub(super) fn host_and_store(
    Engine {
        store,
        schema,
        programs,
        entropy,
        minter,
        presence,
        ceilings,
        store_id,
        generation,
        dev_effects,
        #[cfg(feature = "evaluation-support")]
        evaluation_precharge,
        ..
    }: &mut Engine,
) -> (ProgramHost<'_>, &mut AnyStore) {
    let host = ProgramHost {
        schema,
        programs,
        entropy: *entropy,
        minter,
        presence: presence.clone(),
        ceilings: *ceilings,
        store_id,
        generation: *generation,
        dev_effects: *dev_effects,
        #[cfg(feature = "evaluation-support")]
        evaluation_precharge: *evaluation_precharge,
    };
    (host, store)
}

pub(super) fn run(
    host: &ProgramHost<'_>,
    tx: &AnyTx<'_>,
    edit: &Edit,
    writer: &str,
    index: usize,
) -> Result<Outcome, RuntimeError> {
    let mut args = BTreeMap::from([("key".into(), Value::String(encode_text(edit.id())))]);
    let (name, text) = match edit {
        Edit::Add { title, .. } => ("addNote", Some(("title", title))),
        Edit::Replace { title, .. } => ("replaceTitle", Some(("title", title))),
        Edit::Remove { .. } => ("removeNote", None),
        Edit::Append { text, .. } => ("appendBody", Some(("text", text))),
    };
    if let Some((field, text)) = text {
        args.insert(field.into(), Value::String(encode_text(text)));
        args.insert("bytes".into(), Value::Int(text.len() as i64));
    }

    let _fault_site = fault::enter(index);
    let mut context = Context::new(writer, args).at(NOW);
    context.generation = host.generation;
    let member = Member::new(Kind::Program, |member| {
        program_attempt(
            host,
            member,
            name,
            None,
            context,
            false,
            &serde_json::Value::Null,
            &mut None,
            false,
            None,
            &mut Vec::new(),
            &mut Default::default(),
        )
    });
    let disposition = Committer::execute(tx, member)?;
    let resolution = Committer::resolution(disposition.map(Pending::value));
    let state = resolution.pending.value.0.outcome.state;
    match state {
        WriteState::Sent {
            result: Value::Bool(wrote),
            ..
        } => Ok(Outcome::Accepted { wrote }),
        WriteState::Failed { why, .. } => {
            let refusal = match why.rule.as_deref() {
                Some("TITLE_TOO_LONG") => Refusal::TitleTooLong,
                Some("MISSING_NOTE") => Refusal::MissingNote,
                Some("ID_ALREADY_EXISTS") => Refusal::AlreadyExists,
                Some("BODY_TOO_LONG") => Refusal::BodyTooLong,
                _ => {
                    return Err(RuntimeError::Store(format!(
                        "Notes program refused: {why:?}"
                    )));
                }
            };
            Ok(Outcome::Refused(refusal))
        }
        _ => Err(RuntimeError::Store(
            "Notes program must return a boolean".into(),
        )),
    }
}

pub(super) fn image(rows: &impl Rows, key: &str) -> Result<Option<Content>, RuntimeError> {
    rows.scan(
        "notes",
        "byWireKey",
        &[Value::String(encode_text(key))],
        &Bounds::default(),
        Dir::Asc,
        1,
    )?
    .into_iter()
    .next()
    .map(|(row, _)| {
        Ok(Content {
            title: decode_text(row.field("title")?.as_str()?)?,
            body: decode_text(row.field("body")?.as_str()?)?,
        })
    })
    .transpose()
}

// Quarry text disallows Unicode control characters except tab, LF and CR.
// Escaping only those characters and the escape marker preserves ordinary
// text and makes the program's concatenation preserve the v1 bytes.
fn encode_text(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '~' => encoded.push_str("~~"),
            c if c.is_control() && !matches!(c, '\t' | '\n' | '\r') => {
                write!(encoded, "~{:02x}", u32::from(c)).expect("writing to String");
            }
            c => encoded.push(c),
        }
    }
    encoded
}

fn decode_text(text: &str) -> Result<String, RuntimeError> {
    let mut decoded = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '~' {
            decoded.push(c);
            continue;
        }
        let escaped = match chars.next() {
            Some('~') => Some('~'),
            Some(first) => first.to_digit(16).and_then(|high| {
                let low = chars.next()?.to_digit(16)?;
                char::from_u32(high * 16 + low)
            }),
            None => None,
        };
        decoded
            .push(escaped.ok_or_else(|| RuntimeError::Store("invalid Notes text escape".into()))?);
    }
    Ok(decoded)
}
