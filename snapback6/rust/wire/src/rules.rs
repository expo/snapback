//! Closed-form deterministic row-level operations and stack-machine interpreter
//! (`LLP 5000.008`, `LLP 5000 §7.3`, aligned with Exact3 `LLP 1203.002` invariants).
//!
//! Structural guarantees:
//! - Strictly `#![no_std]` + `alloc`, `#![forbid(unsafe_code)]`.
//! - Table-versioned canonical binary encoding with SHA-256 digest (`compute_rule_image_digest`).
//! - **All reads and guards strictly precede all writes** (`ReadAfterWrite` rejected at decode).
//! - **Slot-bound writes**: every write targets a row slot (`0..MAX_OP_READS`) bound during the
//!   read phase, eliminating implicit post-write reads and unifying net-change coalescing.
//! - **Static decode-time verification**: stack underflow/overflow, final stack height `0`,
//!   operand type checking (including `Enum` and `Bytes`), `app_code != 0`, ascending field order,
//!   bounded `partitions <= 4`, `params <= 16`, `reads <= 8`, `writes <= 8`, `steps <= 256`,
//!   `stack <= 32`, and declared `writes_collections`.
//! - **One shared interpreter** runs identically on `ReferenceTier3Server`, `Tier3SqlServer`,
//!   and `Tier3SyncDriver` local CQRS overlay.

// @ref LLP 5000.008#bytecode-specification-snapback6-wirerules — canonical #![no_std] slot-bound closed-form bytecode, static validator, and deterministic interpreter
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use crate::codec::{CodecError, Reader, Writer};
use crate::row::{FieldValue, JoinKind, Row};
use crate::{Digest32, reason, sha256};

pub const CLOSED_FORM_MAGIC: [u8; 4] = *b"SB6O";
pub const CLOSED_FORM_TABLE_VERSION: u16 = 1;
pub const MAX_OP_PARTITIONS: usize = 4;
pub const MAX_OP_PARAMS: usize = 16;
pub const MAX_OP_READS: usize = 8;
pub const MAX_OP_WRITES: usize = 8;
pub const MAX_OP_STEPS: usize = 256;
pub const MAX_OP_STACK: usize = 32;
pub const MAX_OP_TEXT_BYTES: usize = 4096;
pub const MAX_OP_BYTES_LIT: usize = 4096;

/// Explicit caller authority policy on a [`ClosedFormOp`] (`LLP 5000.008 D1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum CallerPolicy {
    /// Any active reader/writer of the target partition(s) (`Owner` or `Member`).
    #[default]
    Readers = 0,
    /// Partition `Owner` only.
    OwnerOnly = 1,
    /// Internal `__snapback_service__` seat only (e.g. `§7.4` workers & webhooks).
    ServiceOnly = 2,
    /// Either active partition reader/writer OR `__snapback_service__`.
    ReadersOrService = 3,
}

impl CallerPolicy {
    pub fn from_u8(v: u8) -> Result<Self, CodecError> {
        match v {
            0 => Ok(Self::Readers),
            1 => Ok(Self::OwnerOnly),
            2 => Ok(Self::ServiceOnly),
            3 => Ok(Self::ReadersOrService),
            _ => Err(CodecError),
        }
    }
}

/// Scalar type tags supported by the closed-form stack VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum OpType {
    Int = 1,
    Text = 2,
    Bool = 3,
    Bytes = 4,
    Enum = 5,
}

impl OpType {
    pub fn from_u8(v: u8) -> Result<Self, CodecError> {
        match v {
            1 => Ok(Self::Int),
            2 => Ok(Self::Text),
            3 => Ok(Self::Bool),
            4 => Ok(Self::Bytes),
            5 => Ok(Self::Enum),
            _ => Err(CodecError),
        }
    }
}

/// Runtime / wire scalar value carried by `CallOp` arguments and stack slots.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum OpValue {
    Null,
    Int(i64),
    Text(String),
    Bool(bool),
    Bytes(Vec<u8>),
    Enum(u32),
}

impl OpValue {
    pub fn op_type(&self) -> Option<OpType> {
        match self {
            Self::Null => None,
            Self::Int(_) => Some(OpType::Int),
            Self::Text(_) => Some(OpType::Text),
            Self::Bool(_) => Some(OpType::Bool),
            Self::Bytes(_) => Some(OpType::Bytes),
            Self::Enum(_) => Some(OpType::Enum),
        }
    }

    pub fn from_field_value(fv: &FieldValue) -> Self {
        match fv {
            FieldValue::Int(i) => Self::Int(*i),
            FieldValue::Text(s) => Self::Text(s.clone()),
            FieldValue::Bool(b) => Self::Bool(*b),
            FieldValue::Bytes(b) => Self::Bytes(b.clone()),
            FieldValue::Enum { tag, .. } => Self::Enum(*tag),
        }
    }

    pub fn to_field_value(&self) -> Option<FieldValue> {
        match self {
            Self::Null => None,
            Self::Int(i) => Some(FieldValue::Int(*i)),
            Self::Text(s) => Some(FieldValue::Text(s.clone())),
            Self::Bool(b) => Some(FieldValue::Bool(*b)),
            Self::Bytes(b) => Some(FieldValue::Bytes(b.clone())),
            Self::Enum(tag) => Some(FieldValue::Enum {
                tag: *tag,
                payload: Vec::new(),
            }),
        }
    }
}

/// Actor role on a target partition exposed via `PushRole(partition_idx)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpRole {
    Owner = 0,
    Member = 1,
    Service = 2,
    None = -1,
}

impl OpRole {
    pub fn as_i64(self) -> i64 {
        match self {
            Self::Owner => 0,
            Self::Member => 1,
            Self::Service => 2,
            Self::None => -1,
        }
    }
}

/// Slot-bound postfix VM instruction (`LLP 5000.008 §2`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum OpInstr {
    // --- Inputs & Literals ---
    PushParam(u8),
    PushActor,
    PushRole(u8),
    PushNowMs,
    PushPartitionRootId(u8),
    PushLit(OpValue),

    // --- Bounded Slot Bindings & Reads (strictly BEFORE first Write*) ---
    /// Pops `key: Text`, reads `(partitions[partition_idx], collection, key)` into `slot`.
    BindRow {
        slot: u8,
        partition_idx: u8,
        collection: String,
    },
    /// Pops `key: Text`, binds fresh row slot (optimistic `Held(None)` on device when newest
    /// segment is held; exact lookup on server).
    BindFreshRow {
        slot: u8,
        partition_idx: u8,
        collection: String,
    },
    /// Binds `partitions[partition_idx]`'s own root row into `slot`.
    BindRoot {
        slot: u8,
        partition_idx: u8,
    },
    /// Read-only bind of `partitions[partition_idx]`'s `through` parent root row into `slot`
    /// (server enforces `can_read` on parent -> `Held(None)` if unreadable, zero §8.4 leak!).
    BindParentRoot {
        slot: u8,
        partition_idx: u8,
    },
    SlotExists {
        slot: u8,
    },
    ReadField {
        slot: u8,
        field_number: u32,
        ty: OpType,
    },
    RequireRow {
        slot: u8,
        app_code: u16,
    },
    RequireAbsent {
        slot: u8,
        app_code: u16,
    },

    // --- Pure Deterministic Expressions ---
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    Not,
    CheckedAdd,
    CheckedSub,
    ByteLen,
    IsNull,
    Coalesce,

    // --- Guards (strictly BEFORE first Write*) ---
    Require {
        app_code: u16,
    },

    // --- Slot-Bound Atomic Writes (strictly AFTER all reads & guards) ---
    /// Pops `field_numbers.len()` values in ascending field order; replaces/inserts row in `slot`.
    WritePut {
        slot: u8,
        field_numbers: Vec<u32>,
    },
    /// Pops `field_numbers.len()` values in ascending field order; patches existing row in `slot`.
    WriteSet {
        slot: u8,
        field_numbers: Vec<u32>,
    },
    /// Pops 1 value; applies convergent [`JoinKind`] to `field_number` in `slot`.
    WriteJoin {
        slot: u8,
        field_number: u32,
        kind: JoinKind,
    },
    /// Deletes the row bound in `slot`.
    WriteRemove {
        slot: u8,
    },
}

