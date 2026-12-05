//! Canonical LLP 1202 numbered-field row values and operations (including
//! canonical key-only `PutIfAbsent` and schema-declared semilattice `Join`).

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use crate::codec::{CodecError, Reader, Writer};
use crate::{MAX_COLLECTION_BYTES, MAX_KEY_BYTES, MAX_TEXT_BYTES};

/// One numbered field value in LLP 1202 canonical form.
///
/// `Enum` carries both its numeric variant tag and opaque payload bytes so an
/// older client on an `open` enum preserves unknown variants verbatim across
/// round-trips.
// @ref LLP 5000.005#d2-permanent-update_required-separated-queued-op-recovery-and-closedopen-enums-amending-llp-5000-6 — open enum verbatim preservation
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum FieldValue {
    Int(i64),
    Text(String),
    Bool(bool),
    Bytes(Vec<u8>),
    Enum { tag: u32, payload: Vec<u8> },
}

impl FieldValue {
    pub fn encode(&self, w: &mut Writer) {
        match self {
            Self::Int(v) => {
                w.u8(1);
                w.i64(*v);
            }
            Self::Text(s) => {
                w.u8(2);
                w.text16(s);
            }
            Self::Bool(b) => {
                w.u8(3);
                w.u8(u8::from(*b));
            }
            Self::Bytes(b) => {
                w.u8(4);
                w.bytes16(b);
            }
            Self::Enum { tag, payload } => {
                w.u8(5);
                w.u32(*tag);
                w.bytes16(payload);
            }
        }
    }

    pub fn decode(r: &mut Reader<'_>) -> Result<Self, CodecError> {
        match r.u8()? {
            1 => Ok(Self::Int(r.i64()?)),
            2 => Ok(Self::Text(r.text16(MAX_TEXT_BYTES)?)),
            3 => match r.u8()? {
                0 => Ok(Self::Bool(false)),
                1 => Ok(Self::Bool(true)),
                _ => Err(CodecError),
            },
            4 => Ok(Self::Bytes(r.bytes16(MAX_TEXT_BYTES)?)),
            5 => {
                let tag = r.u32()?;
                let payload = r.bytes16(MAX_TEXT_BYTES)?;
                Ok(Self::Enum { tag, payload })
            }
            _ => Err(CodecError),
        }
    }
}

/// Canonical row image keyed by permanent field numbers (ascending order on the wire).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Row {
    pub fields: BTreeMap<u32, FieldValue>,
}

impl Row {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&mut self, field_number: u32, value: FieldValue) -> &mut Self {
        self.fields.insert(field_number, value);
        self
    }

    pub fn get(&self, field_number: u32) -> Option<&FieldValue> {
        self.fields.get(&field_number)
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u16(self.fields.len() as u16);
        for (&num, val) in &self.fields {
            w.u32(num);
            val.encode(&mut w);
        }
        w.finish()
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut r = Reader::new(bytes);
        let count = r.u16()? as usize;
        let mut fields = BTreeMap::new();
        let mut prev: Option<u32> = None;
        for _ in 0..count {
            let num = r.u32()?;
            if num == 0 || prev.is_some_and(|p| num <= p) {
                return Err(CodecError);
            }
            prev = Some(num);
            let val = FieldValue::decode(&mut r)?;
            fields.insert(num, val);
        }
        r.finish()?;
        Ok(Self { fields })
    }
}

/// True join-semilattice field combinators permitted on `convergent` collections.
// @ref LLP 5000.004#d1-schema-declared-convergence-and-conditional-adoption-of-exact3-llp-1203002 — strictly associative, commutative, idempotent joins
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum JoinKind {
    Min = 1,
    Max = 2,
    Or = 3,
    And = 4,
}

