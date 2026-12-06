//! Canonical `#![no_std]` binary wire protocol for Snapback 6 Tier-3 multi-partition sync
//! (`LLP 5000.006` + `LLP 5000.007 D1`).
//!
//! Replaces `serde_json` on the wire so every client language computes byte-identical
//! chains (`next_chain`), row payloads carry zero JSON expansion, and all request/reply
//! fields decode with strict length bounds.

// @ref LLP 5000.007#d1-unified-reference-first-tier-3-engine--canonical-binary-wire — canonical binary Tier-3 wire replacing JSON
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::codec::{CodecError, Reader, Writer};
use crate::rules::{
    MAX_OP_PARAMS, MAX_OP_PARTITIONS, MAX_OP_WRITES, OpValue, read_op_value, write_op_value,
};
use crate::{
    Chain, Digest32, Installation, MAX_COLLECTION_BYTES, MAX_KEY_BYTES, MAX_OP_BYTES, Salt,
    UpdateRequiredInfo, Verdict, sha256,
};

pub const TIER3_WIRE_VERSION: u8 = 1;
pub const MAX_TIER3_ROW_BYTES: usize = 512 * 1024;
pub const MAX_TIER3_LIST_LEN: usize = 4096;

/// Durability policy advertised honestly on every Tier-3 reply (`LLP 5000.006 §5.2`,
/// `LLP 5000.007 D2.3`): `Ephemeral` reports `durable_position = 0` honestly while
/// signaling clients not to raise `DurabilityBackpressure`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum DurabilityModeFlag {
    #[default]
    Ephemeral = 0,
    AsyncArchive = 1,
    SyncArchive = 2,
}

impl DurabilityModeFlag {
    pub fn from_u8(v: u8) -> Result<Self, CodecError> {
        match v {
            0 => Ok(Self::Ephemeral),
            1 => Ok(Self::AsyncArchive),
            2 => Ok(Self::SyncArchive),
            _ => Err(CodecError),
        }
    }
}

/// Partition identity (`LLP 5000` §2.2–§2.3).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum PartitionId {
    Everyone,
    Account(String),
    Root { group: String, root_id: String },
}

impl PartitionId {
    pub fn canonical_key(&self) -> String {
        match self {
            Self::Everyone => "everyone".into(),
            Self::Account(a) => format!("acct:{a}"),
            Self::Root { group, root_id } => format!("root:{group}:{root_id}"),
        }
    }

    pub fn parse_canonical(s: &str) -> Result<Self, String> {
        if s == "everyone" {
            return Ok(Self::Everyone);
        }
        if let Some(a) = s.strip_prefix("acct:") {
            return Ok(Self::Account(a.to_string()));
        }
        if let Some(rest) = s.strip_prefix("root:")
            && let Some((g, r)) = rest.split_once(':')
        {
            return Ok(Self::Root {
                group: g.to_string(),
                root_id: r.to_string(),
            });
        }
        Err(format!("invalid canonical partition key `{s}`"))
    }
}

/// Unit held whole or not at all by a device (`LLP 5000.000` §1, `LLP 5000.006` §1.1).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum UnitId {
    AccountRoots,
    PartitionEager(PartitionId),
    Segment {
        partition: PartitionId,
        collection: String,
        segment_index: u32,
    },
}

impl UnitId {
    pub fn canonical_key(&self) -> String {
        match self {
            Self::AccountRoots => "roots".into(),
            Self::PartitionEager(p) => format!("eager:{}", p.canonical_key()),
            Self::Segment {
                partition,
                collection,
                segment_index,
            } => format!("seg:{}:{collection}:{segment_index}", partition.canonical_key()),
        }
    }

    pub fn partition(&self) -> Option<&PartitionId> {
        match self {
            Self::AccountRoots => None,
            Self::PartitionEager(p) => Some(p),
            Self::Segment { partition, .. } => Some(partition),
        }
    }
}

/// Deterministic SHA-256 digest over a sorted slice of attached `UnitId`s (`LLP 5000.007 D1.2`).
pub fn attached_units_digest(units: &[UnitId]) -> Digest32 {
    let mut sorted: Vec<String> = units.iter().map(UnitId::canonical_key).collect();
    sorted.sort();
    sorted.dedup();
    let mut w = Writer::new();
    w.u32(sorted.len() as u32);
    for key in &sorted {
        w.text16(key);
    }
    sha256(&w.finish())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Role {
    Owner = 0,
    Member = 1,
}

impl Role {
    pub fn from_u8(v: u8) -> Result<Self, CodecError> {
        match v {
            0 => Ok(Self::Owner),
            1 => Ok(Self::Member),
            _ => Err(CodecError),
        }
    }
}

/// Stateless client-owned transfer phase (`LLP 5000.006 §2.2`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum TransferPhase {
    Scan = 0,
    Catchup = 1,
}

impl TransferPhase {
    pub fn from_u8(v: u8) -> Result<Self, CodecError> {
        match v {
            0 => Ok(Self::Scan),
            1 => Ok(Self::Catchup),
            _ => Err(CodecError),
        }
    }
}

/// Stateless client-owned keyset transfer cursor with frozen finite `catchup_end_pos`
/// (`LLP 5000.006 §2.2`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TransferCursor {
    pub unit: UnitId,
    pub start_pos: u64,
    pub catchup_end_pos: Option<u64>,
    pub last_collection: Option<String>,
    pub last_key: Option<String>,
    pub last_catchup_pos: u64,
    pub phase: TransferPhase,
}