/// Complete declared closed-form operation stored in `ReleaseManifest.operations`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ClosedFormOp {
    pub op_id: u32,
    pub name: String,
    pub partition_count: u8,
    pub caller_policy: CallerPolicy,
    pub params: Vec<OpType>,
    pub writes_collections: Vec<String>,
    pub code: Vec<OpInstr>,
}

impl ClosedFormOp {
    /// Collect all distinct permanent `app_code` values referenced by guards in `self.code`.
    pub fn referenced_app_codes(&self) -> Vec<u16> {
        let mut out = Vec::new();
        for instr in &self.code {
            let code = match instr {
                OpInstr::Require { app_code }
                | OpInstr::RequireRow { app_code, .. }
                | OpInstr::RequireAbsent { app_code, .. } => Some(*app_code),
                _ => None,
            };
            if let Some(c) = code
                && !out.contains(&c)
            {
                out.push(c);
            }
        }
        out.sort_unstable();
        out
    }

    /// Collect all `(partition_idx, collection)` pairs read by this op (for collection-scoped barriers).
    pub fn read_collections(&self) -> Vec<(u8, String)> {
        let mut out = Vec::new();
        for instr in &self.code {
            if let OpInstr::BindRow {
                partition_idx,
                collection,
                ..
            }
            | OpInstr::BindFreshRow {
                partition_idx,
                collection,
                ..
            } = instr
            {
                let pair = (*partition_idx, collection.clone());
                if !out.contains(&pair) {
                    out.push(pair);
                }
            }
        }
        out
    }
}