impl JoinKind {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Min),
            2 => Some(Self::Max),
            3 => Some(Self::Or),
            4 => Some(Self::And),
            _ => None,
        }
    }

    /// Apply a provably commutative, associative, idempotent join.
    pub fn apply(self, current: Option<&FieldValue>, incoming: &FieldValue) -> Option<FieldValue> {
        match (self, current, incoming) {
            (Self::Min, None, FieldValue::Int(b)) => Some(FieldValue::Int(*b)),
            (Self::Min, Some(FieldValue::Int(a)), FieldValue::Int(b)) => {
                Some(FieldValue::Int((*a).min(*b)))
            }
            (Self::Max, None, FieldValue::Int(b)) => Some(FieldValue::Int(*b)),
            (Self::Max, Some(FieldValue::Int(a)), FieldValue::Int(b)) => {
                Some(FieldValue::Int((*a).max(*b)))
            }
            (Self::Or, None, FieldValue::Bool(b)) => Some(FieldValue::Bool(*b)),
            (Self::Or, Some(FieldValue::Bool(a)), FieldValue::Bool(b)) => {
                Some(FieldValue::Bool(*a || *b))
            }
            (Self::And, None, FieldValue::Bool(b)) => Some(FieldValue::Bool(*b)),
            (Self::And, Some(FieldValue::Bool(a)), FieldValue::Bool(b)) => {
                Some(FieldValue::Bool(*a && *b))
            }
            _ => None,
        }
    }
}

/// Wire operations decided by the server and folded locally for optimistic views.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Operation {
    Add {
        collection: String,
        key: String,
        row: Row,
    },
    Set {
        collection: String,
        key: String,
        fields: BTreeMap<u32, FieldValue>,
    },
    Put {
        collection: String,
        key: String,
        row: Row,
    },
    Remove {
        collection: String,
        key: String,
    },
    /// Canonical set-membership mark: inserts if absent, `unchanged` if present (never `exists`).
    // @ref LLP 5000.004#d1-schema-declared-convergence-and-conditional-adoption-of-exact3-llp-1203002 — PutIfAbsent for key-only convergent marks
    PutIfAbsent {
        collection: String,
        key: String,
        row: Row,
    },
    /// Lowered schema-declared semilattice join on a `convergent` collection.
    Join {
        collection: String,
        key: String,
        joins: Vec<(u32, JoinKind, FieldValue)>,
    },
}

impl Operation {
    pub fn collection(&self) -> &str {
        match self {
            Self::Add { collection, .. }
            | Self::Set { collection, .. }
            | Self::Put { collection, .. }
            | Self::Remove { collection, .. }
            | Self::PutIfAbsent { collection, .. }
            | Self::Join { collection, .. } => collection,
        }
    }

