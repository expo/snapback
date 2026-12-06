//! Lossless typed Exact3 column projection for `LLP 1202` numbered `Row`s (`LLP 5000.006 §1.2`):
//!
//! - Maps declared Snapback 6 field numbers directly to positional Exact3 scalar values
//!   (`Signed`, `Text`, `Bool`, `Bytes`, `EnumTag`, `Null`) — zero hex-blob indirection!
//! - Appends Exact3's trailing `local_only: true` `_sb6_pending: Option<bool>` column so
//!   Exact3 `Engine::scan` / `Window` reads live `pending(row)` directly.
//! - Appends trailing nullable `_sb6_extra: Option<Vec<u8>>` preserving any unknown
//!   higher-numbered fields from newer compatible server revisions losslessly without refetch.
//!
//! Zero SQLite, zero `tokio`, `#![forbid(unsafe_code)]`.

// @ref LLP 5000.006#12-direct-visibility-of-pendingrow-unknown-fields-_sb6_extra-and-provisional-sentinels — typed Exact3 column projection with local_only _sb6_pending and trailing _sb6_extra unknown-field preservation
use std::collections::BTreeSet;

use snapback6_schema::{CollectionSpec, FieldType};
use snapback6_wire::row::{FieldValue, Row};

/// Host-agnostic typed column scalar matching Exact3 `exact_collection_api::Value`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exact3TypedValue {
    Null,
    Bool(bool),
    Signed(i64),
    Text(String),
    Bytes(Vec<u8>),
}

/// Ordered column projection schema for one Exact3 collection:
/// `[partition_key (optional), row_key, declared_fields..., _sb6_pending, _sb6_extra]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exact3ColumnLayout {
    pub has_partition_prefix: bool,
    /// `(field_number, field_type)` in exact positional column order matching Exact3's `Collection::fields`.
    pub fields: Vec<(u32, FieldType)>,
}

impl Exact3ColumnLayout {
    pub fn from_collection_spec(spec: &CollectionSpec, has_partition_prefix: bool) -> Self {
        Self {
            has_partition_prefix,
            fields: spec
                .fields
                .iter()
                .map(|f| (f.number, f.ty.clone()))
                .collect(),
        }
    }

    /// Total positional column count including key column(s), `_sb6_pending`, and `_sb6_extra`.
    pub fn column_count(&self) -> usize {
        usize::from(self.has_partition_prefix) + 1 + self.fields.len() + 2
    }

    pub fn pending_column_index(&self) -> usize {
        usize::from(self.has_partition_prefix) + 1 + self.fields.len()
    }

    pub fn extra_column_index(&self) -> usize {
        self.pending_column_index() + 1
    }

    /// Project a numbered Snapback 6 [`Row`] into Exact3 positional typed columns, packing
    /// any unknown higher-numbered fields into trailing `_sb6_extra` (`LLP 5000 §6.1`).
    pub fn project_row(
        &self,
        partition_key: Option<&str>,
        row_key: &str,
        row: &Row,
        is_pending: bool,
    ) -> Vec<Exact3TypedValue> {
        let mut cols = Vec::with_capacity(self.column_count());
        if self.has_partition_prefix {
            cols.push(Exact3TypedValue::Text(
                partition_key.unwrap_or("").to_owned(),
            ));
        }
        cols.push(Exact3TypedValue::Text(row_key.to_owned()));

        let mut known = BTreeSet::new();
        for (fnum, fty) in &self.fields {
            known.insert(*fnum);
            let val = match (row.get(*fnum), fty) {
                (Some(FieldValue::Int(i)), FieldType::Int) => Exact3TypedValue::Signed(*i),
                (Some(FieldValue::Text(s)), FieldType::Text) => Exact3TypedValue::Text(s.clone()),
                (Some(FieldValue::Bool(b)), FieldType::Bool) => Exact3TypedValue::Bool(*b),
                (Some(FieldValue::Bytes(b)), FieldType::Bytes | FieldType::AssetRef) => {
                    Exact3TypedValue::Bytes(b.clone())
                }
                (Some(FieldValue::Enum { tag, .. }), FieldType::Enum(_)) => {
                    Exact3TypedValue::Signed(i64::from(*tag))
                }
                _ => Exact3TypedValue::Null,
            };
            cols.push(val);
        }

        // Trailing `local_only` `_sb6_pending` column: `Bool(true)` iff uncommitted locally, else `Null`.
        cols.push(if is_pending {
            Exact3TypedValue::Bool(true)
        } else {
            Exact3TypedValue::Null
        });

        // Trailing `_sb6_extra` column: canonical encoded `Row` of unknown higher-numbered fields!
        let mut extra = Row::new();
        for (&fnum, fval) in &row.fields {
            if !known.contains(&fnum) {
                extra.fields.insert(fnum, fval.clone());
            }
        }
        if extra.fields.is_empty() {
            cols.push(Exact3TypedValue::Null);
        } else {
            cols.push(Exact3TypedValue::Bytes(extra.encode()));
        }
        cols
    }