/// Exhaustive static validation error for [`ClosedFormOp`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpValidationError {
    ZeroOpId,
    PartitionCountOutOfRange,
    TooManyParams,
    TooManySteps,
    TooManyReads,
    TooManyWrites,
    ReadAfterWrite { at: usize },
    GuardAfterWrite { at: usize },
    StackUnderflow { at: usize },
    StackOverflow { at: usize },
    StackNotEmpty { remaining: usize },
    TypeMismatch { at: usize },
    ParamOutOfRange { at: usize },
    PartitionIdxOutOfRange { at: usize },
    SlotOrder { at: usize },
    UnboundSlot { at: usize },
    WriteToReadOnlySlot { at: usize },
    UndeclaredWriteCollection { at: usize },
    EmptyFieldList { at: usize },
    NonAscendingFields { at: usize },
    ZeroAppCode { at: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StackTy {
    Typed(OpType),
    Nullable(OpType),
    AnyNull,
}

impl StackTy {
    fn base_type(self) -> Option<OpType> {
        match self {
            Self::Typed(t) | Self::Nullable(t) => Some(t),
            Self::AnyNull => None,
        }
    }

    fn matches_non_null(self, expected: OpType) -> bool {
        matches!(self, Self::Typed(t) | Self::Nullable(t) if t == expected)
    }

    fn matches_eq_compat(a: Self, b: Self) -> bool {
        match (a.base_type(), b.base_type()) {
            (Some(ta), Some(tb)) => ta == tb,
            (None, _) | (_, None) => true,
        }
    }
}

#[derive(Clone, Debug)]
struct SlotMeta {
    writable: bool,
    collection: Option<String>,
}

/// Static decode-time / release-activation validator (`LLP 5000.008 §3`).
///
/// Guarantees every accepted [`ClosedFormOp`] is strictly bounded, type-sound, slot-ordered,
/// reads-before-writes, and stack-balanced with final stack height `0`.
pub fn validate_op(op: &ClosedFormOp) -> Result<(), OpValidationError> {
    if op.op_id == 0 {
        return Err(OpValidationError::ZeroOpId);
    }
    if op.partition_count == 0 || (op.partition_count as usize) > MAX_OP_PARTITIONS {
        return Err(OpValidationError::PartitionCountOutOfRange);
    }
    if op.params.len() > MAX_OP_PARAMS {
        return Err(OpValidationError::TooManyParams);
    }
    if op.code.len() > MAX_OP_STEPS {
        return Err(OpValidationError::TooManySteps);
    }

    let mut stack: Vec<StackTy> = Vec::with_capacity(MAX_OP_STACK);
    let mut slots: Vec<SlotMeta> = Vec::with_capacity(MAX_OP_READS);
    let mut seen_write = false;
    let mut write_count = 0usize;

    let push = |stack: &mut Vec<StackTy>, ty: StackTy, at: usize| -> Result<(), OpValidationError> {
        if stack.len() >= MAX_OP_STACK {
            return Err(OpValidationError::StackOverflow { at });
        }
        stack.push(ty);
        Ok(())
    };
    let pop = |stack: &mut Vec<StackTy>, at: usize| -> Result<StackTy, OpValidationError> {
        stack.pop().ok_or(OpValidationError::StackUnderflow { at })
    };

    for (at, instr) in op.code.iter().enumerate() {
        match instr {
            OpInstr::PushParam(idx) => {
                let Some(&ty) = op.params.get(*idx as usize) else {
                    return Err(OpValidationError::ParamOutOfRange { at });
                };
                push(&mut stack, StackTy::Typed(ty), at)?;
            }
            OpInstr::PushActor => push(&mut stack, StackTy::Typed(OpType::Text), at)?,
            OpInstr::PushRole(pidx) => {
                if *pidx >= op.partition_count {
                    return Err(OpValidationError::PartitionIdxOutOfRange { at });
                }
                push(&mut stack, StackTy::Typed(OpType::Int), at)?;
            }
            OpInstr::PushNowMs => push(&mut stack, StackTy::Typed(OpType::Int), at)?,
            OpInstr::PushPartitionRootId(pidx) => {
                if *pidx >= op.partition_count {
                    return Err(OpValidationError::PartitionIdxOutOfRange { at });
                }
                push(&mut stack, StackTy::Typed(OpType::Text), at)?;
            }
            OpInstr::PushLit(val) => {
                let ty = match val.op_type() {
                    Some(t) => StackTy::Typed(t),
                    None => StackTy::AnyNull,
                };
                push(&mut stack, ty, at)?;
            }
            OpInstr::BindRow {
                slot,
                partition_idx,
                collection,
            }
            | OpInstr::BindFreshRow {
                slot,
                partition_idx,
                collection,
            } => {
                if seen_write {
                    return Err(OpValidationError::ReadAfterWrite { at });
                }
                if *partition_idx >= op.partition_count {
                    return Err(OpValidationError::PartitionIdxOutOfRange { at });
                }
                if (*slot as usize) != slots.len() {
                    return Err(OpValidationError::SlotOrder { at });
                }
                if slots.len() >= MAX_OP_READS {
                    return Err(OpValidationError::TooManyReads);
                }
                let key_ty = pop(&mut stack, at)?;
                if !key_ty.matches_non_null(OpType::Text) {
                    return Err(OpValidationError::TypeMismatch { at });
                }
                slots.push(SlotMeta {
                    writable: true,
                    collection: Some(collection.clone()),
                });
            }
            OpInstr::BindRoot {
                slot,
                partition_idx,
            } => {
                if seen_write {
                    return Err(OpValidationError::ReadAfterWrite { at });
                }
                if *partition_idx >= op.partition_count {
                    return Err(OpValidationError::PartitionIdxOutOfRange { at });
                }
                if (*slot as usize) != slots.len() {
                    return Err(OpValidationError::SlotOrder { at });
                }
                if slots.len() >= MAX_OP_READS {
                    return Err(OpValidationError::TooManyReads);
                }
                slots.push(SlotMeta {
                    writable: true,
                    collection: None,
                });
            }
            OpInstr::BindParentRoot {
                slot,
                partition_idx,
            } => {
                if seen_write {
                    return Err(OpValidationError::ReadAfterWrite { at });
                }
                if *partition_idx >= op.partition_count {
                    return Err(OpValidationError::PartitionIdxOutOfRange { at });
                }
                if (*slot as usize) != slots.len() {
                    return Err(OpValidationError::SlotOrder { at });
                }
                if slots.len() >= MAX_OP_READS {
                    return Err(OpValidationError::TooManyReads);
                }
                slots.push(SlotMeta {
                    writable: false, // Parent root is strictly read-only!
                    collection: None,
                });
            }
            OpInstr::SlotExists { slot } => {
                if seen_write {
                    return Err(OpValidationError::ReadAfterWrite { at });
                }
                if (*slot as usize) >= slots.len() {
                    return Err(OpValidationError::UnboundSlot { at });
                }
                push(&mut stack, StackTy::Typed(OpType::Bool), at)?;
            }
            OpInstr::ReadField { slot, ty, .. } => {
                if seen_write {
                    return Err(OpValidationError::ReadAfterWrite { at });
                }
                if (*slot as usize) >= slots.len() {
                    return Err(OpValidationError::UnboundSlot { at });
                }
                push(&mut stack, StackTy::Nullable(*ty), at)?;
            }
            OpInstr::RequireRow { slot, app_code } | OpInstr::RequireAbsent { slot, app_code } => {
                if seen_write {
                    return Err(OpValidationError::GuardAfterWrite { at });
                }
                if (*slot as usize) >= slots.len() {
                    return Err(OpValidationError::UnboundSlot { at });
                }
                if *app_code == 0 {
                    return Err(OpValidationError::ZeroAppCode { at });
                }
            }
            OpInstr::Eq | OpInstr::Ne => {
                let rhs = pop(&mut stack, at)?;
                let lhs = pop(&mut stack, at)?;
                if !StackTy::matches_eq_compat(lhs, rhs) {
                    return Err(OpValidationError::TypeMismatch { at });
                }
                push(&mut stack, StackTy::Typed(OpType::Bool), at)?;
            }
            OpInstr::Lt | OpInstr::Le | OpInstr::Gt | OpInstr::Ge => {
                let rhs = pop(&mut stack, at)?;
                let lhs = pop(&mut stack, at)?;
                if !lhs.matches_non_null(OpType::Int) || !rhs.matches_non_null(OpType::Int) {
                    return Err(OpValidationError::TypeMismatch { at });
                }
                push(&mut stack, StackTy::Typed(OpType::Bool), at)?;
            }
            OpInstr::And | OpInstr::Or => {
                let rhs = pop(&mut stack, at)?;
                let lhs = pop(&mut stack, at)?;
                if !lhs.matches_non_null(OpType::Bool) || !rhs.matches_non_null(OpType::Bool) {
                    return Err(OpValidationError::TypeMismatch { at });
                }
                push(&mut stack, StackTy::Typed(OpType::Bool), at)?;
            }
            OpInstr::Not => {
                let v = pop(&mut stack, at)?;
                if !v.matches_non_null(OpType::Bool) {
                    return Err(OpValidationError::TypeMismatch { at });
                }
                push(&mut stack, StackTy::Typed(OpType::Bool), at)?;
            }
            OpInstr::CheckedAdd | OpInstr::CheckedSub => {
                let rhs = pop(&mut stack, at)?;
                let lhs = pop(&mut stack, at)?;
                if !lhs.matches_non_null(OpType::Int) || !rhs.matches_non_null(OpType::Int) {
                    return Err(OpValidationError::TypeMismatch { at });
                }
                push(&mut stack, StackTy::Typed(OpType::Int), at)?;
            }
            OpInstr::ByteLen => {
                let v = pop(&mut stack, at)?;
                if !v.matches_non_null(OpType::Text) && !v.matches_non_null(OpType::Bytes) {
                    return Err(OpValidationError::TypeMismatch { at });
                }
                push(&mut stack, StackTy::Typed(OpType::Int), at)?;
            }
            OpInstr::IsNull => {
                let _ = pop(&mut stack, at)?;
                push(&mut stack, StackTy::Typed(OpType::Bool), at)?;
            }
            OpInstr::Coalesce => {
                let fallback = pop(&mut stack, at)?;
                let primary = pop(&mut stack, at)?;
                if !StackTy::matches_eq_compat(primary, fallback) {
                    return Err(OpValidationError::TypeMismatch { at });
                }
                let out_ty = match (primary.base_type(), fallback) {
                    (_, StackTy::Typed(t)) => StackTy::Typed(t),
                    (Some(t), _) => StackTy::Nullable(t),
                    (None, other) => other,
                };
                push(&mut stack, out_ty, at)?;
            }
            OpInstr::Require { app_code } => {
                if seen_write {
                    return Err(OpValidationError::GuardAfterWrite { at });
                }
                if *app_code == 0 {
                    return Err(OpValidationError::ZeroAppCode { at });
                }
                let cond = pop(&mut stack, at)?;
                if !cond.matches_non_null(OpType::Bool) {
                    return Err(OpValidationError::TypeMismatch { at });
                }
            }
            OpInstr::WritePut {
                slot,
                field_numbers,
            }
            | OpInstr::WriteSet {
                slot,
                field_numbers,
            } => {
                seen_write = true;
                write_count += 1;
                if write_count > MAX_OP_WRITES {
                    return Err(OpValidationError::TooManyWrites);
                }
                let Some(meta) = slots.get(*slot as usize) else {
                    return Err(OpValidationError::UnboundSlot { at });
                };
                if !meta.writable {
                    return Err(OpValidationError::WriteToReadOnlySlot { at });
                }
                if let Some(ref coll) = meta.collection
                    && !op.writes_collections.iter().any(|c| c == coll)
                {
                    return Err(OpValidationError::UndeclaredWriteCollection { at });
                }
                if field_numbers.is_empty() {
                    return Err(OpValidationError::EmptyFieldList { at });
                }
                for pair in field_numbers.windows(2) {
                    if pair[1] <= pair[0] {
                        return Err(OpValidationError::NonAscendingFields { at });
                    }
                }
                for _ in 0..field_numbers.len() {
                    let _ = pop(&mut stack, at)?;
                }
            }
            OpInstr::WriteJoin { slot, .. } => {
                seen_write = true;
                write_count += 1;
                if write_count > MAX_OP_WRITES {
                    return Err(OpValidationError::TooManyWrites);
                }
                let Some(meta) = slots.get(*slot as usize) else {
                    return Err(OpValidationError::UnboundSlot { at });
                };
                if !meta.writable {
                    return Err(OpValidationError::WriteToReadOnlySlot { at });
                }
                if let Some(ref coll) = meta.collection
                    && !op.writes_collections.iter().any(|c| c == coll)
                {
                    return Err(OpValidationError::UndeclaredWriteCollection { at });
                }
                let _ = pop(&mut stack, at)?;
            }
            OpInstr::WriteRemove { slot } => {
                seen_write = true;
                write_count += 1;
                if write_count > MAX_OP_WRITES {
                    return Err(OpValidationError::TooManyWrites);
                }
                let Some(meta) = slots.get(*slot as usize) else {
                    return Err(OpValidationError::UnboundSlot { at });
                };
                if !meta.writable {
                    return Err(OpValidationError::WriteToReadOnlySlot { at });
                }
                if let Some(ref coll) = meta.collection
                    && !op.writes_collections.iter().any(|c| c == coll)
                {
                    return Err(OpValidationError::UndeclaredWriteCollection { at });
                }
            }
        }
    }

    if !stack.is_empty() {
        return Err(OpValidationError::StackNotEmpty {
            remaining: stack.len(),
        });
    }
    Ok(())
}

/// Answer to one snapshot row lookup during [`eval_closed_form`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpSlotLookup {
    Held(Option<Row>),
    NotHeld,
}