/// One numbered Tier-3 action submitted by an installation.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Tier3Action {
    RowWrite {
        partition: PartitionId,
        collection: String,
        key: String,
        value: Option<Vec<u8>>,
    },
    /// Schema-checked convergent or numbered-field row operation (`LLP 5000.004`, unified D1).
    RowOp {
        partition: PartitionId,
        op_bytes: Vec<u8>,
    },
    CreateRoot {
        group: String,
        root_id: String,
        parent_partition: Option<PartitionId>,
        root_value: Vec<u8>,
    },
    GrantMember {
        partition: PartitionId,
        target_account: String,
        role: Role,
        expires_at: Option<i64>,
    },
    RevokeMember {
        partition: PartitionId,
        target_account: String,
    },
    LeavePartition {
        partition: PartitionId,
    },
    DeleteRoot {
        partition: PartitionId,
    },
    /// Tier-3 conditional/monotonic backfill write (`LLP 5000.007 D4`): sets field only if
    /// absent or strictly greater than current value inside the writer transaction.
    ConditionalBackfill {
        partition: PartitionId,
        collection: String,
        key: String,
        field_number: u32,
        monotonic_i64: i64,
    },
    /// Declared closed-form multi-partition operation (`LLP 5000.008 D1–D2`).
    CallOp {
        partitions: Vec<PartitionId>,
        op_id: u32,
        args: Vec<OpValue>,
    },
}

impl Tier3Action {
    /// Deterministic canonical binary encoding used for wire transport AND chain hashing!
    pub fn encode_binary(&self) -> Vec<u8> {
        let mut w = Writer::new();
        write_action(&mut w, self);
        w.finish()
    }