    /// Reconstruct the complete [`Row`] (including unknown `_sb6_extra` fields) and `is_pending`
    /// flag directly from Exact3 positional typed columns!
    pub fn reconstruct_row(
        &self,
        cols: &[Exact3TypedValue],
    ) -> Result<(Option<String>, String, Row, bool), String> {
        if cols.len() != self.column_count() {
            return Err(format!(
                "column count mismatch: expected {}, got {}",
                self.column_count(),
                cols.len()
            ));
        }
        let mut idx = 0usize;
        let partition_key = if self.has_partition_prefix {
            let p = match &cols[idx] {
                Exact3TypedValue::Text(s) => s.clone(),
                other => return Err(format!("expected Text partition_key, got {other:?}")),
            };
            idx += 1;
            Some(p)
        } else {
            None
        };
        let row_key = match &cols[idx] {
            Exact3TypedValue::Text(s) => s.clone(),
            other => return Err(format!("expected Text row_key, got {other:?}")),
        };
        idx += 1;

        let mut row = Row::new();
        for (fnum, fty) in &self.fields {
            match (&cols[idx], fty) {
                (Exact3TypedValue::Null, _) => {}
                (Exact3TypedValue::Signed(i), FieldType::Int) => {
                    row.set(*fnum, FieldValue::Int(*i));
                }
                (Exact3TypedValue::Text(s), FieldType::Text) => {
                    row.set(*fnum, FieldValue::Text(s.clone()));
                }
                (Exact3TypedValue::Bool(b), FieldType::Bool) => {
                    row.set(*fnum, FieldValue::Bool(*b));
                }
                (Exact3TypedValue::Bytes(b), FieldType::Bytes | FieldType::AssetRef) => {
                    row.set(*fnum, FieldValue::Bytes(b.clone()));
                }
                (Exact3TypedValue::Signed(tag), FieldType::Enum(_)) => {
                    row.set(
                        *fnum,
                        FieldValue::Enum {
                            tag: *tag as u32,
                            payload: Vec::new(),
                        },
                    );
                }
                (other, expected) => {
                    return Err(format!(
                        "column {idx} (field #{fnum}) type mismatch: expected {expected:?}, got {other:?}"
                    ));
                }
            }
            idx += 1;
        }

        let is_pending = matches!(cols[idx], Exact3TypedValue::Bool(true));
        idx += 1;

        if let Exact3TypedValue::Bytes(extra_bytes) = &cols[idx] {
            let extra = Row::decode(extra_bytes)
                .map_err(|_| "corrupt _sb6_extra unknown-field bytes".to_string())?;
            for (fnum, fval) in extra.fields {
                row.fields.entry(fnum).or_insert(fval);
            }
        }

        Ok((partition_key, row_key, row, is_pending))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use snapback6_schema::{Convergence, FieldSpec};

    #[test]
    fn typed_exact3_column_projection_preserves_scalars_pending_and_unknown_extra_fields() {
        let spec = CollectionSpec {
            convergence: Convergence::None,
            fields: vec![
                FieldSpec {
                    number: 1,
                    name: "body".into(),
                    ty: FieldType::Text,
                    join: None,
                },
                FieldSpec {
                    number: 4,
                    name: "made_at".into(),
                    ty: FieldType::Int,
                    join: None,
                },
            ],
        };
        let layout = Exact3ColumnLayout::from_collection_spec(&spec, true);
        assert_eq!(layout.column_count(), 6);

        // Row from newer compatible server revision carrying unknown field #99!
        let mut row = Row::new();
        row.set(1, FieldValue::Text("hello exact3".into()));
        row.set(4, FieldValue::Int(12345));
        row.set(99, FieldValue::Text("future-revision-reaction".into()));

        let cols = layout.project_row(Some("root:chats:c1"), "m1", &row, true);
        assert_eq!(cols[0], Exact3TypedValue::Text("root:chats:c1".into()));
        assert_eq!(cols[1], Exact3TypedValue::Text("m1".into()));
        assert_eq!(cols[2], Exact3TypedValue::Text("hello exact3".into()));
        assert_eq!(cols[3], Exact3TypedValue::Signed(12345));
        assert_eq!(cols[4], Exact3TypedValue::Bool(true));
        assert!(matches!(cols[5], Exact3TypedValue::Bytes(_)));

        let (p, k, decoded, pending) = layout.reconstruct_row(&cols).unwrap();
        assert_eq!(p.as_deref(), Some("root:chats:c1"));
        assert_eq!(k, "m1");
        assert!(pending);
        assert_eq!(decoded, row);
    }
}