/// Snapshot interface supplied by `ReferenceTier3Server`, `Tier3SqlServer`, and `Tier3SyncDriver`.
pub trait OpSnapshot {
    fn read_row(
        &self,
        partition_idx: u8,
        collection: &str,
        key: &str,
        optimistic_fresh: bool,
    ) -> OpSlotLookup;

    /// Returns `(root_collection, root_key, lookup)` for `partitions[partition_idx]`'s own root row.
    fn read_root(&self, partition_idx: u8) -> Option<(String, String, OpSlotLookup)>;

    /// Returns parent partition's root row if `partitions[partition_idx]` is `through parent` AND
    /// the actor is authorized to read the parent (`§8.4`), else `OpSlotLookup::Held(None)`.
    fn read_parent_root(&self, partition_idx: u8) -> OpSlotLookup;
}

/// Immutable evaluation context for one [`ClosedFormOp`] invocation.
pub struct OpEvalContext<'a> {
    pub actor: &'a str,
    pub roles: &'a [OpRole],
    pub partition_root_ids: &'a [&'a str],
    pub now_ms: i64,
    pub args: &'a [OpValue],
}

/// One net coalesced row mutation emitted by [`eval_closed_form`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpMutation {
    pub partition_idx: u8,
    pub collection: String,
    pub key: String,
    /// `Some(row)` for insert/update; `None` for delete tombstone.
    pub value: Option<Row>,
}

/// Deterministic verdict of [`eval_closed_form`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpEvalOutcome {
    Changed(Vec<OpMutation>),
    Unchanged,
    Refused { reason: u8, app_reason: u16 },
    NotHeld,
}

#[derive(Clone, Debug)]
struct BoundSlot {
    partition_idx: u8,
    collection: String,
    key: String,
    original: Option<Row>,
    current: Option<Row>,
    dirty: bool,
    writable: bool,
}