    pub fn decode_binary(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut r = Reader::new(bytes);
        let a = read_action(&mut r)?;
        r.finish()?;
        Ok(a)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Tier3SubmittedAction {
    pub salt: Salt,
    pub action: Tier3Action,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DirectoryDelta {
    pub dir_pos: u64,
    pub partition: PartitionId,
    /// Optional `through` parent partition so offline devices can evaluate `BindParentRoot`
    /// and walk ancestors for `PushRole` (`LLP 5000.008 D5`).
    #[cfg_attr(feature = "serde", serde(default))]
    pub parent_partition: Option<PartitionId>,
    pub attached: bool,
    pub role: Option<Role>,
    pub expires_at: Option<i64>,
    /// Server-maintained sort key (e.g. `latest` timestamp) for `AccountRoots` ordering.
    pub order_key: i64,
    pub initial_units: Vec<UnitId>,
}

/// One bounded server-resolved row write pinned on an accepted `CallOp` outcome for exact
/// Layer-1 `AcceptedBehind` device overlay (`LLP 5000.008 D5`, `<= MAX_OP_WRITES = 8`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ResolvedRowWrite {
    pub partition: PartitionId,
    pub collection: String,
    pub key: String,
    pub value: Option<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RowDelta {
    pub collection: String,
    pub key: String,
    pub value: Option<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct UnitDelta {
    pub unit: UnitId,
    pub cut: u64,
    pub rows: Vec<RowDelta>,
}

/// One bounded keyset transfer chunk (`LLP 5000.006 §2.2`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct StagedPage {
    pub unit: UnitId,
    /// Target cut when publishing (`catchup_end_pos` for finite keyset transfers).
    pub target_cut: u64,
    pub page_index: u32,
    pub total_pages: u32,
    pub rows: Vec<(String, String, Vec<u8>)>,
    /// Tombstones applied during `Catchup` phase `(collection, key)`.
    pub tombstones: Vec<(String, String)>,
    pub next_cursor: Option<TransferCursor>,
    pub restart_required: bool,
    pub publish: bool,
}

/// Compact persisted decision verdict (`LLP 5000.006 §4.1`, `LLP 5000.007 D1.1`, `LLP 5000.008 D3/D5`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Tier3Outcome {
    pub number: u64,
    pub accepted: bool,
    pub reason: u8,
    /// Permanent author-assigned refusal code (`u16`, `0` when `reason != RULE_REFUSED`).
    #[cfg_attr(feature = "serde", serde(default))]
    pub app_reason: u16,
    pub position: u64,
    pub chain: Chain,
    pub written_units: Vec<UnitId>,
    pub server_stamps: Vec<(u32, i64)>,
    /// Bounded (`<= 8`) resolved writes for accepted `CallOp` actions so Layer-1 `AcceptedBehind`
    /// overlays never re-execute stateful/clock-guarded bytecode across skewed unit cuts!
    #[cfg_attr(feature = "serde", serde(default))]
    pub resolved_writes: Vec<ResolvedRowWrite>,
}

impl Tier3Outcome {
    pub fn verdict(&self) -> Verdict {
        if self.accepted {
            Verdict::Accepted {
                position: self.position,
            }
        } else {
            Verdict::Refused {
                reason: self.reason,
                position: self.position,
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Tier3SyncRequest {
    pub incarnation: u64,
    pub installation: Installation,
    pub schema_family: u32,
    pub schema_revision: u32,
    pub base: u64,
    pub first_number: u64,
    pub chain: Chain,
    /// Client's acknowledged server-stored attached set version (`LLP 5000.007 D1.2`).
    pub attached_version: u64,
    pub attached_digest: Digest32,
    /// Only attached units whose local `cut < base` (`LLP 5000.006 §2.1`).
    pub behind_units: Vec<(UnitId, u64)>,
    /// Optional explicit attached list (empty on normal polls when server holds attached set;
    /// populated only on initial sync or `AttachedResyncRequired`).
    pub attached_units: Vec<UnitId>,
    pub want_attach: Vec<UnitId>,
    pub want_release: Vec<UnitId>,
    /// Stateless client-owned keyset transfer cursors (`LLP 5000.006 §2.2`).
    pub transfers: Vec<TransferCursor>,
    /// Whole-reply install byte budget (`LLP 5000 §12.10`, `LLP 5000.006 §2.1`).
    pub max_reply_bytes: u32,
    pub page_rows_limit: u32,
    pub actions: Vec<Tier3SubmittedAction>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Tier3Refusal {
    /// Carries preserved server frontier/chain/verdicts for chain-equality reconciliation
    /// (`LLP 5000.006 §5.5`, `LLP 5000.007 D2.4`).
    WrongIncarnation {
        server_incarnation: u64,
        restored_frontier: u64,
        restored_chain: Chain,
        preserved_verdicts: Vec<Tier3Outcome>,
    },
    WrongBase,
    CopiedStore {
        server_frontier: u64,
        server_chain: Chain,
        matched_verdicts: Vec<Tier3Outcome>,
    },
    AttachedResyncRequired {
        server_attached_version: u64,
    },
    FamilyRetired {
        min_schema_family: u32,
    },
    UpdateRequired(UpdateRequiredInfo),
    AccountDeleted,
    DurabilityBackpressure,
    Unauthorized,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Tier3SyncResponse {
    pub incarnation: u64,
    pub installation: Installation,
    pub base: u64,
    pub position: u64,
    pub durable_position: u64,
    pub durability_mode: DurabilityModeFlag,
    pub frontier: u64,
    pub chain: Chain,
    pub attached_version: u64,
    pub attached_digest: Digest32,
    pub outcomes: Vec<Tier3Outcome>,
    pub directory_deltas: Vec<DirectoryDelta>,
    pub detached_partitions: Vec<PartitionId>,
    pub unit_deltas: Vec<UnitDelta>,
    pub staged_pages: Vec<StagedPage>,
    /// Units omitted from this reply due to `max_reply_bytes` budget (`LLP 5000.006 §2.1`).
    pub deferred_units: Vec<UnitId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[allow(clippy::large_enum_variant)]
pub enum Tier3SyncReply {
    Ok(Tier3SyncResponse),
    Refused(Tier3Refusal),
}

pub fn encode_tier3_request(req: &Tier3SyncRequest) -> Vec<u8> {
    let mut w = Writer::new();
    w.u8(TIER3_WIRE_VERSION);
    w.u8(1); // Request tag
    w.u64(req.incarnation);
    w.fixed(&req.installation);
    w.u32(req.schema_family);
    w.u32(req.schema_revision);
    w.u64(req.base);
    w.u64(req.first_number);
    w.fixed(&req.chain);
    w.u64(req.attached_version);
    w.fixed(&req.attached_digest);
    w.u32(req.behind_units.len() as u32);
    for (u, cut) in &req.behind_units {
        write_unit(&mut w, u);
        w.u64(*cut);
    }
    w.u32(req.attached_units.len() as u32);
    for u in &req.attached_units {
        write_unit(&mut w, u);
    }
    w.u32(req.want_attach.len() as u32);
    for u in &req.want_attach {
        write_unit(&mut w, u);
    }
    w.u32(req.want_release.len() as u32);
    for u in &req.want_release {
        write_unit(&mut w, u);
    }
    w.u32(req.transfers.len() as u32);
    for t in &req.transfers {
        write_transfer_cursor(&mut w, t);
    }
    w.u32(req.max_reply_bytes);
    w.u32(req.page_rows_limit);
    w.u32(req.actions.len() as u32);
    for sub in &req.actions {
        w.fixed(&sub.salt);
        write_action(&mut w, &sub.action);
    }
    w.finish()
}

pub fn decode_tier3_request(bytes: &[u8]) -> Result<Tier3SyncRequest, CodecError> {
    let mut r = Reader::new(bytes);
    if r.u8()? != TIER3_WIRE_VERSION || r.u8()? != 1 {
        return Err(CodecError);
    }
    let incarnation = r.u64()?;
    let installation: Installation = r.take(16)?.try_into().map_err(|_| CodecError)?;
    let schema_family = r.u32()?;
    let schema_revision = r.u32()?;
    let base = r.u64()?;
    let first_number = r.u64()?;
    let chain: Chain = r.take(32)?.try_into().map_err(|_| CodecError)?;
    let attached_version = r.u64()?;
    let attached_digest: Digest32 = r.take(32)?.try_into().map_err(|_| CodecError)?;

    let behind_len = r.u32()? as usize;
    if behind_len > MAX_TIER3_LIST_LEN {
        return Err(CodecError);
    }
    let mut behind_units = Vec::with_capacity(behind_len);
    for _ in 0..behind_len {
        let u = read_unit(&mut r)?;
        let cut = r.u64()?;
        behind_units.push((u, cut));
    }

    let att_len = r.u32()? as usize;
    if att_len > MAX_TIER3_LIST_LEN {
        return Err(CodecError);
    }
    let mut attached_units = Vec::with_capacity(att_len);
    for _ in 0..att_len {
        attached_units.push(read_unit(&mut r)?);
    }

    let want_att_len = r.u32()? as usize;
    if want_att_len > MAX_TIER3_LIST_LEN {
        return Err(CodecError);
    }
    let mut want_attach = Vec::with_capacity(want_att_len);
    for _ in 0..want_att_len {
        want_attach.push(read_unit(&mut r)?);
    }

    let want_rel_len = r.u32()? as usize;
    if want_rel_len > MAX_TIER3_LIST_LEN {
        return Err(CodecError);
    }
    let mut want_release = Vec::with_capacity(want_rel_len);
    for _ in 0..want_rel_len {
        want_release.push(read_unit(&mut r)?);
    }

    let tr_len = r.u32()? as usize;
    if tr_len > MAX_TIER3_LIST_LEN {
        return Err(CodecError);
    }
    let mut transfers = Vec::with_capacity(tr_len);
    for _ in 0..tr_len {
        transfers.push(read_transfer_cursor(&mut r)?);
    }

    let max_reply_bytes = r.u32()?;
    let page_rows_limit = r.u32()?;

    let act_len = r.u32()? as usize;
    if act_len > MAX_TIER3_LIST_LEN {
        return Err(CodecError);
    }
    let mut actions = Vec::with_capacity(act_len);
    for _ in 0..act_len {
        let salt: Salt = r.take(8)?.try_into().map_err(|_| CodecError)?;
        let action = read_action(&mut r)?;
        actions.push(Tier3SubmittedAction { salt, action });
    }
    r.finish()?;
    Ok(Tier3SyncRequest {
        incarnation,
        installation,
        schema_family,
        schema_revision,
        base,
        first_number,
        chain,
        attached_version,
        attached_digest,
        behind_units,
        attached_units,
        want_attach,
        want_release,
        transfers,
        max_reply_bytes,
        page_rows_limit,
        actions,
    })
}

pub fn encode_tier3_reply(reply: &Tier3SyncReply) -> Vec<u8> {
    let mut w = Writer::new();
    w.u8(TIER3_WIRE_VERSION);
    match reply {
        Tier3SyncReply::Ok(resp) => {
            w.u8(2); // Ok tag
            w.u64(resp.incarnation);
            w.fixed(&resp.installation);
            w.u64(resp.base);
            w.u64(resp.position);
            w.u64(resp.durable_position);
            w.u8(resp.durability_mode as u8);
            w.u64(resp.frontier);
            w.fixed(&resp.chain);
            w.u64(resp.attached_version);
            w.fixed(&resp.attached_digest);
            w.u32(resp.outcomes.len() as u32);
            for o in &resp.outcomes {
                write_outcome(&mut w, o);
            }
            w.u32(resp.directory_deltas.len() as u32);
            for d in &resp.directory_deltas {
                w.u64(d.dir_pos);
                write_partition(&mut w, &d.partition);
                match &d.parent_partition {
                    Some(pp) => {
                        w.u8(1);
                        write_partition(&mut w, pp);
                    }
                    None => w.u8(0),
                }
                w.u8(u8::from(d.attached));
                match d.role {
                    Some(role) => {
                        w.u8(1);
                        w.u8(role as u8);
                    }
                    None => w.u8(0),
                }
                match d.expires_at {
                    Some(exp) => {
                        w.u8(1);
                        w.i64(exp);
                    }
                    None => w.u8(0),
                }
                w.i64(d.order_key);
                w.u32(d.initial_units.len() as u32);
                for u in &d.initial_units {
                    write_unit(&mut w, u);
                }
            }
            w.u32(resp.detached_partitions.len() as u32);
            for p in &resp.detached_partitions {
                write_partition(&mut w, p);
            }
            w.u32(resp.unit_deltas.len() as u32);
            for ud in &resp.unit_deltas {
                write_unit(&mut w, &ud.unit);
                w.u64(ud.cut);
                w.u32(ud.rows.len() as u32);
                for rd in &ud.rows {
                    w.text16(&rd.collection);
                    w.text16(&rd.key);
                    match &rd.value {
                        Some(v) => {
                            w.u8(1);
                            w.bytes32(v);
                        }
                        None => w.u8(0),
                    }
                }
            }
            w.u32(resp.staged_pages.len() as u32);
            for sp in &resp.staged_pages {
                write_unit(&mut w, &sp.unit);
                w.u64(sp.target_cut);
                w.u32(sp.page_index);
                w.u32(sp.total_pages);
                w.u32(sp.rows.len() as u32);
                for (c, k, v) in &sp.rows {
                    w.text16(c);
                    w.text16(k);
                    w.bytes32(v);
                }
                w.u32(sp.tombstones.len() as u32);
                for (c, k) in &sp.tombstones {
                    w.text16(c);
                    w.text16(k);
                }
                match &sp.next_cursor {
                    Some(cur) => {
                        w.u8(1);
                        write_transfer_cursor(&mut w, cur);
                    }
                    None => w.u8(0),
                }
                w.u8(u8::from(sp.restart_required));
                w.u8(u8::from(sp.publish));
            }
            w.u32(resp.deferred_units.len() as u32);
            for u in &resp.deferred_units {
                write_unit(&mut w, u);
            }
        }
        Tier3SyncReply::Refused(refusal) => {
            w.u8(3); // Refused tag
            match refusal {
                Tier3Refusal::WrongIncarnation {
                    server_incarnation,
                    restored_frontier,
                    restored_chain,
                    preserved_verdicts,
                } => {
                    w.u8(1);
                    w.u64(*server_incarnation);
                    w.u64(*restored_frontier);
                    w.fixed(restored_chain);
                    w.u32(preserved_verdicts.len() as u32);
                    for o in preserved_verdicts {
                        write_outcome(&mut w, o);
                    }
                }
                Tier3Refusal::WrongBase => w.u8(2),
                Tier3Refusal::CopiedStore {
                    server_frontier,
                    server_chain,
                    matched_verdicts,
                } => {
                    w.u8(3);
                    w.u64(*server_frontier);
                    w.fixed(server_chain);
                    w.u32(matched_verdicts.len() as u32);
                    for o in matched_verdicts {
                        write_outcome(&mut w, o);
                    }
                }
                Tier3Refusal::AttachedResyncRequired {
                    server_attached_version,
                } => {
                    w.u8(4);
                    w.u64(*server_attached_version);
                }
                Tier3Refusal::FamilyRetired { min_schema_family } => {
                    w.u8(5);
                    w.u32(*min_schema_family);
                }
                Tier3Refusal::UpdateRequired(info) => {
                    w.u8(6);
                    w.u16(info.min_protocol_version);
                    w.u32(info.min_schema_family);
                    w.u32(info.min_schema_revision);
                    w.u32(info.min_app_build);
                    w.text16(&info.update_url);
                    w.text16(&info.message);
                }
                Tier3Refusal::AccountDeleted => w.u8(7),
                Tier3Refusal::DurabilityBackpressure => w.u8(8),
                Tier3Refusal::Unauthorized => w.u8(9),
            }
        }
    }
    w.finish()
}

pub fn decode_tier3_reply(bytes: &[u8]) -> Result<Tier3SyncReply, CodecError> {
    let mut r = Reader::new(bytes);
    if r.u8()? != TIER3_WIRE_VERSION {
        return Err(CodecError);
    }
    let reply = match r.u8()? {
        2 => {
            let incarnation = r.u64()?;
            let installation: Installation = r.take(16)?.try_into().map_err(|_| CodecError)?;
            let base = r.u64()?;
            let position = r.u64()?;
            let durable_position = r.u64()?;
            let durability_mode = DurabilityModeFlag::from_u8(r.u8()?)?;
            let frontier = r.u64()?;
            let chain: Chain = r.take(32)?.try_into().map_err(|_| CodecError)?;
            let attached_version = r.u64()?;
            let attached_digest: Digest32 = r.take(32)?.try_into().map_err(|_| CodecError)?;

            let out_len = r.u32()? as usize;
            if out_len > MAX_TIER3_LIST_LEN {
                return Err(CodecError);
            }
            let mut outcomes = Vec::with_capacity(out_len);
            for _ in 0..out_len {
                outcomes.push(read_outcome(&mut r)?);
            }

            let dir_len = r.u32()? as usize;
            if dir_len > MAX_TIER3_LIST_LEN {
                return Err(CodecError);
            }
            let mut directory_deltas = Vec::with_capacity(dir_len);
            for _ in 0..dir_len {
                let dir_pos = r.u64()?;
                let partition = read_partition(&mut r)?;
                let parent_partition = match r.u8()? {
                    0 => None,
                    1 => Some(read_partition(&mut r)?),
                    _ => return Err(CodecError),
                };
                let attached = match r.u8()? {
                    0 => false,
                    1 => true,
                    _ => return Err(CodecError),
                };
                let role = match r.u8()? {
                    0 => None,
                    1 => Some(Role::from_u8(r.u8()?)?),
                    _ => return Err(CodecError),
                };
                let expires_at = match r.u8()? {
                    0 => None,
                    1 => Some(r.i64()?),
                    _ => return Err(CodecError),
                };
                let order_key = r.i64()?;
                let iu_len = r.u32()? as usize;
                if iu_len > MAX_TIER3_LIST_LEN {
                    return Err(CodecError);
                }
                let mut initial_units = Vec::with_capacity(iu_len);
                for _ in 0..iu_len {
                    initial_units.push(read_unit(&mut r)?);
                }
                directory_deltas.push(DirectoryDelta {
                    dir_pos,
                    partition,
                    parent_partition,
                    attached,
                    role,
                    expires_at,
                    order_key,
                    initial_units,
                });
            }

            let det_len = r.u32()? as usize;
            if det_len > MAX_TIER3_LIST_LEN {
                return Err(CodecError);
            }
            let mut detached_partitions = Vec::with_capacity(det_len);
            for _ in 0..det_len {
                detached_partitions.push(read_partition(&mut r)?);
            }

            let ud_len = r.u32()? as usize;
            if ud_len > MAX_TIER3_LIST_LEN {
                return Err(CodecError);
            }
            let mut unit_deltas = Vec::with_capacity(ud_len);
            for _ in 0..ud_len {
                let unit = read_unit(&mut r)?;
                let cut = r.u64()?;
                let r_len = r.u32()? as usize;
                if r_len > MAX_TIER3_LIST_LEN {
                    return Err(CodecError);
                }
                let mut rows = Vec::with_capacity(r_len);
                for _ in 0..r_len {
                    let collection = r.text16(MAX_COLLECTION_BYTES)?;
                    let key = r.text16(MAX_KEY_BYTES)?;
                    let value = match r.u8()? {
                        0 => None,
                        1 => Some(r.bytes32(MAX_TIER3_ROW_BYTES)?),
                        _ => return Err(CodecError),
                    };
                    rows.push(RowDelta {
                        collection,
                        key,
                        value,
                    });
                }
                unit_deltas.push(UnitDelta { unit, cut, rows });
            }

            let sp_len = r.u32()? as usize;
            if sp_len > MAX_TIER3_LIST_LEN {
                return Err(CodecError);
            }
            let mut staged_pages = Vec::with_capacity(sp_len);
            for _ in 0..sp_len {
                let unit = read_unit(&mut r)?;
                let target_cut = r.u64()?;
                let page_index = r.u32()?;
                let total_pages = r.u32()?;
                let r_len = r.u32()? as usize;
                if r_len > MAX_TIER3_LIST_LEN {
                    return Err(CodecError);
                }
                let mut rows = Vec::with_capacity(r_len);
                for _ in 0..r_len {
                    let c = r.text16(MAX_COLLECTION_BYTES)?;
                    let k = r.text16(MAX_KEY_BYTES)?;
                    let v = r.bytes32(MAX_TIER3_ROW_BYTES)?;
                    rows.push((c, k, v));
                }
                let t_len = r.u32()? as usize;
                if t_len > MAX_TIER3_LIST_LEN {
                    return Err(CodecError);
                }
                let mut tombstones = Vec::with_capacity(t_len);
                for _ in 0..t_len {
                    let c = r.text16(MAX_COLLECTION_BYTES)?;
                    let k = r.text16(MAX_KEY_BYTES)?;
                    tombstones.push((c, k));
                }
                let next_cursor = match r.u8()? {
                    0 => None,
                    1 => Some(read_transfer_cursor(&mut r)?),
                    _ => return Err(CodecError),
                };
                let restart_required = match r.u8()? {
                    0 => false,
                    1 => true,
                    _ => return Err(CodecError),
                };
                let publish = match r.u8()? {
                    0 => false,
                    1 => true,
                    _ => return Err(CodecError),
                };
                staged_pages.push(StagedPage {
                    unit,
                    target_cut,
                    page_index,
                    total_pages,
                    rows,
                    tombstones,
                    next_cursor,
                    restart_required,
                    publish,
                });
            }

            let def_len = r.u32()? as usize;
            if def_len > MAX_TIER3_LIST_LEN {
                return Err(CodecError);
            }
            let mut deferred_units = Vec::with_capacity(def_len);
            for _ in 0..def_len {
                deferred_units.push(read_unit(&mut r)?);
            }

            Tier3SyncReply::Ok(Tier3SyncResponse {
                incarnation,
                installation,
                base,
                position,
                durable_position,
                durability_mode,
                frontier,
                chain,
                attached_version,
                attached_digest,
                outcomes,
                directory_deltas,
                detached_partitions,
                unit_deltas,
                staged_pages,
                deferred_units,
            })
        }
        3 => {
            let refusal = match r.u8()? {
                1 => {
                    let server_incarnation = r.u64()?;
                    let restored_frontier = r.u64()?;
                    let restored_chain: Chain = r.take(32)?.try_into().map_err(|_| CodecError)?;
                    let v_len = r.u32()? as usize;
                    if v_len > MAX_TIER3_LIST_LEN {
                        return Err(CodecError);
                    }
                    let mut preserved_verdicts = Vec::with_capacity(v_len);
                    for _ in 0..v_len {
                        preserved_verdicts.push(read_outcome(&mut r)?);
                    }
                    Tier3Refusal::WrongIncarnation {
                        server_incarnation,
                        restored_frontier,
                        restored_chain,
                        preserved_verdicts,
                    }
                }
                2 => Tier3Refusal::WrongBase,
                3 => {
                    let server_frontier = r.u64()?;
                    let server_chain: Chain = r.take(32)?.try_into().map_err(|_| CodecError)?;
                    let v_len = r.u32()? as usize;
                    if v_len > MAX_TIER3_LIST_LEN {
                        return Err(CodecError);
                    }
                    let mut matched_verdicts = Vec::with_capacity(v_len);
                    for _ in 0..v_len {
                        matched_verdicts.push(read_outcome(&mut r)?);
                    }
                    Tier3Refusal::CopiedStore {
                        server_frontier,
                        server_chain,
                        matched_verdicts,
                    }
                }
                4 => Tier3Refusal::AttachedResyncRequired {
                    server_attached_version: r.u64()?,
                },
                5 => Tier3Refusal::FamilyRetired {
                    min_schema_family: r.u32()?,
                },
                6 => Tier3Refusal::UpdateRequired(UpdateRequiredInfo {
                    min_protocol_version: r.u16()?,
                    min_schema_family: r.u32()?,
                    min_schema_revision: r.u32()?,
                    min_app_build: r.u32()?,
                    update_url: r.text16(2048)?,
                    message: r.text16(2048)?,
                }),
                7 => Tier3Refusal::AccountDeleted,
                8 => Tier3Refusal::DurabilityBackpressure,
                9 => Tier3Refusal::Unauthorized,
                _ => return Err(CodecError),
            };
            Tier3SyncReply::Refused(refusal)
        }
        _ => return Err(CodecError),
    };
    r.finish()?;
    Ok(reply)
}

fn write_partition(w: &mut Writer, p: &PartitionId) {
    match p {
        PartitionId::Everyone => w.u8(0),
        PartitionId::Account(a) => {
            w.u8(1);
            w.text16(a);
        }
        PartitionId::Root { group, root_id } => {
            w.u8(2);
            w.text16(group);
            w.text16(root_id);
        }
    }
}

fn read_partition(r: &mut Reader<'_>) -> Result<PartitionId, CodecError> {
    match r.u8()? {
        0 => Ok(PartitionId::Everyone),
        1 => Ok(PartitionId::Account(r.text16(MAX_KEY_BYTES)?)),
        2 => Ok(PartitionId::Root {
            group: r.text16(MAX_COLLECTION_BYTES)?,
            root_id: r.text16(MAX_KEY_BYTES)?,
        }),
        _ => Err(CodecError),
    }
}

fn write_unit(w: &mut Writer, u: &UnitId) {
    match u {
        UnitId::AccountRoots => w.u8(0),
        UnitId::PartitionEager(p) => {
            w.u8(1);
            write_partition(w, p);
        }
        UnitId::Segment {
            partition,
            collection,
            segment_index,
        } => {
            w.u8(2);
            write_partition(w, partition);
            w.text16(collection);
            w.u32(*segment_index);
        }
    }
}

fn read_unit(r: &mut Reader<'_>) -> Result<UnitId, CodecError> {
    match r.u8()? {
        0 => Ok(UnitId::AccountRoots),
        1 => Ok(UnitId::PartitionEager(read_partition(r)?)),
        2 => Ok(UnitId::Segment {
            partition: read_partition(r)?,
            collection: r.text16(MAX_COLLECTION_BYTES)?,
            segment_index: r.u32()?,
        }),
        _ => Err(CodecError),
    }
}

fn write_transfer_cursor(w: &mut Writer, t: &TransferCursor) {
    write_unit(w, &t.unit);
    w.u64(t.start_pos);
    match t.catchup_end_pos {
        Some(end) => {
            w.u8(1);
            w.u64(end);
        }
        None => w.u8(0),
    }
    match &t.last_collection {
        Some(c) => {
            w.u8(1);
            w.text16(c);
        }
        None => w.u8(0),
    }
    match &t.last_key {
        Some(k) => {
            w.u8(1);
            w.text16(k);
        }
        None => w.u8(0),
    }
    w.u64(t.last_catchup_pos);
    w.u8(t.phase as u8);
}

fn read_transfer_cursor(r: &mut Reader<'_>) -> Result<TransferCursor, CodecError> {
    let unit = read_unit(r)?;
    let start_pos = r.u64()?;
    let catchup_end_pos = match r.u8()? {
        0 => None,
        1 => Some(r.u64()?),
        _ => return Err(CodecError),
    };
    let last_collection = match r.u8()? {
        0 => None,
        1 => Some(r.text16(MAX_COLLECTION_BYTES)?),
        _ => return Err(CodecError),
    };
    let last_key = match r.u8()? {
        0 => None,
        1 => Some(r.text16(MAX_KEY_BYTES)?),
        _ => return Err(CodecError),
    };
    let last_catchup_pos = r.u64()?;
    let phase = TransferPhase::from_u8(r.u8()?)?;
    Ok(TransferCursor {
        unit,
        start_pos,
        catchup_end_pos,
        last_collection,
        last_key,
        last_catchup_pos,
        phase,
    })
}

fn write_action(w: &mut Writer, a: &Tier3Action) {
    match a {
        Tier3Action::RowWrite {
            partition,
            collection,
            key,
            value,
        } => {
            w.u8(1);
            write_partition(w, partition);
            w.text16(collection);
            w.text16(key);
            match value {
                Some(v) => {
                    w.u8(1);
                    w.bytes32(v);
                }
                None => w.u8(0),
            }
        }
        Tier3Action::RowOp {
            partition,
            op_bytes,
        } => {
            w.u8(2);
            write_partition(w, partition);
            w.bytes16(op_bytes);
        }
        Tier3Action::CreateRoot {
            group,
            root_id,
            parent_partition,
            root_value,
        } => {
            w.u8(3);
            w.text16(group);
            w.text16(root_id);
            match parent_partition {
                Some(p) => {
                    w.u8(1);
                    write_partition(w, p);
                }
                None => w.u8(0),
            }
            w.bytes32(root_value);
        }
        Tier3Action::GrantMember {
            partition,
            target_account,
            role,
            expires_at,
        } => {
            w.u8(4);
            write_partition(w, partition);
            w.text16(target_account);
            w.u8(*role as u8);
            match expires_at {
                Some(e) => {
                    w.u8(1);
                    w.i64(*e);
                }
                None => w.u8(0),
            }
        }
        Tier3Action::RevokeMember {
            partition,
            target_account,
        } => {
            w.u8(5);
            write_partition(w, partition);
            w.text16(target_account);
        }
        Tier3Action::LeavePartition { partition } => {
            w.u8(6);
            write_partition(w, partition);
        }
        Tier3Action::DeleteRoot { partition } => {
            w.u8(7);
            write_partition(w, partition);
        }
        Tier3Action::ConditionalBackfill {
            partition,
            collection,
            key,
            field_number,
            monotonic_i64,
        } => {
            w.u8(8);
            write_partition(w, partition);
            w.text16(collection);
            w.text16(key);
            w.u32(*field_number);
            w.i64(*monotonic_i64);
        }
        Tier3Action::CallOp {
            partitions,
            op_id,
            args,
        } => {
            w.u8(9);
            w.u8(partitions.len() as u8);
            for p in partitions {
                write_partition(w, p);
            }
            w.u32(*op_id);
            w.u8(args.len() as u8);
            for a in args {
                write_op_value(w, a);
            }
        }
    }
}

fn read_action(r: &mut Reader<'_>) -> Result<Tier3Action, CodecError> {
    match r.u8()? {
        1 => {
            let partition = read_partition(r)?;
            let collection = r.text16(MAX_COLLECTION_BYTES)?;
            let key = r.text16(MAX_KEY_BYTES)?;
            let value = match r.u8()? {
                0 => None,
                1 => Some(r.bytes32(MAX_TIER3_ROW_BYTES)?),
                _ => return Err(CodecError),
            };
            Ok(Tier3Action::RowWrite {
                partition,
                collection,
                key,
                value,
            })
        }
        2 => {
            let partition = read_partition(r)?;
            let op_bytes = r.bytes16(MAX_OP_BYTES)?;
            Ok(Tier3Action::RowOp {
                partition,
                op_bytes,
            })
        }
        3 => {
            let group = r.text16(MAX_COLLECTION_BYTES)?;
            let root_id = r.text16(MAX_KEY_BYTES)?;
            let parent_partition = match r.u8()? {
                0 => None,
                1 => Some(read_partition(r)?),
                _ => return Err(CodecError),
            };
            let root_value = r.bytes32(MAX_TIER3_ROW_BYTES)?;
            Ok(Tier3Action::CreateRoot {
                group,
                root_id,
                parent_partition,
                root_value,
            })
        }
        4 => {
            let partition = read_partition(r)?;
            let target_account = r.text16(MAX_KEY_BYTES)?;
            let role = Role::from_u8(r.u8()?)?;
            let expires_at = match r.u8()? {
                0 => None,
                1 => Some(r.i64()?),
                _ => return Err(CodecError),
            };
            Ok(Tier3Action::GrantMember {
                partition,
                target_account,
                role,
                expires_at,
            })
        }
        5 => {
            let partition = read_partition(r)?;
            let target_account = r.text16(MAX_KEY_BYTES)?;
            Ok(Tier3Action::RevokeMember {
                partition,
                target_account,
            })
        }
        6 => Ok(Tier3Action::LeavePartition {
            partition: read_partition(r)?,
        }),
        7 => Ok(Tier3Action::DeleteRoot {
            partition: read_partition(r)?,
        }),
        8 => Ok(Tier3Action::ConditionalBackfill {
            partition: read_partition(r)?,
            collection: r.text16(MAX_COLLECTION_BYTES)?,
            key: r.text16(MAX_KEY_BYTES)?,
            field_number: r.u32()?,
            monotonic_i64: r.i64()?,
        }),
        9 => {
            let p_len = r.u8()? as usize;
            if p_len == 0 || p_len > MAX_OP_PARTITIONS {
                return Err(CodecError);
            }
            let mut partitions = Vec::with_capacity(p_len);
            for _ in 0..p_len {
                partitions.push(read_partition(r)?);
            }
            let op_id = r.u32()?;
            let a_len = r.u8()? as usize;
            if a_len > MAX_OP_PARAMS {
                return Err(CodecError);
            }
            let mut args = Vec::with_capacity(a_len);
            for _ in 0..a_len {
                args.push(read_op_value(r)?);
            }
            Ok(Tier3Action::CallOp {
                partitions,
                op_id,
                args,
            })
        }
        _ => Err(CodecError),
    }
}

fn write_outcome(w: &mut Writer, o: &Tier3Outcome) {
    w.u64(o.number);
    w.u8(u8::from(o.accepted));
    w.u8(o.reason);
    w.u16(o.app_reason);
    w.u64(o.position);
    w.fixed(&o.chain);
    w.u16(o.written_units.len() as u16);
    for u in &o.written_units {
        write_unit(w, u);
    }
    w.u16(o.server_stamps.len() as u16);
    for (fnum, ts) in &o.server_stamps {
        w.u32(*fnum);
        w.i64(*ts);
    }
    w.u16(o.resolved_writes.len() as u16);
    for rw in &o.resolved_writes {
        write_partition(w, &rw.partition);
        w.text16(&rw.collection);
        w.text16(&rw.key);
        match &rw.value {
            Some(v) => {
                w.u8(1);
                w.bytes32(v);
            }
            None => w.u8(0),
        }
    }
}

fn read_outcome(r: &mut Reader<'_>) -> Result<Tier3Outcome, CodecError> {
    let number = r.u64()?;
    let accepted = match r.u8()? {
        0 => false,
        1 => true,
        _ => return Err(CodecError),
    };
    let reason = r.u8()?;
    let app_reason = r.u16()?;
    let position = r.u64()?;
    let chain: Chain = r.take(32)?.try_into().map_err(|_| CodecError)?;
    let wu_len = r.u16()? as usize;
    if wu_len > 64 {
        return Err(CodecError);
    }
    let mut written_units = Vec::with_capacity(wu_len);
    for _ in 0..wu_len {
        written_units.push(read_unit(r)?);
    }
    let st_len = r.u16()? as usize;
    if st_len > 64 {
        return Err(CodecError);
    }
    let mut server_stamps = Vec::with_capacity(st_len);
    for _ in 0..st_len {
        let f = r.u32()?;
        let v = r.i64()?;
        server_stamps.push((f, v));
    }
    let rw_len = r.u16()? as usize;
    if rw_len > MAX_OP_WRITES {
        return Err(CodecError);
    }
    let mut resolved_writes = Vec::with_capacity(rw_len);
    for _ in 0..rw_len {
        let partition = read_partition(r)?;
        let collection = r.text16(MAX_COLLECTION_BYTES)?;
        let key = r.text16(MAX_KEY_BYTES)?;
        let value = match r.u8()? {
            0 => None,
            1 => Some(r.bytes32(MAX_TIER3_ROW_BYTES)?),
            _ => return Err(CodecError),
        };
        resolved_writes.push(ResolvedRowWrite {
            partition,
            collection,
            key,
            value,
        });
    }
    Ok(Tier3Outcome {
        number,
        accepted,
        reason,
        app_reason,
        position,
        chain,
        written_units,
        server_stamps,
        resolved_writes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn tier3_binary_request_and_reply_round_trip_in_no_std() {
        let unit = UnitId::Segment {
            partition: PartitionId::Root {
                group: "chats".into(),
                root_id: "c1".into(),
            },
            collection: "messages".into(),
            segment_index: 2,
        };
        let req = Tier3SyncRequest {
            incarnation: 7,
            installation: [0x22; 16],
            schema_family: 1,
            schema_revision: 3,
            base: 42,
            first_number: 10,
            chain: [0xAB; 32],
            attached_version: 5,
            attached_digest: attached_units_digest(core::slice::from_ref(&unit)),
            behind_units: vec![(unit.clone(), 40)],
            attached_units: vec![],
            want_attach: vec![UnitId::AccountRoots],
            want_release: vec![],
            transfers: vec![TransferCursor {
                unit: unit.clone(),
                start_pos: 38,
                catchup_end_pos: Some(42),
                last_collection: Some("messages".into()),
                last_key: Some("m9".into()),
                last_catchup_pos: 40,
                phase: TransferPhase::Catchup,
            }],
            max_reply_bytes: 1_048_576,
            page_rows_limit: 64,
            actions: vec![
                Tier3SubmittedAction {
                    salt: [1; 8],
                    action: Tier3Action::RowWrite {
                        partition: PartitionId::Root {
                            group: "chats".into(),
                            root_id: "c1".into(),
                        },
                        collection: "messages".into(),
                        key: "m10".into(),
                        value: Some(b"hello".to_vec()),
                    },
                },
                Tier3SubmittedAction {
                    salt: [2; 8],
                    action: Tier3Action::ConditionalBackfill {
                        partition: PartitionId::Root {
                            group: "chats".into(),
                            root_id: "c1".into(),
                        },
                        collection: "conversations".into(),
                        key: "c1".into(),
                        field_number: 3,
                        monotonic_i64: 999,
                    },
                },
                Tier3SubmittedAction {
                    salt: [3; 8],
                    action: Tier3Action::CallOp {
                        partitions: vec![
                            PartitionId::Account("alice".into()),
                            PartitionId::Everyone,
                        ],
                        op_id: 7,
                        args: vec![
                            OpValue::Text("draft-1".into()),
                            OpValue::Enum(2),
                            OpValue::Bytes(vec![1, 2, 3]),
                        ],
                    },
                },
            ],
        };
        let encoded = encode_tier3_request(&req);
        let decoded = decode_tier3_request(&encoded).unwrap();
        assert_eq!(req, decoded);

        let reply = Tier3SyncReply::Ok(Tier3SyncResponse {
            incarnation: 7,
            installation: [0x22; 16],
            base: 42,
            position: 45,
            durable_position: 0,
            durability_mode: DurabilityModeFlag::Ephemeral,
            frontier: 11,
            chain: [0xCD; 32],
            attached_version: 6,
            attached_digest: attached_units_digest(&[UnitId::AccountRoots, unit.clone()]),
            outcomes: vec![Tier3Outcome {
                number: 10,
                accepted: true,
                reason: 0,
                app_reason: 0,
                position: 44,
                chain: [0xEE; 32],
                written_units: vec![UnitId::AccountRoots, unit.clone()],
                server_stamps: vec![(2, 1_700_000_000)],
                resolved_writes: vec![ResolvedRowWrite {
                    partition: PartitionId::Everyone,
                    collection: "posts".into(),
                    key: "draft-1".into(),
                    value: Some(vec![9, 8, 7]),
                }],
            }],
            directory_deltas: vec![DirectoryDelta {
                dir_pos: 44,
                partition: PartitionId::Root {
                    group: "chats".into(),
                    root_id: "c1".into(),
                },
                parent_partition: None,
                attached: true,
                role: Some(Role::Owner),
                expires_at: None,
                order_key: 1_700_000_000,
                initial_units: vec![unit.clone()],
            }],
            detached_partitions: vec![],
            unit_deltas: vec![],
            staged_pages: vec![],
            deferred_units: vec![unit],
        });
        let r_enc = encode_tier3_reply(&reply);
        let r_dec = decode_tier3_reply(&r_enc).unwrap();
        assert_eq!(reply, r_dec);
    }
}