    pub fn key(&self) -> &str {
        match self {
            Self::Add { key, .. }
            | Self::Set { key, .. }
            | Self::Put { key, .. }
            | Self::Remove { key, .. }
            | Self::PutIfAbsent { key, .. }
            | Self::Join { key, .. } => key,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        match self {
            Self::Add {
                collection,
                key,
                row,
            } => {
                w.u8(1);
                w.text16(collection);
                w.text16(key);
                w.bytes16(&row.encode());
            }
            Self::Set {
                collection,
                key,
                fields,
            } => {
                w.u8(2);
                w.text16(collection);
                w.text16(key);
                w.u16(fields.len() as u16);
                for (&num, val) in fields {
                    w.u32(num);
                    val.encode(&mut w);
                }
            }
            Self::Put {
                collection,
                key,
                row,
            } => {
                w.u8(3);
                w.text16(collection);
                w.text16(key);
                w.bytes16(&row.encode());
            }
            Self::Remove { collection, key } => {
                w.u8(4);
                w.text16(collection);
                w.text16(key);
            }
            Self::PutIfAbsent {
                collection,
                key,
                row,
            } => {
                w.u8(5);
                w.text16(collection);
                w.text16(key);
                w.bytes16(&row.encode());
            }
            Self::Join {
                collection,
                key,
                joins,
            } => {
                w.u8(6);
                w.text16(collection);
                w.text16(key);
                w.u16(joins.len() as u16);
                for (num, kind, val) in joins {
                    w.u32(*num);
                    w.u8(*kind as u8);
                    val.encode(&mut w);
                }
            }
        }
        w.finish()
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut r = Reader::new(bytes);
        let op = match r.u8()? {
            1 => {
                let collection = r.text16(MAX_COLLECTION_BYTES)?;
                let key = r.text16(MAX_KEY_BYTES)?;
                let row = Row::decode(&r.bytes16(crate::MAX_OP_BYTES)?)?;
                Self::Add {
                    collection,
                    key,
                    row,
                }
            }
            2 => {
                let collection = r.text16(MAX_COLLECTION_BYTES)?;
                let key = r.text16(MAX_KEY_BYTES)?;
                let count = r.u16()? as usize;
                let mut fields = BTreeMap::new();
                for _ in 0..count {
                    let num = r.u32()?;
                    if num == 0 {
                        return Err(CodecError);
                    }
                    fields.insert(num, FieldValue::decode(&mut r)?);
                }
                Self::Set {
                    collection,
                    key,
                    fields,
                }
            }
            3 => {
                let collection = r.text16(MAX_COLLECTION_BYTES)?;
                let key = r.text16(MAX_KEY_BYTES)?;
                let row = Row::decode(&r.bytes16(crate::MAX_OP_BYTES)?)?;
                Self::Put {
                    collection,
                    key,
                    row,
                }
            }
            4 => {
                let collection = r.text16(MAX_COLLECTION_BYTES)?;
                let key = r.text16(MAX_KEY_BYTES)?;
                Self::Remove { collection, key }
            }
            5 => {
                let collection = r.text16(MAX_COLLECTION_BYTES)?;
                let key = r.text16(MAX_KEY_BYTES)?;
                let row = Row::decode(&r.bytes16(crate::MAX_OP_BYTES)?)?;
                Self::PutIfAbsent {
                    collection,
                    key,
                    row,
                }
            }
            6 => {
                let collection = r.text16(MAX_COLLECTION_BYTES)?;
                let key = r.text16(MAX_KEY_BYTES)?;
                let count = r.u16()? as usize;
                let mut joins = Vec::with_capacity(count.min(64));
                for _ in 0..count {
                    let num = r.u32()?;
                    let kind = JoinKind::from_u8(r.u8()?).ok_or(CodecError)?;
                    let val = FieldValue::decode(&mut r)?;
                    joins.push((num, kind, val));
                }
                Self::Join {
                    collection,
                    key,
                    joins,
                }
            }
            _ => return Err(CodecError),
        };
        r.finish()?;
        Ok(op)
    }

    /// Pure deterministic execution of one operation against an optional stored row.
    /// Returns `Ok(true)` if the row changed, `Ok(false)` if unchanged, or `Err(reason)`.
    pub fn apply(&self, current: &mut Option<Row>) -> Result<bool, u8> {
        match self {
            Self::Add { row, .. } => {
                if current.is_some() {
                    return Err(crate::reason::EXISTS);
                }
                *current = Some(row.clone());
                Ok(true)
            }
            Self::Set { fields, .. } => {
                let Some(existing) = current.as_mut() else {
                    return Err(crate::reason::MISSING);
                };
                let mut changed = false;
                for (&num, val) in fields {
                    if existing.fields.get(&num) != Some(val) {
                        existing.fields.insert(num, val.clone());
                        changed = true;
                    }
                }
                Ok(changed)
            }
            Self::Put { row, .. } => {
                if current.as_ref() == Some(row) {
                    Ok(false)
                } else {
                    *current = Some(row.clone());
                    Ok(true)
                }
            }
            Self::Remove { .. } => Ok(current.take().is_some()),
            Self::PutIfAbsent { row, .. } => {
                if current.is_some() {
                    Ok(false)
                } else {
                    *current = Some(row.clone());
                    Ok(true)
                }
            }
            Self::Join { joins, .. } => {
                let mut next = current.clone().unwrap_or_default();
                let mut changed = current.is_none();
                for (num, kind, incoming) in joins {
                    let prev = next.fields.get(num);
                    let merged = kind
                        .apply(prev, incoming)
                        .ok_or(crate::reason::INVALID_FIELD)?;
                    if prev != Some(&merged) {
                        next.fields.insert(*num, merged);
                        changed = true;
                    }
                }
                if changed {
                    *current = Some(next);
                }
                Ok(changed)
            }
        }
    }
}