/// Shared deterministic `#![no_std]` interpreter (`LLP 5000.008`, `LLP 1203.002 D2`).
pub fn eval_closed_form(
    op: &ClosedFormOp,
    ctx: &OpEvalContext<'_>,
    snapshot: &dyn OpSnapshot,
) -> OpEvalOutcome {
    if validate_op(op).is_err() {
        return OpEvalOutcome::Refused {
            reason: reason::MALFORMED,
            app_reason: 0,
        };
    }
    if ctx.roles.len() != op.partition_count as usize
        || ctx.partition_root_ids.len() != op.partition_count as usize
        || ctx.args.len() != op.params.len()
    {
        return OpEvalOutcome::Refused {
            reason: reason::BAD_OP_ARGS,
            app_reason: 0,
        };
    }
    for (arg, expected) in ctx.args.iter().zip(op.params.iter()) {
        if arg.op_type() != Some(*expected) {
            return OpEvalOutcome::Refused {
                reason: reason::BAD_OP_ARGS,
                app_reason: 0,
            };
        }
    }

    let mut stack: Vec<OpValue> = Vec::with_capacity(MAX_OP_STACK);
    let mut slots: Vec<BoundSlot> = Vec::with_capacity(MAX_OP_READS);

    for instr in &op.code {
        match instr {
            OpInstr::PushParam(i) => stack.push(ctx.args[*i as usize].clone()),
            OpInstr::PushActor => stack.push(OpValue::Text(String::from(ctx.actor))),
            OpInstr::PushRole(pidx) => stack.push(OpValue::Int(ctx.roles[*pidx as usize].as_i64())),
            OpInstr::PushNowMs => stack.push(OpValue::Int(ctx.now_ms)),
            OpInstr::PushPartitionRootId(pidx) => stack.push(OpValue::Text(String::from(
                ctx.partition_root_ids[*pidx as usize],
            ))),
            OpInstr::PushLit(v) => stack.push(v.clone()),

            OpInstr::BindRow {
                partition_idx,
                collection,
                ..
            } => {
                let key = match stack.pop() {
                    Some(OpValue::Text(s)) => s,
                    _ => {
                        return OpEvalOutcome::Refused {
                            reason: reason::BAD_OP_ARGS,
                            app_reason: 0,
                        };
                    }
                };
                match snapshot.read_row(*partition_idx, collection, &key, false) {
                    OpSlotLookup::NotHeld => return OpEvalOutcome::NotHeld,
                    OpSlotLookup::Held(row) => slots.push(BoundSlot {
                        partition_idx: *partition_idx,
                        collection: collection.clone(),
                        key,
                        current: row.clone(),
                        original: row,
                        dirty: false,
                        writable: true,
                    }),
                }
            }
            OpInstr::BindFreshRow {
                partition_idx,
                collection,
                ..
            } => {
                let key = match stack.pop() {
                    Some(OpValue::Text(s)) => s,
                    _ => {
                        return OpEvalOutcome::Refused {
                            reason: reason::BAD_OP_ARGS,
                            app_reason: 0,
                        };
                    }
                };
                match snapshot.read_row(*partition_idx, collection, &key, true) {
                    OpSlotLookup::NotHeld => return OpEvalOutcome::NotHeld,
                    OpSlotLookup::Held(row) => slots.push(BoundSlot {
                        partition_idx: *partition_idx,
                        collection: collection.clone(),
                        key,
                        current: row.clone(),
                        original: row,
                        dirty: false,
                        writable: true,
                    }),
                }
            }
            OpInstr::BindRoot { partition_idx, .. } => match snapshot.read_root(*partition_idx) {
                None => slots.push(BoundSlot {
                    partition_idx: *partition_idx,
                    collection: String::new(),
                    key: String::new(),
                    original: None,
                    current: None,
                    dirty: false,
                    writable: false,
                }),
                Some((collection, key, OpSlotLookup::Held(row))) => slots.push(BoundSlot {
                    partition_idx: *partition_idx,
                    collection,
                    key,
                    current: row.clone(),
                    original: row,
                    dirty: false,
                    writable: true,
                }),
                Some((_, _, OpSlotLookup::NotHeld)) => return OpEvalOutcome::NotHeld,
            },
            OpInstr::BindParentRoot { partition_idx, .. } => {
                match snapshot.read_parent_root(*partition_idx) {
                    OpSlotLookup::NotHeld => return OpEvalOutcome::NotHeld,
                    OpSlotLookup::Held(row) => slots.push(BoundSlot {
                        partition_idx: *partition_idx,
                        collection: String::new(),
                        key: String::new(),
                        current: row.clone(),
                        original: row,
                        dirty: false,
                        writable: false,
                    }),
                }
            }
            OpInstr::SlotExists { slot } => {
                stack.push(OpValue::Bool(slots[*slot as usize].original.is_some()));
            }
            OpInstr::ReadField {
                slot,
                field_number,
                ty,
            } => {
                let val = match &slots[*slot as usize].original {
                    Some(r) => match r.get(*field_number) {
                        Some(fv) => {
                            let ov = OpValue::from_field_value(fv);
                            if ov.op_type() != Some(*ty) {
                                return OpEvalOutcome::Refused {
                                    reason: reason::BAD_OP_ARGS,
                                    app_reason: 0,
                                };
                            }
                            ov
                        }
                        None => OpValue::Null,
                    },
                    None => OpValue::Null,
                };
                stack.push(val);
            }
            OpInstr::RequireRow { slot, app_code } => {
                if slots[*slot as usize].original.is_none() {
                    return OpEvalOutcome::Refused {
                        reason: reason::RULE_REFUSED,
                        app_reason: *app_code,
                    };
                }
            }
            OpInstr::RequireAbsent { slot, app_code } => {
                if slots[*slot as usize].original.is_some() {
                    return OpEvalOutcome::Refused {
                        reason: reason::RULE_REFUSED,
                        app_reason: *app_code,
                    };
                }
            }
            OpInstr::Eq => {
                let rhs = stack.pop().unwrap();
                let lhs = stack.pop().unwrap();
                stack.push(OpValue::Bool(lhs == rhs));
            }
            OpInstr::Ne => {
                let rhs = stack.pop().unwrap();
                let lhs = stack.pop().unwrap();
                stack.push(OpValue::Bool(lhs != rhs));
            }
            OpInstr::Lt | OpInstr::Le | OpInstr::Gt | OpInstr::Ge => {
                let rhs = stack.pop().unwrap();
                let lhs = stack.pop().unwrap();
                let (OpValue::Int(a), OpValue::Int(b)) = (lhs, rhs) else {
                    return OpEvalOutcome::Refused {
                        reason: reason::BAD_OP_ARGS,
                        app_reason: 0,
                    };
                };
                let res = match instr {
                    OpInstr::Lt => a < b,
                    OpInstr::Le => a <= b,
                    OpInstr::Gt => a > b,
                    OpInstr::Ge => a >= b,
                    _ => unreachable!(),
                };
                stack.push(OpValue::Bool(res));
            }
            OpInstr::And => {
                let rhs = stack.pop().unwrap();
                let lhs = stack.pop().unwrap();
                let (OpValue::Bool(a), OpValue::Bool(b)) = (lhs, rhs) else {
                    return OpEvalOutcome::Refused {
                        reason: reason::BAD_OP_ARGS,
                        app_reason: 0,
                    };
                };
                stack.push(OpValue::Bool(a && b));
            }
            OpInstr::Or => {
                let rhs = stack.pop().unwrap();
                let lhs = stack.pop().unwrap();
                let (OpValue::Bool(a), OpValue::Bool(b)) = (lhs, rhs) else {
                    return OpEvalOutcome::Refused {
                        reason: reason::BAD_OP_ARGS,
                        app_reason: 0,
                    };
                };
                stack.push(OpValue::Bool(a || b));
            }
            OpInstr::Not => match stack.pop().unwrap() {
                OpValue::Bool(b) => stack.push(OpValue::Bool(!b)),
                _ => {
                    return OpEvalOutcome::Refused {
                        reason: reason::BAD_OP_ARGS,
                        app_reason: 0,
                    };
                }
            },
            OpInstr::CheckedAdd => {
                let rhs = stack.pop().unwrap();
                let lhs = stack.pop().unwrap();
                let (OpValue::Int(a), OpValue::Int(b)) = (lhs, rhs) else {
                    return OpEvalOutcome::Refused {
                        reason: reason::BAD_OP_ARGS,
                        app_reason: 0,
                    };
                };
                match a.checked_add(b) {
                    Some(sum) => stack.push(OpValue::Int(sum)),
                    None => {
                        return OpEvalOutcome::Refused {
                            reason: reason::ARITH_OVERFLOW,
                            app_reason: 0,
                        };
                    }
                }
            }
            OpInstr::CheckedSub => {
                let rhs = stack.pop().unwrap();
                let lhs = stack.pop().unwrap();
                let (OpValue::Int(a), OpValue::Int(b)) = (lhs, rhs) else {
                    return OpEvalOutcome::Refused {
                        reason: reason::BAD_OP_ARGS,
                        app_reason: 0,
                    };
                };
                match a.checked_sub(b) {
                    Some(diff) => stack.push(OpValue::Int(diff)),
                    None => {
                        return OpEvalOutcome::Refused {
                            reason: reason::ARITH_OVERFLOW,
                            app_reason: 0,
                        };
                    }
                }
            }
            OpInstr::ByteLen => match stack.pop().unwrap() {
                OpValue::Text(s) => stack.push(OpValue::Int(s.len() as i64)),
                OpValue::Bytes(b) => stack.push(OpValue::Int(b.len() as i64)),
                _ => {
                    return OpEvalOutcome::Refused {
                        reason: reason::BAD_OP_ARGS,
                        app_reason: 0,
                    };
                }
            },
            OpInstr::IsNull => {
                let v = stack.pop().unwrap();
                stack.push(OpValue::Bool(matches!(v, OpValue::Null)));
            }
            OpInstr::Coalesce => {
                let fallback = stack.pop().unwrap();
                let primary = stack.pop().unwrap();
                stack.push(if matches!(primary, OpValue::Null) {
                    fallback
                } else {
                    primary
                });
            }
            OpInstr::Require { app_code } => match stack.pop().unwrap() {
                OpValue::Bool(true) => {}
                OpValue::Bool(false) => {
                    return OpEvalOutcome::Refused {
                        reason: reason::RULE_REFUSED,
                        app_reason: *app_code,
                    };
                }
                _ => {
                    return OpEvalOutcome::Refused {
                        reason: reason::BAD_OP_ARGS,
                        app_reason: 0,
                    };
                }
            },
            OpInstr::WritePut {
                slot,
                field_numbers,
            } => {
                let mut vals = Vec::with_capacity(field_numbers.len());
                for _ in 0..field_numbers.len() {
                    vals.push(stack.pop().unwrap());
                }
                vals.reverse();
                let mut row = Row::new();
                for (&fnum, v) in field_numbers.iter().zip(vals) {
                    if let Some(fv) = v.to_field_value() {
                        row.fields.insert(fnum, fv);
                    }
                }
                let s = &mut slots[*slot as usize];
                if !s.writable || s.collection.is_empty() {
                    return OpEvalOutcome::Refused {
                        reason: reason::BAD_OP_ARGS,
                        app_reason: 0,
                    };
                }
                s.current = Some(row);
                s.dirty = true;
            }
            OpInstr::WriteSet {
                slot,
                field_numbers,
            } => {
                let mut vals = Vec::with_capacity(field_numbers.len());
                for _ in 0..field_numbers.len() {
                    vals.push(stack.pop().unwrap());
                }
                vals.reverse();
                let s = &mut slots[*slot as usize];
                if !s.writable || s.collection.is_empty() {
                    return OpEvalOutcome::Refused {
                        reason: reason::BAD_OP_ARGS,
                        app_reason: 0,
                    };
                }
                let Some(ref mut row) = s.current else {
                    return OpEvalOutcome::Refused {
                        reason: reason::MISSING,
                        app_reason: 0,
                    };
                };
                for (&fnum, v) in field_numbers.iter().zip(vals) {
                    match v.to_field_value() {
                        Some(fv) => {
                            row.fields.insert(fnum, fv);
                        }
                        None => {
                            row.fields.remove(&fnum);
                        }
                    }
                }
                s.dirty = true;
            }
            OpInstr::WriteJoin {
                slot,
                field_number,
                kind,
            } => {
                let v = stack.pop().unwrap();
                let Some(fv) = v.to_field_value() else {
                    return OpEvalOutcome::Refused {
                        reason: reason::BAD_OP_ARGS,
                        app_reason: 0,
                    };
                };
                let s = &mut slots[*slot as usize];
                if !s.writable || s.collection.is_empty() {
                    return OpEvalOutcome::Refused {
                        reason: reason::BAD_OP_ARGS,
                        app_reason: 0,
                    };
                }
                let row = s.current.get_or_insert_with(Row::new);
                let merged = match kind.apply(row.fields.get(field_number), &fv) {
                    Some(m) => m,
                    None => {
                        return OpEvalOutcome::Refused {
                            reason: reason::BAD_OP_ARGS,
                            app_reason: 0,
                        };
                    }
                };
                row.fields.insert(*field_number, merged);
                s.dirty = true;
            }
            OpInstr::WriteRemove { slot } => {
                let s = &mut slots[*slot as usize];
                if !s.writable || s.collection.is_empty() {
                    return OpEvalOutcome::Refused {
                        reason: reason::BAD_OP_ARGS,
                        app_reason: 0,
                    };
                }
                s.current = None;
                s.dirty = true;
            }
        }
    }

    // Coalesce multiple slots pointing to the same `(partition_idx, collection, key)` with final write winning,
    // omitting net no-ops where final state equals original snapshot!
    let mut order: Vec<(u8, String, String)> = Vec::new();
    let mut originals: BTreeMap<(u8, String, String), Option<Row>> = BTreeMap::new();
    let mut finals: BTreeMap<(u8, String, String), Option<Row>> = BTreeMap::new();
    for s in slots {
        if !s.dirty {
            continue;
        }
        let id = (s.partition_idx, s.collection, s.key);
        if !originals.contains_key(&id) {
            order.push(id.clone());
            originals.insert(id.clone(), s.original);
        }
        finals.insert(id, s.current);
    }

    let mut out = Vec::new();
    for id in order {
        let orig = originals.get(&id).cloned().flatten();
        let fin = finals.get(&id).cloned().flatten();
        if orig != fin {
            out.push(OpMutation {
                partition_idx: id.0,
                collection: id.1,
                key: id.2,
                value: fin,
            });
        }
    }

    if out.is_empty() {
        OpEvalOutcome::Unchanged
    } else {
        OpEvalOutcome::Changed(out)
    }
}

// ---------------------------------------------------------------------------
// Canonical `#![no_std]` binary encoding + SHA-256 rule_image_digest
// ---------------------------------------------------------------------------

pub fn write_op_value(w: &mut Writer, v: &OpValue) {
    match v {
        OpValue::Null => w.u8(0),
        OpValue::Int(i) => {
            w.u8(1);
            w.i64(*i);
        }
        OpValue::Text(s) => {
            w.u8(2);
            w.text16(s);
        }
        OpValue::Bool(b) => {
            w.u8(3);
            w.u8(u8::from(*b));
        }
        OpValue::Bytes(b) => {
            w.u8(4);
            w.bytes16(b);
        }
        OpValue::Enum(tag) => {
            w.u8(5);
            w.u32(*tag);
        }
    }
}

pub fn read_op_value(r: &mut Reader<'_>) -> Result<OpValue, CodecError> {
    match r.u8()? {
        0 => Ok(OpValue::Null),
        1 => Ok(OpValue::Int(r.i64()?)),
        2 => Ok(OpValue::Text(r.text16(MAX_OP_TEXT_BYTES)?)),
        3 => match r.u8()? {
            0 => Ok(OpValue::Bool(false)),
            1 => Ok(OpValue::Bool(true)),
            _ => Err(CodecError),
        },
        4 => Ok(OpValue::Bytes(r.bytes16(MAX_OP_BYTES_LIT)?)),
        5 => Ok(OpValue::Enum(r.u32()?)),
        _ => Err(CodecError),
    }
}

fn write_join_kind(w: &mut Writer, k: JoinKind) {
    w.u8(k as u8);
}

fn read_join_kind(r: &mut Reader<'_>) -> Result<JoinKind, CodecError> {
    JoinKind::from_u8(r.u8()?).ok_or(CodecError)
}

/// Encode one validated [`ClosedFormOp`] into canonical binary bytes.
pub fn encode_op(op: &ClosedFormOp) -> Result<Vec<u8>, OpValidationError> {
    validate_op(op)?;
    let mut w = Writer::new();
    w.fixed(&CLOSED_FORM_MAGIC);
    w.u16(CLOSED_FORM_TABLE_VERSION);
    w.u32(op.op_id);
    w.text16(&op.name);
    w.u8(op.partition_count);
    w.u8(op.caller_policy as u8);
    w.u8(op.params.len() as u8);
    for &p in &op.params {
        w.u8(p as u8);
    }
    w.u16(op.writes_collections.len() as u16);
    for c in &op.writes_collections {
        w.text16(c);
    }
    w.u16(op.code.len() as u16);
    for instr in &op.code {
        match instr {
            OpInstr::PushParam(i) => {
                w.u8(1);
                w.u8(*i);
            }
            OpInstr::PushActor => w.u8(2),
            OpInstr::PushRole(p) => {
                w.u8(3);
                w.u8(*p);
            }
            OpInstr::PushNowMs => w.u8(4),
            OpInstr::PushPartitionRootId(p) => {
                w.u8(5);
                w.u8(*p);
            }
            OpInstr::PushLit(v) => {
                w.u8(6);
                write_op_value(&mut w, v);
            }
            OpInstr::BindRow {
                slot,
                partition_idx,
                collection,
            } => {
                w.u8(10);
                w.u8(*slot);
                w.u8(*partition_idx);
                w.text16(collection);
            }
            OpInstr::BindFreshRow {
                slot,
                partition_idx,
                collection,
            } => {
                w.u8(11);
                w.u8(*slot);
                w.u8(*partition_idx);
                w.text16(collection);
            }
            OpInstr::BindRoot {
                slot,
                partition_idx,
            } => {
                w.u8(12);
                w.u8(*slot);
                w.u8(*partition_idx);
            }
            OpInstr::BindParentRoot {
                slot,
                partition_idx,
            } => {
                w.u8(13);
                w.u8(*slot);
                w.u8(*partition_idx);
            }
            OpInstr::SlotExists { slot } => {
                w.u8(14);
                w.u8(*slot);
            }
            OpInstr::ReadField {
                slot,
                field_number,
                ty,
            } => {
                w.u8(15);
                w.u8(*slot);
                w.u32(*field_number);
                w.u8(*ty as u8);
            }
            OpInstr::RequireRow { slot, app_code } => {
                w.u8(16);
                w.u8(*slot);
                w.u16(*app_code);
            }
            OpInstr::RequireAbsent { slot, app_code } => {
                w.u8(17);
                w.u8(*slot);
                w.u16(*app_code);
            }
            OpInstr::Eq => w.u8(20),
            OpInstr::Ne => w.u8(21),
            OpInstr::Lt => w.u8(22),
            OpInstr::Le => w.u8(23),
            OpInstr::Gt => w.u8(24),
            OpInstr::Ge => w.u8(25),
            OpInstr::And => w.u8(26),
            OpInstr::Or => w.u8(27),
            OpInstr::Not => w.u8(28),
            OpInstr::CheckedAdd => w.u8(29),
            OpInstr::CheckedSub => w.u8(30),
            OpInstr::ByteLen => w.u8(31),
            OpInstr::IsNull => w.u8(32),
            OpInstr::Coalesce => w.u8(33),
            OpInstr::Require { app_code } => {
                w.u8(40);
                w.u16(*app_code);
            }
            OpInstr::WritePut {
                slot,
                field_numbers,
            } => {
                w.u8(50);
                w.u8(*slot);
                w.u16(field_numbers.len() as u16);
                for &f in field_numbers {
                    w.u32(f);
                }
            }
            OpInstr::WriteSet {
                slot,
                field_numbers,
            } => {
                w.u8(51);
                w.u8(*slot);
                w.u16(field_numbers.len() as u16);
                for &f in field_numbers {
                    w.u32(f);
                }
            }
            OpInstr::WriteJoin {
                slot,
                field_number,
                kind,
            } => {
                w.u8(52);
                w.u8(*slot);
                w.u32(*field_number);
                write_join_kind(&mut w, *kind);
            }
            OpInstr::WriteRemove { slot } => {
                w.u8(53);
                w.u8(*slot);
            }
        }
    }
    Ok(w.finish())
}

/// Decode and statically validate a canonical [`ClosedFormOp`].
pub fn decode_op(bytes: &[u8]) -> Result<ClosedFormOp, CodecError> {
    let mut r = Reader::new(bytes);
    if r.take(4)? != CLOSED_FORM_MAGIC {
        return Err(CodecError);
    }
    if r.u16()? != CLOSED_FORM_TABLE_VERSION {
        return Err(CodecError);
    }
    let op_id = r.u32()?;
    let name = r.text16(256)?;
    let partition_count = r.u8()?;
    let caller_policy = CallerPolicy::from_u8(r.u8()?)?;
    let p_len = r.u8()? as usize;
    if p_len > MAX_OP_PARAMS {
        return Err(CodecError);
    }
    let mut params = Vec::with_capacity(p_len);
    for _ in 0..p_len {
        params.push(OpType::from_u8(r.u8()?)?);
    }
    let wc_len = r.u16()? as usize;
    if wc_len > 64 {
        return Err(CodecError);
    }
    let mut writes_collections = Vec::with_capacity(wc_len);
    for _ in 0..wc_len {
        writes_collections.push(r.text16(256)?);
    }
    let c_len = r.u16()? as usize;
    if c_len > MAX_OP_STEPS {
        return Err(CodecError);
    }
    let mut code = Vec::with_capacity(c_len);
    for _ in 0..c_len {
        let instr = match r.u8()? {
            1 => OpInstr::PushParam(r.u8()?),
            2 => OpInstr::PushActor,
            3 => OpInstr::PushRole(r.u8()?),
            4 => OpInstr::PushNowMs,
            5 => OpInstr::PushPartitionRootId(r.u8()?),
            6 => OpInstr::PushLit(read_op_value(&mut r)?),
            10 => OpInstr::BindRow {
                slot: r.u8()?,
                partition_idx: r.u8()?,
                collection: r.text16(256)?,
            },
            11 => OpInstr::BindFreshRow {
                slot: r.u8()?,
                partition_idx: r.u8()?,
                collection: r.text16(256)?,
            },
            12 => OpInstr::BindRoot {
                slot: r.u8()?,
                partition_idx: r.u8()?,
            },
            13 => OpInstr::BindParentRoot {
                slot: r.u8()?,
                partition_idx: r.u8()?,
            },
            14 => OpInstr::SlotExists { slot: r.u8()? },
            15 => OpInstr::ReadField {
                slot: r.u8()?,
                field_number: r.u32()?,
                ty: OpType::from_u8(r.u8()?)?,
            },
            16 => OpInstr::RequireRow {
                slot: r.u8()?,
                app_code: r.u16()?,
            },
            17 => OpInstr::RequireAbsent {
                slot: r.u8()?,
                app_code: r.u16()?,
            },
            20 => OpInstr::Eq,
            21 => OpInstr::Ne,
            22 => OpInstr::Lt,
            23 => OpInstr::Le,
            24 => OpInstr::Gt,
            25 => OpInstr::Ge,
            26 => OpInstr::And,
            27 => OpInstr::Or,
            28 => OpInstr::Not,
            29 => OpInstr::CheckedAdd,
            30 => OpInstr::CheckedSub,
            31 => OpInstr::ByteLen,
            32 => OpInstr::IsNull,
            33 => OpInstr::Coalesce,
            40 => OpInstr::Require { app_code: r.u16()? },
            50 => {
                let slot = r.u8()?;
                let n = r.u16()? as usize;
                if n > 64 {
                    return Err(CodecError);
                }
                let mut field_numbers = Vec::with_capacity(n);
                for _ in 0..n {
                    field_numbers.push(r.u32()?);
                }
                OpInstr::WritePut {
                    slot,
                    field_numbers,
                }
            }
            51 => {
                let slot = r.u8()?;
                let n = r.u16()? as usize;
                if n > 64 {
                    return Err(CodecError);
                }
                let mut field_numbers = Vec::with_capacity(n);
                for _ in 0..n {
                    field_numbers.push(r.u32()?);
                }
                OpInstr::WriteSet {
                    slot,
                    field_numbers,
                }
            }
            52 => OpInstr::WriteJoin {
                slot: r.u8()?,
                field_number: r.u32()?,
                kind: read_join_kind(&mut r)?,
            },
            53 => OpInstr::WriteRemove { slot: r.u8()? },
            _ => return Err(CodecError),
        };
        code.push(instr);
    }
    r.finish()?;
    let op = ClosedFormOp {
        op_id,
        name,
        partition_count,
        caller_policy,
        params,
        writes_collections,
        code,
    };
    validate_op(&op).map_err(|_| CodecError)?;
    Ok(op)
}

/// Deterministic SHA-256 digest of a sorted `ReleaseManifest.operations` table
/// bound into `ReleaseManifest.rule_image_digest` (`LLP 5000.008 §3`).
pub fn compute_rule_image_digest(
    operations: &BTreeMap<u32, ClosedFormOp>,
) -> Result<Digest32, OpValidationError> {
    let mut w = Writer::new();
    w.fixed(&CLOSED_FORM_MAGIC);
    w.u16(CLOSED_FORM_TABLE_VERSION);
    w.u32(operations.len() as u32);
    for (id, op) in operations {
        w.u32(*id);
        let enc = encode_op(op)?;
        w.bytes32(&enc);
    }
    Ok(sha256(&w.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    struct MemSnap {
        rows: BTreeMap<(u8, String, String), Row>,
        roots: BTreeMap<u8, (String, String, Row)>,
        parent_roots: BTreeMap<u8, Option<Row>>,
        unheld: Vec<(u8, String)>,
    }

    impl OpSnapshot for MemSnap {
        fn read_row(
            &self,
            partition_idx: u8,
            collection: &str,
            key: &str,
            optimistic_fresh: bool,
        ) -> OpSlotLookup {
            if self
                .unheld
                .iter()
                .any(|(p, c)| *p == partition_idx && c == collection)
            {
                return OpSlotLookup::NotHeld;
            }
            if optimistic_fresh {
                return OpSlotLookup::Held(
                    self.rows
                        .get(&(partition_idx, String::from(collection), String::from(key)))
                        .cloned(),
                );
            }
            OpSlotLookup::Held(
                self.rows
                    .get(&(partition_idx, String::from(collection), String::from(key)))
                    .cloned(),
            )
        }

        fn read_root(&self, partition_idx: u8) -> Option<(String, String, OpSlotLookup)> {
            self.roots
                .get(&partition_idx)
                .map(|(c, k, r)| (c.clone(), k.clone(), OpSlotLookup::Held(Some(r.clone()))))
        }

        fn read_parent_root(&self, partition_idx: u8) -> OpSlotLookup {
            OpSlotLookup::Held(self.parent_roots.get(&partition_idx).cloned().flatten())
        }
    }

    fn edit_message_op() -> ClosedFormOp {
        // editMessage(msg_id: Text, new_body: Text):
        //   slot 0 = messages[msg_id]
        //   slot 1 = root
        //   require slot 0 exists (code 101)
        //   require slot 0.author(2) == actor || role == Owner(0) (code 102)
        //   require (slot 1.locked(3) ?? false) == false (code 103)
        //   set slot 0.body(1) = new_body
        ClosedFormOp {
            op_id: 1,
            name: String::from("editMessage"),
            partition_count: 1,
            caller_policy: CallerPolicy::Readers,
            params: vec![OpType::Text, OpType::Text],
            writes_collections: vec![String::from("messages")],
            code: vec![
                OpInstr::PushParam(0),
                OpInstr::BindRow {
                    slot: 0,
                    partition_idx: 0,
                    collection: String::from("messages"),
                },
                OpInstr::BindRoot {
                    slot: 1,
                    partition_idx: 0,
                },
                OpInstr::RequireRow {
                    slot: 0,
                    app_code: 101,
                },
                OpInstr::ReadField {
                    slot: 0,
                    field_number: 2,
                    ty: OpType::Text,
                },
                OpInstr::PushActor,
                OpInstr::Eq,
                OpInstr::PushRole(0),
                OpInstr::PushLit(OpValue::Int(0)),
                OpInstr::Eq,
                OpInstr::Or,
                OpInstr::Require { app_code: 102 },
                OpInstr::ReadField {
                    slot: 1,
                    field_number: 3,
                    ty: OpType::Bool,
                },
                OpInstr::PushLit(OpValue::Bool(false)),
                OpInstr::Coalesce,
                OpInstr::Not,
                OpInstr::Require { app_code: 103 },
                OpInstr::PushParam(1),
                OpInstr::WriteSet {
                    slot: 0,
                    field_numbers: vec![1],
                },
            ],
        }
    }

    #[test]
    fn closed_form_op_round_trips_and_evaluates_author_and_locked_guards() {
        let op = edit_message_op();
        let bytes = encode_op(&op).unwrap();
        let decoded = decode_op(&bytes).unwrap();
        assert_eq!(decoded, op);

        let mut msg = Row::new();
        msg.set(1, FieldValue::Text(String::from("old")));
        msg.set(2, FieldValue::Text(String::from("alice")));
        let mut root = Row::new();
        root.set(3, FieldValue::Bool(false));

        let mut snap = MemSnap {
            rows: BTreeMap::from([(
                (0, String::from("messages"), String::from("m1")),
                msg,
            )]),
            roots: BTreeMap::from([(0, (String::from("chats"), String::from("c1"), root))]),
            parent_roots: BTreeMap::new(),
            unheld: vec![],
        };

        // 1. Author Alice can edit unlocked room -> Changed!
        let ctx_alice = OpEvalContext {
            actor: "alice",
            roles: &[OpRole::Member],
            partition_root_ids: &["c1"],
            now_ms: 1_000,
            args: &[
                OpValue::Text(String::from("m1")),
                OpValue::Text(String::from("new-text")),
            ],
        };
        let out = eval_closed_form(&op, &ctx_alice, &snap);
        match out {
            OpEvalOutcome::Changed(muts) => {
                assert_eq!(muts.len(), 1);
                assert_eq!(
                    muts[0].value.as_ref().unwrap().get(1),
                    Some(&FieldValue::Text(String::from("new-text")))
                );
            }
            other => panic!("expected Changed, got {other:?}"),
        }

        // 2. Non-author Member Bob is refused with permanent app_code 102!
        let ctx_bob = OpEvalContext {
            actor: "bob",
            roles: &[OpRole::Member],
            partition_root_ids: &["c1"],
            now_ms: 1_000,
            args: &[
                OpValue::Text(String::from("m1")),
                OpValue::Text(String::from("hacked")),
            ],
        };
        assert_eq!(
            eval_closed_form(&op, &ctx_bob, &snap),
            OpEvalOutcome::Refused {
                reason: reason::RULE_REFUSED,
                app_reason: 102,
            }
        );

        // 3. Owner Bob CAN edit Alice's message!
        let ctx_bob_owner = OpEvalContext {
            actor: "bob",
            roles: &[OpRole::Owner],
            partition_root_ids: &["c1"],
            now_ms: 1_000,
            args: &[
                OpValue::Text(String::from("m1")),
                OpValue::Text(String::from("moderated")),
            ],
        };
        assert!(matches!(
            eval_closed_form(&op, &ctx_bob_owner, &snap),
            OpEvalOutcome::Changed(_)
        ));

        // 4. Locking root row refuses even Alice with app_code 103!
        snap.roots
            .get_mut(&0)
            .unwrap()
            .2
            .set(3, FieldValue::Bool(true));
        assert_eq!(
            eval_closed_form(&op, &ctx_alice, &snap),
            OpEvalOutcome::Refused {
                reason: reason::RULE_REFUSED,
                app_reason: 103,
            }
        );

        // 5. Unheld collection returns NotHeld!
        snap.unheld.push((0, String::from("messages")));
        assert_eq!(eval_closed_form(&op, &ctx_alice, &snap), OpEvalOutcome::NotHeld);
    }

    #[test]
    fn validator_rejects_read_after_write_parent_write_overflow_and_bad_stack() {
        // Read after write
        let bad_raw = ClosedFormOp {
            op_id: 2,
            name: String::from("bad_raw"),
            partition_count: 1,
            caller_policy: CallerPolicy::Readers,
            params: vec![OpType::Text],
            writes_collections: vec![String::from("messages")],
            code: vec![
                OpInstr::PushParam(0),
                OpInstr::BindRow {
                    slot: 0,
                    partition_idx: 0,
                    collection: String::from("messages"),
                },
                OpInstr::WriteRemove { slot: 0 },
                OpInstr::BindRoot {
                    slot: 1,
                    partition_idx: 0,
                },
            ],
        };
        assert_eq!(
            validate_op(&bad_raw),
            Err(OpValidationError::ReadAfterWrite { at: 3 })
        );

        // Write to read-only parent root
        let bad_parent = ClosedFormOp {
            op_id: 3,
            name: String::from("bad_parent"),
            partition_count: 1,
            caller_policy: CallerPolicy::Readers,
            params: vec![],
            writes_collections: vec![],
            code: vec![
                OpInstr::BindParentRoot {
                    slot: 0,
                    partition_idx: 0,
                },
                OpInstr::WriteRemove { slot: 0 },
            ],
        };
        assert_eq!(
            validate_op(&bad_parent),
            Err(OpValidationError::WriteToReadOnlySlot { at: 1 })
        );

        // Non-empty final stack
        let bad_stack = ClosedFormOp {
            op_id: 4,
            name: String::from("bad_stack"),
            partition_count: 1,
            caller_policy: CallerPolicy::Readers,
            params: vec![],
            writes_collections: vec![],
            code: vec![OpInstr::PushLit(OpValue::Int(7))],
        };
        assert_eq!(
            validate_op(&bad_stack),
            Err(OpValidationError::StackNotEmpty { remaining: 1 })
        );

        // Zero app_code rejected
        let bad_code = ClosedFormOp {
            op_id: 5,
            name: String::from("bad_code"),
            partition_count: 1,
            caller_policy: CallerPolicy::Readers,
            params: vec![],
            writes_collections: vec![],
            code: vec![
                OpInstr::PushLit(OpValue::Bool(true)),
                OpInstr::Require { app_code: 0 },
            ],
        };
        assert_eq!(
            validate_op(&bad_code),
            Err(OpValidationError::ZeroAppCode { at: 1 })
        );

        // CheckedAdd overflow returns ARITH_OVERFLOW cleanly without panicking!
        let add_op = ClosedFormOp {
            op_id: 6,
            name: String::from("add_overflow"),
            partition_count: 1,
            caller_policy: CallerPolicy::Readers,
            params: vec![OpType::Int],
            writes_collections: vec![String::from("acct")],
            code: vec![
                OpInstr::PushLit(OpValue::Text(String::from("b1"))),
                OpInstr::BindRow {
                    slot: 0,
                    partition_idx: 0,
                    collection: String::from("acct"),
                },
                OpInstr::PushParam(0),
                OpInstr::PushLit(OpValue::Int(1)),
                OpInstr::CheckedAdd,
                OpInstr::WritePut {
                    slot: 0,
                    field_numbers: vec![1],
                },
            ],
        };
        let empty_snap = MemSnap {
            rows: BTreeMap::new(),
            roots: BTreeMap::new(),
            parent_roots: BTreeMap::new(),
            unheld: vec![],
        };
        let ctx_ovf = OpEvalContext {
            actor: "alice",
            roles: &[OpRole::Owner],
            partition_root_ids: &[""],
            now_ms: 0,
            args: &[OpValue::Int(i64::MAX)],
        };
        assert_eq!(
            eval_closed_form(&add_op, &ctx_ovf, &empty_snap),
            OpEvalOutcome::Refused {
                reason: reason::ARITH_OVERFLOW,
                app_reason: 0,
            }
        );
    }
}
